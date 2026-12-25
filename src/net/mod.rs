//! Fetching tracks over HTTP while they play.
//!
//! One thread does all of it: an async runtime that sleeps whenever no
//! bytes are arriving, however many tracks are being fetched. Requests
//! go through one client, so connections are kept and used again, with
//! HTTP/2 where the server speaks it. Certificates are checked by the
//! system's own verifier, which is what makes certificates a user has
//! installed count (on Android, see [`android`]).
//!
//! * [`meter`]: what the connection carries, measured from what arrives.
//! * `fetch`: one track's bytes into a [`crate::growing`] entry, by range
//!   requests that go where the readers need them, through failures.
//! * [`stream`]: a track offered in several qualities, played in the
//!   best the connection carries and changed on the way if that changes.
//! * [`jellyfin`]: the addresses a Jellyfin server offers a track at.

pub(crate) mod fetch;
pub mod jellyfin;
pub mod meter;
pub mod stream;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use tokio::sync::{oneshot, Notify};

use crate::error::{Error, ErrorKind};
use meter::Meter;

/// One thing to ask a server for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    /// Sent with it, besides those every request gets.
    pub headers: Vec<(String, String)>,
}

impl Request {
    pub fn get(url: impl Into<String>) -> Self {
        Self { url: url.into(), headers: Vec::new() }
    }
}

#[derive(Clone, Debug)]
pub struct NetOptions {
    pub user_agent: String,
    /// Sent with every request: how the server knows the user.
    pub headers: Vec<(String, String)>,
    pub connect_timeout: Duration,
    /// A request from which nothing has come for this long is dropped
    /// and made again.
    pub quiet_timeout: Duration,
    /// A fetch that has had nothing at all for this long, through
    /// however many attempts, fails.
    pub give_up: Duration,
    /// What the connection carried when it was last used, in bits a
    /// second, if the application kept that: the first track is then
    /// started at a quality to suit.
    pub told_bits_per_second: Option<f64>,
}

impl Default for NetOptions {
    fn default() -> Self {
        Self {
            user_agent: concat!("RustyAmp/", env!("CARGO_PKG_VERSION")).to_string(),
            headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            quiet_timeout: Duration::from_secs(12),
            give_up: Duration::from_secs(45),
            told_bits_per_second: None,
        }
    }
}

struct Inner {
    handle: tokio::runtime::Handle,
    client: reqwest::Client,
    meter: Meter,
    options: NetOptions,
    /// The most bits a second a track is to be fetched at; 0 for no limit.
    ceiling: AtomicU64,
    /// Wakes whatever waits before trying again.
    nudge: Notify,
    /// The fetches of files, which take turns: see `fetch.rs`.
    turns: Mutex<Vec<std::sync::Weak<fetch::Control>>>,
    serial: AtomicU64,
    since: std::time::Instant,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    thread_id: ThreadId,
}

/// The engine's network side. Cheap to clone; the thread stops when the
/// last clone and the last fetch are gone.
#[derive(Clone)]
pub struct Net(Arc<Inner>);

impl Net {
    pub fn new(options: NetOptions) -> Result<Self, Error> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let for_client = options.clone();
        let thread = thread::Builder::new()
            .name("rustyamp-net".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread().enable_io().enable_time().build() {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        let _ = ready_tx.send(Err(Error::from(e).about("starting the network thread")));
                        return;
                    }
                };
                let client = runtime.block_on(async { client(&for_client) });
                let _ = ready_tx.send(client.map(|client| (runtime.handle().clone(), client)));
                // Runs the fetches until the engine's network side goes.
                let _ = runtime.block_on(stop_rx);
            })
            .map_err(|e| Error::from(e).about("starting the network thread"))?;
        let (handle, client) = ready_rx
            .recv()
            .map_err(|_| Error::new(ErrorKind::Other, "the network thread did not start"))??;
        Ok(Self(Arc::new(Inner {
            handle,
            client,
            meter: Meter::new(options.told_bits_per_second),
            options,
            ceiling: AtomicU64::new(0),
            nudge: Notify::new(),
            turns: Mutex::new(Vec::new()),
            serial: AtomicU64::new(1),
            since: std::time::Instant::now(),
            stop: Mutex::new(Some(stop_tx)),
            thread_id: thread.thread().id(),
            thread: Mutex::new(Some(thread)),
        })))
    }

    pub fn meter(&self) -> &Meter {
        &self.0.meter
    }

    pub fn options(&self) -> &NetOptions {
        &self.0.options
    }

    pub(crate) fn client(&self) -> &reqwest::Client {
        &self.0.client
    }

    pub(crate) fn handle(&self) -> &tokio::runtime::Handle {
        &self.0.handle
    }

    pub(crate) fn turns(&self) -> &Mutex<Vec<std::sync::Weak<fetch::Control>>> {
        &self.0.turns
    }

    pub(crate) fn next_serial(&self) -> u64 {
        self.0.serial.fetch_add(1, Ordering::Relaxed)
    }

    /// Milliseconds since the network side started; never 0.
    pub(crate) fn clock(&self) -> u64 {
        self.0.since.elapsed().as_millis() as u64 + 1
    }

    /// The most a track is to be fetched at on the network in use, in
    /// bits a second: for a connection that is paid for by the byte.
    /// `None` for the best there is. A track being played above a new
    /// limit moves down at the end of what it has fetched.
    pub fn set_ceiling(&self, bits_per_second: Option<u32>) {
        self.0.ceiling.store(u64::from(bits_per_second.unwrap_or(0)), Ordering::Relaxed);
    }

    pub fn ceiling(&self) -> Option<u32> {
        match self.0.ceiling.load(Ordering::Relaxed) {
            0 => None,
            limit => Some(limit as u32),
        }
    }

    /// The device has moved to another network: what was measured of
    /// the old one is forgotten, and whatever waits to try again tries
    /// now. `told_bits_per_second`: what the new one carries, if known.
    pub fn network_changed(&self, told_bits_per_second: Option<f64>) {
        self.0.meter.reset(told_bits_per_second);
        self.nudge();
    }

    /// Whatever waits before trying again tries now: for when the
    /// application learns that the connection is back.
    pub fn nudge(&self) {
        self.0.nudge.notify_waiters();
    }

    pub(crate) async fn nudged(&self) {
        self.0.nudge.notified().await;
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = stop.send(());
        }
        let thread = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(thread) = thread {
            // The last clone may be let go by a fetch, on the thread itself.
            if thread::current().id() != self.thread_id {
                let _ = thread.join();
            }
        }
    }
}

fn client(options: &NetOptions) -> Result<reqwest::Client, Error> {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
    let mut headers = HeaderMap::new();
    for (name, value) in &options.headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Error::new(ErrorKind::Other, format!("{name}: not a header's name")))?;
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| Error::new(ErrorKind::Other, format!("{name}: not a header's value")))?;
        // Kept out of anything the client logs.
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    reqwest::Client::builder()
        .user_agent(options.user_agent.clone())
        .default_headers(headers)
        .connect_timeout(options.connect_timeout)
        .read_timeout(options.quiet_timeout)
        // A connection is kept for the next track, and the one after.
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(4)
        .tcp_keepalive(Duration::from_secs(60))
        .tcp_nodelay(true)
        .http2_adaptive_window(true)
        .build()
        .map_err(|e| Error::new(ErrorKind::Other, format!("setting up the HTTP client: {}", e.without_url())))
}

/// Android: certificates are checked by the system, which needs to be
/// reached through the Java side. The application calls
/// `rustls_platform_verifier::android::init_with_env` (or one of its
/// siblings) once with its context before the first request, and has
/// the `org.rustls:rustls-platform-verifier` component in its Gradle
/// build. Certificates the user installed then count wherever the
/// application's network security configuration trusts `user`
/// certificates.
pub mod android {}
