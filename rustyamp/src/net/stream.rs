//! A track offered in several qualities, played in the best the
//! connection carries.
//!
//! The application lists the track's [`Variant`]s, best first: the file
//! itself, and whatever the server will make of it at lower bit rates.
//! A [`StreamTrack`] plays it as one [`PcmSource`]:
//!
//! * It starts in the best quality the link is known to carry and the
//!   application's limit allows; on a link nothing is known of, in the
//!   best, and moves down within a moment if that proves too much.
//! * While playing it compares what arrives with what is played. When
//!   what is fetched ahead would run out, it asks for a lower quality
//!   from that point on and joins it to the end of what it has, on the
//!   sample. What was fetched in the better quality is played first.
//! * When the link has room again it tries the better quality from a
//!   few seconds ahead, and moves up once enough of that has arrived
//!   to show that it will hold. An attempt that does not get there is
//!   dropped, and the next one waits longer.
//! * A quality that fails is left for another; the track fails only
//!   when none can be had.
//!
//! A join lines the two up by their audio and not by the clock, since a
//! server's idea of "from 83.2 seconds" need not be exact, and crosses
//! from one to the other over a few milliseconds.
//!
//! All of this runs on the thread that decodes the track: there is no
//! thread or timer of its own while a track plays as it should. A move
//! to another quality is prepared on a short-lived thread, because
//! opening it waits for the server.

use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use super::fetch::Feed;
use super::{Net, Request};
use crate::decode::{ByteSource, FileSource, TrackDecoder};
use crate::error::{Error, ErrorKind, Trouble};
use crate::growing::GrowingBytes;
use crate::player::{Opener, QueueItem};
use crate::source::{PcmSource, SourceFormat};
use crate::store::Namespace;
use crate::CHANNELS;

/// Where a quality of the track is had from.
#[derive(Clone)]
pub enum Delivery {
    /// A file on the server, which sends any part of it.
    File(Request),
    /// Made by the server on request, from the given second of the
    /// track on: a transcode.
    Made(Arc<dyn Fn(f64) -> Request + Send + Sync>),
}

/// One quality the track can be had in.
#[derive(Clone)]
pub struct Variant {
    /// For events and logs: "original", "opus 128".
    pub name: String,
    /// What it takes to play, on average.
    pub bits_per_second: u32,
    pub delivery: Delivery,
    /// A hint for telling the format, as in a file's name.
    pub extension: Option<String>,
    /// The name it is kept under in the cache once all of it has come;
    /// `None` not to keep it.
    pub cache_key: Option<String>,
}

/// A track, as the server offers it.
#[derive(Clone)]
pub struct StreamSpec {
    /// Best first.
    pub variants: Vec<Variant>,
    /// How long the track is, if the server says.
    pub seconds: Option<f64>,
}

/// Why a quality came to be played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Start,
    /// The link does not carry the one before.
    Slow,
    /// The application's limit rules out the one before.
    Limit,
    /// The link has room for better.
    Room,
    /// The one before failed.
    Failed,
    Seek,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// The track plays in this quality from here on.
    Playing { variant: usize, name: String, seconds: f64, why: Why, cached: bool },
    /// Playing waits for the network.
    Waiting { seconds: f64 },
    /// All of this quality is in the cache now: the track can be
    /// analysed from there (see [`StreamTrack::analysis`]).
    Kept { variant: usize, name: String },
}

pub type Listener = Arc<dyn Fn(StreamEvent) + Send + Sync>;

/// How the choosing is done. The defaults are meant to be right.
#[derive(Clone)]
pub struct StreamOptions {
    /// A quality is started in if the link carries this many times its
    /// bit rate.
    pub start_margin: f64,
    /// A move down is prepared when what is fetched would run out
    /// within this many seconds.
    pub down_lead: f64,
    /// A move up is tried when the link seems to carry this many times
    /// the better quality's bit rate, and
    pub up_margin: f64,
    /// made once this many seconds of it are fetched ahead.
    pub up_proof: f64,
    /// An attempt to move up that has not got there in this long is dropped.
    pub up_patience: Duration,
    /// How long after one the next attempt waits; doubled each time, to
    /// eight times this.
    pub up_again: Duration,
    /// With nothing at all arriving for this long, the track ends.
    pub patience: Duration,
    /// Fetch no more than this many seconds past what is playing: for
    /// a connection paid for by the byte. `None` fetches the whole
    /// track as fast as it comes, which lets the radio sleep sooner.
    pub ahead: Option<f64>,
    /// A move to another quality that is ready is made at the quietest
    /// moment of the next so many seconds, where it is heard least;
    /// sooner if what is fetched does not reach that far. 0 moves at
    /// once.
    pub quiet_window: f64,
    pub listener: Option<Listener>,
}

impl Default for StreamOptions {
    fn default() -> Self {
        Self {
            start_margin: 1.25,
            down_lead: 12.0,
            up_margin: 1.3,
            up_proof: 15.0,
            up_patience: Duration::from_secs(25),
            up_again: Duration::from_secs(15),
            patience: crate::growing::PATIENCE,
            ahead: None,
            quiet_window: 3.0,
            listener: None,
        }
    }
}

/// How fresh a measurement of the link has to be to act on.
const FRESH: Duration = Duration::from_secs(6);
/// A new quality is asked for from this long before it is needed, so
/// that the two can be lined up.
const LEAD_IN: f64 = 0.5;
/// How far either way a join looks for where the two line up.
const REACH: f64 = 0.1;
/// How much audio a join compares.
const COMPARE: usize = 8192;
/// How long a join takes to cross from one to the other.
const CROSS: f64 = 0.03;

#[derive(Default)]
struct Counts {
    moves: AtomicU64,
    waits: AtomicU64,
}

struct Shared {
    net: Net,
    cache: Arc<Namespace>,
    spec: StreamSpec,
    options: StreamOptions,
    /// The fetch of each variant that is a file, while anything uses it.
    files: Mutex<Vec<Weak<Feed>>>,
    /// Kept by a prefetch until the track is opened.
    warm: Mutex<Option<Arc<Feed>>>,
    /// The same for a quality made on request, from its start: which
    /// one, and what the server is sending of it.
    warm_made: Mutex<Option<(usize, Arc<Feed>)>>,
    /// The one being sent now, whoever asked for it: it is shared.
    made: Mutex<Option<(usize, std::sync::Weak<Feed>)>>,
    counts: Counts,
}

impl Shared {
    fn tell(&self, event: StreamEvent) {
        if let Some(listener) = &self.options.listener {
            listener(event);
        }
    }

    /// The link's speed in bits a second, if measured lately or told.
    fn speed(&self) -> Option<f64> {
        let speed = self.net.meter().speed()?;
        speed.age.is_none_or(|age| age < FRESH).then_some(speed.bits_per_second)
    }

    /// The same, as of this moment: for choosing what to fall back to.
    fn speed_now(&self) -> Option<f64> {
        let speed = self.net.meter().speed()?;
        speed.age.is_none_or(|age| age < FRESH).then_some(speed.now_bits_per_second)
    }

    fn allowed(&self, variant: usize) -> bool {
        self.net.ceiling().is_none_or(|limit| self.spec.variants[variant].bits_per_second <= limit)
    }

    /// The variants in the order to try them, for a link of `speed`:
    /// the best that fits, then the lesser ones, then the better.
    fn order(&self, speed: Option<f64>, bad: &HashSet<usize>, below: Option<usize>) -> Vec<usize> {
        let variants = &self.spec.variants;
        let all: Vec<usize> = (0..variants.len()).filter(|i| !bad.contains(i) && below.is_none_or(|b| *i > b)).collect();
        let mut allowed: Vec<usize> = all.iter().copied().filter(|&i| self.allowed(i)).collect();
        if allowed.is_empty() {
            // Nothing is within the limit: the least there is.
            allowed.extend(all.last());
        }
        let fits = |i: usize| {
            speed.is_none_or(|s| f64::from(variants[i].bits_per_second) * self.options.start_margin <= s)
        };
        let first = allowed.iter().position(|&i| fits(i)).unwrap_or(allowed.len().saturating_sub(1));
        let mut order: Vec<usize> = allowed[first.min(allowed.len())..].to_vec();
        order.extend(allowed[..first.min(allowed.len())].iter().rev());
        // Better than what would be fetched, and already here.
        let cached: Vec<usize> = all
            .iter()
            .copied()
            .filter(|&i| order.first().is_none_or(|&f| i < f) && self.cached(i))
            .collect();
        if let Some(&best) = cached.first() {
            order.retain(|&i| i != best);
            order.insert(0, best);
        }
        order
    }

    fn cached(&self, variant: usize) -> bool {
        self.spec.variants[variant].cache_key.as_deref().is_some_and(|key| self.cache.contains(key))
    }

    /// The fetch of a variant that is a file: the one going, or a new one.
    fn file_feed(&self, variant: usize, request: &Request) -> Result<Arc<Feed>, Error> {
        let mut files = self.files.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(feed) = files[variant].upgrade().filter(|feed| !feed.failed()) {
            return Ok(feed);
        }
        let v = &self.spec.variants[variant];
        let feed = match v.cache_key.as_deref() {
            // Another track in the queue may be the same file.
            Some(key) => {
                self.net.feed(&self.cache, key, || Feed::ranged(&self.net, &self.cache, key, true, request.clone()))?
            }
            None => Arc::new(Feed::ranged(&self.net, &self.cache, &scratch_key(), false, request.clone())?),
        };
        if let (Some(listener), true) = (self.options.listener.clone(), v.cache_key.is_some()) {
            let name = v.name.clone();
            feed.control.when_kept(move || listener(StreamEvent::Kept { variant, name }));
        }
        files[variant] = Arc::downgrade(&feed);
        Ok(feed)
    }
}

impl Shared {
    /// What the server makes of `variant` from the start of the track:
    /// the one already being sent, if there is one, or asked for now.
    /// `hold`: it is kept going for whoever plays the track later.
    fn made_feed(&self, variant: usize, hold: bool) -> Result<Arc<Feed>, Error> {
        let v = &self.spec.variants[variant];
        let (Delivery::Made(make), Some(key)) = (&v.delivery, v.cache_key.as_deref()) else {
            return Err(Error::new(ErrorKind::Other, "not made on request, or not kept"));
        };
        let mut made = self.made.lock().unwrap_or_else(|p| p.into_inner());
        let going = made.as_ref().filter(|(of, _)| *of == variant).and_then(|(_, feed)| feed.upgrade());
        let feed = match going.filter(|feed| !feed.failed()) {
            Some(feed) => feed,
            None => {
                let feed = Arc::new(Feed::timed(&self.net, &self.cache, key, true, make(0.0))?);
                *made = Some((variant, Arc::downgrade(&feed)));
                feed
            }
        };
        if hold {
            *self.warm_made.lock().unwrap_or_else(|p| p.into_inner()) = Some((variant, feed.clone()));
        }
        Ok(feed)
    }
}

/// Says what the stream does, when `RUSTYAMP_STREAM_TRACE` is set.
fn trace(what: impl FnOnce() -> String) {
    static ON: std::sync::OnceLock<(bool, Instant)> = std::sync::OnceLock::new();
    let (on, since) = ON.get_or_init(|| (std::env::var_os("RUSTYAMP_STREAM_TRACE").is_some(), Instant::now()));
    if *on {
        eprintln!("  stream {:7.2} s: {}", since.elapsed().as_secs_f32(), what());
    }
}

fn scratch_key() -> String {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    format!("~stream-{}-{}", std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed))
}

/// A track that plays from the network.
#[derive(Clone)]
pub struct StreamTrack {
    shared: Arc<Shared>,
}

impl StreamTrack {
    /// `cache`: where what is fetched is kept, and read from the next
    /// time.
    pub fn new(net: &Net, cache: &Arc<Namespace>, spec: StreamSpec, options: StreamOptions) -> Self {
        assert!(!spec.variants.is_empty(), "a track with nothing to play it from");
        let files = Mutex::new(spec.variants.iter().map(|_| Weak::new()).collect());
        let shared = Shared {
            net: net.clone(),
            cache: cache.clone(),
            spec,
            options,
            files,
            warm: Mutex::new(None),
            warm_made: Mutex::new(None),
            made: Mutex::new(None),
            counts: Counts::default(),
        };
        Self { shared: Arc::new(shared) }
    }

    /// The track as an entry for the player's queue.
    pub fn item(&self, id: u64) -> QueueItem {
        let track = self.clone();
        let open: Opener = Arc::new(move |rate| Ok(Box::new(track.open(rate)?) as Box<dyn PcmSource>));
        QueueItem::source(id, open)
    }

    /// Opens the track for playing at `rate`. Waits for the server.
    pub fn open(&self, rate: u32) -> Result<StreamSource, Error> {
        StreamSource::open(self.shared.clone(), rate)
    }

    /// Starts fetching the track before it is wanted: for the next one
    /// in the queue. Does nothing if it is in the cache, or if the
    /// quality it would start in is made on request.
    pub fn prefetch(&self) {
        let shared = &self.shared;
        let Some(&variant) = shared.order(shared.speed(), &HashSet::new(), None).first() else { return };
        if shared.cached(variant) {
            return;
        }
        if let Delivery::File(request) = &shared.spec.variants[variant].delivery {
            if let Ok(feed) = shared.file_feed(variant, request) {
                *shared.warm.lock().unwrap_or_else(|p| p.into_inner()) = Some(feed);
            }
        }
    }

    /// Fetches the track into the cache for later, in the best quality
    /// allowed that is a file: for tracks further down the queue, or ones
    /// first heard in a lesser quality. It goes after everything that is
    /// being played or about to be, one file at a time, and is taken up
    /// where it stopped if it is broken off. The fetching goes on while
    /// what is returned is kept. `None` if there is nothing to do: it is
    /// in the cache, or no quality allowed is a file; or, unless
    /// `even_if_metered`, the network is paid for by the byte.
    pub fn stock(&self, even_if_metered: bool) -> Option<Stocked> {
        let shared = &self.shared;
        if (shared.net.metered() && !even_if_metered) || shared.net.over_budget() {
            return None;
        }
        let variant = (0..shared.spec.variants.len()).find(|&i| {
            let v = &shared.spec.variants[i];
            shared.allowed(i) && v.cache_key.is_some() && matches!(v.delivery, Delivery::File(_))
        })?;
        if (0..=variant).any(|i| shared.cached(i)) {
            return None;
        }
        let Delivery::File(request) = &shared.spec.variants[variant].delivery else { return None };
        let fresh = shared.files.lock().unwrap_or_else(|p| p.into_inner())[variant].upgrade().is_none();
        let feed = shared.file_feed(variant, request).ok()?;
        if fresh && Arc::strong_count(&feed) == 1 {
            // Nobody plays it: it waits its turn behind what is played.
            feed.control.background.store(true, Ordering::Release);
            feed.control.wake();
        }
        Some(Stocked { _feed: feed })
    }

    /// Whether [`StreamTrack::stock`] has anything to fetch: `None` if
    /// not, now or later (it is in the cache, or there is no file to
    /// fetch); `Some(false)` if not as things are (the network is paid
    /// for by the byte, its budget is spent, or the limit is below the
    /// file); `Some(true)` if so.
    pub fn stockable(&self) -> Option<bool> {
        let shared = &self.shared;
        let file = (0..shared.spec.variants.len()).find(|&i| {
            let v = &shared.spec.variants[i];
            v.cache_key.is_some() && matches!(v.delivery, Delivery::File(_))
        })?;
        if (0..=file).any(|i| shared.cached(i)) {
            return None;
        }
        Some(!shared.net.metered() && !shared.net.over_budget() && shared.allowed(file))
    }

    /// Whether nothing that is being played still wants the link.
    pub fn link_is_free(&self) -> bool {
        self.shared.net.link_free()
    }

    /// The track for [`crate::analyzer::Analyzer`] before it is all
    /// here: its first and last minute are analysed, and fetched for
    /// that if they are not here. So the join into a track that is
    /// still coming in can be planned as well as any other. The cost is
    /// its last minute, fetched sooner than it would have been; ask
    /// when [`StreamTrack::link_is_free`]. `None` when there is no need
    /// (it is in the cache: see [`StreamTrack::analysis`]) or no way:
    /// the track is short, no quality that is allowed is a file, or the
    /// network's budget is spent.
    pub fn ends_analysis(&self, id: u64) -> Option<crate::analyzer::AnalysisJob> {
        use crate::decode::{ends_tail_from, Ends, ENDS_LEAST_SECS};
        let shared = self.shared.clone();
        if shared.spec.seconds.is_none_or(|seconds| seconds < ENDS_LEAST_SECS) || shared.net.over_budget() {
            return None;
        }
        let variant = (0..shared.spec.variants.len()).find(|&i| {
            let v = &shared.spec.variants[i];
            shared.allowed(i) && v.cache_key.is_some() && matches!(v.delivery, Delivery::File(_))
        })?;
        if (0..=variant).any(|i| shared.cached(i)) {
            return None;
        }
        let key = shared.spec.variants[variant].cache_key.clone();
        let ends: crate::analyzer::EndsOpener = Arc::new(move |rate| {
            let v = &shared.spec.variants[variant];
            let Delivery::File(request) = &v.delivery else {
                return Err(Error::new(ErrorKind::Other, "not a file"));
            };
            // The fetch that plays it, if there is one: what is read
            // here is then there for that too.
            let feed = shared.file_feed(variant, request)?;
            // Kept until the track is opened, as a prefetch is: let go
            // when the ends have been read, it would be fetched over
            // again to be played.
            shared.warm.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(|| feed.clone());
            let open = |feed: &Arc<Feed>| -> Result<FileSource, Error> {
                Ok(FileSource::new(TrackDecoder::open(Box::new(feed.reader()), v.extension.as_deref())?, rate)?)
            };
            let head = open(&feed)?;
            let frames = head
                .frames()
                .ok_or_else(|| Error::new(ErrorKind::Other, "the file does not say how long it is"))?;
            let tail_from = ends_tail_from(frames, rate);
            let mut tail = open(&feed)?;
            if !tail.seek(tail_from) {
                return Err(Error::new(ErrorKind::Io, "could not get to the end of the track"));
            }
            Ok(Ends { head: Box::new(Held(head, feed.clone())), tail: Box::new(Held(tail, feed)), tail_from })
        });
        let open: Opener = Arc::new(|_| Err(Error::new(ErrorKind::Other, "only its ends are analysed")));
        Some(crate::analyzer::AnalysisJob { id, open, key, ends: Some(ends) })
    }

    /// The track for [`crate::analyzer::Analyzer`] before it is wanted
    /// for playing, as `id`, by whichever way suits what it would be
    /// played in now. A long file: its two ends
    /// ([`StreamTrack::ends_analysis`]). A short file, or a quality the
    /// server makes on request: all of it, fetched now by the fetch
    /// that will also play it, so nothing is fetched twice and the
    /// track starts from what is already here. Ask when
    /// [`StreamTrack::link_is_free`]. `None` when there is no need (it
    /// is in the cache) or the network's budget is spent.
    pub fn ahead_analysis(&self, id: u64) -> Option<crate::analyzer::AnalysisJob> {
        let shared = self.shared.clone();
        if shared.net.over_budget() || (0..shared.spec.variants.len()).any(|i| shared.allowed(i) && shared.cached(i)) {
            return None;
        }
        let &variant = shared.order(shared.speed(), &HashSet::new(), None).first()?;
        let v = &shared.spec.variants[variant];
        let key = v.cache_key.clone();
        let open: Opener = match &v.delivery {
            Delivery::File(_) => {
                if let Some(job) = self.ends_analysis(id) {
                    return Some(job);
                }
                Arc::new(move |rate| {
                    let v = &shared.spec.variants[variant];
                    let Delivery::File(request) = &v.delivery else {
                        return Err(Error::new(ErrorKind::Other, "not a file"));
                    };
                    let feed = shared.file_feed(variant, request)?;
                    shared.warm.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(|| feed.clone());
                    let source = FileSource::new(TrackDecoder::open(Box::new(feed.reader()), v.extension.as_deref())?, rate)?;
                    Ok(Box::new(Held(source, feed)) as Box<dyn PcmSource>)
                })
            }
            Delivery::Made(_) => {
                // Kept only if it has a name in the cache: without one
                // it could not be handed on to whoever plays it later.
                key.as_ref()?;
                Arc::new(move |rate| {
                    let v = &shared.spec.variants[variant];
                    let feed = shared.made_feed(variant, true)?;
                    let source = FileSource::new(TrackDecoder::open(Box::new(feed.reader()), v.extension.as_deref())?, rate)?;
                    Ok(Box::new(Held(source, feed)) as Box<dyn PcmSource>)
                })
            }
        };
        Some(crate::analyzer::AnalysisJob { id, open, key, ends: None })
    }

    /// The track for [`crate::analyzer::Analyzer`], as `id`: read from
    /// the cache, in the best quality that is whole there. `None` while
    /// none is; [`StreamEvent::Kept`] says when one has come. Analysing
    /// never fetches anything.
    pub fn analysis(&self, id: u64) -> Option<crate::analyzer::AnalysisJob> {
        let shared = self.shared.clone();
        let variant = (0..shared.spec.variants.len()).find(|&i| shared.cached(i))?;
        let key = shared.spec.variants[variant].cache_key.clone()?;
        let stored = key.clone();
        let open: Opener = Arc::new(move |rate| {
            let v = &shared.spec.variants[variant];
            let entry = shared.cache.open(&key).ok_or_else(|| Error::new(ErrorKind::Io, "no longer in the cache"))?;
            let source = FileSource::new(TrackDecoder::open(Box::new(entry), v.extension.as_deref())?, rate)?;
            Ok(Box::new(source) as Box<dyn PcmSource>)
        });
        Some(crate::analyzer::AnalysisJob { id, open, key: Some(stored), ends: None })
    }

    /// How many times the track has moved to another quality, and how
    /// many times playing has had to wait for the network.
    pub fn counts(&self) -> (u64, u64) {
        (self.shared.counts.moves.load(Ordering::Relaxed), self.shared.counts.waits.load(Ordering::Relaxed))
    }
}

/// A source, and the fetch it reads from kept going.
struct Held(FileSource, #[allow(dead_code)] Arc<Feed>);

impl PcmSource for Held {
    fn read(&mut self, out: &mut [f32]) -> usize {
        self.0.read(out)
    }

    fn seek(&mut self, frame: u64) -> bool {
        self.0.seek(frame)
    }

    fn trouble(&self) -> Trouble {
        self.0.trouble()
    }
}

/// A track being fetched for later: see [`StreamTrack::stock`].
pub struct Stocked {
    _feed: Arc<Feed>,
}

/// What a leg's reader and the source that plays it tell each other.
#[derive(Default)]
struct Eye {
    /// Where the decoder's last read ended.
    at: AtomicU64,
    /// Bytes that are not there are not to be waited for.
    leave: AtomicBool,
    /// A read was ended because waiting for it was not worth it.
    left: AtomicBool,
}

/// What a leg that was left says stopped it.
const LEFT: &str = "the link is too slow for this quality";

/// Whether a read that waits should stop waiting, given how long it has.
type Gate = Arc<dyn Fn(Duration) -> bool + Send + Sync>;

/// A fetched track's bytes for a decoder, with waits that can be ended.
struct Watched {
    inner: GrowingBytes,
    feed: Arc<Feed>,
    eye: Arc<Eye>,
    gate: Gate,
    patience: Duration,
}

impl ByteSource for Watched {
    fn len(&self) -> Option<u64> {
        self.inner.len()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let started = Instant::now();
        let mut quiet_since = started;
        let mut seen = self.feed.control.bytes.load(Ordering::Relaxed);
        let leave = |inner: &GrowingBytes, kind, why: &str| {
            inner.leave();
            if kind == io::ErrorKind::WouldBlock {
                self.eye.left.store(true, Ordering::Release);
            }
            Err(io::Error::new(kind, Error::new(ErrorKind::Io, why)))
        };
        loop {
            if self.eye.leave.load(Ordering::Acquire) && self.inner.ready(offset) == 0 {
                return leave(&self.inner, io::ErrorKind::WouldBlock, LEFT);
            }
            // Without a connection there is nothing to look after meanwhile.
            let look_again = Duration::from_millis(if self.feed.online() { 200 } else { 1000 });
            if self.inner.wait(offset, look_again) {
                break;
            }
            let bytes = self.feed.control.bytes.load(Ordering::Relaxed);
            if bytes != seen {
                seen = bytes;
                quiet_since = Instant::now();
            }
            if !self.feed.online() {
                // No connection: nothing is given up on, and no other
                // quality would come any sooner.
                quiet_since = Instant::now();
                continue;
            }
            if quiet_since.elapsed() >= self.patience {
                let why = format!("no data for {:.0} s", quiet_since.elapsed().as_secs_f32());
                return leave(&self.inner, io::ErrorKind::TimedOut, &why);
            }
            if (self.gate)(started.elapsed()) {
                return leave(&self.inner, io::ErrorKind::WouldBlock, LEFT);
            }
        }
        let n = self.inner.read_at(offset, buf)?;
        self.eye.at.store(offset + n as u64, Ordering::Release);
        self.feed.touch();
        Ok(n)
    }

    fn ready(&self, offset: u64) -> u64 {
        self.inner.ready(offset)
    }
}

/// One quality of the track, open and being read.
struct Leg {
    variant: usize,
    source: FileSource,
    /// The frame of the track that this leg's first frame is. Not
    /// always exact: see `StreamSource::join`.
    origin: i64,
    /// Frames read from it.
    local: u64,
    /// The fetch; none when it is read from the cache.
    feed: Option<Arc<Feed>>,
    /// Made on request: it can be moved about in only once all of it
    /// is here.
    made: bool,
    eye: Arc<Eye>,
    bytes_per_second: f64,
    /// Its first audio, read when it was opened.
    head: Vec<f32>,
    head_taken: usize,
}

impl Leg {
    /// The frame of the track the next read gives.
    fn at(&self) -> i64 {
        self.origin + self.local as i64
    }

    /// Whether everything from where it is read to its end is here.
    fn whole(&self) -> bool {
        let Some(feed) = &self.feed else { return true };
        if feed.filler.is_whole() {
            return true;
        }
        let at = self.eye.at.load(Ordering::Acquire);
        feed.filler.len().is_some_and(|len| at + feed.filler.ready(at) >= len)
    }

    /// Seconds of audio fetched past where it is read.
    fn ahead(&self) -> f64 {
        let Some(feed) = &self.feed else { return f64::INFINITY };
        if self.whole() {
            return f64::INFINITY;
        }
        feed.filler.ready(self.eye.at.load(Ordering::Acquire)) as f64 / self.bytes_per_second
    }

    fn read(&mut self, out: &mut [f32]) -> usize {
        let from_head = (self.head.len() - self.head_taken).min(out.len());
        out[..from_head].copy_from_slice(&self.head[self.head_taken..self.head_taken + from_head]);
        self.head_taken += from_head;
        let mut n = from_head / CHANNELS;
        if from_head < out.len() {
            n += self.source.read(&mut out[from_head..]);
        }
        self.local += n as u64;
        n
    }

    /// Puts back audio that was read from it, to be read again.
    fn unread(&mut self, mut audio: Vec<f32>) {
        self.local -= (audio.len() / CHANNELS) as u64;
        audio.extend_from_slice(&self.head[self.head_taken..]);
        self.head = audio;
        self.head_taken = 0;
    }

    /// Reads its first audio and keeps it: so that the fetch is sent to
    /// where this leg starts, the wait for that is had here and not
    /// when it is played, and what is fetched ahead is counted from the
    /// right place.
    fn primed(mut self) -> Self {
        self.head = vec![0.0; 1024 * CHANNELS];
        let n = self.source.read(&mut self.head);
        self.head.truncate(n * CHANNELS);
        self
    }

    /// Reads on to `frame` of the track, letting the audio go.
    fn skip_to(&mut self, frame: i64) {
        let mut buf = [0.0f32; 4096];
        while self.at() < frame {
            let want = ((frame - self.at()) as usize).min(buf.len() / CHANNELS);
            if self.read(&mut buf[..want * CHANNELS]) == 0 {
                break;
            }
        }
    }
}

/// Why a leg stopped, or could not be opened: what the decoder says is
/// only that reading failed.
fn stopped(eye: &Eye, feed: Option<&Arc<Feed>>, said: Option<Error>) -> Option<Error> {
    if eye.left.load(Ordering::Acquire) {
        return Some(Error::new(ErrorKind::Io, LEFT));
    }
    feed.and_then(|feed| feed.filler.failure()).or(said)
}

/// Opens `variant` from `start` (a frame of the track at `rate`) on.
fn prepare(shared: &Arc<Shared>, variant: usize, start: u64, rate: u32, eye: Arc<Eye>, gate: Gate) -> Result<Leg, Error> {
    let fed = Mutex::new(None);
    prepare_inner(shared, variant, start, rate, eye.clone(), gate, &fed).map_err(|said| {
        let feed = fed.lock().unwrap_or_else(|p| p.into_inner()).take();
        stopped(&eye, feed.as_ref(), None).unwrap_or(said)
    })
}

#[allow(clippy::too_many_arguments)]
fn prepare_inner(
    shared: &Arc<Shared>,
    variant: usize,
    start: u64,
    rate: u32,
    eye: Arc<Eye>,
    gate: Gate,
    fed: &Mutex<Option<Arc<Feed>>>,
) -> Result<Leg, Error> {
    let v = &shared.spec.variants[variant];
    let extension = v.extension.as_deref();
    let nominal = f64::from(v.bits_per_second.max(8000)) / 8.0;
    if let Some(entry) = v.cache_key.as_deref().and_then(|key| shared.cache.open(key)) {
        let mut source = FileSource::new(TrackDecoder::open(Box::new(entry), extension)?, rate)?;
        if start > 0 && !source.seek(start) {
            return Err(Error::new(ErrorKind::CannotSeek, "the cached track cannot be moved about in"));
        }
        return Ok(Leg {
            variant,
            source,
            origin: 0,
            local: start,
            feed: None,
            made: false,
            eye,
            bytes_per_second: nominal,
            head: Vec::new(),
            head_taken: 0,
        });
    }
    let watched = |feed: &Arc<Feed>| {
        Box::new(Watched {
            inner: feed.reader(),
            feed: feed.clone(),
            eye: eye.clone(),
            gate: gate.clone(),
            patience: shared.options.patience,
        })
    };
    match &v.delivery {
        Delivery::File(request) => {
            let feed = shared.file_feed(variant, request)?;
            *fed.lock().unwrap_or_else(|p| p.into_inner()) = Some(feed.clone());
            feed.control.hold.store(false, Ordering::Release);
            // It is wanted for playing now, whatever it was started for.
            feed.control.background.store(false, Ordering::Release);
            feed.control.wake();
            let mut source = FileSource::new(TrackDecoder::open(watched(&feed), extension)?, rate)?;
            if start > 0 && !source.seek(start) {
                return Err(Error::new(ErrorKind::Io, "could not get to that part of the track"));
            }
            let measured = feed
                .filler
                .len()
                .zip(shared.spec.seconds.filter(|&s| s > 1.0))
                .map(|(len, seconds)| len as f64 / seconds);
            if let Some(ahead) = shared.options.ahead {
                let limit = (ahead * measured.unwrap_or(nominal)) as u64;
                feed.control.ahead_limit.store(limit.max(64 * 1024), Ordering::Relaxed);
            }
            let bytes_per_second = measured.unwrap_or(nominal);
            feed.control.rate.store(bytes_per_second as u64, Ordering::Relaxed);
            // Twenty seconds of it are fetched whatever else is going on.
            feed.control.urgent.store(((20.0 * bytes_per_second) as u64).max(256 * 1024), Ordering::Relaxed);
            let (made, head) = (false, Vec::new());
            let feed = Some(feed);
            Ok(Leg { variant, source, origin: 0, local: start, feed, made, eye, bytes_per_second, head, head_taken: 0 }
                .primed())
        }
        Delivery::Made(make) => {
            let keep = start == 0 && v.cache_key.is_some();
            let feed = if keep {
                // What was asked for ahead of time, or is being played
                // from its start elsewhere, if it is this.
                let feed = shared.made_feed(variant, false)?;
                shared.warm_made.lock().unwrap_or_else(|p| p.into_inner()).take();
                feed
            } else {
                Arc::new(Feed::timed(&shared.net, &shared.cache, &scratch_key(), false, make(start as f64 / f64::from(rate)))?)
            };
            *fed.lock().unwrap_or_else(|p| p.into_inner()) = Some(feed.clone());
            let source = FileSource::new(TrackDecoder::open(watched(&feed), extension)?, rate)?;
            Ok(Leg {
                variant,
                source,
                origin: start as i64,
                local: 0,
                feed: Some(feed),
                made: true,
                eye,
                bytes_per_second: nominal,
                head: Vec::new(),
                head_taken: 0,
            }
            .primed())
        }
    }
}

/// A move to another quality, being prepared.
struct Pending {
    variant: usize,
    /// The frame of the track from which it may be played.
    from: u64,
    why: Why,
    /// Whether `from` is the moment chosen for the move: see
    /// `StreamSource::place`.
    placed: bool,
    result: Receiver<Result<Leg, Error>>,
    leg: Option<Leg>,
    eye: Arc<Eye>,
    began: Instant,
}

/// A track playing from the network. See the module.
pub struct StreamSource {
    shared: Arc<Shared>,
    rate: u32,
    leg: Leg,
    /// The frame of the track the next read gives.
    pos: u64,
    pending: Option<Pending>,
    /// Shared with the gate of the leg that plays.
    pending_ready: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    /// Audio a join took from the new leg ahead of its being read.
    carry: Vec<f32>,
    carried: usize,
    /// Frames still to fade in over, after a jump.
    fade_in: usize,
    thought: Instant,
    up_after: Instant,
    up_wait: Duration,
    /// Variants that have failed for good.
    bad: HashSet<usize>,
    gaps: u64,
    ended: Option<Error>,
    over: bool,
}

impl StreamSource {
    fn open(shared: Arc<Shared>, rate: u32) -> Result<Self, Error> {
        // What a prefetch started is taken up by the first fetch below.
        let warm = shared.warm.lock().unwrap_or_else(|p| p.into_inner()).take();
        let pending_ready = Arc::new(Mutex::new(None));
        let mut bad = HashSet::new();
        let mut last = Error::new(ErrorKind::Other, "nothing to play the track from");
        let mut below = None;
        for _ in 0..shared.spec.variants.len() * 2 {
            let Some(&variant) = shared.order(shared.speed(), &bad, below).first() else { break };
            let eye = Arc::new(Eye::default());
            let gate = gate(&shared, variant, eye.clone(), pending_ready.clone());
            match prepare(&shared, variant, 0, rate, eye, gate) {
                Ok(leg) => {
                    drop(warm);
                    let now = Instant::now();
                    let up_wait = shared.options.up_again;
                    shared.tell(StreamEvent::Playing {
                        variant,
                        name: shared.spec.variants[variant].name.clone(),
                        seconds: 0.0,
                        why: Why::Start,
                        cached: leg.feed.is_none(),
                    });
                    return Ok(Self {
                        shared,
                        rate,
                        leg,
                        pos: 0,
                        pending: None,
                        pending_ready,
                        carry: Vec::new(),
                        carried: 0,
                        fade_in: 0,
                        thought: now,
                        up_after: now + up_wait,
                        up_wait,
                        bad,
                        gaps: 0,
                        ended: None,
                        over: false,
                    });
                }
                Err(error) => {
                    if left_for_slowness(&error) {
                        // Too slow for it: a lesser one, if there is one.
                        below = Some(variant);
                        if shared.order(shared.speed(), &bad, below).is_empty() {
                            below = None;
                            bad.insert(variant);
                        }
                    } else {
                        bad.insert(variant);
                    }
                    last = error;
                }
            }
        }
        Err(last)
    }

    fn seconds(&self, frame: u64) -> f64 {
        frame as f64 / f64::from(self.rate)
    }

    fn frames(&self, seconds: f64) -> u64 {
        (seconds.max(0.0) * f64::from(self.rate)).round() as u64
    }

    /// Seconds of the track left to play, as far as is known.
    fn left(&self) -> f64 {
        self.shared.spec.seconds.map_or(f64::INFINITY, |s| (s - self.seconds(self.pos)).max(0.0))
    }

    fn drop_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.eye.leave.store(true, Ordering::Release);
            *self.pending_ready.lock().unwrap_or_else(|p| p.into_inner()) = None;
            // The leg that plays is to be fetched again.
            self.leg.eye.leave.store(false, Ordering::Release);
            if let Some(feed) = &self.leg.feed {
                feed.control.hold.store(false, Ordering::Release);
                feed.control.wake();
            }
        }
    }

    /// Starts preparing a move to `variant`, to be made at `from` or after.
    fn begin(&mut self, variant: usize, from: u64, why: Why) {
        // Whole milliseconds, and early enough to line the two up.
        let lead = self.frames(LEAD_IN);
        let start = from.saturating_sub(lead) / u64::from(self.rate / 1000).max(1) * u64::from(self.rate / 1000).max(1);
        let eye = Arc::new(Eye::default());
        let ready = Arc::new(AtomicBool::new(false));
        let gate = gate(&self.shared, variant, eye.clone(), self.pending_ready.clone());
        let (send, result) = mpsc::channel();
        let (shared, rate) = (self.shared.clone(), self.rate);
        let (for_thread, flag) = (eye.clone(), ready.clone());
        let spawned = thread::Builder::new().name("rustyamp-stream".into()).spawn(move || {
            let leg = prepare(&shared, variant, start, rate, for_thread, gate);
            flag.store(true, Ordering::Release);
            let _ = send.send(leg);
        });
        if spawned.is_err() {
            return;
        }
        // Set once the leg is open: a read of the old one that waits is
        // ended by it.
        *self.pending_ready.lock().unwrap_or_else(|p| p.into_inner()) = Some(ready);
        trace(|| {
            format!(
                "at {:.2} s, {:.1} s ahead, link {:?}/{:?}: preparing {} from {:.2} s (asked from {:.2}), {why:?}",
                self.seconds(self.pos),
                self.leg.ahead(),
                self.shared.speed().map(|s| s as u64 / 1000),
                self.shared.speed_now().map(|s| s as u64 / 1000),
                self.shared.spec.variants[variant].name,
                self.seconds(from),
                self.seconds(start),
            )
        });
        self.pending = Some(Pending { variant, from, why, placed: false, result, leg: None, eye, began: Instant::now() });
        if matches!(why, Why::Slow | Why::Limit) {
            // What the link has goes to the new one from here on; the
            // old plays out what it has.
            self.leg.eye.leave.store(true, Ordering::Release);
            if let Some(feed) = &self.leg.feed {
                feed.control.hold.store(true, Ordering::Release);
                feed.control.wake();
            }
        }
    }

    /// Looks at how the fetching goes, and what to do about it.
    fn think(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.thought) < Duration::from_millis(250) {
            return;
        }
        self.thought = now;
        let options = self.shared.options.clone();
        if let Some(pending) = self.pending.as_mut() {
            if pending.leg.is_none() {
                match pending.result.try_recv() {
                    Ok(Ok(leg)) => pending.leg = Some(leg),
                    Ok(Err(error)) => {
                        if !left_for_slowness(&error) && !matches!(error.kind, ErrorKind::Io) {
                            self.bad.insert(pending.variant);
                        }
                        let up = pending.why == Why::Room;
                        self.drop_pending();
                        if up {
                            self.put_off_moving_up();
                        }
                        return;
                    }
                    Err(TryRecvError::Disconnected) => self.drop_pending(),
                    Err(TryRecvError::Empty) => {}
                }
            }
        }
        let variants = &self.shared.spec.variants;
        let speed = self.shared.speed();
        let ahead = self.leg.ahead();
        let whole = self.leg.whole();
        let here = f64::from(variants[self.leg.variant].bits_per_second).max(self.leg.bytes_per_second * 8.0);
        if let Some(pending) = &self.pending {
            if pending.why == Why::Room {
                let too_long = pending.began.elapsed() > options.up_patience;
                let in_danger = !whole && ahead < 5.0;
                let slower = speed.is_some_and(|s| s < f64::from(variants[pending.variant].bits_per_second));
                if too_long || in_danger || slower || !self.shared.allowed(pending.variant) {
                    trace(|| format!("gave up moving up: long {too_long}, danger {in_danger}, slower {slower}"));
                    self.drop_pending();
                    self.put_off_moving_up();
                }
            }
            return;
        }
        // Down: the limit, or a fetch that will not keep up.
        let over_limit = !whole && !self.shared.allowed(self.leg.variant);
        // When what is fetched ahead runs out, at a link of `speed`;
        // never, if the rest of the track is here before that.
        let left = self.left();
        let runs_out_at = |speed: Option<f64>| match speed {
            Some(speed) if !whole && speed < here => {
                let gain = speed / here;
                let runs_out = ahead / (1.0 - gain);
                let all_here = (left - ahead) / gain.max(1e-9);
                if all_here <= runs_out {
                    f64::INFINITY
                } else {
                    runs_out
                }
            }
            _ => f64::INFINITY,
        };
        // By the steady figure, in good time. By what arrives this
        // moment, only when it is close: a link that has just fallen is
        // seen there seconds sooner, and so is one that only stumbled.
        let slow = runs_out_at(speed) < options.down_lead
            || runs_out_at(self.shared.speed_now()) < options.down_lead / 2.0;
        if over_limit || slow {
            let lesser = self.shared.order(self.shared.speed_now(), &self.bad, Some(self.leg.variant));
            if let Some(&variant) = lesser.first() {
                let from = self.pos + self.frames((ahead * 0.85 - 1.0).max(0.0));
                self.begin(variant, from, if over_limit { Why::Limit } else { Why::Slow });
            }
            return;
        }
        // Up: when what plays is safe and the link may carry better.
        let better: Vec<usize> =
            (0..self.leg.variant).filter(|i| !self.bad.contains(i) && self.shared.allowed(*i)).collect();
        let safe = whole || ahead >= options.down_lead + 8.0;
        if better.is_empty() || now < self.up_after || !safe || self.left() < options.up_proof * 2.0 {
            return;
        }
        let target = match speed {
            Some(speed) => {
                better.iter().copied().find(|&i| f64::from(variants[i].bits_per_second) * options.up_margin <= speed)
            }
            // Nothing is arriving to measure. The best is tried: it is
            // moved to only once enough of it has come to show it holds.
            None => better.first().copied(),
        };
        if let Some(variant) = target {
            let from = self.pos + self.frames(LEAD_IN + 1.0);
            self.begin(variant, from, Why::Room);
        }
    }

    fn put_off_moving_up(&mut self) {
        self.up_after = Instant::now() + self.up_wait;
        self.up_wait = (self.up_wait * 2).min(self.shared.options.up_again * 8);
    }

    /// Whether the move being prepared can be made now.
    fn can_join(&self) -> bool {
        let Some(pending) = &self.pending else { return false };
        let Some(leg) = &pending.leg else { return false };
        // How much of it is fetched past where the track now is: the
        // join reads that far into it, and must not wait.
        let behind = (self.pos as i64 - leg.at()).max(0) as f64 / f64::from(self.rate);
        let past = leg.ahead() - behind;
        match pending.why {
            Why::Room => past >= self.shared.options.up_proof.min(self.left()),
            _ => past >= REACH + 0.4,
        }
    }

    fn playing(&mut self, why: Why) {
        self.shared.counts.moves.fetch_add(1, Ordering::Relaxed);
        if why == Why::Room {
            self.up_wait = self.shared.options.up_again;
        }
        self.up_after = Instant::now() + self.up_wait;
        let variant = self.leg.variant;
        self.shared.tell(StreamEvent::Playing {
            variant,
            name: self.shared.spec.variants[variant].name.clone(),
            seconds: self.seconds(self.pos),
            why,
            cached: self.leg.feed.is_none(),
        });
    }

    /// Chooses when the move that is ready is made: at the quietest
    /// moment of what comes next, as far as both legs are fetched.
    fn place(&mut self) {
        let Some(pending) = self.pending.as_ref() else { return };
        let Some(new) = pending.leg.as_ref() else { return };
        let behind = (self.pos as i64 - new.at()).max(0) as f64 / f64::from(self.rate);
        let new_reaches = new.ahead() - behind - REACH - 0.5;
        // Moving up, what plays is safe. Moving down it is about to
        // run out, and is not waited on.
        let old_reaches = if pending.why == Why::Room { f64::INFINITY } else { self.leg.ahead() - 1.0 };
        let window = self.shared.options.quiet_window.min(new_reaches).min(old_reaches).min(self.left() - 1.0);
        let mut wait = 0;
        if window >= 0.25 {
            let mut audio = vec![0.0f32; self.frames(window) as usize * CHANNELS];
            let n = self.leg.read(&mut audio);
            audio.truncate(n * CHANNELS);
            wait = quietest(&audio, self.rate);
            self.leg.unread(audio);
        }
        trace(|| format!("the move is made in {:.2} s, of {window:.2} s looked at", wait as f64 / f64::from(self.rate)));
        if let Some(pending) = self.pending.as_mut() {
            pending.from = self.pos + wait as u64;
            pending.placed = true;
        }
    }

    /// Makes `leg` the one that plays, and gives back the old one.
    fn adopt(&mut self, leg: Leg) -> Leg {
        *self.pending_ready.lock().unwrap_or_else(|p| p.into_inner()) = None;
        std::mem::replace(&mut self.leg, leg)
    }

    /// Moves to the prepared leg where the old one is now, lining the
    /// two up by their audio and crossing from one to the other.
    fn join(&mut self) {
        let Some(pending) = self.pending.take() else { return };
        let Some(mut new) = pending.leg else { return };
        // No move is in preparation any more: reads of the new leg wait.
        *self.pending_ready.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let reach = self.frames(REACH) as i64;
        let pos = self.pos as i64;
        new.skip_to(pos - reach);
        let back = (pos - new.at()).clamp(0, reach) as usize;
        let mut old = vec![0.0f32; COMPARE * CHANNELS];
        let had = self.leg.read(&mut old);
        old.truncate(had * CHANNELS);
        let mut fresh = vec![0.0f32; (back + had + reach as usize) * CHANNELS];
        let got = new.read(&mut fresh);
        fresh.truncate(got * CHANNELS);
        let shift = if new.at() - (got as i64) > pos { 0 } else { line_up(&old, &fresh, back, reach as usize) };
        // `fresh[first..]` is the new leg's audio from `pos` on.
        let first = (back as isize + shift).max(0) as usize;
        trace(|| {
            format!(
                "join at {:.3} s: {had} frames of the old, {got} of the new from {} back, shift {shift}",
                self.seconds(self.pos),
                back
            )
        });
        let cross = (self.frames(CROSS) as usize).clamp(1, had.max(1));
        self.carry.clear();
        self.carried = 0;
        let frames = got.saturating_sub(first);
        self.carry.reserve(frames * CHANNELS);
        for i in 0..frames {
            let mix = (i as f32 + 0.5) / cross as f32;
            for c in 0..CHANNELS {
                let to = fresh[(first + i) * CHANNELS + c];
                let sample = if i < had && mix < 1.0 { old[i * CHANNELS + c] * (1.0 - mix) + to * mix } else { to };
                self.carry.push(sample);
            }
        }
        // What the new leg calls its place is brought into line with
        // the track's, as played so far.
        new.origin = pos + frames as i64 - new.local as i64;
        let old = self.adopt(new);
        self.gaps += old.source.trouble().gaps;
        self.playing(pending.why);
    }

    /// The leg that plays has stopped before the track's end: carries
    /// on from another, waiting for one if it has to. False when
    /// nothing can be had.
    fn recover(&mut self, mut error: Error, seeking: bool) -> bool {
        trace(|| format!("at {:.3} s the leg stopped: {}", self.seconds(self.pos), error.message));
        let waited = Instant::now();
        let mut told = false;
        let mut tries = 0;
        let mut below = left_for_slowness(&error).then_some(self.leg.variant);
        loop {
            let (leg, why) = if let Some(mut pending) = self.pending.take() {
                let leg = match pending.leg.take() {
                    Some(leg) => Ok(leg),
                    None => {
                        if !told {
                            told = true;
                            self.shared.counts.waits.fetch_add(1, Ordering::Relaxed);
                            self.shared.tell(StreamEvent::Waiting { seconds: self.seconds(self.pos) });
                        }
                        match pending.result.recv_timeout(self.shared.options.patience) {
                            Ok(leg) => leg,
                            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                                pending.eye.leave.store(true, Ordering::Release);
                                Err(Error::new(ErrorKind::Io, "no data from the server"))
                            }
                        }
                    }
                };
                *self.pending_ready.lock().unwrap_or_else(|p| p.into_inner()) = None;
                (leg.map_err(|e| (pending.variant, e)), pending.why)
            } else {
                let Some(&variant) = self.shared.order(self.shared.speed(), &self.bad, below).first() else {
                    if below.take().is_some() {
                        // Nothing lesser: the same again is all there is.
                        continue;
                    }
                    self.ended = Some(error);
                    return false;
                };
                if !told && !self.shared.cached(variant) {
                    told = true;
                    self.shared.counts.waits.fetch_add(1, Ordering::Relaxed);
                    self.shared.tell(StreamEvent::Waiting { seconds: self.seconds(self.pos) });
                }
                let eye = Arc::new(Eye::default());
                let gate = gate(&self.shared, variant, eye.clone(), self.pending_ready.clone());
                let why = match below {
                    _ if seeking => Why::Seek,
                    Some(_) => Why::Slow,
                    None => Why::Failed,
                };
                (prepare(&self.shared, variant, self.pos, self.rate, eye, gate).map_err(|e| (variant, e)), why)
            };
            match leg {
                Ok(mut leg) => {
                    leg.skip_to(self.pos as i64);
                    if leg.at() > self.pos as i64 {
                        // It starts later than the old one stopped.
                        self.pos = leg.at() as u64;
                    }
                    leg.origin = self.pos as i64 - leg.local as i64;
                    trace(|| format!("carrying on at {:.3} s in {}", self.seconds(self.pos), leg.variant));
                    self.fade_in = self.frames(CROSS) as usize;
                    let old = self.adopt(leg);
                    self.gaps += old.source.trouble().gaps;
                    self.playing(why);
                    return true;
                }
                Err((variant, e)) => {
                    tries += 1;
                    if left_for_slowness(&e) {
                        below = Some(variant);
                    } else if !matches!(e.kind, ErrorKind::Io) || tries >= 3 {
                        self.bad.insert(variant);
                    }
                    error = e;
                    if waited.elapsed() > self.shared.options.patience * 2 || tries > self.shared.spec.variants.len() * 3 {
                        self.ended = Some(error);
                        return false;
                    }
                }
            }
        }
    }
}

/// Whether a leg stopped because waiting for it was given up as not
/// worth it, and not because anything broke.
/// The frame at which `audio` is quietest: the start of the 40 ms with
/// the least in them, and of those within a decibel of that the first.
fn quietest(audio: &[f32], rate: u32) -> usize {
    const SPAN: usize = 4;
    let hop = (rate as usize / 100).max(1);
    let hops: Vec<f64> =
        audio.chunks_exact(hop * CHANNELS).map(|c| c.iter().map(|&x| f64::from(x) * f64::from(x)).sum()).collect();
    if hops.len() < SPAN {
        return 0;
    }
    let spans: Vec<f64> = hops.windows(SPAN).map(|w| w.iter().sum()).collect();
    let least = spans.iter().copied().fold(f64::INFINITY, f64::min);
    spans.iter().position(|&power| power <= least * 1.26 + 1e-9).unwrap_or(0) * hop
}

fn left_for_slowness(error: &Error) -> bool {
    error.message == LEFT
}

/// The gate for a leg of `variant`: a read that waits is ended when a
/// move to another quality is ready, or when the link is measured as
/// too slow for this one and there is a lesser.
fn gate(shared: &Arc<Shared>, variant: usize, eye: Arc<Eye>, ready: Arc<Mutex<Option<Arc<AtomicBool>>>>) -> Gate {
    let shared = Arc::downgrade(shared);
    Arc::new(move |waited| {
        if eye.leave.load(Ordering::Acquire) {
            return true;
        }
        if ready.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(|r| r.load(Ordering::Acquire)) {
            return true;
        }
        let Some(shared) = shared.upgrade() else { return true };
        let variants = &shared.spec.variants;
        let lesser = variants[variant + 1..].iter().any(|v| v.bits_per_second < variants[variant].bits_per_second);
        let slow = shared.speed().is_some_and(|s| s < f64::from(variants[variant].bits_per_second));
        lesser && slow && waited >= Duration::from_millis(300)
    })
}

/// Where in `fresh` the audio of `old` is: how many frames later than
/// `back`, where it should be. Both interleaved; looks `back` frames
/// before and `reach` after. 0 when there is nothing to tell by.
fn line_up(old: &[f32], fresh: &[f32], back: usize, reach: usize) -> isize {
    const STEP: usize = 4;
    let mono = |x: &[f32], step: usize| -> Vec<f32> {
        x.chunks_exact(CHANNELS * step).map(|c| c.iter().sum::<f32>() / (CHANNELS * step) as f32).collect()
    };
    let score = |a: &[f32], b: &[f32]| -> f64 {
        let n = a.len().min(b.len());
        let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
        for i in 0..n {
            ab += f64::from(a[i]) * f64::from(b[i]);
            aa += f64::from(a[i]) * f64::from(a[i]);
            bb += f64::from(b[i]) * f64::from(b[i]);
        }
        if aa < 1e-7 * n as f64 || bb < 1e-7 * n as f64 {
            0.0
        } else {
            ab / (aa * bb).sqrt()
        }
    };
    let frames = old.len() / CHANNELS;
    if frames < 1024 || fresh.len() / CHANNELS < back + frames {
        return 0;
    }
    // Roughly, on every fourth frame; then exactly, around the best.
    let (a, b) = (mono(old, STEP), mono(fresh, STEP));
    let centre = back / STEP;
    let mut best = (f64::MIN, 0isize);
    for shift in -((back / STEP) as isize)..=(reach / STEP) as isize {
        let at = (centre as isize + shift) as usize;
        if at + a.len() > b.len() {
            break;
        }
        // Where it should be wins a near tie: music repeats.
        let s = score(&a, &b[at..]) - 0.02 * shift.unsigned_abs() as f64 * STEP as f64 / reach.max(1) as f64;
        if s > best.0 {
            best = (s, shift * STEP as isize);
        }
    }
    if best.0 < 0.5 {
        return 0;
    }
    let (a, b) = (mono(old, 1), mono(fresh, 1));
    let mut exact = (f64::MIN, best.1);
    for shift in best.1 - STEP as isize..=best.1 + STEP as isize {
        let at = back as isize + shift;
        if at < 0 || at as usize + a.len() > b.len() {
            continue;
        }
        let s = score(&a, &b[at as usize..]) - 0.02 * shift.unsigned_abs() as f64 / reach.max(1) as f64;
        if s > exact.0 {
            exact = (s, shift);
        }
    }
    exact.1
}

impl PcmSource for StreamSource {
    fn format(&self) -> Option<SourceFormat> {
        self.leg.source.format()
    }

    fn read(&mut self, out: &mut [f32]) -> usize {
        let want = out.len() / CHANNELS;
        let mut done = 0;
        while done < want && !self.over {
            if self.carried < self.carry.len() {
                let n = (self.carry.len() - self.carried).min((want - done) * CHANNELS);
                out[done * CHANNELS..done * CHANNELS + n].copy_from_slice(&self.carry[self.carried..self.carried + n]);
                self.carried += n;
                done += n / CHANNELS;
                self.pos += (n / CHANNELS) as u64;
                continue;
            }
            self.think();
            let mut take = want - done;
            if self.can_join() {
                let from = self.pending.as_ref().map_or(0, |p| p.from);
                if self.pos >= from {
                    if self.pending.as_ref().is_some_and(|p| !p.placed) {
                        self.place();
                        continue;
                    }
                    self.join();
                    continue;
                }
                take = take.min((from - self.pos) as usize);
            }
            let n = self.leg.read(&mut out[done * CHANNELS..(done + take) * CHANNELS]);
            if self.fade_in > 0 && n > 0 {
                let whole = self.frames(CROSS) as f32;
                for i in 0..n.min(self.fade_in) {
                    let gain = 1.0 - (self.fade_in - i) as f32 / whole;
                    for c in 0..CHANNELS {
                        out[(done + i) * CHANNELS + c] *= gain;
                    }
                }
                self.fade_in -= n.min(self.fade_in);
            }
            done += n;
            self.pos += n as u64;
            if n == take {
                continue;
            }
            // The leg has stopped: at the track's end, or short of it.
            let said = self.leg.source.trouble().cut_short;
            match said.and_then(|said| stopped(&self.leg.eye, self.leg.feed.as_ref(), Some(said))) {
                None => self.over = true,
                Some(error) => {
                    if !self.recover(error, false) {
                        self.over = true;
                    }
                }
            }
        }
        done
    }

    fn seek(&mut self, frame: u64) -> bool {
        self.drop_pending();
        self.carry.clear();
        self.carried = 0;
        self.over = false;
        self.ended = None;
        let local = frame as i64 - self.leg.origin;
        // A leg made on request can only be moved about in once all of
        // it is here; before that, asking for a new one is quicker.
        let movable = !self.leg.made || self.leg.whole();
        self.leg.head.clear();
        self.leg.head_taken = 0;
        if movable && local >= 0 && self.leg.source.seek(local as u64) {
            self.leg.local = local as u64;
            self.pos = frame;
            return true;
        }
        self.pos = frame;
        let error = Error::new(ErrorKind::Io, "moving to another part of the track");
        if self.recover(error, true) {
            return true;
        }
        self.over = true;
        false
    }

    fn trouble(&self) -> Trouble {
        Trouble { gaps: self.gaps + self.leg.source.trouble().gaps, cut_short: self.ended.clone() }
    }
}

impl Drop for StreamSource {
    fn drop(&mut self) {
        if let Some(pending) = &self.pending {
            pending.eye.leave.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(frames: usize, seed: u32) -> Vec<f32> {
        // Low-passed noise: like music, it does not repeat.
        let mut state = seed;
        let mut y = 0.0f32;
        (0..frames)
            .flat_map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                y += 0.1 * ((state >> 8) as f32 / 8_388_608.0 - 1.0 - y);
                [y, y]
            })
            .collect()
    }

    #[test]
    fn the_quietest_moment_is_found_and_the_first_of_equals_taken() {
        let rate = 48_000;
        let mut audio = noise(rate as usize * 2, 3);
        // A dip at 0.3 s, and two silences of 80 ms at 0.7 s and 1.5 s.
        for (at, gain) in [(0.3, 0.3), (0.7, 0.0), (1.5, 0.0)] {
            let from = (at * f64::from(rate)) as usize;
            for sample in &mut audio[from * CHANNELS..(from + rate as usize * 80 / 1000) * CHANNELS] {
                *sample *= gain;
            }
        }
        let found = quietest(&audio, rate) as f64 / f64::from(rate);
        assert!((0.7..0.74).contains(&found), "{found}");
        // All alike: at once.
        assert_eq!(quietest(&vec![0.25; rate as usize * CHANNELS], rate), 0);
        assert_eq!(quietest(&[], rate), 0);
    }

    #[test]
    fn two_copies_of_the_same_audio_are_lined_up_to_the_frame() {
        let all = noise(30_000, 7);
        for shift in [-4000isize, -37, 0, 1, 250, 4800] {
            let back = 4800usize;
            let old = &all[10_000 * 2..(10_000 + COMPARE) * 2];
            // `fresh` starts `back + shift` frames before where `old` does.
            let start = (10_000 - back as isize - shift) as usize;
            let fresh: Vec<f32> = all[start * 2..].iter().map(|s| s * 0.7).collect();
            assert_eq!(line_up(old, &fresh, back, 4800), shift, "shifted by {shift}");
        }
        // Silence, and audio that has nothing to do with the other.
        let silence = vec![0.0f32; 40_000];
        assert_eq!(line_up(&silence[..COMPARE * 2], &silence, 4800, 4800), 0);
        let other = noise(30_000, 99);
        assert_eq!(line_up(&all[20_000..20_000 + COMPARE * 2], &other, 4800, 4800), 0);
    }
}
