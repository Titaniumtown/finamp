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

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    /// Where what is learnt of each network is kept from one run to the
    /// next: its speed, and how much was fetched over it. See
    /// [`Net::set_network`].
    pub memory: Option<Arc<crate::store::Namespace>>,
    /// Certificates to trust besides the system's, each in PEM: for a
    /// server with a certificate of its owner's own making.
    pub trusted_pem: Vec<Vec<u8>>,
    /// How many more connections fetch the file that is being played,
    /// from its far end, when that is found to bring it in sooner: it
    /// does where the server or the path limits each connection, and
    /// then the radio is done sooner. 0 for never.
    pub parallel: u32,
    /// Only on a link at least this fast, in bits a second, and
    pub parallel_from: f64,
    /// with at least this many bytes still to come.
    pub parallel_least: u64,
    /// On a network paid for by the byte a track is fetched this many
    /// seconds ahead of what plays, as fast as it comes, and then left
    /// until only the second figure is left: the radio sleeps in
    /// between, and a track that is skipped has cost at most the first.
    /// `None` fetches the whole track there too.
    pub metered_burst: Option<(f64, f64)>,
    /// The most a track is fetched at, in bits a second, on a network
    /// whose [`Budget`] is spent.
    pub budget_ceiling: u32,
}

/// Whether a server answers over HTTP/3.
#[cfg(feature = "http3")]
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Quic {
    /// It says it does; a request is on its way to see.
    Trying,
    Works,
    /// It did not answer, or broke off: not tried again before this.
    Failed(std::time::Instant),
}

/// What the application knows of the network the device is on.
#[derive(Debug, Clone, PartialEq)]
pub struct Network {
    /// Something that names it, the same each time it is joined: the
    /// name of the Wi-Fi network, "cellular", "ethernet". What each
    /// carries is remembered under it, so that the first track on a
    /// network met before starts in the quality that suits it.
    pub id: Option<String>,
    /// Whether there is a connection at all. Without one nothing is
    /// asked of the server and nothing is given up on: fetches wait,
    /// at no cost, and go on the moment this says so.
    pub online: bool,
    /// It is paid for by the byte.
    pub metered: bool,
    /// What it carries, in bits a second, if the application knows
    /// better than what was measured last time.
    pub told_bits_per_second: Option<f64>,
}

impl Default for Network {
    fn default() -> Self {
        Self { id: None, online: true, metered: false, told_bits_per_second: None }
    }
}

/// What has been fetched over one network.
#[derive(Debug, Clone, PartialEq)]
pub struct NetworkUse {
    pub id: String,
    /// Bytes fetched over it, in this run and those before.
    pub bytes: u64,
    /// What it carried when it was last measured.
    pub bits_per_second: Option<f64>,
    pub budget: Option<Budget>,
    /// Bytes fetched over it in the budget's period.
    pub period_bytes: u64,
}

#[derive(Default)]
struct Networks {
    now: Network,
    /// By id: bytes fetched, and the speed last measured.
    known: std::collections::BTreeMap<String, Known>,
}

/// What is kept of one network.
#[derive(Default, Clone)]
struct Known {
    /// Bytes fetched over it, ever.
    bytes: u64,
    /// The speed last measured.
    speed: Option<f64>,
    budget: Option<Budget>,
    /// What `bytes` was when the budget's period began.
    period_from: u64,
}

/// How much may be fetched over a network in a stretch of time that the
/// application names: "2026-12", say, for a month. Naming another
/// starts the count again. Once it is spent, tracks are fetched at no
/// more than [`NetOptions::budget_ceiling`] there and nothing is
/// fetched for later, until the period is another or the budget more.
#[derive(Debug, Clone, PartialEq)]
pub struct Budget {
    pub bytes: u64,
    pub period: String,
}

/// What networks without a name are counted under.
const UNNAMED: &str = "unnamed";
const MEMORY_KEY: &str = "networks";

impl Default for NetOptions {
    fn default() -> Self {
        Self {
            user_agent: concat!("RustyAmp/", env!("CARGO_PKG_VERSION")).to_string(),
            headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            quiet_timeout: Duration::from_secs(12),
            give_up: Duration::from_secs(45),
            told_bits_per_second: None,
            memory: None,
            trusted_pem: Vec::new(),
            parallel: 2,
            parallel_from: 5_000_000.0,
            parallel_least: 8 << 20,
            metered_burst: Some((120.0, 30.0)),
            budget_ceiling: 96_000,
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
    /// The fetches of files that are kept, by where they are kept: a
    /// file wanted twice at once is fetched once.
    /// By cache and key: the fetch of a file, and what goes on of it
    /// after everybody has let go.
    #[allow(clippy::type_complexity)]
    feeds: Mutex<
        std::collections::HashMap<
            String,
            (std::sync::Weak<fetch::Feed>, (std::sync::Weak<fetch::Control>, std::sync::Weak<crate::growing::Filler>)),
        >,
    >,
    networks: Mutex<Networks>,
    /// Whether more connections bring a file in sooner on this
    /// network: 0 not known, 1 they do, 2 they do not.
    pub(crate) parallel_helps: std::sync::atomic::AtomicU8,
    /// By server ("host:port"): see [`Quic`].
    #[cfg(feature = "http3")]
    quic: Mutex<std::collections::HashMap<String, Quic>>,
    /// By server: a request it answered over HTTP/3, to ask again.
    #[cfg(feature = "http3")]
    pub(crate) quic_asked: Mutex<std::collections::HashMap<String, Request>>,
    offline: AtomicBool,
    metered: AtomicBool,
    /// Bytes fetched over the network in use that are not yet in `networks`.
    uncounted: AtomicU64,
    /// Qualities made on request that are arriving now. They take no
    /// part in the turns files take, and what is fetched for later
    /// waits for them.
    pub(crate) timed_active: std::sync::atomic::AtomicU32,
    /// Bytes left of the budget of the network in use; `i64::MAX`
    /// without one.
    budget_left: std::sync::atomic::AtomicI64,
    #[allow(clippy::type_complexity)]
    on_budget: Mutex<Option<Box<dyn Fn(&str) + Send + Sync>>>,
    online_again: Notify,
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
        let remembered = Networks { known: recall(options.memory.as_deref()), ..Networks::default() };
        let net = Self(Arc::new(Inner {
            handle,
            client,
            meter: Meter::new(options.told_bits_per_second),
            options,
            ceiling: AtomicU64::new(0),
            nudge: Notify::new(),
            turns: Mutex::new(Vec::new()),
            feeds: Mutex::new(std::collections::HashMap::new()),
            networks: Mutex::new(remembered),
            parallel_helps: std::sync::atomic::AtomicU8::new(0),
            #[cfg(feature = "http3")]
            quic: Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "http3")]
            quic_asked: Mutex::new(std::collections::HashMap::new()),
            offline: AtomicBool::new(false),
            metered: AtomicBool::new(false),
            uncounted: AtomicU64::new(0),
            timed_active: std::sync::atomic::AtomicU32::new(0),
            budget_left: std::sync::atomic::AtomicI64::new(i64::MAX),
            on_budget: Mutex::new(None),
            online_again: Notify::new(),
            serial: AtomicU64::new(1),
            since: std::time::Instant::now(),
            stop: Mutex::new(Some(stop_tx)),
            thread_id: thread.thread().id(),
            thread: Mutex::new(Some(thread)),
        }));
        net.0.budgeted();
        Ok(net)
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

    /// The fetch of the file kept under `key` in `cache`: the one going
    /// on, or the one `start` makes.
    pub(crate) fn feed(
        &self,
        cache: &crate::store::Namespace,
        key: &str,
        start: impl FnOnce() -> Result<fetch::Feed, Error>,
    ) -> Result<Arc<fetch::Feed>, Error> {
        let name = format!("{}\0{key}", cache.dir().display());
        let mut feeds = self.0.feeds.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(feed) = feeds.get(&name).and_then(|(feed, _)| feed.upgrade()).filter(|feed| !feed.failed()) {
            return Ok(feed);
        }
        // One that everybody let go of may still be going, to finish for
        // the cache or on its way out. It is stopped and waited for:
        // what it had is set aside, and taken up by the one made here.
        // Side by side they would fetch the file twice.
        if let Some((_, (control, filler))) = feeds.get(&name).map(|(_, left)| ((), left.clone())) {
            if let Some(control) = control.upgrade() {
                control.stop();
            }
            let since = std::time::Instant::now();
            while filler.strong_count() > 0 && since.elapsed() < Duration::from_secs(1) {
                thread::sleep(Duration::from_millis(5));
            }
        }
        let feed = Arc::new(start()?);
        feeds.retain(|_, (feed, (_, filler))| feed.strong_count() > 0 || filler.strong_count() > 0);
        feeds.insert(name, (Arc::downgrade(&feed), (Arc::downgrade(&feed.control), Arc::downgrade(&feed.filler))));
        Ok(feed)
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
        let set = match self.0.ceiling.load(Ordering::Relaxed) {
            0 => None,
            limit => Some(limit as u32),
        };
        if self.over_budget() {
            return Some(set.map_or(self.0.options.budget_ceiling, |set| set.min(self.0.options.budget_ceiling)));
        }
        set
    }

    /// Whether the budget of the network in use is spent.
    pub fn over_budget(&self) -> bool {
        self.0.budget_left.load(Ordering::Relaxed) <= 0
    }

    /// Sets, changes or with `None` lifts the budget of the network
    /// called `id`. It is kept from one run to the next.
    pub fn set_budget(&self, id: &str, budget: Option<Budget>) {
        self.settle();
        {
            let mut networks = self.0.networks.lock().unwrap_or_else(|p| p.into_inner());
            let known = networks.known.entry(id.to_string()).or_default();
            if budget.as_ref().map(|b| &b.period) != known.budget.as_ref().map(|b| &b.period) {
                known.period_from = known.bytes;
            }
            known.budget = budget;
        }
        self.0.budgeted();
        self.remember();
        // What was held back or let through by the old one is looked at again.
        self.turns_changed();
    }

    /// Has `call` called, with the network's name, when a budget is
    /// spent. It is called on the network's own thread: it must not wait.
    pub fn on_budget(&self, call: impl Fn(&str) + Send + Sync + 'static) {
        *self.0.on_budget.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(call));
    }

    /// The device has moved to another network: what was measured of
    /// the old one is forgotten, and whatever waits to try again tries
    /// now. `told_bits_per_second`: what the new one carries, if known.
    /// [`Net::set_network`] says more.
    pub fn network_changed(&self, told_bits_per_second: Option<f64>) {
        self.settle();
        self.0.meter.reset(told_bits_per_second);
        self.nudge();
    }

    /// Says what network the device is on now: to be called whenever
    /// that changes, and when the connection goes or comes back.
    pub fn set_network(&self, network: Network) {
        self.settle();
        let (was_offline, same) = {
            let mut networks = self.0.networks.lock().unwrap_or_else(|p| p.into_inner());
            let same = networks.now.id == network.id && network.told_bits_per_second.is_none();
            if !same {
                // What it carried the last time, unless told otherwise.
                let remembered = network.id.as_ref().and_then(|id| networks.known.get(id)).and_then(|known| known.speed);
                self.0.meter.reset(network.told_bits_per_second.or(remembered));
                self.0.parallel_helps.store(0, Ordering::Release);
            }
            networks.now = network.clone();
            (self.0.offline.swap(!network.online, Ordering::AcqRel), same)
        };
        self.0.metered.store(network.metered, Ordering::Release);
        self.0.budgeted();
        if network.online && (was_offline || !same) {
            // Connections over HTTP/3 are carried over to the new
            // network, and looked at to see that they came through.
            #[cfg(feature = "http3")]
            fetch::quic::moved(self);
            self.0.online_again.notify_waiters();
            self.nudge();
            self.turns_changed();
        }
        self.remember();
    }

    #[cfg(feature = "http3")]
    pub(crate) fn quic(&self, server: &str) -> Option<Quic> {
        self.0.quic.lock().unwrap_or_else(|p| p.into_inner()).get(server).copied()
    }

    /// Every server and what is known of it.
    #[cfg(feature = "http3")]
    pub(crate) fn quic_all(&self) -> Vec<(String, Quic)> {
        self.0.quic.lock().unwrap_or_else(|p| p.into_inner()).iter().map(|(k, v)| (k.clone(), *v)).collect()
    }

    #[cfg(feature = "http3")]
    pub(crate) fn forget_quic(&self, server: &str) {
        self.0.quic.lock().unwrap_or_else(|p| p.into_inner()).remove(server);
    }

    #[cfg(feature = "http3")]
    pub(crate) fn set_quic(&self, server: &str, state: Quic) {
        self.0.quic.lock().unwrap_or_else(|p| p.into_inner()).insert(server.to_string(), state);
    }

    /// The servers that are being talked to over HTTP/3.
    pub fn http3_servers(&self) -> Vec<String> {
        #[cfg(feature = "http3")]
        {
            let quic = self.0.quic.lock().unwrap_or_else(|p| p.into_inner());
            return quic.iter().filter(|(_, state)| **state == Quic::Works).map(|(server, _)| server.clone()).collect();
        }
        #[cfg(not(feature = "http3"))]
        Vec::new()
    }

    /// Whether there is a connection, as far as the application has said.
    pub fn online(&self) -> bool {
        !self.0.offline.load(Ordering::Acquire)
    }

    /// Whether the network in use is paid for by the byte.
    pub fn metered(&self) -> bool {
        self.0.metered.load(Ordering::Acquire)
    }

    /// Returns when there is a connection.
    pub(crate) async fn wait_online(&self) {
        loop {
            let again = self.0.online_again.notified();
            if self.online() {
                return;
            }
            again.await;
        }
    }

    /// Counts bytes fetched, for [`Net::usage`].
    pub(crate) fn count(&self, bytes: usize) {
        self.0.uncounted.fetch_add(bytes as u64, Ordering::Relaxed);
        if self.0.budget_left.load(Ordering::Relaxed) != i64::MAX {
            let before = self.0.budget_left.fetch_sub(bytes as i64, Ordering::AcqRel);
            if before > 0 && before <= bytes as i64 {
                let id = {
                    let networks = self.0.networks.lock().unwrap_or_else(|p| p.into_inner());
                    networks.now.id.clone().unwrap_or_else(|| UNNAMED.to_string())
                };
                if let Some(call) = self.0.on_budget.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                    call(&id);
                }
            }
        }
    }

    fn settle(&self) {
        self.0.settle();
    }

    /// How much has been fetched over each network, and what each
    /// carried when last measured.
    pub fn usage(&self) -> Vec<NetworkUse> {
        self.settle();
        let networks = self.0.networks.lock().unwrap_or_else(|p| p.into_inner());
        networks
            .known
            .iter()
            .map(|(id, known)| NetworkUse {
                id: id.clone(),
                bytes: known.bytes,
                bits_per_second: known.speed,
                budget: known.budget.clone(),
                period_bytes: known.bytes.saturating_sub(known.period_from),
            })
            .collect()
    }

    /// Writes what is known of the networks to where it is kept. Done
    /// whenever the network changes and when the network side ends; an
    /// application may call it at other times, before it is put away
    /// for instance.
    pub fn remember(&self) {
        self.0.remember();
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

impl Inner {
    /// Works out what is left of the budget of the network in use.
    fn budgeted(&self) {
        let networks = self.networks.lock().unwrap_or_else(|p| p.into_inner());
        let id = networks.now.id.as_deref().unwrap_or(UNNAMED);
        let left = networks.known.get(id).and_then(|known| {
            let budget = known.budget.as_ref()?;
            let used = known.bytes.saturating_sub(known.period_from) + self.uncounted.load(Ordering::Acquire);
            Some((budget.bytes as i64).saturating_sub(used as i64).min(i64::MAX - 1))
        });
        self.budget_left.store(left.unwrap_or(i64::MAX), Ordering::Release);
    }

    /// Puts what has been fetched and measured to the network's name.
    fn settle(&self) {
        let mut networks = self.networks.lock().unwrap_or_else(|p| p.into_inner());
        let id = networks.now.id.clone().unwrap_or_else(|| UNNAMED.to_string());
        let bytes = self.uncounted.swap(0, Ordering::AcqRel);
        // Only what was measured: a figure that was told is not learnt.
        let measured = self.meter.speed().filter(|speed| speed.age.is_some()).map(|speed| speed.bits_per_second);
        if bytes > 0 || measured.is_some() {
            let known = networks.known.entry(id).or_default();
            known.bytes += bytes;
            known.speed = measured.or(known.speed);
        }
    }

    fn remember(&self) {
        self.settle();
        let Some(memory) = self.options.memory.as_ref() else { return };
        let networks = self.networks.lock().unwrap_or_else(|p| p.into_inner());
        let known: serde_json::Map<String, serde_json::Value> = networks
            .known
            .iter()
            .map(|(id, known)| {
                let mut kept = serde_json::json!({"bytes": known.bytes, "bits_per_second": known.speed});
                if let Some(budget) = &known.budget {
                    kept["budget"] = serde_json::json!({
                        "bytes": budget.bytes, "period": budget.period, "from": known.period_from,
                    });
                }
                (id.clone(), kept)
            })
            .collect();
        let text = serde_json::Value::Object(known).to_string();
        // Nothing new is nothing to write: the disk is left asleep.
        if memory.get(MEMORY_KEY).as_deref() != Some(text.as_bytes()) {
            memory.put(MEMORY_KEY, text.as_bytes());
        }
    }
}

/// Reads back what [`Net::remember`] wrote.
fn recall(memory: Option<&crate::store::Namespace>) -> std::collections::BTreeMap<String, Known> {
    let stored = memory.and_then(|memory| memory.get(MEMORY_KEY));
    let parsed: Option<serde_json::Value> = stored.and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let Some(serde_json::Value::Object(known)) = parsed else { return Default::default() };
    known
        .into_iter()
        .map(|(id, value)| {
            let budget = value["budget"]["bytes"].as_u64().zip(value["budget"]["period"].as_str()).map(|(bytes, period)| {
                Budget { bytes, period: period.to_string() }
            });
            let known = Known {
                bytes: value["bytes"].as_u64().unwrap_or(0),
                speed: value["bits_per_second"].as_f64(),
                budget,
                period_from: value["budget"]["from"].as_u64().unwrap_or(0),
            };
            (id, known)
        })
        .collect()
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.remember();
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
    builder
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
