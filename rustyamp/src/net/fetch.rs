//! One track's bytes, from a server into a [`crate::growing`] entry.
//!
//! A [`Feed`] is the entry with a task on the network thread filling it.
//! Two kinds:
//!
//! * **ranged**: a file on the server. It is asked for by byte range,
//!   starting wherever a reader waits, so a seek becomes a request; what
//!   is left over is filled in afterwards, and the whole goes into the
//!   cache. A request that fails or goes quiet is made again from where
//!   it stopped.
//! * **timed**: something the server makes on request, from a point in
//!   the track on (a transcode). It comes once, from its start to its
//!   end, with no length known and no way to ask for a part again; if
//!   it breaks off, whoever plays it asks for a new one from where they
//!   are.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use reqwest::header::{
    HeaderValue, ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_RANGE,
};
use reqwest::header::{LAST_MODIFIED, RANGE, RETRY_AFTER};
use reqwest::{Response, StatusCode};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout, timeout_at};

use crate::Held as _;
use super::{Net, Request};
use crate::error::{Error, ErrorKind};
use crate::growing::{grow_resumable, grow_with, Filler, GrowingBytes, NEAR};
use crate::store::Namespace;

/// What a fetch is told and what it tells, from other threads.
pub(crate) struct Control {
    /// Fetch nothing that no reader waits for: the bandwidth is wanted
    /// elsewhere.
    pub hold: AtomicBool,
    /// Nobody plays this any more.
    orphan: AtomicBool,
    /// Fetch no further than this many bytes past where the reader is;
    /// 0 for no limit.
    pub ahead_limit: AtomicU64,
    /// This many bytes past where the reader is are fetched whoever's
    /// turn it is: what playing needs soon.
    pub urgent: AtomicU64,
    /// Fetched for later and not for playing: it goes after everything
    /// else.
    pub background: AtomicBool,
    /// It is to end now: another fetch of the same file takes over.
    stop: AtomicBool,
    /// What a second of the file is in bytes, when whoever plays it
    /// knows: for fetching by the burst on a network paid for by the
    /// byte. 0 when not known.
    pub rate: AtomicU64,
    /// Where the fetch that serves the readers is: see [`helper`].
    main_next: AtomicU64,
    /// How many helpers there are, and whether they are wanted.
    helpers: AtomicU32,
    helping: AtomicBool,
    /// What each helper is fetching.
    claims: Mutex<Vec<Range<u64>>>,
    /// Requests made by helpers.
    pub helped: AtomicU64,
    /// The order it was started in: see [`Net::my_turn`].
    serial: u64,
    /// It has something to fetch and is not being held back.
    wanting: AtomicBool,
    /// When it was last read from, in milliseconds of the network's
    /// clock, and 0 for never: a track being played is read all the time.
    read_at: AtomicU64,
    /// Called once each, when all of it is here and in the cache; and
    /// whether that has happened.
    kept: std::sync::Mutex<(bool, Vec<Box<dyn FnOnce() + Send>>)>,
    wake: Notify,
    pub requests: AtomicU32,
    pub retries: AtomicU32,
    pub bytes: AtomicU64,
    /// The task has ended.
    pub over: AtomicBool,
    on_over: Notify,
    /// The `Content-Type`, once there is an answer.
    pub mime: Mutex<Option<String>>,
}

/// A track read from within this long is taken to be playing.
const PLAYING: u64 = 3000;

impl Control {
    fn new(serial: u64) -> Self {
        Self {
            hold: AtomicBool::new(false),
            orphan: AtomicBool::new(false),
            ahead_limit: AtomicU64::new(0),
            urgent: AtomicU64::new(1 << 20),
            background: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            rate: AtomicU64::new(0),
            main_next: AtomicU64::new(0),
            helpers: AtomicU32::new(0),
            helping: AtomicBool::new(false),
            claims: Mutex::new(Vec::new()),
            helped: AtomicU64::new(0),
            serial,
            wanting: AtomicBool::new(false),
            read_at: AtomicU64::new(0),
            kept: std::sync::Mutex::new((false, Vec::new())),
            wake: Notify::new(),
            requests: AtomicU32::new(0),
            retries: AtomicU32::new(0),
            bytes: AtomicU64::new(0),
            over: AtomicBool::new(false),
            on_over: Notify::new(),
            mime: Mutex::default(),
        }
    }

    /// Returns when the task has ended.
    pub async fn ended(&self) {
        loop {
            let ended = self.on_over.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if self.over.load(Ordering::Acquire) {
                return;
            }
            ended.await;
        }
    }

    /// Whether all of it is in the cache.
    pub fn is_kept(&self) -> bool {
        self.kept.held().0
    }

    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Has `told` called when the whole track is in the cache: on a
    /// thread of the network side's, so it must not take long.
    pub fn when_kept(&self, told: impl FnOnce() + Send + 'static) {
        let mut kept = self.kept.held();
        if kept.0 {
            drop(kept);
            told();
        } else {
            kept.1.push(Box::new(told));
        }
    }

    /// Notes that a reader has just read from the track.
    pub fn touch(&self, net: &Net) {
        let now = net.clock();
        let before = self.read_at.load(Ordering::Relaxed);
        if now.saturating_sub(before) >= 250 {
            self.read_at.store(now, Ordering::Relaxed);
            if now.saturating_sub(before) >= PLAYING {
                // It was not being played, and is now.
                net.turns_changed();
            }
        }
    }

    /// Lower goes first: what is being played, then what is waiting to
    /// be, then what nobody plays any more; among equals, the older.
    fn rank(&self, now: u64) -> (u8, u64) {
        let read = self.read_at.load(Ordering::Relaxed);
        let class = if self.background.load(Ordering::Acquire) {
            3
        } else if self.orphan.load(Ordering::Acquire) {
            2
        } else if read > 0 && now.saturating_sub(read) < PLAYING {
            0
        } else {
            1
        };
        (class, self.serial)
    }

    /// Ends the fetch, which sets aside what it has.
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.wake();
    }

    fn set_wanting(&self, wanting: bool, net: &Net) {
        if self.wanting.swap(wanting, Ordering::AcqRel) != wanting {
            net.turns_changed();
        }
    }
}

impl Net {
    /// Whether `control`'s fetch may go on with what is not urgent.
    /// Fetches of files take turns, so that the track being played has
    /// the link to itself until it is all here, and the next one after
    /// it: each comes sooner than it would side by side, and the fetching
    /// is over in one go.
    fn my_turn(&self, control: &Control) -> bool {
        if control.background.load(Ordering::Acquire) && self.0.timed_active.load(Ordering::Acquire) > 0 {
            return false;
        }
        let now = self.clock();
        let mine = control.rank(now);
        let mut turns = self.turns().held();
        turns.retain(|other| other.strong_count() > 0);
        !turns.iter().filter_map(Weak::upgrade).any(|other| {
            other.serial != control.serial
                && other.wanting.load(Ordering::Acquire)
                && !other.over.load(Ordering::Acquire)
                && other.rank(now) < mine
        })
    }

    /// Whether nothing that is being played still wants the link: the
    /// moment for fetching what is not needed yet.
    pub(crate) fn link_free(&self) -> bool {
        if self.0.timed_active.load(Ordering::Acquire) > 0 {
            return false;
        }
        let now = self.clock();
        let turns = self.turns().held();
        !turns.iter().filter_map(Weak::upgrade).any(|other| {
            other.wanting.load(Ordering::Acquire) && !other.over.load(Ordering::Acquire) && other.rank(now).0 == 0
        })
    }

    /// Has every fetch look again at whose turn it is.
    pub(crate) fn turns_changed(&self) {
        let turns = self.turns().held();
        turns.iter().filter_map(Weak::upgrade).for_each(|control| control.wake());
    }
}

/// A track being fetched.
pub(crate) struct Feed {
    pub filler: Arc<Filler>,
    bytes: GrowingBytes,
    pub control: Arc<Control>,
    net: Net,
}

impl Feed {
    /// A file on the server, into `cache` under `key` if `keep`.
    pub fn ranged(net: &Net, cache: &Arc<Namespace>, key: &str, keep: bool, request: Request) -> Result<Self, Error> {
        let feed = Self::new(net, cache, key, keep, true)?;
        net.turns().held().push(Arc::downgrade(&feed.control));
        net.handle().spawn(ranged(net.clone(), request, feed.filler.clone(), feed.control.clone()));
        Ok(feed)
    }

    /// What the server makes for `request`, start to end. `keep`:
    /// whether it goes into the cache when it has all come.
    pub fn timed(net: &Net, cache: &Arc<Namespace>, key: &str, keep: bool, request: Request) -> Result<Self, Error> {
        let feed = Self::new(net, cache, key, keep, false)?;
        net.handle().spawn(timed(net.clone(), request, feed.filler.clone(), feed.control.clone()));
        Ok(feed)
    }

    /// `resumable`: what was fetched of it another time is taken up.
    fn new(net: &Net, cache: &Arc<Namespace>, key: &str, keep: bool, resumable: bool) -> Result<Self, Error> {
        let (filler, bytes) =
            if keep && resumable { grow_resumable(cache, key)? } else { grow_with(cache, key, None, keep)? };
        let control = Arc::new(Control::new(net.next_serial()));
        let wake = control.clone();
        filler.on_wait(move || wake.wake());
        let filler = Arc::new(filler);
        net.fills(&filler);
        Ok(Self { filler, bytes, control, net: net.clone() })
    }

    /// The bytes, for a decoder. A reader that has to wait gets the
    /// fetch sent to where it waits.
    pub fn reader(&self) -> GrowingBytes {
        self.bytes.reader()
    }

    /// Whether the fetch has ended without all of it: it failed.
    pub fn failed(&self) -> bool {
        self.filler.failure().is_some() || (self.control.over.load(Ordering::Acquire) && !self.filler.is_whole())
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.control.orphan.store(true, Ordering::Release);
        self.control.wake();
    }
}

impl Feed {
    /// Notes a read, for [`Net::my_turn`].
    pub fn touch(&self) {
        self.control.touch(&self.net);
    }

    /// Whether there is a connection to fetch over.
    pub fn online(&self) -> bool {
        self.net.online()
    }
}

/// An orphaned fetch with this much of the file is finished for the
/// cache's sake; one with less is dropped.
const WORTH_FINISHING: f64 = 0.5;

enum Stop {
    /// Worth another try, after at least this long.
    Retry(Error, Duration),
    Fatal(Error),
}

fn io(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// What went wrong with a request, without the address: that may have
/// the user's key in it.
pub(crate) fn said(e: reqwest::Error) -> Error {
    let e = e.without_url();
    let what = if e.is_connect() {
        "could not reach the server"
    } else if e.is_timeout() {
        "the server did not answer in time"
    } else {
        "the connection failed"
    };
    let mut source: &dyn std::error::Error = &e;
    while let Some(inner) = source.source() {
        source = inner;
    }
    io(format!("{what} ({source})"))
}

fn backoff(failures: u32, control: &Control) -> Duration {
    let base = 250u64 << failures.saturating_sub(1).min(5);
    // A little off the beat, so that many fetches do not all return at once.
    let jitter = (control.serial.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) % 21;
    Duration::from_millis(base.min(5000) * (90 + jitter) / 100)
}

struct Begun {
    response: Response,
    /// Where in the file the body starts.
    start: u64,
    /// The file's length, if the answer says.
    total: Option<u64>,
    /// Whether the server did as asked and sent the range.
    ranged: bool,
    validator: Option<HeaderValue>,
    takes_ranges: bool,
}

/// Asks for the file from `start` on, to `end` if given.
async fn begin(
    net: &Net,
    request: &Request,
    range: Option<(u64, Option<u64>)>,
    validator: Option<&HeaderValue>,
    control: &Control,
) -> Result<Begun, Stop> {
    let ask = net.ask(reqwest::Method::GET, request).map_err(Stop::Fatal)?;
    let mut ask = ask.header(ACCEPT_ENCODING, "identity");
    if let Some((start, end)) = range {
        let end = end.map(|e| (e - 1).to_string()).unwrap_or_default();
        ask = ask.header(RANGE, format!("bytes={start}-{end}"));
        if let (Some(validator), true) = (validator, start > 0) {
            ask = ask.header(IF_RANGE, validator.clone());
        }
    }
    control.requests.fetch_add(1, Ordering::Relaxed);
    let sent = Instant::now();
    let patience = net.options().connect_timeout + net.options().quiet_timeout;
    // Over HTTP/3 where the server has been shown to answer over it.
    #[cfg(feature = "http3")]
    let server = quic::server_of(&net.address(&request.url));
    #[cfg(feature = "http3")]
    let over_quic = server.as_deref().is_some_and(|server| net.quic(server) == Some(super::Quic::Works));
    #[cfg(feature = "http3")]
    let patience = if over_quic {
        // A network that has stopped letting it through is not waited
        // on for long: the other way is there.
        ask = ask.version(reqwest::Version::HTTP_3);
        patience.min(quic::ANSWER_WITHIN)
    } else {
        patience
    };
    let ask = ask.build().map_err(|e| Stop::Fatal(said(e)))?;
    let answer = timeout(patience, net.0.line.send(ask, true)).await;
    #[cfg(feature = "http3")]
    if let (true, Some(server), true) = (over_quic, server.as_deref(), !matches!(answer, Ok(Ok(_)))) {
        // Back to what worked before; the next try goes that way.
        net.set_quic(server, super::Quic::Failed(Instant::now() + quic::AGAIN_AFTER));
    }
    let response = match answer {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => return Err(Stop::Retry(said(e), Duration::ZERO)),
        Err(_) => return Err(Stop::Retry(io("the server did not answer in time"), Duration::ZERO)),
    };
    #[cfg(feature = "http3")]
    if let Some(server) = server.as_deref() {
        quic::noticed(net, request, server, response.headers());
    }
    net.meter().answered(sent.elapsed());
    let status = response.status();
    let headers = response.headers();
    let number = |name| headers.get(name).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
    let validator = headers
        .get(ETAG)
        // A weak tag is no promise that the bytes are the same.
        .filter(|tag| !tag.as_bytes().starts_with(b"W/"))
        .or_else(|| headers.get(LAST_MODIFIED))
        .cloned();
    if status.is_success() {
        let mime = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
        *control.mime.held() = mime.and_then(|v| v.split(';').next()).map(|v| v.trim().to_ascii_lowercase());
    }
    let takes_ranges = headers.get(ACCEPT_RANGES).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"bytes"));
    let asked = range.map_or(0, |r| r.0);
    match status {
        StatusCode::PARTIAL_CONTENT => {
            // "bytes 100-199/1000", or "/*" when the server does not know.
            let said = headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).unwrap_or("");
            let rest = said.trim().strip_prefix("bytes").map(str::trim).unwrap_or("");
            let (span, total) = rest.split_once('/').unwrap_or((rest, "*"));
            let start = span.split_once('-').and_then(|(a, _)| a.trim().parse::<u64>().ok());
            if start != Some(asked) {
                return Err(Stop::Fatal(io(format!("asked for bytes from {asked} and was sent \"{said}\""))));
            }
            let total = total.trim().parse().ok();
            Ok(Begun { response, start: asked, total, ranged: true, validator, takes_ranges: true })
        }
        StatusCode::OK => {
            let total = number(CONTENT_LENGTH);
            Ok(Begun { response, start: 0, total, ranged: false, validator, takes_ranges })
        }
        StatusCode::RANGE_NOT_SATISFIABLE => Err(Stop::Fatal(io(format!("the file has no byte {asked}")))),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            Err(Stop::Fatal(Error::new(ErrorKind::Denied, format!("the server refused ({status})"))))
        }
        StatusCode::NOT_FOUND | StatusCode::GONE => {
            Err(Stop::Fatal(Error::new(ErrorKind::NotFound, format!("the server does not have it ({status})"))))
        }
        s if s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS || s == StatusCode::REQUEST_TIMEOUT => {
            let wait = number(RETRY_AFTER).map_or(Duration::ZERO, |s| Duration::from_secs(s.min(30)));
            Err(Stop::Retry(io(format!("the server answered {status}")), wait))
        }
        _ => Err(Stop::Fatal(io(format!("the server answered {status}")))),
    }
}

/// Finding out whether a server can be talked to over HTTP/3. A server
/// that says it can (`Alt-Svc`) is asked once over it, off to the side;
/// only when that is answered do fetches go that way. One that stops
/// answering is left alone for a while, and everything is found out
/// afresh on another network: some let no UDP through.
///
/// A connection over HTTP/3 belongs to no address of the device's: when
/// the network changes it goes on from the new address, with no new
/// handshake, and what was being fetched carries on. So a server that
/// answered over it is still counted on after a change; it is asked at
/// once, which also shows the server the new address without waiting
/// for the next fetch, and if no answer comes it is dropped.
#[cfg(feature = "http3")]
pub(crate) mod quic {
    use super::*;
    use crate::net::Quic;

    pub const AGAIN_AFTER: Duration = Duration::from_secs(300);
    pub const ANSWER_WITHIN: Duration = Duration::from_secs(4);
    const PROOF_WITHIN: Duration = Duration::from_secs(5);
    const MOVED_WITHIN: Duration = Duration::from_secs(3);

    async fn answers(net: &Net, request: &Request, within: Duration) -> bool {
        let Ok(ask) = net.ask(reqwest::Method::HEAD, request) else { return false };
        let Ok(ask) = ask.version(reqwest::Version::HTTP_3).build() else { return false };
        // Any answer at all shows that it gets through.
        matches!(timeout(within, net.0.line.send(ask, true)).await, Ok(Ok(_)))
    }

    /// The network changed, or came back.
    pub(crate) fn moved(net: &Net) {
        for (server, state) in net.quic_all() {
            if state != Quic::Works {
                // What did not get through before may now.
                net.forget_quic(&server);
                continue;
            }
            let asked = net.0.line.quic_asked.held().get(&server).cloned();
            let Some(request) = asked else { continue };
            let net = net.clone();
            net.clone().handle().spawn(async move {
                if !answers(&net, &request, MOVED_WITHIN).await && net.quic(&server) == Some(Quic::Works) {
                    net.set_quic(&server, Quic::Failed(Instant::now() + AGAIN_AFTER));
                }
            });
        }
    }

    /// "host:port" of an https address.
    pub fn server_of(url: &str) -> Option<String> {
        let url = reqwest::Url::parse(url).ok()?;
        (url.scheme() == "https").then(|| format!("{}:{}", url.host_str().unwrap_or(""), url.port_or_known_default().unwrap_or(443)))
    }

    /// Whether `headers` offer HTTP/3 at the port `server` is on.
    fn offered(server: &str, headers: &reqwest::header::HeaderMap) -> bool {
        let port = server.rsplit(':').next().unwrap_or("443");
        headers.get_all(reqwest::header::ALT_SVC).iter().filter_map(|v| v.to_str().ok()).any(|value| {
            value.split(',').any(|service| {
                let service = service.trim();
                service.strip_prefix("h3=\"").and_then(|rest| rest.split('"').next()) == Some(&format!(":{port}"))
            })
        })
    }

    /// Looks at an answer: a server that offers HTTP/3 is put to the test.
    pub fn noticed(net: &Net, request: &Request, server: &str, headers: &reqwest::header::HeaderMap) {
        let due = match net.quic(server) {
            None => true,
            Some(Quic::Failed(until)) => Instant::now() >= until,
            Some(Quic::Trying | Quic::Works) => false,
        };
        if !due || !offered(server, headers) {
            return;
        }
        net.set_quic(server, Quic::Trying);
        let (net, request, server) = (net.clone(), request.clone(), server.to_string());
        net.clone().handle().spawn(async move {
            let state = if answers(&net, &request, PROOF_WITHIN).await {
                net.0.line.quic_asked.held().insert(server.clone(), request);
                Quic::Works
            } else {
                Quic::Failed(Instant::now() + AGAIN_AFTER)
            };
            net.set_quic(&server, state);
        });
    }
}

/// Keeps the meter's count of transfers right.
struct Body {
    net: Net,
    response: Response,
    /// Where the next bytes of the body go.
    next: u64,
    /// Where the range that was asked for ends.
    end: Option<u64>,
    /// When something last came.
    heard: Instant,
}

impl Body {
    fn new(net: &Net, response: Response, next: u64, end: Option<u64>) -> Self {
        net.meter().begin();
        Self { net: net.clone(), response, next, end, heard: Instant::now() }
    }

    /// The next bytes, or `None` at the end. An error as well if the
    /// server has been quiet for too long, however often this was asked.
    async fn chunk(&mut self) -> Result<Option<impl std::ops::Deref<Target = [u8]>>, Error> {
        let until = self.heard + self.net.options().quiet_timeout;
        let chunk = timeout_at(until.into(), self.response.chunk()).await;
        let chunk = chunk.map_err(|_| io("the server went quiet"))?.map_err(said)?;
        self.heard = Instant::now();
        Ok(chunk)
    }
}

impl Drop for Body {
    fn drop(&mut self) {
        self.net.meter().end();
    }
}

/// Waits before another try; sooner if the application says the
/// connection is back, or something about the fetch changes.
async fn pause(net: &Net, control: &Control, wait: Duration) {
    tokio::select! {
        () = sleep(wait) => {}
        () = net.nudged() => {}
        () = control.wake.notified() => {}
    }
}

/// Puts the finished track in the cache, off the network thread: that
/// reads the file through for its checksum and waits for the disk.
async fn seal(filler: Arc<Filler>, control: &Control) {
    let done = tokio::task::spawn_blocking(move || filler.finish()).await;
    if done.is_ok_and(|sealed| sealed) {
        let told = {
            let mut kept = control.kept.held();
            kept.0 = true;
            std::mem::take(&mut kept.1)
        };
        told.into_iter().for_each(|told| told());
    }
}

struct Over<'a>(&'a Control, &'a Net);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.over.store(true, Ordering::Release);
        self.0.on_over.notify_waiters();
        // Whoever waited for this one's turn to end goes on.
        self.1.turns_changed();
    }
}

/// More connections for a file whose every connection is slower than
/// the link.
///
/// The fetch in [`ranged`] goes on as it would alone: it serves the
/// readers, from where they are, and does everything that needs care
/// (proving the file is the same, retrying, giving up). A helper only
/// brings in pieces from the far end of the file, backwards, well ahead
/// of it, and stops at the first thing that goes wrong. Where the two
/// meet, the fetch finds the bytes there and goes elsewhere.
///
/// Whether it helps is tried once on each network: the rate with
/// helpers against the rate without. On a link that is itself the
/// limit they bring nothing, and are not used again there.
mod help {
    use super::*;

    // `Inner::parallel_helps`; 0 is not known yet.
    const HELPS: u8 = 1;
    const NO_HELP: u8 = 2;
    /// How long the rate is measured without helpers, and with them.
    const ALONE: Duration = Duration::from_millis(1500);
    const TOGETHER: Duration = Duration::from_millis(2500);
    /// What they have to bring to be kept.
    const GAIN: f64 = 1.25;

    /// The fetch's side of it.
    pub struct Trial {
        /// Since when, and from how many bytes, the rate is counted.
        since: Option<(Instant, u64)>,
        last: Instant,
        /// The rate alone, once measured, in bytes a second.
        alone: Option<f64>,
        trying: bool,
    }

    impl Trial {
        pub fn new() -> Self {
            Self { since: None, last: Instant::now(), alone: None, trying: false }
        }

        /// Called when bytes have arrived. Starts helpers, and judges them.
        pub fn arrived(
            &mut self,
            net: &Net,
            request: &Request,
            filler: &Arc<Filler>,
            control: &Arc<Control>,
            validator: Option<&HeaderValue>,
        ) {
            let options = net.options();
            let Some(len) = filler.len() else { return };
            let verdict = net.0.parallel_helps.load(Ordering::Acquire);
            let wanted = options.parallel > 0
                && verdict != NO_HELP
                && validator.is_some()
                && !net.metered()
                && !control.background.load(Ordering::Acquire)
                && !control.hold.load(Ordering::Acquire)
                && control.ahead_limit.load(Ordering::Relaxed) == 0
                && !net.over_budget()
                && net.my_turn(control);
            if !wanted {
                control.helping.store(false, Ordering::Release);
                self.since = None;
                self.trying = false;
                return;
            }
            let now = Instant::now();
            let bytes = control.bytes.load(Ordering::Relaxed);
            // The rate counts only while bytes keep coming.
            if now.duration_since(self.last) > Duration::from_millis(500) {
                self.since = None;
            }
            self.last = now;
            let (since, from) = *self.since.get_or_insert((now, bytes));
            let rate = |over: Duration| (bytes - from) as f64 / over.as_secs_f64();
            let left = len.saturating_sub(filler.have_bytes());
            let start = |control: &Arc<Control>, rate: f64| {
                control.helping.store(true, Ordering::Release);
                while control.helpers.load(Ordering::Acquire) < options.parallel {
                    control.helpers.fetch_add(1, Ordering::AcqRel);
                    let validator = validator.cloned();
                    net.handle().spawn(helper(net.clone(), request.clone(), filler.clone(), control.clone(), validator, rate));
                }
            };
            if verdict == HELPS {
                let fast = net.meter().speed().map_or(0.0, |s| s.bits_per_second);
                if left >= options.parallel_least && fast >= options.parallel_from && !control.helping.load(Ordering::Acquire) {
                    start(control, fast / 8.0);
                }
                return;
            }
            let over = now.duration_since(since);
            if !self.trying {
                if over < ALONE {
                    return;
                }
                let alone = rate(over);
                if left < options.parallel_least || alone * 8.0 < options.parallel_from {
                    return;
                }
                self.alone = Some(alone);
                self.trying = true;
                self.since = Some((now, bytes));
                start(control, alone);
            } else if over >= TOGETHER {
                let helps = self.alone.is_some_and(|alone| rate(over) >= alone * GAIN);
                trace_help(|| format!("alone {:.0} kB/s, with help {:.0} kB/s", self.alone.unwrap_or(0.0) / 1e3, rate(over) / 1e3));
                net.0.parallel_helps.store(if helps { HELPS } else { NO_HELP }, Ordering::Release);
                self.trying = false;
                if !helps {
                    control.helping.store(false, Ordering::Release);
                }
            }
        }
    }

    fn trace_help(what: impl FnOnce() -> String) {
        if std::env::var_os("RUSTYAMP_FETCH_TRACE").is_some() {
            eprintln!("fetch: {}", what());
        }
    }

    /// The piece a helper takes next: the last of what is missing, no
    /// nearer the fetch than it will need for itself.
    fn far_piece(filler: &Filler, control: &Control, rate: f64) -> Option<Range<u64>> {
        let len = filler.len()?;
        let piece = ((rate * 2.0) as u64).clamp(512 << 10, 8 << 20);
        let floor = control.main_next.load(Ordering::Acquire).saturating_add((piece * 2).max((rate * 4.0) as u64));
        let have = filler.have();
        let mut claims = control.claims.held();
        let mut end = len;
        while end > floor {
            // What is there, or taken, just below `end`: go under it.
            let taken = have.iter().chain(claims.iter()).filter(|r| r.start < end && r.end >= end).map(|r| r.start).min();
            if let Some(start) = taken {
                end = start;
                continue;
            }
            let below = have.iter().chain(claims.iter()).filter(|r| r.end <= end).map(|r| r.end).max().unwrap_or(0);
            let start = below.max(end.saturating_sub(piece)).max(floor);
            if start >= end {
                return None;
            }
            claims.push(start..end);
            return Some(start..end);
        }
        None
    }

    struct Helping<'a>(&'a Control, Option<Range<u64>>);

    impl Drop for Helping<'_> {
        fn drop(&mut self) {
            if let Some(piece) = self.1.take() {
                self.0.claims.held().retain(|c| *c != piece);
            }
            self.0.helpers.fetch_sub(1, Ordering::AcqRel);
            // The fetch may have been waiting for this piece.
            self.0.wake();
        }
    }

    async fn helper(
        net: Net,
        request: Request,
        filler: Arc<Filler>,
        control: Arc<Control>,
        validator: Option<HeaderValue>,
        rate: f64,
    ) {
        let mut helping = Helping(&control, None);
        let wanted = |control: &Control| {
            control.helping.load(Ordering::Acquire)
                && !control.over.load(Ordering::Acquire)
                && !control.stop.load(Ordering::Acquire)
                && !control.hold.load(Ordering::Acquire)
                && !control.orphan.load(Ordering::Acquire)
                && net.online()
        };
        while wanted(&control) {
            let Some(piece) = far_piece(&filler, &control, rate) else { return };
            helping.1 = Some(piece.clone());
            control.helped.fetch_add(1, Ordering::Relaxed);
            let Ok(begun) = begin(&net, &request, Some((piece.start, Some(piece.end))), validator.as_ref(), &control).await
            else {
                return;
            };
            // Anything but the piece asked for, of the same file: leave it.
            if !begun.ranged || begun.start != piece.start || begun.validator != validator || begun.total != filler.len() {
                return;
            }
            let mut body = Body::new(&net, begun.response, piece.start, Some(piece.end));
            while body.next < piece.end && wanted(&control) {
                let Ok(Some(data)) = body.chunk().await else { return };
                let data = &data[..(piece.end - body.next).min(data.len() as u64) as usize];
                // Counted before it is handed on: whoever reads it may look at once.
                net.count(data.len());
                if filler.write(body.next, data).is_err() {
                    return;
                }
                body.next += data.len() as u64;
                control.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                net.meter().arrived(data.len());
            }
            if body.next < piece.end {
                return;
            }
            control.claims.held().retain(|c| *c != piece);
            helping.1 = None;
            control.wake();
        }
    }
}

async fn ranged(net: Net, request: Request, filler: Arc<Filler>, control: Arc<Control>) {
    fetch_ranges(net, request, filler.clone(), control).await;
    // The last to let go of it puts what there is away, which waits for
    // the disk: not on the thread everything arrives on.
    let _ = tokio::task::spawn_blocking(move || drop(filler));
}

async fn fetch_ranges(net: Net, request: Request, filler: Arc<Filler>, control: Arc<Control>) {
    let _over = Over(&control, &net);
    let mut trial = help::Trial::new();
    let mut body: Option<Body> = None;
    // Whether the server sends ranges: not known until it has, or has not.
    let mut takes_ranges: Option<bool> = None;
    // Part of it may be here from another time: then the first answer
    // has to show that the file is still the same.
    let mut validator: Option<HeaderValue> = filler.validator().and_then(|v| HeaderValue::from_str(&v).ok());
    let mut failures = 0u32;
    let mut progress = Instant::now();
    // Between bursts: see `NetOptions::metered_burst`.
    let mut resting = false;
    // The device goes to another network: what is on its way over the old
    // one will not come.
    let mut moved = Box::pin(net.0.line.renewed.notified());
    loop {
        if control.stop.load(Ordering::Acquire) {
            return;
        }
        if control.orphan.load(Ordering::Acquire) && filler.readers() <= 1 {
            let whole = filler.len().unwrap_or(u64::MAX) as f64;
            // Held: the link is too slow for this, and nobody is left
            // to say otherwise.
            if control.hold.load(Ordering::Acquire) || (filler.have_bytes() as f64) < whole * WORTH_FINISHING {
                return;
            }
        }
        if !net.online() {
            // Nothing to be had: wait, at no cost, for word that there is.
            body = None;
            control.set_wanting(false, &net);
            tokio::select! {
                () = net.wait_online() => {}
                () = control.wake.notified() => {}
            }
            // Time without a connection is not time the server took.
            failures = 0;
            progress = Instant::now();
            continue;
        }
        let at = body.as_ref().map(|b| b.next);
        // Going elsewhere costs a request: it pays when the reader would
        // wait longer for the fetch to get there on its own.
        let rate = net.meter().speed().map_or(0.0, |s| s.bits_per_second / 8.0);
        let near = ((rate * net.meter().latency().as_secs_f64() * 2.0) as u64).max(NEAR);
        let Some(mut gap) = filler.next_gap_within(at.unwrap_or(0), near) else {
            drop(body);
            // It wants no more of the link, before anyone is told.
            control.set_wanting(false, &net);
            seal(filler, &control).await;
            return;
        };
        let awaited = filler.awaited();
        // How far ahead of the readers it is fetched: as far as it was
        // told; or, on a network paid for by the byte, a burst's worth,
        // and after that nothing until little is left.
        let told = control.ahead_limit.load(Ordering::Relaxed);
        let per_second = control.rate.load(Ordering::Relaxed) as f64;
        let burst = net.options().metered_burst.filter(|_| net.metered() && per_second > 0.0 && told == 0);
        let (limit, low) = match burst {
            Some((most, least)) => ((most * per_second) as u64, (least.min(most) * per_second) as u64),
            None => (told, told),
        };
        let reach = if resting { low } else { limit };
        let far = limit > 0 && gap.start > filler.read_end().saturating_add(reach);
        resting = far;
        let held = control.hold.load(Ordering::Acquire) || far;
        control.set_wanting(!held, &net);
        let urgent = !control.background.load(Ordering::Acquire)
            && gap.start < filler.read_end().saturating_add(control.urgent.load(Ordering::Relaxed));
        if !awaited && (held || (!urgent && !net.my_turn(&control))) {
            body = None;
            // Whatever changes this wakes it, the readers having come far
            // enough as well. Looking on the clock is only in case.
            if far && filler.wake_at(gap.start.saturating_sub(reach)) {
                continue;
            }
            pause(&net, &control, Duration::from_secs(if far { 30 } else { 10 })).await;
            continue;
        }
        // A helper is bringing that in: unless a reader waits there, it
        // is left to it.
        let claimed = control.claims.held().iter().any(|c| c.contains(&gap.start));
        if claimed && !awaited {
            body = None;
            pause(&net, &control, Duration::from_millis(250)).await;
            continue;
        }
        if takes_ranges == Some(false) {
            // All this server does is send the file from its start.
            gap = at.unwrap_or(0)..u64::MAX;
        }
        if at != Some(gap.start) {
            body = None;
            let end = filler.len().filter(|&len| gap.end < len).map(|_| gap.end);
            let begun = tokio::select! {
                begun = begin(&net, &request, Some((gap.start, end)), validator.as_ref(), &control) => begun,
                () = &mut moved => {
                    moved = Box::pin(net.0.line.renewed.notified());
                    continue;
                }
                // Nothing has come from the old address yet, and nothing may.
                () = net.readdressed() => continue,
            };
            match begun {
                Ok(begun) => {
                    if filler.unproven() {
                        let same = begun.validator.is_some()
                            && begun.validator == validator
                            && begun.total.is_none_or(|total| filler.len() == Some(total))
                            && (begun.ranged || gap.start == 0);
                        if same {
                            filler.prove();
                        } else {
                            // Another file now: begin again, from its start.
                            filler.forget();
                            validator = None;
                            continue;
                        }
                    }
                    if !begun.ranged && gap.start > 0 && takes_ranges == Some(true) {
                        filler.fail(io("the file changed on the server while it was being fetched"));
                        return;
                    }
                    takes_ranges = match (begun.ranged, gap.start) {
                        (true, _) => Some(true),
                        (false, 0) => takes_ranges.or(begun.takes_ranges.then_some(true)),
                        (false, _) => Some(false),
                    };
                    if let Some(total) = begun.total {
                        match filler.len() {
                            None => filler.set_len(total),
                            Some(len) if len != total => {
                                filler.fail(io("the file changed on the server while it was being fetched"));
                                return;
                            }
                            Some(_) => {}
                        }
                    }
                    validator = begun.validator.or(validator);
                    if let Some(said) = validator.as_ref().and_then(|v| v.to_str().ok()) {
                        filler.set_validator(said);
                    }
                    let end = if begun.ranged { end } else { None };
                    body = Some(Body::new(&net, begun.response, begun.start, end));
                }
                Err(Stop::Fatal(error)) => {
                    filler.fail(error);
                    return;
                }
                Err(Stop::Retry(error, wait)) => {
                    failures += 1;
                    control.retries.fetch_add(1, Ordering::Relaxed);
                    if progress.elapsed() >= net.options().give_up {
                        filler.fail(error);
                        return;
                    }
                    pause(&net, &control, backoff(failures, &control).max(wait)).await;
                    continue;
                }
            }
        }
        let Some(open) = body.as_mut() else { continue };
        let chunk = tokio::select! {
            chunk = open.chunk() => chunk,
            // Something changed: a reader waits somewhere, or nobody is left.
            () = control.wake.notified() => continue,
            () = &mut moved => {
                moved = Box::pin(net.0.line.renewed.notified());
                // Connections over HTTP/3 come along.
                if open.response.version() != reqwest::Version::HTTP_3 {
                    body = None;
                }
                continue;
            }
        };
        let broke = match chunk {
            Ok(Some(data)) => {
                let most = filler.len().map_or(u64::MAX, |len| len.saturating_sub(open.next));
                let data = &data[..most.min(data.len() as u64) as usize];
                // Counted before it is handed on: whoever reads it may look at once.
                net.count(data.len());
                if filler.write(open.next, data).is_err() {
                    return;
                }
                open.next += data.len() as u64;
                control.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                net.meter().arrived(data.len());
                failures = 0;
                progress = Instant::now();
                control.main_next.store(open.next, Ordering::Release);
                let reached = open.next;
                if takes_ranges == Some(true) {
                    trial.arrived(&net, &request, &filler, &control, validator.as_ref());
                }
                if filler.ready(reached) > 0 {
                    // What comes next is here already, from a helper.
                    body = None;
                }
                None
            }
            Ok(None) => {
                let (next, end) = (open.next, open.end);
                body = None;
                match (end, filler.len()) {
                    // The whole of what was asked for.
                    (Some(end), _) if next >= end => None,
                    (None, Some(len)) if next >= len => None,
                    // No length was ever given: the end of the body is the end.
                    (None, None) => {
                        filler.set_len(next);
                        None
                    }
                    // The next request starts where this one stopped.
                    _ => Some(io("the connection closed early")),
                }
            }
            Err(e) => {
                body = None;
                Some(e)
            }
        };
        if let Some(error) = broke {
            failures += 1;
            control.retries.fetch_add(1, Ordering::Relaxed);
            if progress.elapsed() >= net.options().give_up {
                filler.fail(error);
                return;
            }
            if failures > 1 {
                pause(&net, &control, backoff(failures - 1, &control)).await;
            }
        }
    }
}

async fn timed(net: Net, request: Request, filler: Arc<Filler>, control: Arc<Control>) {
    let _over = Over(&control, &net);
    let mut started = Instant::now();
    let mut failures = 0u32;
    let begun = loop {
        if control.orphan.load(Ordering::Acquire) || control.stop.load(Ordering::Acquire) {
            return;
        }
        if !net.online() {
            tokio::select! {
                () = net.wait_online() => {}
                () = control.wake.notified() => {}
            }
            started = Instant::now();
            continue;
        }
        let begun = tokio::select! {
            begun = begin(&net, &request, None, None, &control) => begun,
            () = net.readdressed() => continue,
        };
        match begun {
            Ok(begun) => break begun,
            Err(Stop::Fatal(error)) => {
                filler.fail(error);
                return;
            }
            Err(Stop::Retry(error, wait)) => {
                failures += 1;
                control.retries.fetch_add(1, Ordering::Relaxed);
                if started.elapsed() >= net.options().give_up {
                    filler.fail(error);
                    return;
                }
                pause(&net, &control, backoff(failures, &control).max(wait)).await;
            }
        }
    };
    let mut body = Body::new(&net, begun.response, 0, None);
    struct Arriving<'a>(&'a Net);
    impl Drop for Arriving<'_> {
        fn drop(&mut self) {
            self.0 .0.timed_active.fetch_sub(1, Ordering::AcqRel);
            self.0.turns_changed();
        }
    }
    // Nothing waits for one that nobody listens to.
    let _arriving = (!control.background.load(Ordering::Acquire)).then(|| {
        net.0.timed_active.fetch_add(1, Ordering::AcqRel);
        Arriving(&net)
    });
    loop {
        let chunk = tokio::select! {
            chunk = body.chunk() => chunk,
            () = control.wake.notified() => {
                if control.orphan.load(Ordering::Acquire) || control.stop.load(Ordering::Acquire) {
                    return;
                }
                continue;
            }
        };
        match chunk {
            Ok(Some(data)) => {
                // Counted before it is handed on: whoever reads it may look at once.
                net.count(data.len());
                if filler.write(body.next, &data).is_err() {
                    return;
                }
                body.next += data.len() as u64;
                control.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                net.meter().arrived(data.len());
            }
            Ok(None) => {
                if begun.total.is_some_and(|total| body.next < total) {
                    filler.fail(io("the stream broke off"));
                    return;
                }
                drop(body);
                seal(filler, &control).await;
                return;
            }
            Err(e) => {
                // It cannot be asked for from here on: whoever plays it
                // asks for a new one from where they are.
                filler.fail(e);
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/common/server.rs"]
pub(crate) mod server;

#[cfg(test)]
mod tests {
    use super::server::Server;
    use super::*;
    use crate::decode::ByteSource;
    use crate::net::NetOptions;
    use crate::store::Store;

    struct Rig {
        server: Server,
        net: Net,
        cache: Arc<Namespace>,
        _store: Store,
    }

    fn rig(name: &str) -> Rig {
        let dir = std::env::temp_dir().join(format!("rustyamp-fetch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir);
        let cache = Arc::new(store.namespace("audio", 1, None));
        let options = NetOptions {
            // A line of its own: a test that changes networks has every
            // fetch on its line begin again.
            user_agent: name.into(),
            quiet_timeout: Duration::from_millis(400),
            give_up: Duration::from_secs(4),
            ..NetOptions::default()
        };
        Rig { server: Server::start(), net: Net::new(options).unwrap(), cache, _store: store }
    }

    fn bytes(n: usize) -> Arc<[u8]> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect::<Vec<u8>>().into()
    }

    fn read_all(mut reader: GrowingBytes, from: u64) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read_at(from + out.len() as u64, &mut buf)?;
            if n == 0 {
                return Ok(out);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "waited ten seconds for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn fetches_take_turns_and_what_is_played_goes_first() {
        let rig = rig("turns");
        let (one, two, three) = (bytes(400_000), bytes(400_001), bytes(400_002));
        rig.server.file("/1", one.clone());
        rig.server.file("/2", two.clone());
        rig.server.file("/3", three.clone());
        rig.server.set_rate(400_000);
        let start = |name: &str| {
            let feed = Feed::ranged(&rig.net, &rig.cache, name, true, Request::get(rig.server.url(&format!("/{name}"))));
            let feed = feed.unwrap();
            feed.control.urgent.store(50_000, Ordering::Relaxed);
            feed
        };
        // Started in this order; the third is the one being played.
        let (first, second, third) = (start("1"), start("2"), start("3"));
        let playing = Arc::new(AtomicBool::new(true));
        let (third_for_reader, on) = (third.reader(), playing.clone());
        let net = rig.net.clone();
        let control = third.control.clone();
        let reader = std::thread::spawn(move || {
            let mut reader = third_for_reader;
            let mut buf = [0u8; 1000];
            let mut at = 0;
            while on.load(Ordering::Acquire) {
                at += reader.read_at(at, &mut buf).unwrap() as u64;
                control.touch(&net);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        until("the played one to be all here", || third.filler.is_whole());
        // The others got what they need soon, and no more than that.
        let (had_first, had_second) = (first.filler.have_bytes(), second.filler.have_bytes());
        assert!(had_first < 150_000 && had_second < 150_000, "{had_first} and {had_second} bytes fetched out of turn");
        // Then the older of them, then the other.
        until("the first to be all here", || first.filler.is_whole());
        let had_second = second.filler.have_bytes();
        assert!(had_second < 150_000, "{had_second} bytes fetched out of turn");
        until("the second to be all here", || second.filler.is_whole());
        playing.store(false, Ordering::Release);
        reader.join().unwrap();
        assert_eq!(read_all(first.reader(), 0).unwrap(), &one[..]);
        assert_eq!(read_all(second.reader(), 0).unwrap(), &two[..]);
    }

    #[test]
    fn without_a_connection_nothing_is_asked_and_nothing_given_up() {
        use crate::net::Network;
        let rig = rig("offline");
        let data = bytes(200_000);
        rig.server.file("/a", data.clone());
        rig.net.set_network(Network { online: false, ..Network::default() });
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        let reader = feed.reader();
        let reading = std::thread::spawn(move || read_all(reader, 0));
        // Longer than a fetch keeps trying for when the server is silent.
        std::thread::sleep(Duration::from_millis(4600));
        assert_eq!(rig.server.hits().len(), 0, "the server was asked with no connection");
        assert!(!feed.failed(), "the fetch was given up with no connection");
        rig.net.set_network(Network::default());
        assert_eq!(reading.join().unwrap().unwrap(), &data[..]);
        assert_eq!(rig.server.hits().len(), 1);
    }

    #[test]
    fn what_each_network_carries_and_costs_is_remembered() {
        use crate::net::Network;
        let dir = std::env::temp_dir().join(format!("rustyamp-fetch-networks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir);
        let cache = Arc::new(store.namespace("audio", 1, None));
        let memory = Arc::new(store.namespace("net", 1, None));
        let server = Server::start();
        let data = bytes(300_000);
        server.file("/a", data.clone());
        server.set_rate(150_000);
        let named = |id: &str| Network { id: Some(id.to_string()), ..Network::default() };
        {
            let net = Net::new(NetOptions { memory: Some(memory.clone()), ..NetOptions::default() }).unwrap();
            net.set_network(named("home"));
            let feed = Feed::ranged(&net, &cache, "a", false, Request::get(server.url("/a"))).unwrap();
            assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[..]);
            net.set_network(named("cellular"));
            // Another network: what was measured of the last one does not count here.
            assert!(net.meter().speed().is_none());
            let usage = net.usage();
            assert_eq!(usage.len(), 1, "{usage:?}");
            assert_eq!((usage[0].id.as_str(), usage[0].bytes), ("home", 300_000));
        }
        // Another run: the network is known when it is met again.
        let net = Net::new(NetOptions { memory: Some(memory), ..NetOptions::default() }).unwrap();
        assert!(net.meter().speed().is_none());
        net.set_network(named("home"));
        let speed = net.meter().speed().expect("the speed remembered");
        assert!(speed.age.is_none() && (0.8e6..1.6e6).contains(&speed.bits_per_second), "{speed:?}");
        let feed = Feed::ranged(&net, &cache, "b", false, Request::get(server.url("/a"))).unwrap();
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[..]);
        let usage = net.usage();
        assert_eq!((usage[0].id.as_str(), usage[0].bytes), ("home", 600_000), "{usage:?}");
    }

    #[test]
    fn on_a_network_paid_for_by_the_byte_a_track_comes_in_bursts() {
        let rig = rig("bursts");
        let data = bytes(2_000_000);
        rig.server.file("/a", data.clone());
        rig.server.set_rate(2_000_000);
        // At 10 kB to the second: 120 s is 1.2 MB, 30 s is 300 kB.
        rig.net.set_network(crate::net::Network { id: Some("cellular".into()), metered: true, ..Default::default() });
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        feed.control.rate.store(10_000, Ordering::Relaxed);
        let mut reader = feed.reader();
        let mut buf = vec![0u8; 50_000];
        let mut at = 0u64;
        let mut read_to = |to: u64, at: &mut u64| {
            while *at < to {
                let n = reader.read_at(*at, &mut buf).unwrap();
                *at += n as u64;
            }
        };
        read_to(50_000, &mut at);
        std::thread::sleep(Duration::from_millis(1500));
        let first = feed.filler.have_bytes();
        assert!((1_200_000..1_400_000).contains(&first), "the first burst: {first}");
        // Played on, but not to where little is left: nothing more is fetched.
        read_to(600_000, &mut at);
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(feed.filler.have_bytes(), first, "it rests");
        let requests = feed.control.requests.load(Ordering::Relaxed);
        // Down to 30 s: the next burst, which here is the rest of it.
        read_to(1_000_000, &mut at);
        std::thread::sleep(Duration::from_millis(3000));
        assert_eq!(feed.filler.have_bytes(), 2_000_000);
        assert_eq!(feed.control.requests.load(Ordering::Relaxed), requests + 1);
        // On another kind of network it is all fetched at once.
        rig.server.file("/b", data.clone());
        rig.net.set_network(crate::net::Network { id: Some("home".into()), ..Default::default() });
        let feed = Feed::ranged(&rig.net, &rig.cache, "b", true, Request::get(rig.server.url("/b"))).unwrap();
        feed.control.rate.store(10_000, Ordering::Relaxed);
        let mut reader = feed.reader();
        reader.read_at(0, &mut buf).unwrap();
        std::thread::sleep(Duration::from_millis(2000));
        assert_eq!(feed.filler.have_bytes(), 2_000_000);
    }

    #[test]
    fn a_budget_that_is_spent_lowers_the_ceiling_until_its_period_is_another() {
        let dir = std::env::temp_dir().join(format!("rustyamp-fetch-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir);
        let cache = Arc::new(store.namespace("audio", 1, None));
        let memory = Arc::new(store.namespace("net", 1, None));
        let server = Server::start();
        let data = bytes(300_000);
        server.file("/a", data.clone());
        let cellular = || crate::net::Network { id: Some("cellular".into()), metered: true, ..Default::default() };
        let budget = |bytes: u64, period: &str| Some(crate::net::Budget { bytes, period: period.into() });
        {
            let net = Net::new(NetOptions { memory: Some(memory.clone()), ..NetOptions::default() }).unwrap();
            let spent = Arc::new(Mutex::new(Vec::new()));
            let told = spent.clone();
            net.on_budget(move |id| told.lock().unwrap().push(id.to_string()));
            net.set_network(cellular());
            net.set_budget("cellular", budget(500_000, "december"));
            net.set_ceiling(Some(320_000));
            assert!(!net.over_budget());
            let feed = Feed::ranged(&net, &cache, "a", false, Request::get(server.url("/a"))).unwrap();
            assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
            assert_eq!((net.over_budget(), net.ceiling()), (false, Some(320_000)));
            let feed = Feed::ranged(&net, &cache, "b", false, Request::get(server.url("/a"))).unwrap();
            assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
            assert_eq!((net.over_budget(), net.ceiling()), (true, Some(96_000)));
            assert_eq!(*spent.lock().unwrap(), ["cellular"]);
            // Only there.
            net.set_network(crate::net::Network { id: Some("home".into()), ..Default::default() });
            assert_eq!((net.over_budget(), net.ceiling()), (false, Some(320_000)));
        }
        // It is remembered; and another period starts the count again.
        let net = Net::new(NetOptions { memory: Some(memory), ..NetOptions::default() }).unwrap();
        net.set_network(cellular());
        assert!(net.over_budget());
        let usage = net.usage();
        let cell = usage.iter().find(|n| n.id == "cellular").unwrap();
        assert_eq!((cell.period_bytes, cell.budget.clone()), (600_000, budget(500_000, "december")));
        net.set_budget("cellular", budget(500_000, "december"));
        assert!(net.over_budget());
        net.set_budget("cellular", budget(500_000, "january"));
        assert!(!net.over_budget());
        net.set_budget("cellular", None);
        assert!(!net.over_budget() && net.ceiling().is_none());
    }

    #[test]
    fn what_is_fetched_for_later_waits_for_a_quality_made_on_request() {
        let rig = rig("later-waits");
        let data = bytes(400_000);
        rig.server.file("/f", data.clone());
        let made = data.clone();
        rig.server.made("/t", move |_| made.to_vec());
        rig.server.set_rate(100_000);
        let timed = Feed::timed(&rig.net, &rig.cache, "t", false, Request::get(rig.server.url("/t"))).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let later = Feed::ranged(&rig.net, &rig.cache, "f", true, Request::get(rig.server.url("/f"))).unwrap();
        later.control.background.store(true, Ordering::Release);
        later.control.wake();
        std::thread::sleep(Duration::from_millis(2000));
        let (playing, waiting) = (timed.filler.have_bytes(), later.filler.have_bytes());
        assert!(playing > 150_000 && waiting < 40_000, "{playing} of what plays, {waiting} of what is for later");
        assert!(read_all(timed.reader(), 0).unwrap() == data[..]);
        // And goes on when that is done.
        let started = Instant::now();
        while !later.filler.is_whole() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(later.filler.is_whole());
    }

    #[test]
    fn a_file_let_go_of_and_asked_for_again_is_not_fetched_twice() {
        for (name, first) in [("again-most", 1_300_000u64), ("again-little", 700_000)] {
            let rig = rig(name);
            let data = bytes(2_000_000);
            rig.server.file("/a", data.clone());
            rig.server.set_rate(500_000);
            let ask = || {
                rig.net.feed(&rig.cache, "a", || Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))))
            };
            let feed = ask().unwrap();
            let mut reader = feed.reader();
            let mut buf = vec![0u8; 50_000];
            let mut at = 0u64;
            while at < first {
                at += reader.read_at(at, &mut buf).unwrap() as u64;
            }
            // Skipped away from, and come straight back to.
            drop(reader);
            drop(feed);
            let feed = ask().unwrap();
            assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
            let sent = rig.server.sent();
            assert!(sent < 2_000_000 + 150_000, "{name}: {sent} bytes sent for a file of two million");
        }
    }

    fn rig_parallel(name: &str) -> Rig {
        let mut rig = rig(name);
        let options = NetOptions {
            quiet_timeout: Duration::from_millis(400),
            give_up: Duration::from_secs(4),
            parallel_from: 1_000_000.0,
            parallel_least: 1 << 20,
            ..NetOptions::default()
        };
        rig.net = Net::new(options).unwrap();
        rig
    }

    #[test]
    fn a_server_slow_on_each_connection_is_fetched_from_over_several() {
        let rig = rig_parallel("several");
        let data = bytes(6 << 20);
        rig.server.file("/a", data.clone());
        rig.server.set_rate_each(500_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        let started = Instant::now();
        assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
        // Alone it would take twelve and a half seconds.
        let took = started.elapsed();
        assert!(took < Duration::from_secs(9), "{took:?}");
        assert!(feed.control.helped.load(Ordering::Relaxed) >= 2);
        assert_eq!(rig.net.0.parallel_helps.load(Ordering::Acquire), 1);
        // Next to nothing is fetched twice.
        let sent = rig.server.sent();
        assert!(sent < (6 << 20) + 400_000, "{sent}");
        // The next file has them from the start.
        rig.server.file("/b", data.clone());
        let feed = Feed::ranged(&rig.net, &rig.cache, "b", true, Request::get(rig.server.url("/b"))).unwrap();
        let started = Instant::now();
        assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(7), "{took:?}");
    }

    #[test]
    fn where_the_link_is_the_limit_more_connections_are_tried_once_and_dropped() {
        let rig = rig_parallel("no-gain");
        let data = bytes(6 << 20);
        rig.server.file("/a", data.clone());
        rig.server.file("/b", data.clone());
        rig.server.set_rate(1_000_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        let started = Instant::now();
        assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(8), "{took:?}");
        assert_eq!(rig.net.0.parallel_helps.load(Ordering::Acquire), 2);
        let helped = feed.control.helped.load(Ordering::Relaxed);
        assert!((1..=6).contains(&helped), "{helped}");
        let sent = rig.server.sent();
        assert!(sent < (6 << 20) + 400_000, "{sent}");
        // Not again on this network, until it is another.
        let feed = Feed::ranged(&rig.net, &rig.cache, "b", true, Request::get(rig.server.url("/b"))).unwrap();
        assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
        assert_eq!(feed.control.helped.load(Ordering::Relaxed), 0);
        rig.net.set_network(crate::net::Network { id: Some("another".into()), ..crate::net::Network::default() });
        assert_eq!(rig.net.0.parallel_helps.load(Ordering::Acquire), 0);
    }

    /// How many downloads are set aside under `dir`.
    fn parts(dir: &std::path::Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        entries
            .flatten()
            .map(|entry| match entry.path() {
                path if path.is_dir() => parts(&path),
                path => usize::from(path.extension().is_some_and(|e| e == "part")),
            })
            .sum()
    }

    /// Fetches some of "/a" and breaks off.
    fn break_off(rig: &Rig, after: u64) {
        rig.server.set_rate(1_000_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        until("some of it to be here", || feed.filler.have_bytes() > after);
        drop(feed);
        until("it to be set aside", || parts(rig.cache.dir()) == 1);
        rig.server.set_rate(0);
    }

    #[test]
    fn a_download_broken_off_is_taken_up_where_it_stopped() {
        let rig = rig("resume");
        let data = bytes(2_000_000);
        rig.server.file("/a", data.clone());
        break_off(&rig, 700_000);
        let sent = rig.server.sent();
        // Another time: only the rest is asked for.
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[..]);
        let more = rig.server.sent() - sent;
        assert!(more < 1_300_000, "{more} more bytes were sent for a file of which 700,000 were here");
        until("the cache to have it", || rig.cache.contains("a"));
        assert_eq!(rig.cache.get("a").unwrap(), &data[..]);
        assert_eq!(parts(rig.cache.dir()), 0);
    }

    #[test]
    fn a_fetch_goes_on_at_once_when_the_device_moves_to_another_network() {
        let dir = std::env::temp_dir().join(format!("rustyamp-fetch-moves-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Arc::new(Store::new(dir).namespace("audio", 1, None));
        // A line of its own, since every fetch on it moves; and long to
        // wait before a server is taken to be gone.
        let options = NetOptions {
            user_agent: "moving fetch".into(),
            quiet_timeout: Duration::from_secs(20),
            ..NetOptions::default()
        };
        let (server, net, data) = (Server::start(), Net::new(options).unwrap(), bytes(900_000));
        let route = server.file("/a", data.clone());
        route.faults.lock().unwrap().stall = Some((300_000, Duration::from_secs(15)));
        let feed = Feed::ranged(&net, &cache, "a", true, Request::get(server.url("/a"))).unwrap();
        until("it to stall", || feed.filler.have_bytes() >= 300_000);
        route.faults.lock().unwrap().stall = None;
        let begun = Instant::now();
        net.0.line.moved_for_all();
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[..]);
        assert!(begun.elapsed() < Duration::from_secs(5), "{:?}", begun.elapsed());
        assert!(server.sent() < 1_300_000, "it goes on from where it was: {} sent", server.sent());
    }

    #[test]
    fn a_download_broken_off_is_begun_again_if_the_file_has_changed() {
        let rig = rig("resume-changed");
        rig.server.file("/a", bytes(2_000_000));
        break_off(&rig, 700_000);
        // The same length, and another file.
        let other: Arc<[u8]> = bytes(2_000_000).iter().map(|b| b ^ 0x5a).collect::<Vec<u8>>().into();
        let route = rig.server.file("/a", other.clone());
        *route.etag.lock().unwrap() = Some("\"v2\"".into());
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &other[..]);
        until("the cache to have it", || rig.cache.contains("a"));
        assert_eq!(rig.cache.get("a").unwrap(), &other[..]);
    }

    #[test]
    fn a_file_is_fetched_with_one_request_and_kept() {
        let rig = rig("whole");
        let data = bytes(300_000);
        rig.server.file("/a", data.clone());
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[..]);
        until("the cache to have it", || rig.cache.contains("a"));
        assert_eq!(rig.cache.get("a").unwrap(), &data[..]);
        let hits = rig.server.hits();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].range, Some((0, None)));
        assert_eq!(hits[0].headers.get("accept-encoding").map(String::as_str), Some("identity"));
    }

    #[test]
    fn a_read_far_ahead_becomes_a_range_request_and_the_rest_is_filled_in() {
        let rig = rig("seek");
        let data = bytes(2_000_000);
        rig.server.file("/a", data.clone());
        rig.server.set_rate(400_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        until("the start of it", || feed.filler.have_bytes() > 20_000);
        let mut reader = feed.reader();
        let mut buf = [0u8; 1000];
        let started = Instant::now();
        assert_eq!(reader.read_at(1_500_000, &mut buf).unwrap(), 1000);
        assert_eq!(buf[..], data[1_500_000..1_501_000]);
        assert!(started.elapsed() < Duration::from_secs(2), "the seek waited {:?}", started.elapsed());
        rig.server.set_rate(0);
        until("the cache to have it", || rig.cache.contains("a"));
        assert_eq!(rig.cache.get("a").unwrap(), &data[..]);
        let hits = rig.server.hits();
        assert_eq!(hits.len(), 3, "{hits:?}");
        assert_eq!(hits[1].range, Some((1_500_000, None)));
        // What was left behind, and no more than that.
        let (from, to) = hits[2].range.unwrap();
        assert!(from > 0 && to == Some(1_500_000), "{hits:?}");
        assert_eq!(hits[2].headers.get("if-range").map(String::as_str), Some("\"v1\""));
    }

    #[test]
    fn dropped_connections_and_failing_answers_are_tried_again_from_where_it_stopped() {
        let rig = rig("faults");
        let data = bytes(500_000);
        let route = rig.server.file("/a", data.clone());
        {
            let mut faults = route.faults.lock().unwrap();
            faults.statuses.extend([503, 500]);
            faults.drops.extend([100_000, 50_000]);
            faults.stall = Some((30_000, Duration::from_secs(3)));
        }
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[..]);
        until("the cache to have it", || rig.cache.contains("a"));
        let starts: Vec<u64> = rig.server.hits().iter().map(|h| h.range.unwrap().0).collect();
        // Two refusals; a request that goes quiet at 30 000 and is given
        // up; one that is dropped 50 000 further on; and the rest.
        assert_eq!(starts, [0, 0, 0, 30_000, 80_000]);
        assert_eq!(feed.control.retries.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn a_server_that_does_not_do_ranges_still_delivers() {
        let rig = rig("noranges");
        let data = bytes(400_000);
        let route = rig.server.file("/a", data.clone());
        route.faults.lock().unwrap().no_ranges = true;
        route.faults.lock().unwrap().no_length = true;
        rig.server.set_rate(2_000_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        let mut reader = feed.reader();
        let mut buf = [0u8; 1000];
        assert_eq!(reader.read_at(300_000, &mut buf).unwrap(), 1000);
        assert_eq!(buf[..], data[300_000..301_000]);
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[..]);
        until("the cache to have it", || rig.cache.contains("a"));
        assert!(rig.server.hits().len() <= 2, "{:?}", rig.server.hits());
    }

    #[test]
    fn what_the_server_will_not_give_fails_at_once_and_says_why() {
        let rig = rig("refused");
        let route = rig.server.file("/locked", bytes(1000));
        route.faults.lock().unwrap().statuses.push_back(401);
        for (path, kind) in [("/nothing", ErrorKind::NotFound), ("/locked", ErrorKind::Denied)] {
            let feed = Feed::ranged(&rig.net, &rig.cache, path, true, Request::get(rig.server.url(path))).unwrap();
            let started = Instant::now();
            let error = read_all(feed.reader(), 0).unwrap_err();
            let error = error.get_ref().and_then(|e| e.downcast_ref::<Error>()).expect("the engine's error");
            assert_eq!(error.kind, kind, "{error:?}");
            assert!(started.elapsed() < Duration::from_secs(1));
            assert!(feed.failed());
        }
    }

    #[test]
    fn closing_leaves_nobody_waiting() {
        let rig = rig("closing");
        rig.server.file("/a", bytes(2_000_000));
        rig.server.set_rate(100_000);
        let fetch = |key| Feed::ranged(&rig.net, &rig.cache, key, true, Request::get(rig.server.url("/a"))).unwrap();
        let feed = fetch("a");
        let mut reader = feed.reader();
        let waiting = std::thread::spawn(move || reader.read_at(1_900_000, &mut [0u8; 1000]).is_err());
        until("it to wait", || feed.filler.awaited());
        let since = Instant::now();
        rig.net.close();
        assert!(waiting.join().unwrap());
        // And whoever comes later.
        assert!(fetch("b").reader().read_at(1_900_000, &mut [0u8; 1000]).is_err());
        assert!(since.elapsed() < Duration::from_secs(1), "{:?}", since.elapsed());
    }

    #[test]
    fn a_fetch_carries_on_where_the_server_is_reached_now() {
        let rig = rig("readdressed");
        let data = bytes(2_000_000);
        rig.server.file("/a", data.clone());
        rig.server.set_rate(2_000_000);
        let elsewhere = Server::start();
        elsewhere.file("/jf/a", data.clone());
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        until("some of it to be here", || feed.filler.have_bytes() > 300_000);
        // Out of the house: that address is dead, and then there is another.
        let route = rig.server.file("/a", data.clone());
        route.faults.lock().unwrap().statuses.extend([503; 100]);
        let home = rig.server.url("");
        rig.net.network_changed(None);
        rig.net.0.line.renewed.notify_waiters();
        until("it to be tried in vain", || rig.server.hits().len() >= 2);
        rig.net.readdress(&home, &elsewhere.url("/jf/"));
        assert!(read_all(feed.reader(), 0).unwrap() == data[..]);
        let first = elsewhere.hits()[0].range.unwrap().0;
        assert!(first >= 300_000, "it went on from where it was, not from {first}");
        let sent = rig.server.sent() + elsewhere.sent();
        assert!(sent < 2_300_000, "{sent}: next to nothing is fetched twice");
        // And back again, for what was asked for at either.
        assert_eq!(rig.net.address(&home), elsewhere.url("/jf"));
        rig.net.readdress(&elsewhere.url("/jf"), &home);
        assert_eq!(rig.net.address(&elsewhere.url("/jf/a?b")), rig.server.url("/a?b"));
        assert_eq!(rig.net.address(&rig.server.url("/a")), rig.server.url("/a"));
        assert_eq!(rig.net.address(&elsewhere.url("/jfx")), elsewhere.url("/jfx"));
    }

    #[test]
    fn a_server_that_cannot_be_reached_is_given_up_on_in_time_and_no_address_is_told() {
        let rig = rig("unreachable");
        let url = "http://127.0.0.1:9/a?ApiKey=secret".to_string();
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(url)).unwrap();
        let started = Instant::now();
        let error = read_all(feed.reader(), 0).unwrap_err().to_string();
        let took = started.elapsed();
        assert!(took > Duration::from_secs(3) && took < Duration::from_secs(10), "{took:?}");
        assert!(error.contains("could not reach the server"), "{error}");
        assert!(!error.contains("secret") && !error.contains("127.0.0.1"), "{error}");
        assert!(feed.control.requests.load(Ordering::Relaxed) >= 4);
    }

    #[test]
    fn a_file_that_changes_on_the_server_is_not_stitched_together() {
        let rig = rig("changed");
        let route = rig.server.file("/a", bytes(600_000));
        route.faults.lock().unwrap().drops.push_back(100_000);
        rig.server.set_rate(1_000_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        until("the first bytes", || feed.filler.have_bytes() > 0);
        *route.etag.lock().unwrap() = Some("\"v2\"".into());
        let error = read_all(feed.reader(), 0).unwrap_err().to_string();
        assert!(error.contains("changed on the server"), "{error}");
        assert!(!rig.cache.contains("a"));
    }

    #[test]
    fn a_fetch_nobody_wants_stops_unless_it_is_nearly_done() {
        let rig = rig("orphan");
        let data = bytes(1_000_000);
        rig.server.file("/a", data.clone());
        rig.server.file("/b", data.clone());
        rig.server.set_rate(1_000_000);
        let early = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        until("a tenth of it", || early.filler.have_bytes() > 100_000);
        let control = early.control.clone();
        drop(early);
        until("the fetch to stop", || control.over.load(Ordering::Acquire));
        assert!(control.bytes.load(Ordering::Relaxed) < 400_000);
        assert!(!rig.cache.contains("a"));

        let late = Feed::ranged(&rig.net, &rig.cache, "b", true, Request::get(rig.server.url("/b"))).unwrap();
        until("most of it", || late.filler.have_bytes() > 600_000);
        drop(late);
        until("the cache to have it", || rig.cache.contains("b"));
        assert_eq!(rig.cache.get("b").unwrap(), &data[..]);
    }

    #[test]
    fn a_held_fetch_leaves_the_link_alone_until_a_reader_waits() {
        let rig = rig("hold");
        let data = bytes(1_000_000);
        rig.server.file("/a", data.clone());
        rig.server.set_rate(500_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        until("some of it", || feed.filler.have_bytes() > 50_000);
        feed.control.hold.store(true, Ordering::Release);
        feed.control.wake();
        std::thread::sleep(Duration::from_millis(300));
        let had = feed.filler.have_bytes();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(feed.filler.have_bytes(), had, "it went on fetching while held");
        let mut reader = feed.reader();
        let mut buf = [0u8; 100];
        assert_eq!(reader.read_at(900_000, &mut buf).unwrap(), 100);
        assert_eq!(buf[..], data[900_000..900_100]);
    }

    #[test]
    fn a_stream_made_on_request_arrives_and_one_that_breaks_off_says_so() {
        let rig = rig("timed");
        let data = bytes(200_000);
        let for_server = data.clone();
        let route = rig.server.made("/t", move |start| for_server[(start * 1000.0) as usize..].to_vec());
        let url = format!("{}?startTimeTicks={}", rig.server.url("/t"), 50 * 10_000_000u64);
        let feed = Feed::timed(&rig.net, &rig.cache, "t", false, Request::get(url.clone())).unwrap();
        assert_eq!(read_all(feed.reader(), 0).unwrap(), &data[50_000..]);
        assert!(!feed.failed() && !rig.cache.contains("t"));
        assert_eq!(rig.server.hits()[0].start, Some(50.0));

        route.faults.lock().unwrap().drops.push_back(40_000);
        let feed = Feed::timed(&rig.net, &rig.cache, "t2", true, Request::get(url)).unwrap();
        assert!(read_all(feed.reader(), 0).is_err());
        assert!(feed.failed() && !rig.cache.contains("t2"));
        assert!(feed.filler.have_bytes() >= 30_000);
    }

    #[test]
    fn the_link_is_measured_from_what_arrives() {
        let rig = rig("meter");
        rig.server.file("/a", bytes(1_500_000));
        rig.server.set_rate(500_000);
        let feed = Feed::ranged(&rig.net, &rig.cache, "a", true, Request::get(rig.server.url("/a"))).unwrap();
        until("two thirds of it", || feed.filler.have_bytes() > 1_000_000);
        let speed = rig.net.meter().speed().unwrap();
        assert!((speed.bits_per_second / 4_000_000.0 - 1.0).abs() < 0.15, "{speed:?}");
        assert!(speed.age.unwrap() < Duration::from_secs(1));
    }
}
