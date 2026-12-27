//! What everything that goes over the network shares: one thread, and one
//! client with its open connections. Tracks, the application's own
//! requests, reports and the remote connection all go through the same
//! [`Line`], so that they reach a server over one connection where it
//! speaks HTTP/2, and wake the radio together.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, COOKIE, LOCATION};
use reqwest::{Method, Response, StatusCode};
use tokio::sync::{oneshot, Notify};

use crate::Held as _;
use super::NetOptions;
use crate::error::{Error, ErrorKind};

/// For so many milliseconds after something came the radio is still on.
const JUST_NOW: u64 = 1500;

pub(crate) struct Line {
    pub handle: tokio::runtime::Handle,
    /// For HTTP/2 and before. Another one takes its place when the device
    /// has moved to another network: the connections of the old one are
    /// dead then, and it would take long to find out.
    client: Mutex<reqwest::Client>,
    /// For HTTP/3, whose connections move along.
    quick: OnceLock<Option<reqwest::Client>>,
    options: NetOptions,
    /// For connections that are taken over by another protocol, which
    /// only HTTP/1.1 lets them be.
    plain: OnceLock<Option<reqwest::Client>>,
    /// There is another client: see `moved`.
    pub renewed: Notify,
    /// An application's link says when the device has moved, which is
    /// sooner and surer than what players are told.
    led: AtomicBool,
    /// The network a player was last told of.
    network: Mutex<Option<String>>,
    /// Bytes are arriving: a moment to send what can wait, since the
    /// radio is on.
    pub stirred: Notify,
    /// When that last was, in milliseconds since `since`; 0 for never.
    stirred_at: AtomicU64,
    since: std::time::Instant,
    /// By server ("host:port"): see [`super::Quic`].
    #[cfg(feature = "http3")]
    pub quic: Mutex<HashMap<String, super::Quic>>,
    /// By server: a request it answered over HTTP/3, to ask again.
    #[cfg(feature = "http3")]
    pub quic_asked: Mutex<HashMap<String, super::Request>>,
    /// How many requests of the application's have been sent.
    pub sent: AtomicU64,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    thread_id: ThreadId,
}

/// The lines in use, by what their clients were made with.
static LINES: Mutex<Vec<(String, Weak<Line>)>> = Mutex::new(Vec::new());

impl Line {
    /// The line for `options`: the one there is, or a new one. It ends
    /// when nobody uses it any more.
    pub fn open(options: &NetOptions) -> Result<Arc<Self>, Error> {
        let key = format!("{:?}", (&options.user_agent, &options.trusted_pem, options.connect_timeout));
        let mut lines = LINES.held();
        lines.retain(|(_, line)| line.strong_count() > 0);
        if let Some(line) = lines.iter().find(|(k, _)| *k == key).and_then(|(_, line)| line.upgrade()) {
            return Ok(line);
        }
        let line = Arc::new(Self::start(options)?);
        lines.push((key, Arc::downgrade(&line)));
        Ok(line)
    }

    fn start(options: &NetOptions) -> Result<Self, Error> {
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
                let client = runtime.block_on(async { client(&for_client, false) });
                let _ = ready_tx.send(client.map(|client| (runtime.handle().clone(), client)));
                // Runs whatever is sent until nobody uses the line.
                let _ = runtime.block_on(stop_rx);
            })
            .map_err(|e| Error::from(e).about("starting the network thread"))?;
        let (handle, client) = ready_rx
            .recv()
            .map_err(|_| Error::new(ErrorKind::Other, "the network thread did not start"))??;
        Ok(Self {
            handle,
            client: Mutex::new(client),
            quick: OnceLock::new(),
            options: options.clone(),
            plain: OnceLock::new(),
            renewed: Notify::new(),
            led: AtomicBool::new(false),
            network: Mutex::default(),
            stirred: Notify::new(),
            stirred_at: AtomicU64::new(0),
            since: std::time::Instant::now(),
            #[cfg(feature = "http3")]
            quic: Mutex::default(),
            #[cfg(feature = "http3")]
            quic_asked: Mutex::default(),
            sent: AtomicU64::new(0),
            stop: Mutex::new(Some(stop_tx)),
            thread_id: thread.thread().id(),
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Bytes have come in.
    pub fn stir(&self) {
        self.stirred_at.store(self.since.elapsed().as_millis() as u64 + 1, Ordering::Release);
        self.stirred.notify_waiters();
    }

    /// Whether bytes came in just now, or else when they next do.
    pub async fn while_stirred(&self) {
        let stirred = self.stirred.notified();
        tokio::pin!(stirred);
        stirred.as_mut().enable();
        let at = self.stirred_at.load(Ordering::Acquire);
        if at > 0 && self.since.elapsed().as_millis() as u64 <= at + JUST_NOW {
            return;
        }
        stirred.await;
    }

    pub fn client(&self) -> reqwest::Client {
        self.client.held().clone()
    }

    /// A player has been told which network the device is on. The first
    /// time anybody says so, that is no reason to think it was on another.
    pub fn moved(&self, to: Option<&str>) {
        let before = std::mem::replace(
            &mut *self.network.held(),
            to.map(str::to_owned),
        );
        if before.is_some() && before.as_deref() != to && !self.led.load(Ordering::Acquire) {
            self.renew();
        }
    }

    /// The device is on another network now, an application's link has
    /// been told.
    pub fn moved_for_all(&self) {
        self.led.store(true, Ordering::Release);
        self.renew();
    }

    fn renew(&self) {
        let _inside = self.handle.enter();
        let mut current = self.client.held();
        if let Ok(new) = client(&self.options, false) {
            *current = new;
        }
        drop(current);
        self.renewed.notify_waiters();
    }

    /// A client that speaks nothing but HTTP/1.1. To be asked for on the
    /// line's own thread.
    pub fn plain(&self) -> Option<reqwest::Client> {
        self.plain.get_or_init(|| client(&self.options, true).ok()).clone()
    }

    /// Sends `ask`, and goes where the answer points if `follow`. The
    /// headers that say who is asking go along to the same host, though
    /// not from a safe connection to an open one.
    pub async fn send(&self, mut ask: reqwest::Request, follow: bool) -> reqwest::Result<Response> {
        self.sent.fetch_add(1, Ordering::Relaxed);
        let mut client = self.client();
        if ask.version() == reqwest::Version::HTTP_3 {
            let quick = self.quick.get_or_init(|| self::client(&self.options, false).ok());
            client = quick.clone().unwrap_or(client);
        }
        for _ in 0..10 {
            let again = if follow { ask.try_clone() } else { None };
            let answer = client.execute(ask).await?;
            let to = match answer.status() {
                StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT => {
                    answer.headers().get(LOCATION).and_then(|v| v.to_str().ok()).and_then(|to| answer.url().join(to).ok())
                }
                _ => None,
            };
            let (Some(to), Some(mut next)) = (to, again) else { return Ok(answer) };
            if !matches!(to.scheme(), "http" | "https") {
                return Ok(answer);
            }
            let from = answer.url();
            if to.host_str() != from.host_str() || (from.scheme() == "https" && to.scheme() == "http") {
                next.headers_mut().remove(AUTHORIZATION);
                next.headers_mut().remove(COOKIE);
            }
            if answer.status() == StatusCode::SEE_OTHER && *next.method() != Method::HEAD {
                *next.method_mut() = Method::GET;
                *next.body_mut() = None;
            }
            *next.url_mut() = to;
            ask = next;
        }
        client.execute(ask).await
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.held().take() {
            let _ = stop.send(());
        }
        let thread = self.thread.held().take();
        if let Some(thread) = thread {
            // The last user may be a fetch, on the thread itself.
            if thread::current().id() != self.thread_id {
                let _ = thread.join();
            }
        }
    }
}

/// `headers` as the client takes them.
pub(crate) fn header_map(headers: &[(String, String)]) -> Result<HeaderMap, Error> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| Error::new(ErrorKind::Other, format!("{name}: not a header's name")))?;
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| Error::new(ErrorKind::Other, format!("{name}: not a header's value")))?;
        // Kept out of anything the client logs.
        value.set_sensitive(name == AUTHORIZATION || name == COOKIE);
        map.insert(name, value);
    }
    Ok(map)
}

fn client(options: &NetOptions, plain: bool) -> Result<reqwest::Client, Error> {
    let mut trusted = Vec::new();
    for pem in &options.trusted_pem {
        let certificate = reqwest::Certificate::from_pem(pem)
            .map_err(|e| Error::new(ErrorKind::Other, format!("a certificate to trust could not be read: {e}")))?;
        trusted.push(certificate);
    }
    let mut builder = reqwest::Client::builder();
    if !trusted.is_empty() {
        builder = builder.tls_certs_merge(trusted);
    }
    if plain {
        builder = builder.http1_only();
    }
    builder
        .user_agent(options.user_agent.clone())
        // Followed by `Line::send`, where that is wanted.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(options.connect_timeout)
        // A connection is kept for the next track, and the one after.
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(4)
        .tcp_keepalive(Duration::from_secs(60))
        .tcp_nodelay(true)
        .http2_adaptive_window(true)
        // A connection that has died is found out while something is
        // wanted of it; when nothing is, nothing is sent.
        .http2_keep_alive_interval(Duration::from_secs(15))
        .http2_keep_alive_timeout(Duration::from_secs(10))
        .http2_keep_alive_while_idle(false)
        .build()
        .map_err(|e| Error::new(ErrorKind::Other, format!("setting up the HTTP client: {}", e.without_url())))
}
