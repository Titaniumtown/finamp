//! RustyAmp as a shared library, for applications not written in Rust.
//!
//! The interface is small on purpose. What happens often (reading the
//! position, setting the volume) is a plain call; everything else is a
//! command given as JSON, and what the engine has to say comes back as
//! JSON through a function the application registers. No call here
//! waits for audio or the network.
//!
//! ```text
//! handle = rustyamp_new(config)          or NULL: rustyamp_last_error()
//! rustyamp_set_listener(handle, fn)      events, each a string to free
//! rustyamp_command(handle, command)      0, or -1: rustyamp_last_error()
//! rustyamp_query(handle, question)       an answer to free, or NULL
//! rustyamp_position(handle, &position)   1 if something is playing
//! rustyamp_set_volume(handle, volume)
//! rustyamp_free(handle)
//! ```
//!
//! Configuration (every field may be left out):
//!
//! ```json
//! {"cache_dir": "/…", "cache_bytes": 2000000000, "output": "device",
//!  "user_agent": "…", "headers": {"X-Any": "…"},
//!  "trusted_certificates": ["-----BEGIN CERTIFICATE-----…"],
//!  "jellyfin": {"server": "https://…", "token": "…", "client": "…",
//!               "device": "…", "device_id": "…", "version": "…"},
//!  "ladder": [192000, 128000, 96000, 64000],
//!  "events": ["now_playing", "queue_ended"]}
//! ```
//!
//! `events` names those to be told of; without it, that is all of them.
//!
//! Commands: `{"op": "set_queue", "items": […], "index": 0,
//! "position_ms": 0}`, `{"op": "set_upcoming", "after": 7, "items": […]}`
//! (what comes after the track last reported as playing, by its `id`. An
//! item that is to come already keeps its own: by that the engine knows a
//! track again that it has begun with, and what was fetched of it),
//! `{"op": "cache", "bytes": 2000000000}` (how much of what was streamed is
//! kept, as `cache_bytes` of the configuration: without a number, a tenth
//! of the room on the disk, up to 2 GB, and less when it is nearly full;
//! what was used longest ago goes first),
//! `{"op": "precache", "items": […], "even_if_metered": false}` (fetch
//! these into the cache for later, behind everything being played; the
//! list replaces the one before), `{"op": "budget", "id": "cellular",
//! "bytes": 2000000000, "period": "2026-12"}` (how much may be fetched
//! over that network in the period named; another name starts the count
//! again; without `bytes` it is lifted. Spent, tracks come at no more
//! than 96 kbit/s there and nothing is fetched ahead; the event
//! `budget_spent` says when), `{"op": "pause"}`, `{"op": "resume"}`,
//! `{"op": "leveling", "mode": "off"|"track"|"album", "target_lufs":
//! -18, "preamp_db": 0, "prevent_clipping": true, "never_boost": false}` (an item may say
//! what is known of its loudness: `"level": {"gain_db": -3.1}` for a
//! gain to use as it is, or `{"track_gain_db", "album_gain_db",
//! "track_peak", "album_peak"}` as ReplayGain has them; heard at once),
//! `{"op": "equalizer", "enabled": true, "preamp_db": -3, "gains": [ten,
//! from 31 Hz to 16 kHz]}` and/or `"bands": [{"hz": 105, "gain_db": 4.5,
//! "q": 0.7, "kind": "peak"|"low_shelf"|"high_shelf"}]`,
//! `{"op": "level", "id": 7, "level": {…}}` (changes what an item said
//! of its loudness, also while it plays),
//! `{"op": "output", "device": "pipewire:…", "rate": 96000,
//! "period_ms": 100}` (which output to play through, at what rate, and
//! how much audio it takes at a time: more saves power, less makes a
//! change heard sooner; each left out means the system's own; playback
//! carries on; the configuration takes the same three),
//! `{"op": "power", "in_sight": false, "offload": true}` (whether the
//! listener has the application in sight: out of sight, the output takes
//! more audio at a time where it can, and goes back to less at the next
//! silent moment or pause where the change would be heard; and whether
//! finished audio may then be handed seconds ahead to hardware that plays
//! it by itself, on Android 16 where there is such hardware; pausing and
//! skipping stay immediate),
//! `{"op": "rate_matching", "mode": "off" | "start" | "track"}` (whether
//! the output is asked to run at the rate of what is played, so that
//! nothing converts it: where playback begins, or as well wherever one
//! track follows another without overlapping it; an item says its rate
//! with `"rate": 44100`; the configuration takes `"rate_matching"` too),
//! `{"op": "headroom", "db": -3}` (everything down by that, ahead of the
//! equalizer), `{"op": "sparkle", "on": true, "shimmer": 51, "room": 17,
//! "stage": 26, "depth": 68, "energy": 0}` (the enhancer: each knob 0 to
//! 127, those shown when left out), `{"op": "limiter", "on": true}`,
//! `{"op": "speed", "speed": 1.25}` (0.5 to 2, at the track's own pitch;
//! positions stay those of the track, and fades fall in the same places
//! in the music),
//! `{"op": "speech", "smart_speed": true, "voice_boost": true}` (pauses
//! cut short, and quiet voices lifted, in items that say `"speech":
//! true`; those are never faded),
//! `{"op": "pause_fades", "out_ms": 300, "in_ms": 200}` (how long a
//! pause takes to fade out and playing on to fade in),
//! `{"op": "fade", "to": 0, "ms": 30000}` (everything to silence, or
//! back with 1, while playback goes on: for going to sleep),
//! `{"op": "albums", "on": true}` (the application's whole queue is
//! albums in order, which play without fades; false that it is not),
//! `{"op": "seek", "position_ms":
//! 0}`, `{"op": "next"}`, `{"op": "stop"}`, `{"op": "ceiling", "bits":
//! 128000}` (or null), `{"op": "network", "id": "wifi:home", "online":
//! true, "metered": false, "bits": null}` (what the device is connected
//! through: say so whenever it changes; without a connection fetches
//! wait at no cost, and each network's speed is remembered under its id),
//! `{"op": "fades", "mode": "sweet"|"crossfade"|"off",
//! "max_fade_secs": 8, "crossfade_secs": 4}`, `{"op": "configure", …}`
//! with the fields of the configuration that have to do with the server.
//! If only the `server` of `jellyfin` is another, it is taken to be the
//! same server at another address, and all that is being fetched carries
//! on there.
//!
//! Questions: `{"q": "signal"}` gives what is done to the audio between
//! the track heard and the output, or `{}` when nothing plays:
//! `{"id", "source": {"codec", "rate", "channels", "bits", "lossless"},
//! "stream": {"name", "cached"}, "engine_rate", "converted",
//! "mixed_down", "speed", "smart_speed", "voice_boost", "gain_db",
//! "gain_from", "headroom_db", "equalizer": {"bands", "preamp_db"}, "sparkle",
//! "limiter", "limited_db", "join": {"kind", "seconds"}, "volume",
//! "untouched", "output": {…}, "plays"}` (`untouched`: no sample is
//! changed before the output has it; `plays`, on Android: "offload",
//! "power_saving", "normal" or "low_latency", as the system said); `{"q": "stats"}` gives counts of how often the engine has
//! woken and the output has taken audio (`engine_wakes`,
//! `output_pulls`), `underrun_frames` and the output's `latency_ms`;
//! `{"q": "output"}` gives the `current`, `chosen` and
//! `engine_rate` of the next, at once; `{"q": "outputs"}`, which looks
//! for what there is and so takes a moment, gives `{"outputs": [{"id", "name",
//! "system": "PipeWire", "kind": "headphones", "connection":
//! "bluetooth", "default", "rate", "lowest_rate", "highest_rate",
//! "exclusive"}], "current": {…}, "chosen": {…}, "engine_rate": 48000}`
//! (`current` has a `through` as well when it follows the system's
//! choice and the system says which output that is; the event
//! `output_moved` says when to ask again);
//! `{"q": "here", "items": […]}` gives `{"here": [true, false]}`:
//! whether each of them can be played without a connection: a file that is there, or a track
//! that is all in the cache in some quality;
//! `{"q": "usage"}` gives `{"networks": [{"id": "wifi:home",
//! "bytes": 123, "bits_per_second": 4.1e6}], "link_bits_per_second":
//! 4.1e6, "cache_bytes": 456}`.
//!
//! A queue may be handed over in full, or some fifty tracks at a time and
//! more when it runs low: the next three are analysed, the next six are
//! fetched on a network that is not paid for by the byte, and the rest cost
//! nothing until their turn comes. The application need not be awake for it.
//!
//! What the application itself has to do with the server can go through
//! this library too, whether anything plays or not: see the functions that
//! begin with `rustyamp_link_`, in `link.rs`.
//!
//! An item is `{"id": 7, "path": "/a/file.flac"}`, or `{"id": 7,
//! "jellyfin": {"id": "…", "seconds": 201.3, "bits_per_second": 900000,
//! "container": "flac", "revision": "…"}}`, or `{"id": 7, "url": "…",
//! "headers": {…}, "seconds": 201.3, "extension": "flac", "cache_key":
//! "…"}`. With `"kept_only": true` a streamed item that is in the cache
//! is played from there and nothing is fetched for it, however good the
//! connection. The id comes back in events and must not be used twice in a
//! queue.
//!
//! Events: `{"event": "now_playing"|"started"|"ended", "id": 7}`,
//! `{"event": "error", "id": 7, "kind": "not_found", "message": "…"}`,
//! `{"event": "buffering", "waiting": true}`, `{"event": "queue_ended"}`,
//! `{"event": "quality", "id": 7, "name": "opus 128", "why": "slow",
//! "seconds": 31.2, "cached": false}`, `{"event": "kept", "id": 7}` (a
//! streamed track is all in the cache), `{"event": "analysed", "id": 7}`
//! (the track has been analysed, so its joins can be planned),
//! `{"event": "join_planned", "overlap": 5.9}` (how many seconds the
//! next track will overlap the playing one; said again when analysis or
//! the settings change the plan), `{"event": "output_lost"}`,
//! `{"event": "output_restored"}`.
//!
//! Tracks handed over are analysed in the background for the joins
//! between them: files at once, streamed tracks when they are all in the
//! cache. Nothing is fetched for the sake of analysis.
//!
//! Events are sent from the engine's threads as things happen, so those
//! of a queue that `set_queue` has just replaced can still arrive after
//! it. Giving every item a new id tells them apart.

use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use rustyamp::analyzer::{AnalysisJob, Analyzer, AnalyzerEvent, Urgency};
use rustyamp::dsp::{Band, BandKind, EqSettings, GRAPHIC_FREQS, GRAPHIC_Q};
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::leveling::{LevelFacts, LevelMode, Leveling};
use rustyamp::speech::{SpeechControl, Spoken};
use rustyamp::speed::{Place, SpeedControl, Speeded};
use rustyamp::net::jellyfin::{Jellyfin, JellyfinTrack, LADDER};
use rustyamp::net::stream::{Delivery, Stocked, StreamEvent, StreamOptions, StreamSpec, StreamTrack, Variant, Why};
use rustyamp::net::{Budget, Net, NetOptions, Network, Request};
use rustyamp::output::{NullOutput, Output};
use rustyamp::sparkle::SparkleSettings;
use rustyamp::player::{Opener, Player, PlayerEvent, PlayerOptions, PowerUse, QueueItem, RateMatching};
use rustyamp::store::{Keep, Namespace, Store};
use serde_json::{json, Value};

/// Given each event as a string made by this library: hand it back to
/// [`rustyamp_free_string`] when read. Called from a thread of the
/// engine's, so it must be safe to call from any thread.
pub type Listener = extern "C" fn(*mut c_char);

/// Where playback is. `id` is the item's.
#[repr(C)]
pub struct RaPosition {
    pub id: u64,
    pub position_us: i64,
    pub paused: i32,
}

mod link;

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::default());
}

fn fail(message: impl std::fmt::Display) {
    let text = message.to_string().replace('\0', " ");
    LAST_ERROR.with(|slot| *slot.borrow_mut() = CString::new(text).unwrap_or_default());
}

/// The listener, kept as a number so that every thread can read it
/// without a lock: 0 is none.
#[derive(Default)]
struct Ears {
    listener: AtomicUsize,
    /// The events the application asked for, if not for all: every other
    /// one would wake it for nothing.
    wanted: Option<Vec<String>>,
}

impl Ears {
    fn tell(&self, event: Value) {
        let address = self.listener.load(Ordering::Acquire);
        let wanted = |name: &str| self.wanted.as_ref().is_none_or(|wanted| wanted.iter().any(|w| w == name));
        if address == 0 || !event["event"].as_str().is_some_and(wanted) {
            return;
        }
        // SAFETY: the number was a `Listener` when it was stored.
        let listener: Listener = unsafe { std::mem::transmute::<usize, Listener>(address) };
        if let Ok(text) = CString::new(event.to_string()) {
            listener(text.into_raw());
        }
    }
}

struct Server {
    net: Net,
    jellyfin: Option<Jellyfin>,
    ladder: Vec<u32>,
    /// Downloads go over the same.
    _fetching: link::Fetching,
}

/// What analyses the tracks handed over, for the joins between them.
struct Study {
    analyzer: Mutex<Analyzer>,
    /// The streamed tracks in the queue, by id: one is analysed when it
    /// is all in the cache, which may be some time after it is handed
    /// over.
    streams: Mutex<HashMap<u64, StreamTrack>>,
    better: Mutex<Better>,
    /// The track that plays next, if it is a streamed one, and whether
    /// its ends have been asked for: see `Study::look_ahead`.
    next_up: Mutex<(Option<u64>, bool)>,
    line_up: Mutex<LineUp>,
}

/// The queue as it was handed over, for doing at each track's turn what is
/// too early to do for all of a long queue.
#[derive(Default)]
struct LineUp {
    /// The track heard.
    now: Option<u64>,
    /// Those after it, in order.
    upcoming: std::collections::VecDeque<u64>,
    /// Files that have not been given to the analyzer yet, and how each is
    /// opened. They are not looked at before their turn comes.
    files: HashMap<u64, (String, Opener)>,
    /// Those that have been looked at.
    looked_at: std::collections::HashSet<u64>,
    /// Being fetched into the cache ahead of time.
    stocked: HashMap<u64, Stocked>,
}

/// How many tracks to come are analysed.
const STUDY_AHEAD: usize = 3;
/// Of those to come, the player itself fetches the first; these are
/// fetched into the cache as well, where the network is not paid for by
/// the byte.
const STOCK_AHEAD: std::ops::Range<usize> = 2..6;

/// Drops all but the newest of what is kept by track.
fn keep_newest<T>(map: &mut HashMap<u64, T>) {
    if map.len() > 256 {
        let mut ids: Vec<u64> = map.keys().copied().collect();
        ids.sort_unstable();
        let from = ids[ids.len() - 128];
        map.retain(|id, _| *id >= from);
    }
}

/// Tracks that were played in less than the file itself, which is
/// fetched when there is a chance to: the next time they are the real
/// thing, and fade as well as the rest.
#[derive(Default)]
struct Better {
    wanted: std::collections::VecDeque<(u64, StreamTrack)>,
    /// The one being fetched.
    active: Option<(u64, Stocked)>,
}

impl Study {
    /// Has the track that plays next analysed from its two ends, if it
    /// is not all here and what plays now no longer wants the link: so
    /// that the join into it is planned though it is still coming in.
    fn look_ahead(&self) {
        let Ok(mut next) = self.next_up.try_lock() else { return };
        let (Some(id), false) = *next else { return };
        let track = self.streams.lock().ok().and_then(|streams| streams.get(&id).cloned());
        let Some(track) = track else { return };
        if !track.link_is_free() {
            return;
        }
        next.1 = true;
        if let Some(job) = track.ahead_analysis(id) {
            self.submit(job);
        }
    }

    /// What plays from here on: `now` if it is a new queue.
    fn line_up(&self, now: Option<u64>, upcoming: impl Iterator<Item = u64>) {
        if let Ok(mut line_up) = self.line_up.lock() {
            line_up.now = now.or(line_up.now);
            line_up.upcoming = upcoming.collect();
            let LineUp { now, upcoming, files, looked_at, .. } = &mut *line_up;
            let there: std::collections::HashSet<u64> = upcoming.iter().copied().chain(*now).collect();
            files.retain(|id, _| there.contains(id));
            looked_at.retain(|id| there.contains(id));
            if let Ok(mut streams) = self.streams.lock() {
                // Besides these, enough to cover what may still be playing.
                if streams.len() > 256 {
                    let newest = streams.keys().copied().max().unwrap_or(0);
                    streams.retain(|id, _| id + 128 > newest || there.contains(id));
                }
            }
        }
        self.look_after_line_up();
    }

    /// `id` is heard now.
    fn now_is(&self, id: u64) {
        if let Ok(mut line_up) = self.line_up.lock() {
            line_up.now = Some(id);
            if let Some(at) = line_up.upcoming.iter().position(|next| *next == id) {
                line_up.upcoming.drain(..=at);
            }
        }
        self.look_after_line_up();
    }

    /// Has the next few analysed and fetched.
    fn look_after_line_up(&self) {
        let next = {
            let (Ok(mut line_up), Ok(streams)) = (self.line_up.lock(), self.streams.lock()) else { return };
            let line_up = &mut *line_up;
            for id in line_up.now.iter().chain(line_up.upcoming.iter().take(STUDY_AHEAD)) {
                if !line_up.looked_at.insert(*id) {
                    continue;
                }
                let file = line_up.files.remove(id);
                let job = match file {
                    Some((path, open)) => Some(AnalysisJob { id: *id, open, key: file_key(&path), ends: None }),
                    None => streams.get(id).and_then(|stream| stream.analysis(*id)),
                };
                if let Some(job) = job {
                    self.submit(job);
                }
            }
            let wanted: Vec<u64> =
                line_up.upcoming.iter().skip(STOCK_AHEAD.start).take(STOCK_AHEAD.len()).copied().collect();
            // One whose turn has come is let go once the player has it:
            // it is a fetch both share.
            let near: Vec<u64> = line_up.upcoming.iter().take(STOCK_AHEAD.end).copied().chain(line_up.now).collect();
            line_up.stocked.retain(|id, _| near.contains(id));
            for id in wanted {
                if !line_up.stocked.contains_key(&id) {
                    if let Some(stocked) = streams.get(&id).and_then(|track| track.stock(false)) {
                        line_up.stocked.insert(id, stocked);
                    }
                }
            }
            line_up.upcoming.front().copied().filter(|id| streams.contains_key(id))
        };
        self.next_is(next);
    }

    fn next_is(&self, id: Option<u64>) {
        if let Ok(mut next) = self.next_up.lock() {
            if next.0 != id {
                *next = (id, false);
            }
        }
        self.look_ahead();
    }

    /// `id` was played in a lesser quality.
    fn want_better(&self, id: u64) {
        let track = self.streams.lock().ok().and_then(|streams| streams.get(&id).cloned());
        let (Some(track), Ok(mut better)) = (track, self.better.lock()) else { return };
        if better.wanted.iter().any(|(wanted, _)| *wanted == id) || better.active.as_ref().is_some_and(|a| a.0 == id) {
            return;
        }
        if better.wanted.len() >= 32 {
            better.wanted.pop_front();
        }
        better.wanted.push_back((id, track));
        drop(better);
        self.fetch_better(None);
    }

    /// Starts on the next of them, if none is being fetched and things
    /// allow. `kept`: this one is in the cache now.
    fn fetch_better(&self, kept: Option<u64>) {
        // Not waited for: starting a fetch can lead back here.
        let Ok(mut better) = self.better.try_lock() else { return };
        if kept.is_some() && better.active.as_ref().map(|a| a.0) == kept {
            better.active = None;
        }
        if better.active.is_some() {
            return;
        }
        while let Some((id, track)) = better.wanted.pop_front() {
            match track.stockable() {
                None => continue,
                Some(false) => {
                    better.wanted.push_front((id, track));
                    return;
                }
                Some(true) => {
                    if let Some(stocked) = track.stock(false) {
                        better.active = Some((id, stocked));
                        return;
                    }
                }
            }
        }
    }

    fn submit(&self, job: AnalysisJob) {
        if let Ok(analyzer) = self.analyzer.lock() {
            analyzer.submit(job, Urgency::Soon);
        }
    }
}

/// What a file's analysis is kept under: it changes when the file does.
fn file_key(path: &str) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok());
    let full = std::fs::canonicalize(path).ok()?;
    Some(format!("file:{}:{}:{}", full.display(), meta.len(), stamp.map_or(0, |d| d.as_nanos())))
}

pub struct Handle {
    player: Player,
    /// For choosing what to play through, when it is a device.
    device: Option<rustyamp::device::DeviceControl>,
    study: Arc<Study>,
    studied: Option<JoinHandle<()>>,
    cache: Arc<Namespace>,
    /// Where what is learnt of each network is kept.
    memory: Arc<Namespace>,
    network: Network,
    /// Tracks being fetched for later: see the "precache" command.
    stocked: Vec<Stocked>,
    /// The speed everything plays at, and where each track that has
    /// been opened is in itself.
    speed: SpeedControl,
    places: Arc<Mutex<HashMap<u64, Place>>>,
    /// What is done to tracks that are spoken word.
    speech: SpeechControl,
    /// Those among the tracks opened, by id.
    spoken: Arc<Mutex<std::collections::BTreeSet<u64>>>,
    /// The quality each streamed track last played in.
    qualities: Arc<Mutex<HashMap<u64, Value>>>,
    lasting: Value,
    server: Option<Server>,
    /// The command that set it.
    configured: Value,
    /// What the one before it fetched with.
    before: Option<Net>,
    ears: Arc<Ears>,
    events: Option<JoinHandle<()>>,
    /// Tells this engine's place from another's: see `link::playing_at`.
    place_token: u64,
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_string)
}

fn headers(value: &Value) -> Vec<(String, String)> {
    value
        .as_object()
        .map(|map| map.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default()
}

/// What of the first configuration holds for every one after it.
fn lasting(config: &Value) -> Value {
    json!({"trusted_certificates": config["trusted_certificates"], "user_agent": config["user_agent"]})
}

fn server(
    config: &Value,
    lasting: &Value,
    memory: &Arc<Namespace>,
    network: &Network,
    ears: &Arc<Ears>,
) -> Result<Server, String> {
    let mut config = if config.is_object() { config.clone() } else { json!({}) };
    for key in ["trusted_certificates", "user_agent"] {
        if config.get(key).is_none_or(Value::is_null) && !lasting[key].is_null() {
            config[key] = lasting[key].clone();
        }
    }
    let config = &config;
    let jellyfin = config.get("jellyfin").filter(|j| j.is_object()).map(|j| Jellyfin {
        server: text(&j["server"]).unwrap_or_default(),
        token: text(&j["token"]).unwrap_or_default(),
        client: text(&j["client"]).unwrap_or_else(|| "RustyAmp".into()),
        device: text(&j["device"]).unwrap_or_else(|| "RustyAmp".into()),
        device_id: text(&j["device_id"]).unwrap_or_else(|| "rustyamp".into()),
        version: text(&j["version"]).unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
    });
    // Without a token the application sends its own `Authorization`,
    // among `headers`.
    let mut all = jellyfin.as_ref().filter(|j| !j.token.is_empty()).map(Jellyfin::headers).unwrap_or_default();
    all.extend(headers(&config["headers"]));
    let mut options = NetOptions { headers: all, memory: Some(memory.clone()), ..NetOptions::default() };
    for pem in config["trusted_certificates"].as_array().into_iter().flatten() {
        options.trusted_pem.push(pem.as_str().ok_or("a certificate that is not text")?.as_bytes().to_vec());
    }
    if let Some(agent) = text(&config["user_agent"]) {
        options.user_agent = agent;
    }
    let net = Net::new(options).map_err(|e| e.to_string())?;
    net.set_network(network.clone());
    let told = ears.clone();
    net.on_budget(move |id| told.tell(json!({"event": "budget_spent", "network": id})));
    let ladder = match config["ladder"].as_array() {
        Some(rungs) => rungs.iter().filter_map(|r| r.as_u64()).map(|r| r as u32).collect(),
        None => LADDER.to_vec(),
    };
    let fetching = link::Fetching::over(&net);
    Ok(Server { net, jellyfin, ladder, _fetching: fetching })
}

fn why(why: Why) -> &'static str {
    match why {
        Why::Start => "start",
        Why::Slow => "slow",
        Why::Limit => "limit",
        Why::Room => "room",
        Why::Failed => "failed",
        Why::Seek => "seek",
    }
}

impl Handle {
    fn new(config: &Value) -> Result<Self, String> {
        let mut device = None;
        let output: Box<dyn Output> = match config["output"].as_str().unwrap_or("device") {
            "device" => {
                let output = rustyamp::device::DeviceOutput::open(output_choice(config))?;
                device = Some(output.control());
                Box::new(output)
            }
            // Plays to nowhere at the pace of time: for tests, and for
            // machines without a sound device.
            "null" => Box::new(NullOutput::new(48_000, 4800)),
            other => return Err(format!("no output called {other}")),
        };
        let cache_dir = text(&config["cache_dir"]).map_or_else(|| std::env::temp_dir().join("rustyamp"), PathBuf::from);
        let store = Store::new(cache_dir);
        let cache = Arc::new(store.namespace("audio", 1, None));
        cache.set_keep(keep(&config["cache_bytes"]));
        let options = PlayerOptions {
            rate_matching: rate_matching(&config["rate_matching"])?,
            known_outputs: Some(Arc::new(store.namespace("outputs", 1, Some(1 << 20)))),
            ..PlayerOptions::default()
        };
        let mut player = Player::new(output, options).map_err(|e| e.to_string())?;
        let wanted = config["events"].as_array().map(|list| list.iter().filter_map(text).collect());
        let ears = Arc::new(Ears { listener: AtomicUsize::new(0), wanted });
        let analyses = Arc::new(rustyamp::cache::analysis_namespace(&store, None));
        let mut analyzer = Analyzer::new(player.rate(), Some(analyses));
        let (found, sink, told) = (analyzer.take_events(), player.analysis_sink(), ears.clone());
        let studied = std::thread::Builder::new()
            .name("rustyamp-studied".into())
            .spawn(move || {
                while let Ok(event) = found.recv() {
                    if let AnalyzerEvent::Done { id, analysis, .. } = event {
                        sink.set_analysis(id, analysis);
                        told.tell(json!({"event": "analysed", "id": id}));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let study = Arc::new(Study { analyzer: Mutex::new(analyzer), streams: Mutex::new(HashMap::new()), better: Mutex::default(), next_up: Mutex::default(), line_up: Mutex::default() });
        let heard = Arc::downgrade(&study);
        let incoming = player.take_events();
        let told = ears.clone();
        let events = std::thread::Builder::new()
            .name("rustyamp-events".into())
            .spawn(move || {
                while let Ok(event) = incoming.recv() {
                    let event = match event {
                        PlayerEvent::NowPlaying { id, .. } => {
                            if let Some(study) = heard.upgrade() {
                                study.now_is(id);
                            }
                            json!({"event": "now_playing", "id": id})
                        }
                        PlayerEvent::Started { id, .. } => json!({"event": "started", "id": id}),
                        PlayerEvent::Ended { id, .. } => json!({"event": "ended", "id": id}),
                        PlayerEvent::TrackError { id, error, .. } => json!({
                            "event": "error", "id": id,
                            "kind": format!("{:?}", error.kind).to_lowercase(), "message": error.message,
                        }),
                        PlayerEvent::TrackDamaged { id, gaps, .. } => json!({"event": "damaged", "id": id, "gaps": gaps}),
                        PlayerEvent::Buffering { waiting } => json!({"event": "buffering", "waiting": waiting}),
                        PlayerEvent::QueueEnded => json!({"event": "queue_ended"}),
                        PlayerEvent::OutputLost { message } => json!({"event": "output_lost", "message": message}),
                        PlayerEvent::OutputRestored { .. } => json!({"event": "output_restored"}),
                        // Ask "output" for what it is now.
                        PlayerEvent::OutputMoved => json!({"event": "output_moved"}),
                        PlayerEvent::Ahead { note } => json!({"event": "ahead", "note": note}),
                        PlayerEvent::JoinPlanned { plan, .. } => json!({"event": "join_planned", "overlap": plan.overlap}),
                        PlayerEvent::RateChanged { .. } => continue,
                    };
                    told.tell(event);
                }
            })
            .map_err(|e| e.to_string())?;
        let places: Arc<Mutex<HashMap<u64, Place>>> = Arc::default();
        let (place, in_track) = (player.place_reader(), places.clone());
        let place_token = link::playing_at(Arc::new(move || {
            let (at, paused) = place()?;
            let place = in_track.lock().ok().and_then(|places| places.get(&at.id).cloned());
            let frame = place.map_or(at.frame, |place| place.track_frame(at.frame));
            Some((frame as f64 / f64::from(at.rate.max(1)), paused))
        }));
        let memory = Arc::new(store.namespace("net", 1, None));
        let network = Network::default();
        let server = if config.get("jellyfin").is_some() || config.get("headers").is_some() {
            Some(server(config, &lasting(config), &memory, &network, &ears)?)
        } else {
            None
        };
        Ok(Self {
            player,
            device,
            study,
            studied: Some(studied),
            cache,
            memory,
            network,
            stocked: Vec::new(),
            speed: SpeedControl::new(),
            places,
            place_token,
            speech: SpeechControl::default(),
            spoken: Arc::default(),
            qualities: Arc::default(),
            server,
            lasting: lasting(config),
            configured: Value::Null,
            before: None,
            ears,
            events: Some(events),
        })
    }

    fn net(&mut self) -> Result<&Server, String> {
        if self.server.is_none() {
            self.server = Some(server(&Value::Null, &self.lasting, &self.memory, &self.network, &self.ears)?);
        }
        Ok(self.server.as_ref().expect("just made"))
    }

    /// Has `item` play at the speed set: its analysis is of the track
    /// as it was made, and is asked for before this.
    fn speeded(&self, mut item: QueueItem) -> QueueItem {
        let (open, control, places, id) = (item.open.clone(), self.speed.clone(), self.places.clone(), item.id);
        let speech = item.tag.long_form.then(|| self.speech.clone());
        item.open = Arc::new(move |rate| {
            let source = open(rate)?;
            let (source, place) = match speech.as_ref() {
                Some(speech) => {
                    let (source, cuts) = Spoken::new(source, rate, speech.clone());
                    Speeded::with_cuts(Box::new(source), rate, control.clone(), Some(cuts))
                }
                None => Speeded::new(source, rate, control.clone()),
            };
            if let Ok(mut places) = places.lock() {
                keep_newest(&mut places);
                places.insert(id, place);
            }
            Ok(Box::new(source) as Box<dyn rustyamp::source::PcmSource>)
        });
        item
    }

    /// The frame of its track that the player's `frame` of `id` is.
    fn track_frame(&self, id: u64, frame: u64) -> u64 {
        let place = self.places.lock().ok().and_then(|places| places.get(&id).cloned());
        place.map_or(frame, |place| place.track_frame(frame))
    }

    /// Has what changed about how the tracks are read heard at once, and
    /// not when all that was read ahead has been played.
    fn reread(&self, change: impl FnOnce()) {
        // Where the listener is, found before the change and gone to
        // after it.
        let at = self.player.position().map(|p| self.track_frame(p.id, p.frame));
        change();
        let speed = self.speed.get();
        self.player.set_speed(speed, at.map(|at| (at as f64 / speed) as u64));
    }

    fn item(&mut self, item: &Value) -> Result<QueueItem, String> {
        let mut made = self.item_unleveled(item)?;
        made.tag.long_form = item["speech"].as_bool().unwrap_or(false);
        if let Ok(mut spoken) = self.spoken.lock() {
            if made.tag.long_form {
                spoken.insert(made.id);
            }
            while spoken.len() > 4096 {
                spoken.pop_first();
            }
        }
        let mut made = self.speeded(made);
        // What the caller knows of its loudness, for leveling.
        if let Some(level) = level_facts(&item["level"]) {
            made.level = level;
        }
        // The rate it is stored at, for an output that follows it.
        made.rate = item["rate"].as_u64().map(|rate| rate as u32).filter(|rate| (8_000..=768_000).contains(rate));
        Ok(made)
    }

    fn item_unleveled(&mut self, item: &Value) -> Result<QueueItem, String> {
        let id = item["id"].as_u64().ok_or("an item without an id")?;
        if let Some(path) = item["path"].as_str() {
            let item = QueueItem::file(id, path);
            // It may have been streamed so far, and downloaded since.
            let streamed = self.study.streams.lock().is_ok_and(|mut streams| streams.remove(&id).is_some());
            if let Ok(mut line_up) = self.study.line_up.lock() {
                line_up.files.insert(id, (path.to_string(), item.open.clone()));
                if streamed {
                    line_up.stocked.remove(&id);
                    line_up.looked_at.remove(&id);
                }
            }
            return Ok(item);
        }
        let ears = self.ears.clone();
        let study = Arc::downgrade(&self.study);
        let qualities = self.qualities.clone();
        let options = StreamOptions {
            listener: Some(Arc::new(move |event| {
                ears.tell(match event {
                    StreamEvent::Playing { variant, name, seconds, why: reason, cached } => {
                        if variant > 0 && !cached {
                            if let Some(study) = study.upgrade() {
                                study.want_better(id);
                            }
                        }
                        if let Ok(mut qualities) = qualities.lock() {
                            keep_newest(&mut qualities);
                            qualities.insert(id, json!({"name": name, "cached": cached}));
                        }
                        json!({
                            "event": "quality", "id": id, "name": name, "why": why(reason), "seconds": seconds, "cached": cached,
                        })
                    }
                    StreamEvent::Waiting { seconds } => json!({"event": "waiting", "id": id, "seconds": seconds}),
                    StreamEvent::Kept { name, .. } => {
                        // All of it is here: it can be analysed now.
                        if let Some(study) = study.upgrade() {
                            let track = study.streams.lock().ok().and_then(|streams| streams.get(&id).cloned());
                            if let Some(job) = track.and_then(|track| track.analysis(id)) {
                                study.submit(job);
                            }
                            study.fetch_better(Some(id));
                            // What played is all here: the link is free.
                            study.look_ahead();
                        }
                        json!({"event": "kept", "id": id, "name": name})
                    }
                });
            })),
            ..StreamOptions::default()
        };
        let mut spec = self.spec(item)?;
        if item["kept_only"].as_bool().unwrap_or(false) {
            let kept = |v: &Variant| v.cache_key.as_deref().is_some_and(|key| self.cache.contains(key));
            if spec.variants.iter().any(kept) {
                spec.variants.retain(kept);
            }
        }
        let cache = self.cache.clone();
        let known = self.study.streams.lock().ok().and_then(|streams| streams.get(&id).cloned());
        let server = self.net()?;
        if let Some(track) = known.filter(|track| track.is_from(&server.net, &spec)) {
            // Still to come: it keeps what was fetched of it.
            return Ok(track.item(id));
        }
        let track = StreamTrack::new(&server.net, &cache, spec, options);
        let item = track.item(id);
        if let Ok(mut streams) = self.study.streams.lock() {
            streams.insert(id, track);
        }
        if let Ok(mut line_up) = self.study.line_up.lock() {
            line_up.files.remove(&id);
        }
        Ok(item)
    }

    /// What a streamed item can be fetched as.
    fn spec(&mut self, item: &Value) -> Result<StreamSpec, String> {
        let server = self.net()?;
        if let Some(track) = item.get("jellyfin").filter(|t| t.is_object()) {
            let jellyfin = server.jellyfin.as_ref().ok_or("a Jellyfin item, and no Jellyfin server configured")?;
            let track = JellyfinTrack {
                id: text(&track["id"]).ok_or("a Jellyfin item without its id")?,
                seconds: track["seconds"].as_f64(),
                bits_per_second: track["bits_per_second"].as_u64().map(|b| b as u32),
                container: text(&track["container"]),
                revision: text(&track["revision"]),
            };
            Ok(jellyfin.spec(&track, &server.ladder))
        } else if let Some(url) = item["url"].as_str() {
            Ok(StreamSpec {
                variants: vec![Variant {
                    name: "original".into(),
                    bits_per_second: item["bits_per_second"].as_u64().unwrap_or(1_000_000) as u32,
                    delivery: Delivery::File(Request { url: url.to_string(), headers: headers(&item["headers"]) }),
                    extension: text(&item["extension"]),
                    cache_key: text(&item["cache_key"]),
                }],
                seconds: item["seconds"].as_f64(),
            })
        } else {
            Err("an item with neither a path, a Jellyfin id nor a URL".to_string())
        }
    }

    /// Answers a question about the engine, as JSON.
    fn query(&mut self, question: &Value) -> Result<Value, String> {
        fn told(info: &rustyamp::device::OutputInfo) -> Value {
            json!({
                "id": info.id, "name": info.name, "system": info.system, "kind": info.kind,
                "connection": info.connection, "default": info.is_default, "rate": info.rate,
                "lowest_rate": info.rates.0, "highest_rate": info.rates.1, "exclusive": info.exclusive,
                "through": info.through.as_deref().map(told),
            })
        }
        match question["q"].as_str().ok_or("a question without a q")? {
            // How often the engine and the output have woken, for
            // seeing what a setting costs.
            "stats" => {
                let stats = self.player.stats();
                Ok(json!({
                    "engine_wakes": stats.engine_wakes, "blocks": stats.blocks, "plain_blocks": stats.plain_blocks,
                    "decode_bursts": stats.decode_bursts, "output_pulls": stats.output.pulls,
                    "underrun_frames": stats.output.underrun_frames,
                    "latency_ms": stats.output.latency_frames * 1000 / u64::from(self.player.rate().max(1)),
                }))
            }
            // What is done to the audio between the track and the output.
            "signal" => {
                let Some(signal) = self.player.signal() else { return Ok(json!({})) };
                let format = self.places.lock().ok().and_then(|places| places.get(&signal.id)?.format());
                let quality = self.qualities.lock().ok().and_then(|q| q.get(&signal.id).cloned());
                let spoken = self.spoken.lock().is_ok_and(|spoken| spoken.contains(&signal.id));
                let (cut, boost) = (spoken && self.speech.smart_speed(), spoken && self.speech.voice_boost());
                let speed = self.speed.get();
                let converted = format.as_ref().is_some_and(|f| f.rate != signal.rate);
                let mixed_down = format.as_ref().is_some_and(|f| f.channels > 2);
                let volume = self.player.volume();
                let untouched = signal.untouched && !converted && !mixed_down && !cut && !boost && speed == 1.0 && volume == 1.0;
                Ok(json!({
                    "id": signal.id,
                    "source": format.as_ref().map(|f| json!({
                        "codec": f.codec, "rate": f.rate, "channels": f.channels, "bits": f.bits,
                        "lossless": f.codec.starts_with("pcm") || matches!(f.codec.as_str(), "flac" | "alac" | "wavpack"),
                    })),
                    "stream": quality,
                    "engine_rate": signal.rate, "converted": converted, "mixed_down": mixed_down,
                    "speed": speed, "smart_speed": cut, "voice_boost": boost,
                    "gain_db": signal.gain_db, "gain_from": format!("{:?}", signal.gain_from).to_lowercase(),
                    "headroom_db": signal.headroom_db,
                    "equalizer": signal.equalizer.map(|(bands, preamp)| json!({"bands": bands, "preamp_db": preamp})),
                    "sparkle": signal.sparkle,
                    "limiter": signal.limiter, "limited_db": signal.limited_db,
                    "join": signal.join.map(|(kind, seconds)| json!({"kind": kind, "seconds": seconds})),
                    "volume": volume, "untouched": untouched,
                    "output": self.device.as_ref().and_then(|d| d.current()).as_ref().map(told),
                    "plays": self.device.as_ref().map(|d| d.way()).filter(|way| !way.is_empty()),
                }))
            }
            // "outputs" looks for what there is, which takes a moment:
            // "output" says only what is in use.
            which @ ("outputs" | "output") => {
                let mut outputs = if which == "outputs" { rustyamp::device::outputs() } else { Vec::new() };
                let current = self.device.as_ref().and_then(|device| device.current());
                let choice = self.device.as_ref().map(|device| device.choice()).unwrap_or_default();
                // A card played through directly cannot be seen by a
                // look meanwhile: it is there all the same.
                if let Some(current) = current.as_ref().filter(|_| which == "outputs") {
                    if !current.is_default && !outputs.iter().any(|output| output.id == current.id) {
                        outputs.push(current.clone());
                    }
                }
                let mut answer = json!({
                    "current": current.as_ref().map(told),
                    "chosen": {"device": choice.device, "rate": choice.rate, "period_ms": choice.period_ms},
                    "engine_rate": self.player.rate(),
                });
                if which == "outputs" {
                    answer["outputs"] = outputs.iter().map(told).collect();
                }
                Ok(answer)
            }
            "here" => {
                let mut here = Vec::new();
                for item in question["items"].as_array().ok_or("no items")? {
                    here.push(match item["path"].as_str() {
                        Some(path) => std::path::Path::new(path).is_file(),
                        None => {
                            let spec = self.spec(item)?;
                            spec.variants.iter().any(|v| v.cache_key.as_deref().is_some_and(|key| self.cache.contains(key)))
                        }
                    });
                }
                Ok(json!({"here": here}))
            }
            "usage" => {
                let (networks, link) = match self.server.as_ref() {
                    Some(server) => (server.net.usage(), server.net.meter().speed()),
                    None => (Vec::new(), None),
                };
                let networks: Vec<Value> = networks
                    .into_iter()
                    .map(|n| {
                        json!({
                            "id": n.id, "bytes": n.bytes, "bits_per_second": n.bits_per_second,
                            "budget_bytes": n.budget.as_ref().map(|b| b.bytes),
                            "period": n.budget.as_ref().map(|b| b.period.clone()),
                            "period_bytes": n.period_bytes,
                        })
                    })
                    .collect();
                let kept = self.cache.usage();
                Ok(json!({
                    "networks": networks,
                    "link_bits_per_second": link.map(|speed| speed.bits_per_second),
                    "http3_servers": self.server.as_ref().map(|server| server.net.http3_servers()).unwrap_or_default(),
                    "cache_bytes": kept.bytes,
                }))
            }
            other => Err(format!("no question called {other}")),
        }
    }

    fn items(&mut self, list: &Value) -> Result<Vec<QueueItem>, String> {
        list.as_array().ok_or("no items")?.iter().map(|item| self.item(item)).collect()
    }

    fn command(&mut self, command: &Value) -> Result<(), String> {
        // A place in a track, as the player counts it: at twice the
        // speed, half as many frames in.
        let speed = self.speed.get();
        let frames =
            |ms: &Value, rate: u32| (ms.as_f64().unwrap_or(0.0).max(0.0) / 1000.0 * f64::from(rate) / speed) as u64;
        match command["op"].as_str().ok_or("a command without an op")? {
            "set_queue" => {
                // Nothing of the old queue is waited for any more.
                if let Ok(analyzer) = self.study.analyzer.lock() {
                    analyzer.clear();
                }
                if let Ok(mut streams) = self.study.streams.lock() {
                    streams.clear();
                }
                let items = self.items(&command["items"])?;
                let index = command["index"].as_u64().unwrap_or(0) as usize;
                let frame = frames(&command["position_ms"], self.player.rate());
                let ids: Vec<u64> = items.iter().map(|item| item.id).collect();
                self.player.set_queue(items, index, frame);
                self.study.line_up(ids.get(index).copied(), ids.iter().skip(index + 1).copied());
                link::playback_changed();
            }
            "set_upcoming" => {
                let items = self.items(&command["items"])?;
                let ids: Vec<u64> = items.iter().map(|item| item.id).collect();
                self.player.set_upcoming(command["after"].as_u64(), items);
                self.study.line_up(None, ids.into_iter());
            }
            "precache" => {
                // Those no longer asked for are let go; one that was
                // well on its way is finished all the same.
                let even_if_metered = command["even_if_metered"].as_bool().unwrap_or(false);
                let mut stocked = Vec::new();
                for item in command["items"].as_array().ok_or("no items")? {
                    if item.get("path").is_some() {
                        continue;
                    }
                    let id = item["id"].as_u64().ok_or("an item without an id")?;
                    self.item(item)?;
                    let track = self.study.streams.lock().ok().and_then(|streams| streams.get(&id).cloned());
                    stocked.extend(track.and_then(|track| track.stock(even_if_metered)));
                }
                self.stocked = stocked;
            }
            "pause" => {
                self.player.pause();
                link::playback_changed();
            }
            "resume" => {
                self.player.resume();
                link::playback_changed();
            }
            "seek" => self.player.seek(frames(&command["position_ms"], self.player.rate())),
            "next" => self.player.next(),
            "stop" => self.player.stop(),
            "ceiling" => {
                self.net()?.net.set_ceiling(command["bits"].as_u64().map(|b| b as u32));
                self.study.fetch_better(None);
            }
            "fades" => {
                let mut fades = FadeSettings::default();
                match command["mode"].as_str() {
                    Some("sweet") => fades.mode = FadeMode::Sweet,
                    Some("crossfade") => fades.mode = FadeMode::Crossfade,
                    Some("off") => fades.mode = FadeMode::Off,
                    Some(other) => return Err(format!("no fade mode called {other}")),
                    None => {}
                }
                if let Some(secs) = command["max_fade_secs"].as_f64() {
                    fades.max_fade_secs = secs as f32;
                }
                if let Some(secs) = command["crossfade_secs"].as_f64() {
                    fades.crossfade_secs = secs as f32;
                }
                self.player.set_fades(fades.sanitized());
            }
            "leveling" => {
                let mut leveling = Leveling::default();
                leveling.mode = match command["mode"].as_str() {
                    Some("off") | None => LevelMode::Off,
                    Some("track") => LevelMode::Track,
                    Some("album") => LevelMode::Album,
                    Some(other) => return Err(format!("no leveling mode called {other}")),
                };
                if let Some(lufs) = command["target_lufs"].as_f64() {
                    leveling.target_lufs = lufs as f32;
                }
                if let Some(db) = command["preamp_db"].as_f64() {
                    leveling.preamp_db = db as f32;
                }
                if let Some(prevent) = command["prevent_clipping"].as_bool() {
                    leveling.prevent_clipping = prevent;
                }
                if let Some(never) = command["never_boost"].as_bool() {
                    leveling.never_boost = never;
                }
                self.player.set_leveling(leveling);
            }
            "level" => {
                let id = command["id"].as_u64().ok_or("level: of which track?")?;
                let level = level_facts(&command["level"]).ok_or("level: what is known of it?")?;
                self.player.set_level(id, level);
            }
            "equalizer" => {
                let number = |value: &Value, what: &str| value.as_f64().map(|v| v as f32).ok_or(format!("a band without {what}"));
                let mut bands = Vec::new();
                if let Some(gains) = command["gains"].as_array() {
                    // Ten gains, one for each octave from 31 Hz to 16 kHz.
                    if gains.len() != GRAPHIC_FREQS.len() {
                        return Err(format!("{} gains for {} bands", gains.len(), GRAPHIC_FREQS.len()));
                    }
                    for (freq, gain) in GRAPHIC_FREQS.iter().zip(gains) {
                        bands.push(Band { kind: BandKind::Peak, freq: *freq, gain_db: number(gain, "a gain")?, q: GRAPHIC_Q });
                    }
                }
                for band in command["bands"].as_array().into_iter().flatten() {
                    let kind = match band["kind"].as_str() {
                        Some("peak") | None => BandKind::Peak,
                        Some("low_shelf") => BandKind::LowShelf,
                        Some("high_shelf") => BandKind::HighShelf,
                        Some(other) => return Err(format!("no kind of band called {other}")),
                    };
                    let (freq, gain_db) = (number(&band["hz"], "a frequency")?, number(&band["gain_db"], "a gain")?);
                    let q = band["q"].as_f64().map_or(if kind == BandKind::Peak { 1.41 } else { 0.71 }, |q| q as f32);
                    if !(freq.is_finite() && freq > 0.0 && gain_db.is_finite() && q.is_finite() && q > 0.0) {
                        return Err(format!("a band at {freq} Hz of {gain_db} dB and Q {q}"));
                    }
                    bands.push(Band { kind, freq, gain_db: gain_db.clamp(-30.0, 30.0), q });
                }
                if bands.len() > 64 {
                    return Err(format!("{} bands: 64 at most", bands.len()));
                }
                let preamp_db = (command["preamp_db"].as_f64().unwrap_or(0.0) as f32).clamp(-30.0, 30.0);
                // With every band at nothing it is out of the path, its
                // preamp too, as in the reference player.
                let flat = bands.iter().all(|band| band.gain_db == 0.0);
                let enabled = command["enabled"].as_bool().unwrap_or(true) && !flat;
                self.player.set_equalizer(EqSettings { enabled, preamp_db, bands });
            }
            "sparkle" => {
                let on = command["on"].as_bool().ok_or("sparkle: on or off?")?;
                let first = SparkleSettings::default();
                let knob = |name: &str, otherwise: u8| command[name].as_u64().map_or(otherwise, |v| v.min(127) as u8);
                self.player.set_sparkle(SparkleSettings {
                    on,
                    shimmer: knob("shimmer", first.shimmer),
                    room: knob("room", first.room),
                    stage: knob("stage", first.stage),
                    depth: knob("depth", first.depth),
                    energy: knob("energy", first.energy),
                });
            }
            "output" => {
                let device = self.device.as_ref().ok_or("the output is not a device")?;
                device.choose(output_choice(command));
                self.player.look_at_output();
            }
            "power" => {
                let flag = |name: &str| command[name].as_bool();
                self.player.set_power(PowerUse {
                    in_sight: flag("in_sight").ok_or("power: is the application in sight?")?,
                    far_ahead: flag("offload").unwrap_or(false),
                });
            }
            "headroom" => self.player.set_headroom(command["db"].as_f64().ok_or("headroom: how many dB?")? as f32),
            "limiter" => self.player.set_limiter(command["on"].as_bool().ok_or("limiter: on or off?")?),
            "rate_matching" => self.player.set_rate_matching(rate_matching(&command["mode"])?),
            "speed" => {
                let speed = command["speed"].as_f64().ok_or("no speed")?;
                if !(speed.is_finite() && speed > 0.0) {
                    return Err(format!("a speed of {speed}"));
                }
                if speed != self.speed.get() {
                    self.reread(|| self.speed.set(speed));
                }
            }
            // For tracks that say they are speech.
            "speech" => {
                let on = |name: &str| command[name].as_bool().unwrap_or(false);
                let (cut, boost) = (on("smart_speed"), on("voice_boost"));
                let changed = (cut, boost) != (self.speech.smart_speed(), self.speech.voice_boost());
                let heard = self.player.position().map(|p| p.id);
                let playing = self.spoken.lock().is_ok_and(|spoken| heard.is_some_and(|id| spoken.contains(&id)));
                if changed && playing {
                    self.reread(|| self.speech.set(cut, boost));
                } else {
                    self.speech.set(cut, boost);
                }
            }
            "pause_fades" => {
                let secs = |name: &str| command[name].as_f64().unwrap_or(0.0) as f32 / 1000.0;
                self.player.set_pause_fades(secs("out_ms"), secs("in_ms"));
            }
            "fade" => {
                let to = command["to"].as_f64().ok_or("a fade to where?")? as f32;
                self.player.fade(to, command["ms"].as_f64().unwrap_or(0.0) as f32 / 1000.0);
            }
            "albums" => self.player.set_albums(command["on"].as_bool()),
            "configure" => {
                // The tracks handed over fetch by what was said before, so
                // that stays if this says the same.
                if self.configured == *command {
                    return Ok(());
                }
                // The same server, reached at another address: everything
                // stays as it is and carries on there.
                let elsewhere = |mut config: Value| {
                    let address = text(&config["jellyfin"]["server"]);
                    if address.is_some() {
                        config["jellyfin"]["server"] = Value::Null;
                    }
                    (config, address)
                };
                let (new, to) = elsewhere(command.clone());
                let (old, from) = elsewhere(self.configured.clone());
                if let (true, Some(from), Some(to), Some(server)) = (new == old, from, to, self.server.as_mut()) {
                    if let Some(jellyfin) = server.jellyfin.as_mut() {
                        jellyfin.server = to.clone();
                    }
                    server.net.readdress(&from, &to);
                    self.configured = command.clone();
                    return Ok(());
                }
                // What the old one counted is written down for the new.
                if let Some(old) = self.server.as_ref() {
                    old.net.remember();
                }
                let new = server(command, &self.lasting, &self.memory, &self.network, &self.ears)?;
                // Tracks of the old one may still be playing.
                self.before = self.server.replace(new).map(|old| old.net);
                self.configured = command.clone();
            }
            "network" => {
                self.network = Network {
                    id: text(&command["id"]),
                    online: command["online"].as_bool().unwrap_or(true),
                    metered: command["metered"].as_bool().unwrap_or(false),
                    told_bits_per_second: command["bits"].as_f64(),
                };
                for net in self.before.iter().chain(self.server.as_ref().map(|server| &server.net)) {
                    net.set_network(self.network.clone());
                }
                self.study.fetch_better(None);
                self.study.look_after_line_up();
            }
            "cache" => self.cache.set_keep(keep(&command["bytes"])),
            "budget" => {
                let id = text(&command["id"]).ok_or("a budget for no network")?;
                let budget = match command["bytes"].as_u64() {
                    Some(bytes) => Some(Budget { bytes, period: text(&command["period"]).unwrap_or_default() }),
                    None => None,
                };
                self.net()?.net.set_budget(&id, budget);
            }
            other => return Err(format!("no command called {other}")),
        }
        Ok(())
    }
}

/// How many bytes of streams are kept; without a number, what suits the disk.
fn keep(bytes: &Value) -> Keep {
    bytes.as_u64().map_or(Keep::Fitting, Keep::Bytes)
}

/// What a caller says of a track's loudness, if it says anything.
fn level_facts(level: &Value) -> Option<LevelFacts> {
    let number = |name: &str| level[name].as_f64().map(|v| v as f32);
    level.is_object().then(|| LevelFacts {
        fixed_gain_db: number("gain_db"),
        track_gain_db: number("track_gain_db"),
        album_gain_db: number("album_gain_db"),
        track_peak: number("track_peak"),
        album_peak: number("album_peak"),
        ..LevelFacts::default()
    })
}

/// "off", "start" or "track": see [`RateMatching`].
fn rate_matching(mode: &Value) -> Result<RateMatching, String> {
    match mode.as_str() {
        None | Some("off") => Ok(RateMatching::Off),
        Some("start") => Ok(RateMatching::OnStart),
        Some("track") => Ok(RateMatching::EachTrack),
        Some(other) => Err(format!("no way of matching rates called {other}")),
    }
}

/// Which device to play through and how, as a configuration or an
/// "output" command says it.
fn output_choice(from: &Value) -> rustyamp::device::OutputChoice {
    rustyamp::device::OutputChoice {
        device: text(&from["device"]),
        rate: from["rate"].as_u64().map(|rate| rate as u32).filter(|rate| *rate >= 8000),
        period_ms: from["period_ms"].as_u64().map(|ms| ms as u32).filter(|ms| *ms > 0),
    }
}

/// Does `work`, and notes why if it comes to nothing: `otherwise` if it
/// panicked, which must not reach the caller's language.
fn guarded<T>(otherwise: &str, work: impl FnOnce() -> Result<T, String>) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(done)) => return Some(done),
        Ok(Err(message)) => fail(message),
        Err(_) => fail(otherwise),
    }
    None
}

fn parse(json: *const c_char) -> Result<Value, String> {
    if json.is_null() {
        return Ok(Value::Null);
    }
    // SAFETY: the caller gives a string that ends in a zero byte.
    let text = unsafe { CStr::from_ptr(json) }.to_str().map_err(|e| e.to_string())?;
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// Starts an engine. `config` is JSON, or null for the defaults. Null
/// comes back if it could not be started: see [`rustyamp_last_error`].
///
/// # Safety
/// `config` is null or a string that ends in a zero byte.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_new(config: *const c_char) -> *mut Handle {
    guarded("the engine could not be started", || parse(config).and_then(|config| Handle::new(&config)))
        .map_or(std::ptr::null_mut(), |handle| Box::into_raw(Box::new(handle)))
}

/// Stops the engine and gives up everything it held. The listener is not
/// called after this returns.
///
/// # Safety
/// `handle` came from [`rustyamp_new`] and is not used again.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_free(handle: *mut Handle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: as the caller promises.
    let mut handle = unsafe { Box::from_raw(handle) };
    link::not_playing(handle.place_token);
    handle.ears.listener.store(0, Ordering::Release);
    let events = handle.events.take();
    let studied = handle.studied.take();
    // The player, or what looks into the tracks to come, may be waiting
    // for the server.
    for net in handle.before.iter().chain(handle.server.as_ref().map(|server| &server.net)) {
        net.close();
    }
    if let Ok(mut streams) = handle.study.streams.lock() {
        streams.clear();
    }
    let _ = catch_unwind(AssertUnwindSafe(move || {
        drop(handle);
        if let Some(studied) = studied {
            let _ = studied.join();
        }
        // The player is gone, so its events have come to an end.
        if let Some(events) = events {
            let _ = events.join();
        }
    }));
}

/// Says where events go; null for nowhere.
///
/// # Safety
/// `handle` came from [`rustyamp_new`].
#[no_mangle]
pub unsafe extern "C" fn rustyamp_set_listener(handle: *mut Handle, listener: Option<Listener>) {
    // SAFETY: as the caller promises.
    if let Some(handle) = unsafe { handle.as_ref() } {
        handle.ears.listener.store(listener.map_or(0, |l| l as usize), Ordering::Release);
    }
}

/// Gives the engine a command, as JSON. 0 if it was taken, -1 if not:
/// see [`rustyamp_last_error`].
///
/// # Safety
/// `handle` came from [`rustyamp_new`]; `command` ends in a zero byte.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_command(handle: *mut Handle, command: *const c_char) -> i32 {
    // SAFETY: as the caller promises.
    let Some(handle) = (unsafe { handle.as_mut() }) else {
        fail("no engine");
        return -1;
    };
    let done = guarded("the command failed", || parse(command).and_then(|command| handle.command(&command)));
    if done.is_some() { 0 } else { -1 }
}

/// Asks the engine something, as JSON, and gives the answer as JSON: a
/// string to hand back to [`rustyamp_free_string`]. Null if it could not
/// be answered: see [`rustyamp_last_error`].
///
/// # Safety
/// `handle` came from [`rustyamp_new`]; `question` ends in a zero byte.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_query(handle: *mut Handle, question: *const c_char) -> *mut c_char {
    // SAFETY: as the caller promises.
    let Some(handle) = (unsafe { handle.as_mut() }) else {
        fail("no engine");
        return std::ptr::null_mut();
    };
    guarded("the question failed", || parse(question).and_then(|question| handle.query(&question)))
        .and_then(|answer| CString::new(answer.to_string()).ok())
        .map_or(std::ptr::null_mut(), CString::into_raw)
}

/// Where playback is: 1 and `out` filled in, or 0 if nothing is playing.
///
/// # Safety
/// `handle` came from [`rustyamp_new`]; `out` points at an [`RaPosition`].
#[no_mangle]
pub unsafe extern "C" fn rustyamp_position(handle: *const Handle, out: *mut RaPosition) -> i32 {
    // SAFETY: as the caller promises.
    let (Some(handle), Some(out)) = (unsafe { handle.as_ref() }, unsafe { out.as_mut() }) else { return 0 };
    out.paused = i32::from(handle.player.is_paused());
    match handle.player.position() {
        Some(position) => {
            out.id = position.id;
            let frame = handle.track_frame(position.id, position.frame);
            out.position_us = (frame as f64 / f64::from(position.rate.max(1)) * 1e6) as i64;
            1
        }
        None => 0,
    }
}

/// Sets the volume: 1.0 is the audio as it is, 0.0 silence.
///
/// # Safety
/// `handle` came from [`rustyamp_new`].
#[no_mangle]
pub unsafe extern "C" fn rustyamp_set_volume(handle: *const Handle, volume: f32) {
    // SAFETY: as the caller promises.
    if let Some(handle) = unsafe { handle.as_ref() } {
        handle.player.set_volume(volume);
    }
}

/// What went wrong in the last call on this thread that said it failed.
/// The string is this library's and stays good until the next call here.
#[no_mangle]
pub extern "C" fn rustyamp_last_error() -> *const c_char {
    LAST_ERROR.with(|slot| slot.borrow().as_ptr())
}

/// Gives back a string the listener was handed.
///
/// # Safety
/// `text` was given to the listener, and is not used again.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_free_string(text: *mut c_char) {
    if !text.is_null() {
        // SAFETY: as the caller promises.
        drop(unsafe { CString::from_raw(text) });
    }
}

/// The version of the engine, as "0.1.0".
#[no_mangle]
pub extern "C" fn rustyamp_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Android: the engine reaches the system through the Java side for two
/// things, the certificates it trusts (so that ones the user installed
/// count) and the audio devices. Both need the application's context,
/// once, before the first engine is made.
///
/// The application has a class `org.rustyamp.RustyAmp` with
/// `@JvmStatic external fun init(context: Context): Int`, loads this
/// library (`System.loadLibrary("rustyamp")`) and calls it with its
/// application context; 1 comes back if all is well. Its Gradle build
/// has the `org.rustls:rustls-platform-verifier` component of the version
/// `Cargo.lock` gives for `rustls-platform-verifier-android`.
#[cfg(target_os = "android")]
mod android {
    use jni::objects::{JClass, JObject};
    use jni::EnvUnowned;
    use std::sync::Once;

    static CONTEXT: Once = Once::new();

    #[no_mangle]
    pub extern "system" fn Java_org_rustyamp_RustyAmp_init<'caller>(
        mut env: EnvUnowned<'caller>,
        _class: JClass<'caller>,
        context: JObject<'caller>,
    ) -> i32 {
        let outcome = env.with_env(|env| -> Result<(), jni::errors::Error> {
            let kept = env.new_global_ref(&context)?;
            let vm = env.get_java_vm()?;
            CONTEXT.call_once(|| {
                // SAFETY: the virtual machine lives as long as the
                // process, and the reference to the context is global
                // and never given back; it is set once.
                unsafe { ndk_context::initialize_android_context(vm.get_raw().cast(), kept.into_raw().cast()) };
            });
            rustls_platform_verifier::android::init_with_env(env, context)?;
            Ok(())
        });
        i32::from(matches!(outcome.into_outcome(), jni::Outcome::Ok(())))
    }

    /// How much the system would have the application keep in caches.
    #[no_mangle]
    pub extern "system" fn Java_org_rustyamp_RustyAmp_cacheQuota<'caller>(
        _env: EnvUnowned<'caller>,
        _class: JClass<'caller>,
        bytes: i64,
    ) {
        rustyamp::store::set_quota(bytes.max(0) as u64);
    }
}
