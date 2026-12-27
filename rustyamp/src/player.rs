//! The player: a queue of tracks played through the mixer to an output.
//!
//! A [`Player`] owns one engine thread. That thread renders audio in bursts
//! into the output's buffer and sleeps in between; commands (pause, seek,
//! skip and so on) wake it. Tracks are decoded ahead on threads of their
//! own, so the engine thread only mixes.

use std::collections::VecDeque;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use crate::ahead::{AheadOptions, AheadProbe, DecodeAhead};
use crate::cache::TrackAnalysis;
use crate::decode::{ByteSource, FileSource, TrackDecoder};
use crate::offload::uptime;
use crate::store::Namespace;
use crate::Held as _;
use crate::dsp::{EqSettings, Equalizer, Limiter, SmoothGain};
use crate::sparkle::{Sparkle, SparkleSettings};
use crate::error::{Error, ErrorKind};
use crate::fades::{plan_join, FadeSettings, JoinTrack};
use crate::leveling::{GainSource, LevelFacts, LevelMode, Leveling};
use crate::output::{self, Feed, Output, OutputChange, OutputStats, SharedDrain, Handing};
use crate::source::{Leveled, PcmSource};
use crate::sweeter::policy::{is_consecutive_albums, TrackTag};
use crate::sweeter::queue::{QueueEvent, QueueMixer};
use crate::sweeter::Plan;
use crate::CHANNELS;

/// Frames rendered at a time.
const BLOCK_FRAMES: usize = 1024;
/// A track's length when nothing says what it is.
const UNKNOWN_FRAMES: u64 = u64::MAX / 4;
/// By when an output has changed how much it takes at a time: a few of
/// the blocks it took before.
const SHORTENS_WITHIN: Duration = Duration::from_millis(350);
/// For how long a change that makes a gap, and is wanted soon, only takes a
/// silence that is longer than the gap.
const LONG_QUIET_IN_SIGHT: Duration = Duration::from_secs(5);
/// While a source is behind, playback holds once less than this is left in
/// the output buffer, and starts again when the source has this much ready.
const HOLD_BELOW_SECS: f32 = 0.1;
const RESUME_WITH_SECS: f32 = 1.0;
/// After a jump, playback starts once the track has this much decoded.
const START_WITH_SECS: f32 = 0.25;
/// A hold shorter than this is not reported.
const REPORT_HOLD_AFTER: Duration = Duration::from_millis(250);
/// The same for a track that has only just been started or moved about in,
/// which takes a moment as a rule.
const REPORT_START_AFTER: Duration = Duration::from_secs(1);

/// Opens a track as a source at the given sample rate.
pub type Opener = Arc<dyn Fn(u32) -> Result<Box<dyn PcmSource>, Error> + Send + Sync>;

/// Opens a track's bytes.
pub type BytesOpener = Arc<dyn Fn() -> Result<Box<dyn ByteSource>, Error> + Send + Sync>;

/// One entry in the play queue.
#[derive(Clone)]
pub struct QueueItem {
    /// The caller's name for the track; it comes back in events.
    pub id: u64,
    pub open: Opener,
    /// What analysis found, if it has been done. Without it the track joins
    /// its neighbours without a fade.
    pub analysis: Option<Arc<TrackAnalysis>>,
    pub tag: TrackTag,
    /// What is known about the track's loudness, for volume leveling.
    /// The engine's own measurement is taken from `analysis` when there
    /// is none here.
    pub level: LevelFacts,
    /// The sample rate of the track as it is stored, when that is known:
    /// the rate the output is asked for when it is to match what plays
    /// (see [`RateMatching`]).
    pub rate: Option<u32>,
}

impl QueueItem {
    /// A track in a file.
    pub fn file(id: u64, path: impl Into<PathBuf>) -> Self {
        let path: PathBuf = path.into();
        let open: Opener = Arc::new(move |rate| {
            let source = FileSource::open(&path, rate).map_err(|e| Error::from(e).about(path.display()))?;
            Ok(Box::new(source) as Box<dyn PcmSource>)
        });
        Self { id, open, analysis: None, tag: TrackTag::default(), level: LevelFacts::default(), rate: None }
    }

    /// A track whose bytes come from wherever `open` gets them: memory,
    /// the cache, or a download still in progress (see
    /// [`crate::growing`]). `open` is called for each reader of the track
    /// (playing it, analysing it, playing it again). `extension` is a
    /// hint for telling the format, as in a file's name.
    pub fn bytes(id: u64, open: BytesOpener, extension: Option<&str>) -> Self {
        let extension = extension.map(str::to_string);
        let open: Opener = Arc::new(move |rate| {
            let track = TrackDecoder::open(open()?, extension.as_deref())?;
            Ok(Box::new(FileSource::new(track, rate)?) as Box<dyn PcmSource>)
        });
        Self { id, open, analysis: None, tag: TrackTag::default(), level: LevelFacts::default(), rate: None }
    }

    /// A track that `open` makes a source for, however it does that.
    pub fn source(id: u64, open: Opener) -> Self {
        Self { id, open, analysis: None, tag: TrackTag::default(), level: LevelFacts::default(), rate: None }
    }

    pub fn with_analysis(mut self, analysis: Arc<TrackAnalysis>) -> Self {
        self.analysis = Some(analysis);
        self
    }

    pub fn with_tag(mut self, tag: TrackTag) -> Self {
        self.tag = tag;
        self
    }

    pub fn with_level(mut self, level: LevelFacts) -> Self {
        self.level = level;
        self
    }
}

#[derive(Clone)]
pub struct PlayerOptions {
    /// How tracks are joined. Its `leveling` flag is set by the engine
    /// from `leveling`.
    pub fades: FadeSettings,
    pub leveling: Leveling,
    pub ahead: AheadOptions,
    /// Seconds of rendered audio kept ready for the output, and the level
    /// at which the engine wakes to render more.
    pub output_buffer_secs: f32,
    pub output_refill_secs: f32,
    /// How long the output is kept open with nothing to hear, paused or
    /// at the end of the queue. Opening it again takes a moment, so not
    /// at once. `None` keeps it open.
    pub rest_after: Option<Duration>,
    /// How long playback goes undisturbed before audio is handed over
    /// far ahead, where that is allowed: see [`Player::set_power`].
    pub ahead_after: Duration,
    pub limiter: bool,
    pub rate_matching: RateMatching,
    /// Where it is kept, from one start of the application to the next, how
    /// long each output takes to begin when audio is handed over far ahead.
    pub known_outputs: Option<Arc<Namespace>>,
}

/// Whether the output is asked to run at the rate of what is played, so
/// that nothing has to convert it. It is only ever asked where a track
/// begins by itself: one that comes in under the track before it plays
/// at the rate that one has, converted if need be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RateMatching {
    /// The output stays at its own rate.
    #[default]
    Off,
    /// Asked when playback begins somewhere (a track is chosen, or the
    /// queue starts), and kept from there on.
    OnStart,
    /// Asked as well wherever one track follows another without
    /// overlapping it. The change takes a moment of silence between the
    /// two; tracks of one rate, as an album's are, still join without
    /// any.
    EachTrack,
}

impl Default for PlayerOptions {
    fn default() -> Self {
        Self {
            fades: FadeSettings::default(),
            leveling: Leveling::default(),
            ahead: AheadOptions::default(),
            output_buffer_secs: 1.0,
            output_refill_secs: 0.5,
            rest_after: Some(Duration::from_secs(5)),
            ahead_after: Duration::from_secs(10),
            limiter: true,
            rate_matching: RateMatching::Off,
            known_outputs: None,
        }
    }
}

/// Something the player reports. `index` is the track's place in the queue.
///
/// What is about a moment in the audio (`Started`, `NowPlaying`, `Ended`,
/// `TrackError`, `TrackDamaged`, `QueueEnded`) is sent when the listener
/// reaches that moment, not when the engine renders it, which is up to
/// the length of the output buffer earlier. After a seek or a skip, what
/// the engine had rendered ahead is never heard: a track that had both
/// started and ended in that stretch is not reported at all, nor is one
/// called off said to be `NowPlaying`, and anything else from it is sent
/// at once. So is `NowPlaying` for the track the
/// jump goes to, which is the one to show from then on; its `Started`
/// follows when its audio is heard, which may be a while if its data
/// is still on the way or there is no output.
#[derive(Clone, Debug, PartialEq)]
pub enum PlayerEvent {
    /// The track's first frame is heard.
    Started { id: u64, index: usize },
    /// The track became the one to show as playing. During a transition
    /// that is part-way through it; after a jump it is at once, before
    /// `Started`.
    NowPlaying { id: u64, index: usize },
    Ended { id: u64, index: usize },
    /// The track could not be opened, or broke off part-way. Playback
    /// goes on with the next one. `error.kind` says which: a missing
    /// file, a read that failed, a format that is not played, damage.
    TrackError { id: u64, index: usize, error: Error },
    /// The track played to its end, with this many stretches of damaged
    /// audio played as silence.
    TrackDamaged { id: u64, index: usize, gaps: u64 },
    /// Playback is waiting for a track's data, or has stopped waiting.
    Buffering { waiting: bool },
    /// Nothing is left to play.
    QueueEnded,
    /// How the track at `to` will follow the one before it.
    JoinPlanned { to: usize, plan: Box<Plan> },
    /// The output changed its sample rate and playback was rebuilt for it.
    RateChanged { rate: u32 },
    /// The output stopped working. Playback stays where it is, and goes on
    /// by itself when there is an output again.
    OutputLost { message: String },
    /// There is an output again after [`PlayerEvent::OutputLost`].
    OutputRestored { rate: u32 },
    /// Playback goes through another output than before, without having
    /// stopped: the listener chose one, or the system moved it.
    OutputMoved,
    /// Audio is handed over far ahead from here on, or not any more, and
    /// how that went: for a log.
    Ahead { note: String },
}

/// See [`Player::analysis_sink`]. Does nothing once the player is gone.
#[derive(Clone)]
pub struct AnalysisSink {
    status: Arc<Status>,
    engine: Thread,
}

impl AnalysisSink {
    pub fn set_analysis(&self, id: u64, analysis: Arc<TrackAnalysis>) {
        if let Ok(mut queue) = self.status.commands.lock() {
            queue.push_back(Command::SetAnalysis(id, analysis));
        }
        self.engine.unpark();
    }
}

/// Where playback is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    pub id: u64,
    pub index: usize,
    /// Frames into the track, at `rate`.
    pub frame: u64,
    pub rate: u32,
}

impl Position {
    pub fn seconds(&self) -> f64 {
        self.frame as f64 / self.rate.max(1) as f64
    }
}

/// What is done to the audio on its way from the track to the output, as
/// it is at this moment.
#[derive(Clone, Debug, PartialEq)]
pub struct Signal {
    /// The track that is heard.
    pub id: u64,
    /// The rate everything is played at.
    pub rate: u32,
    pub gain_db: f32,
    pub gain_from: GainSource,
    pub headroom_db: f32,
    /// Bands of the equalizer that do something, and its preamp; none
    /// while it is off.
    pub equalizer: Option<(usize, f32)>,
    /// Whether the enhancer is on: see [`Player::set_sparkle`].
    pub sparkle: bool,
    /// Whether the limiter is there to act, and the most it has turned
    /// anything down since this was last asked for, in dB.
    pub limiter: bool,
    pub limited_db: f32,
    /// The way into the next track, if one is planned that is not
    /// simply end to end: its kind and its length in seconds.
    pub join: Option<(String, f32)>,
    /// The engine changes no sample of the track as its source gives it.
    pub untouched: bool,
}

/// Counters for judging how much work playback takes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlayerStats {
    /// Times the engine thread woke up.
    pub engine_wakes: u64,
    /// Blocks rendered, and how many of them were a single track passed
    /// through untouched.
    pub blocks: u64,
    pub plain_blocks: u64,
    /// Times decoding threads woke to refill their buffers.
    pub decode_bursts: u64,
    pub output: OutputStats,
}

enum Command {
    SetQueue { items: Vec<QueueItem>, index: usize, frame: u64 },
    Append(Vec<QueueItem>),
    Pause,
    Resume,
    Seek(u64),
    Next,
    Jump(usize),
    Audition(f32),
    Stop,
    SetFades(FadeSettings),
    SetLeveling(Leveling),
    SetLevel(u64, LevelFacts),
    SetSpeed(f64, Option<u64>),
    SetAlbums(Option<bool>),
    SetPauseFades(f32, f32),
    Fade(f32, f32),
    Describe(Sender<Signal>),
    SetEqualizer(EqSettings),
    SetSparkle(SparkleSettings),
    SetLimiter(bool),
    SetHeadroom(f32),
    SetRateMatching(RateMatching),
    SetAnalysis(u64, Arc<TrackAnalysis>),
    SetPower(PowerUse),
    /// The volume was changed.
    Volume,
    SetUpcoming(Option<u64>, Vec<QueueItem>),
    Shutdown,
}

/// How much may be put off to save power: see [`Player::set_power`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerUse {
    /// The listener has the application in sight.
    pub in_sight: bool,
    /// Audio may be handed seconds ahead to hardware that plays it by
    /// itself, where there is such hardware, while out of sight.
    pub far_ahead: bool,
}

impl Default for PowerUse {
    fn default() -> Self {
        Self { in_sight: true, far_ahead: false }
    }
}

/// How long an output that broke while it was far ahead is only played
/// through in the ordinary way.
const AHEAD_AGAIN: Duration = Duration::from_secs(300);

impl Command {
    /// Whether the command changes what should be heard now, so that
    /// audio handed over ahead has to be taken back.
    fn is_heard_now(&self, in_sight: bool) -> bool {
        match self {
            Command::SetQueue { .. }
            | Command::Pause
            | Command::Resume
            | Command::Seek(_)
            | Command::Next
            | Command::Jump(_)
            | Command::Audition(_)
            | Command::Stop
            | Command::SetSpeed(..)
            | Command::Fade(..)
            | Command::Volume
            | Command::Shutdown => true,
            // Heard seconds later, unless somebody is trying them out, or
            // the hardware lets go of what it has without stopping.
            _ => in_sight && self.is_setting(),
        }
    }

    /// Whether it changes how the audio sounds from here on, which is
    /// worked into it before it waits to be played.
    fn is_setting(&self) -> bool {
        matches!(
            self,
            Command::SetEqualizer(_)
                | Command::SetSparkle(_)
                | Command::SetLimiter(_)
                | Command::SetHeadroom(_)
                | Command::SetLeveling(_)
        )
    }

    /// Whether playback goes on after it, so that audio handed over ahead
    /// only has to be replaced.
    fn plays_on(&self) -> bool {
        self.is_setting()
            || matches!(
                self,
                Command::SetQueue { .. }
                    | Command::Seek(_)
                    | Command::Next
                    | Command::Jump(_)
                    | Command::SetSpeed(..)
                    | Command::Volume
            )
    }
}

/// A point where the shown track or its position jumped: from output frame
/// `fed` on, queue entry `index` plays from `frame`.
#[derive(Clone, Copy)]
struct Marker {
    fed: u64,
    id: u64,
    index: usize,
    frame: u64,
    /// False once the queue has run out: the position stays at `frame`.
    moving: bool,
}

struct Status {
    commands: Mutex<VecDeque<Command>>,
    markers: Mutex<Vec<Marker>>,
    output: Mutex<Option<Arc<output::Shared>>>,
    rate: AtomicU64,
    paused: AtomicBool,
    /// The volume, as the bits of an `f32`; kept here so that it outlives
    /// an output that is rebuilt.
    volume: AtomicU32,
    engine_wakes: AtomicU64,
    blocks: AtomicU64,
    plain_blocks: AtomicU64,
    decode_bursts: AtomicU64,
}

impl Status {
    fn position(&self) -> Option<Position> {
        let shared = self.output.lock().ok()?.clone()?;
        // What a jump is dropping counts as gone already: the position is
        // where playback goes on, also while the output is not running.
        let cut = shared.cut_frames();
        let heard = shared.heard_frames().max(cut);
        let markers = self.markers.lock().ok()?;
        // A track is heard from its first frame on: up to there it is the
        // one before, if there is one since the jump.
        let since_cut = || markers.iter().filter(|m| m.fed >= cut);
        let marker = since_cut()
            .rev()
            .find(|m| m.fed < heard)
            .or(since_cut().next())
            .or(markers.iter().rev().find(|m| m.fed <= heard))
            .or(markers.first())?;
        Some(Position {
            id: marker.id,
            index: marker.index,
            frame: marker.frame + if marker.moving { heard.saturating_sub(marker.fed) } else { 0 },
            rate: self.rate.load(Ordering::Acquire) as u32,
        })
    }
}

/// Plays a queue of tracks. Dropping it stops playback.
pub struct Player {
    status: Arc<Status>,
    engine: Thread,
    thread: Option<JoinHandle<()>>,
    events: Receiver<PlayerEvent>,
}

impl Player {
    /// Starts the engine on `output`.
    pub fn new(output: Box<dyn Output>, options: PlayerOptions) -> Result<Self, Error> {
        let status = Arc::new(Status {
            commands: Mutex::new(VecDeque::new()),
            markers: Mutex::new(Vec::new()),
            output: Mutex::new(None),
            rate: AtomicU64::new(u64::from(output.rate())),
            paused: AtomicBool::new(false),
            volume: AtomicU32::new(1f32.to_bits()),
            engine_wakes: AtomicU64::new(0),
            blocks: AtomicU64::new(0),
            plain_blocks: AtomicU64::new(0),
            decode_bursts: AtomicU64::new(0),
        });
        let (tx, events) = channel();
        let (ready_tx, ready_rx) = channel();
        let for_engine = status.clone();
        let handle = thread::Builder::new()
            .name("rustyamp-engine".into())
            .spawn(move || match Engine::new(output, options, for_engine, tx) {
                Ok(mut engine) => {
                    let _ = ready_tx.send(Ok(()));
                    // Under load this thread must still get its turn in
                    // time to keep the output fed.
                    crate::threads::work_promptly();
                    engine.run();
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(Error::new(ErrorKind::Output, e)));
                }
            })
            .map_err(|e| Error::new(ErrorKind::Other, e.to_string()))?;
        ready_rx.recv().map_err(|_| Error::new(ErrorKind::Other, "the engine thread ended early"))??;
        Ok(Self { status, engine: handle.thread().clone(), thread: Some(handle), events })
    }

    fn send(&self, command: Command) {
        if matches!(
            command,
            Command::SetQueue { .. } | Command::Append(_) | Command::Jump(_) | Command::Next | Command::SetUpcoming(..)
        ) {
            // Audio is likely on its way: an output that waits for it
            // should not take the silence until then for the end.
            if let Some(shared) = self.status.output.lock().ok().and_then(|o| o.clone()) {
                shared.expect_audio();
            }
        }
        if let Ok(mut queue) = self.status.commands.lock() {
            queue.push_back(command);
        }
        self.engine.unpark();
    }

    /// Replaces the queue and plays `items[index]` from `frame`.
    pub fn set_queue(&self, items: Vec<QueueItem>, index: usize, frame: u64) {
        self.send(Command::SetQueue { items, index, frame });
    }

    /// Adds tracks to the end of the queue.
    pub fn append(&self, items: Vec<QueueItem>) {
        self.send(Command::Append(items));
    }

    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    pub fn resume(&self) {
        self.send(Command::Resume);
    }

    pub fn is_paused(&self) -> bool {
        self.status.paused.load(Ordering::Acquire)
    }

    /// Seeks in the track shown as playing, in frames at [`Player::rate`].
    pub fn seek(&self, frame: u64) {
        self.send(Command::Seek(frame));
    }

    pub fn seek_seconds(&self, seconds: f64) {
        self.seek((seconds.max(0.0) * self.rate() as f64) as u64);
    }

    /// Moves on to the next track now.
    pub fn next(&self) {
        self.send(Command::Next);
    }

    /// Plays the queue entry at `index` from its start.
    pub fn jump(&self, index: usize) {
        self.send(Command::Jump(index));
    }

    /// Skips ahead in the current track to `lead_secs` before the coming
    /// transition, to hear it without waiting for it.
    pub fn audition(&self, lead_secs: f32) {
        self.send(Command::Audition(lead_secs));
    }

    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    pub fn set_fades(&self, fades: FadeSettings) {
        self.send(Command::SetFades(fades));
    }

    /// Gives the analysis of every queued track with this `id`, when it
    /// was not known at the time the track was queued: the results of an
    /// [`Analyzer`](crate::analyzer::Analyzer), typically. The coming join
    /// is planned again with it unless that join is already audible; a
    /// track that is playing keeps the volume it was started with.
    pub fn set_analysis(&self, id: u64, analysis: Arc<TrackAnalysis>) {
        self.send(Command::SetAnalysis(id, analysis));
    }

    /// Replaces what comes after the track `after`: for an application that
    /// keeps the queue itself (its order, shuffling, repeating) and tells
    /// the engine only what comes next. `after` is the track that was last
    /// reported as playing; without it, that is the one heard now.
    ///
    /// The engine is up to a second ahead of what is heard, and some
    /// seconds more where hardware is handed audio far ahead. By its id it
    /// knows a track again that it has begun with, and that one goes on. If
    /// another is to come now, one that is coming in over the playing track
    /// goes again where the engine is, and the other comes in instead. What
    /// has gone further, up to being the one shown as playing, is reported
    /// when it is heard, unless playback goes back before that, and is then
    /// the application's to end.
    pub fn set_upcoming(&self, after: Option<u64>, items: Vec<QueueItem>) {
        self.send(Command::SetUpcoming(after, items));
    }

    /// Sets the volume: 1.0 leaves the audio untouched, 0.0 is silence.
    /// It is applied where the audio leaves for the device, so a change
    /// is heard within one device buffer, as a short ramp.
    pub fn set_volume(&self, volume: f32) {
        let volume = if volume.is_finite() { volume.clamp(0.0, 4.0) } else { 1.0 };
        self.status.volume.store(volume.to_bits(), Ordering::Release);
        if let Some(output) = self.status.output.lock().ok().and_then(|o| o.clone()) {
            output.set_volume(volume);
            if output.is_far_ahead() {
                self.send(Command::Volume);
            }
        }
    }

    /// Says how much may be put off to save power. Out of sight, the
    /// output takes more audio at a time where it can, and may have it
    /// handed over seconds ahead. Pausing, seeking and skipping stay
    /// immediate.
    pub fn set_power(&self, power: PowerUse) {
        self.send(Command::SetPower(power));
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.status.volume.load(Ordering::Acquire))
    }

    /// Takes effect on what is playing, without a click.
    pub fn set_leveling(&self, leveling: Leveling) {
        self.send(Command::SetLeveling(leveling));
    }

    /// Changes what is known of the loudness of the track called `id`,
    /// wherever it is in the queue: for a caller that learns a gain
    /// late, or that chooses between a track's gain and its album's by
    /// what the track is played among. One that is playing glides to
    /// its new gain.
    pub fn set_level(&self, id: u64, level: LevelFacts) {
        self.send(Command::SetLevel(id, level));
    }

    /// The speed the tracks play at. Their sources are made by the caller
    /// to play at it (see [`crate::speed::Speeded`]); the player has to
    /// know, because the joins between tracks are planned from the
    /// tracks as they were made. `frame` is where in the track that is
    /// heard to go on from, counted at the new speed.
    pub fn set_speed(&self, speed: f64, frame: Option<u64>) {
        self.send(Command::SetSpeed(speed, frame));
    }

    /// Whether the queue is whole albums in order, which are played
    /// without fades, for a caller that hands over only part of its
    /// queue. `None` has the player judge by what it has.
    pub fn set_albums(&self, albums: Option<bool>) {
        self.send(Command::SetAlbums(albums));
    }

    /// Over how many seconds a pause fades out and playing on fades in.
    /// 0 is the few milliseconds it takes not to click. The start of a
    /// track is never faded in.
    pub fn set_pause_fades(&self, out: f32, back_in: f32) {
        self.send(Command::SetPauseFades(out, back_in));
    }

    /// Fades everything to silence (0) or back (1) over `secs`, while
    /// playback goes on: for going to sleep.
    pub fn fade(&self, to: f32, secs: f32) {
        self.send(Command::Fade(to, secs));
    }

    /// What is being done to the audio; `None` when nothing plays.
    pub fn signal(&self) -> Option<Signal> {
        let (tell, told) = channel();
        self.send(Command::Describe(tell));
        told.recv_timeout(Duration::from_millis(500)).ok()
    }

    /// The equalizer, which acts on everything that is played, after
    /// the tracks have been mixed and before the limiter.
    pub fn set_equalizer(&self, settings: EqSettings) {
        self.send(Command::SetEqualizer(settings));
    }

    /// The enhancer, which comes after the equalizer and before the
    /// limiter. Off, it leaves the audio alone.
    pub fn set_sparkle(&self, settings: SparkleSettings) {
        self.send(Command::SetSparkle(settings));
    }

    /// Turns everything down by `db` (0 or less), ahead of the
    /// equalizer: room for loud tracks when nothing levels them.
    pub fn set_headroom(&self, db: f32) {
        self.send(Command::SetHeadroom(db));
    }

    /// Whether the limiter holds what would go past full scale. Off,
    /// such audio is left for the output to clip.
    pub fn set_limiter(&self, on: bool) {
        self.send(Command::SetLimiter(on));
    }

    /// Has the engine look at its output now and not at its next turn:
    /// for when another output has been chosen through the device's
    /// control.
    pub fn look_at_output(&self) {
        self.engine.unpark();
    }

    /// Whether the output follows the rate of what is played: see
    /// [`RateMatching`]. A change is taken up where the next track
    /// begins by itself; turned off, the output goes back to its own
    /// rate at once.
    pub fn set_rate_matching(&self, matching: RateMatching) {
        self.send(Command::SetRateMatching(matching));
    }

    /// What has happened since the last look.
    /// A handle for giving the player what analysis has found from
    /// another thread, as [`Player::set_analysis`] does from this one.
    pub fn analysis_sink(&self) -> AnalysisSink {
        AnalysisSink { status: self.status.clone(), engine: self.engine.clone() }
    }

    /// Takes the events away to be read elsewhere, on another thread for
    /// instance; [`Player::events`] gives none after this.
    pub fn take_events(&mut self) -> Receiver<PlayerEvent> {
        std::mem::replace(&mut self.events, channel().1)
    }

    pub fn events(&self) -> &Receiver<PlayerEvent> {
        &self.events
    }

    /// The rate the engine and its output run at.
    pub fn rate(&self) -> u32 {
        self.status.rate.load(Ordering::Acquire) as u32
    }

    /// What the listener is hearing now: buffered audio and the output's
    /// own delay are taken into account.
    pub fn position(&self) -> Option<Position> {
        self.status.position()
    }

    /// [`Player::position`] and [`Player::is_paused`] for another thread.
    /// It keeps nothing playing: once the player is gone the place stands.
    pub fn place_reader(&self) -> impl Fn() -> Option<(Position, bool)> + Send + Sync + 'static {
        let status = self.status.clone();
        move || Some((status.position()?, status.paused.load(Ordering::Acquire)))
    }

    pub fn stats(&self) -> PlayerStats {
        let output = self.status.output.lock().ok().and_then(|o| o.as_ref().map(|s| s.stats())).unwrap_or_default();
        PlayerStats {
            engine_wakes: self.status.engine_wakes.load(Ordering::Relaxed),
            blocks: self.status.blocks.load(Ordering::Relaxed),
            plain_blocks: self.status.plain_blocks.load(Ordering::Relaxed),
            decode_bursts: self.status.decode_bursts.load(Ordering::Relaxed),
            output,
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.send(Command::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// A deck the mixer may still report on: which track it was playing.
#[derive(Clone, Copy)]
struct DeckNote {
    deck: u64,
    index: usize,
    id: u64,
    /// The queue it belongs to; a new queue makes the index meaningless.
    queue: u64,
}

/// Something to report once the listener has got to it.
struct Timed {
    /// The track to start at another rate once this has been reached,
    /// instead of reporting anything.
    switch: Option<usize>,
    /// The output frame it belongs to.
    due: u64,
    /// The deck it is about, for the events that are about one.
    deck: Option<u64>,
    event: PlayerEvent,
}

/// A track handed to the mixer.
struct Lined {
    /// The name this deck goes by in the mixer; never used twice.
    deck: u64,
    index: usize,
    probe: AheadProbe,
    /// Decoding bursts already added to the statistics.
    counted: u64,
}

struct Engine {
    rate: u32,
    /// The output plays at the pace of time, so waiting must be covered.
    realtime: bool,
    options: PlayerOptions,
    status: Arc<Status>,
    events: Sender<PlayerEvent>,
    output: Box<dyn Output>,
    drain: SharedDrain,
    feed: Feed,
    mixer: QueueMixer,
    /// See [`PlayerOptions::rest_after`]: whether the output has been let
    /// go of, and since when there has been nothing to hear.
    resting: bool,
    silent_since: Option<Instant>,
    power: PowerUse,
    /// The output has yet to be told that it is in sight again.
    to_shorten: bool,
    /// When it came into sight.
    sight_since: Instant,
    /// Playback goes on after a pause that the output was let go of in.
    resume_ahead: bool,
    /// How often the output broke while it was far ahead, and until when,
    /// by [`uptime`], that is not tried again.
    broke_ahead: u32,
    /// Another way of playing was started beside the one there is: since
    /// when. And whether that is not to be tried (again).
    beside: Option<Instant>,
    no_beside: bool,
    not_ahead_until: Duration,
    /// The output has audio handed over seconds ahead.
    far_ahead: bool,
    /// Since when it could be.
    calm_since: Option<Instant>,
    /// Whether the output is ready for it, once asked: `false` where it
    /// cannot be had.
    ahead_ready: Option<bool>,
    limiter: Limiter,
    /// Whether the limiter holds anything down: see [`Player::set_limiter`].
    limiting: bool,
    equalizer: Equalizer,
    /// See [`Player::set_sparkle`]; what it is set to is kept, to set it
    /// up afresh.
    sparkle: Sparkle,
    sparkle_set: SparkleSettings,
    /// See [`Player::set_headroom`].
    headroom: SmoothGain,
    /// What the equalizer is set to, to set it up again at another rate.
    eq: EqSettings,
    /// The gain each open track is played at, by its deck: changed
    /// when the leveling is.
    deck_gains: Vec<(u64, Arc<AtomicU32>)>,
    block: Vec<f32>,
    queue: Vec<QueueItem>,
    /// The queue is whole albums in order, which are played gapless and
    /// leveled as albums.
    queue_is_albums: bool,
    /// Changes whenever the queue is replaced, so mixer events from an old
    /// queue are not mistaken for the new one's.
    generation: u64,
    decks: Vec<DeckNote>,
    deck_serial: u64,
    current: Option<Lined>,
    next: Option<Lined>,
    last_ended: Option<usize>,
    /// The tracks in the queue that had begun when they were taken out of
    /// it. They go when playback goes back to before them.
    called_off: Range<usize>,
    /// Playback was stopped on purpose.
    halted: bool,
    paused: bool,
    /// No audio has been rendered since playback (re)started.
    starting: bool,
    /// Frames fed when playback last jumped; what was fed before is dropped.
    cut_fed: u64,
    /// The output frame up to which tracks were faded or mixed.
    mixed_until: u64,
    /// The output is gone and has been reported so.
    output_lost: bool,
    /// Frames of silence a fresh limiter still has to give before audio.
    lead: usize,
    /// Frames the limiter still holds of the last track of the queue, to
    /// be played out before the queue is said to have ended.
    tail: usize,
    held_since: Option<Instant>,
    hold_reported: bool,
    /// Since when a track has not got going for want of its data.
    slow_start: Option<Instant>,
    idle: bool,
    /// What is waiting to be reported, in order.
    timed: VecDeque<Timed>,
    /// The output frame at which the last track of the queue ended.
    end_due: u64,
    /// Frames of the block being rendered that are before the present
    /// moment in the mixer.
    partial: u64,
    /// When the first of `timed` (told by its frame) should be heard.
    expected: Option<(u64, Instant)>,
    /// What had been heard at the last look, to tell an output that has
    /// stopped taking audio.
    last_heard: u64,
    /// The rate last asked of the output, to match a track.
    asked: Option<u32>,
    /// The track that is not lined up behind the current one because the
    /// output is to change rate between the two.
    switch_after: Option<usize>,
    /// The track to start now, the one before it having been heard out.
    switch_now: Option<usize>,
    /// See [`Player::set_speed`].
    speed: f64,
    /// See [`Player::set_albums`].
    albums: Option<bool>,
    /// See [`Player::set_pause_fades`] and [`Player::fade`].
    pause_fades: (f32, f32),
    fade: (f32, f32),
    /// The way into the track that is lined up.
    join: Option<(String, f32)>,
}

impl Engine {
    fn new(
        output: Box<dyn Output>,
        options: PlayerOptions,
        status: Arc<Status>,
        events: Sender<PlayerEvent>,
    ) -> Result<Self, String> {
        let rate = output.rate();
        let (feed, drain) = output::buffer(rate, options.output_buffer_secs, options.output_refill_secs, thread::current());
        if let Ok(mut slot) = status.output.lock() {
            feed.shared().set_volume(f32::from_bits(status.volume.load(Ordering::Acquire)));
            *slot = Some(feed.shared());
        }
        feed.set_finished(true);
        let mut limiter = Limiter::new(rate);
        limiter.enabled = options.limiter;
        let mut options = options;
        options.fades.leveling = options.leveling.mode != LevelMode::Off;
        let mut engine = Self {
            rate,
            realtime: output.realtime(),
            options,
            status,
            events,
            output,
            drain: Arc::new(Mutex::new(drain)),
            feed,
            mixer: QueueMixer::new(rate),
            limiter,
            limiting: true,
            equalizer: Equalizer::new(rate),
            sparkle: Sparkle::new(rate),
            sparkle_set: SparkleSettings::default(),
            headroom: SmoothGain::new(1.0),
            eq: EqSettings::default(),
            deck_gains: Vec::new(),
            block: vec![0.0; BLOCK_FRAMES * CHANNELS],
            queue: Vec::new(),
            queue_is_albums: false,
            generation: 0,
            decks: Vec::new(),
            deck_serial: 0,
            current: None,
            next: None,
            last_ended: None,
            called_off: 0..0,
            halted: false,
            paused: false,
            starting: true,
            cut_fed: 0,
            mixed_until: 0,
            output_lost: false,
            lead: 0,
            tail: 0,
            held_since: None,
            hold_reported: false,
            slow_start: None,
            idle: true,
            timed: VecDeque::new(),
            end_due: 0,
            partial: 0,
            expected: None,
            last_heard: 0,
            asked: None,
            switch_after: None,
            switch_now: None,
            speed: 1.0,
            albums: None,
            pause_fades: (0.0, 0.0),
            fade: (1.0, 0.0),
            join: None,
            resting: false,
            silent_since: None,
            power: PowerUse::default(),
            to_shorten: false,
            sight_since: Instant::now(),
            resume_ahead: false,
            broke_ahead: 0,
            beside: None,
            no_beside: false,
            not_ahead_until: Duration::ZERO,
            far_ahead: false,
            calm_since: None,
            ahead_ready: None,
        };
        engine.output.start(engine.drain.clone())?;
        Ok(engine)
    }

    /// Works out what kind of queue this is, after it has changed.
    fn judge_queue(&mut self) {
        let tags: Vec<TrackTag> = self.queue.iter().map(|item| item.tag.clone()).collect();
        self.queue_is_albums = self.albums.unwrap_or_else(|| is_consecutive_albums(&tags));
    }

    /// Tells the output how to fade: a new one knows nothing of it.
    fn tell_fades(&self) {
        let frames = |secs: f32| if secs.is_finite() { (secs.clamp(0.0, 600.0) * self.rate as f32) as u32 } else { 0 };
        let shared = self.feed.shared();
        shared.set_pause_fades(frames(self.pause_fades.0), frames(self.pause_fades.1));
        shared.fade(self.fade.0, frames(self.fade.1));
    }

    fn renew_sparkle(&mut self) {
        self.sparkle = Sparkle::new(self.rate);
        self.sparkle.apply(self.sparkle_set);
    }

    fn describe(&self) -> Option<Signal> {
        if self.idle {
            return None;
        }
        let (index, _, _) = self.heard()?;
        let (gain_db, gain_from) = self.gain(index);
        let headroom_db = crate::dsp::lin_to_db(self.headroom.target());
        let eq = !self.equalizer.is_idle();
        let bands = self.eq.bands.iter().filter(|band| band.gain_db != 0.0).count();
        Some(Signal {
            id: self.queue[index].id,
            rate: self.rate,
            gain_db,
            gain_from,
            headroom_db,
            equalizer: eq.then_some((bands, self.eq.preamp_db)),
            sparkle: self.sparkle_set.on,
            limiter: self.options.limiter && self.limiting,
            limited_db: 0.0,
            join: self.join.clone().filter(|_| self.next.is_some()),
            untouched: gain_db == 0.0
                && !eq
                && self.sparkle.is_idle()
                && self.headroom.target() == 1.0
                && self.mixer.is_plain(BLOCK_FRAMES as u64),
        })
    }

    fn emit(&self, event: PlayerEvent) {
        let _ = self.events.send(event);
    }

    /// The output frame of a moment `age` frames back in what the mixer
    /// has rendered.
    fn output_frame(&self, age: u64) -> u64 {
        (self.feed.fed_frames() + self.limiter_holds() + self.partial).saturating_sub(age)
    }

    /// Reports something that happened in the mixer `age` frames ago, once
    /// the listener gets there.
    fn emit_heard(&mut self, deck: Option<u64>, age: u64, event: PlayerEvent) {
        let due = self.output_frame(age);
        self.timed.push_back(Timed { switch: None, due, deck, event });
    }

    /// What the output has taken, and what of that has been heard.
    fn taken_and_heard(&self) -> (u64, u64) {
        let shared = self.feed.shared();
        let taken = shared.taken_frames().max(self.cut_fed);
        (taken, shared.heard_frames().max(self.cut_fed))
    }

    /// Sends what the listener has reached.
    fn release(&mut self) {
        if self.timed.is_empty() {
            return;
        }
        let (taken, heard) = self.taken_and_heard();
        // Without counting what a jump dropped as heard: for telling
        // whether the audio after the jump has begun.
        let shared = self.feed.shared();
        let really_taken = shared.taken_frames();
        let really_heard = really_taken.saturating_sub(shared.latency_frames());
        let now = Instant::now();

        while let Some(first) = self.timed.front() {
            // A track has started when its first frame has been heard,
            // not when the one before it has: after a jump that may be a
            // while, if its data is still on the way. A track that is
            // over already (it could not be opened, say) has nothing to
            // wait for.
            let starting = matches!(first.event, PlayerEvent::Started { .. });
            let over_already = || {
                self.timed.iter().any(|t| {
                    t.deck == first.deck && t.due <= first.due && matches!(t.event, PlayerEvent::Ended { .. })
                })
            };
            let (need, taken, heard) =
                if starting { (first.due + 1, really_taken, really_heard) } else { (first.due, taken, heard) };
            let reached = heard >= need || (starting && over_already());
            // At the end of the queue the output takes nothing more, and
            // its own delay can only be waited out. Far ahead there is a
            // clock that says what is heard, once it is.
            let waited_out = !shared.is_far_ahead()
                && taken >= need
                && self.expected.is_some_and(|(due, at)| due == first.due && now >= at);
            if !reached && !waited_out {
                break;
            }
            if let Some(timed) = self.timed.pop_front() {
                match timed.switch {
                    Some(index) => self.switch_now = Some(index),
                    None => {
                        if matches!(timed.event, PlayerEvent::NowPlaying { .. }) {
                            shared.set_reported(timed.due + 1);
                        }
                        let _ = self.events.send(timed.event);
                    }
                }
            }
        }
    }

    /// How long until the next thing to report is heard.
    fn next_report(&mut self) -> Option<Duration> {
        let due = self.timed.front()?.due;
        if (self.paused && self.feed.shared().is_quiet()) || self.output_lost {
            // Nothing moves; a command or the output wakes the engine.
            self.expected = None;
            return None;
        }
        let (taken, heard) = self.taken_and_heard();
        let stalled = std::mem::replace(&mut self.last_heard, heard) == heard;
        if !self.realtime {
            return Some(Duration::from_millis(5));
        }
        let for_frames = |frames: u64| Duration::from_secs_f64(frames as f64 / f64::from(self.rate.max(1)));
        // The output's delay counts from when it has taken the audio. It is
        // not known any earlier, where the output has only just begun. Far
        // ahead there is a clock instead, and nothing may be taken for long.
        let to_take = taken < due && !self.feed.shared().is_far_ahead();
        let wait = for_frames(due.saturating_sub(if to_take { taken } else { heard }));
        if taken < due {
            self.expected = None;
        } else if self.expected.is_none_or(|(of, _)| of != due) {
            self.expected = Some((due, Instant::now() + wait));
        }
        Some(wait.max(Duration::from_millis(if stalled { 100 } else { 3 })))
    }

    /// After a jump: nothing the engine had rendered ahead will be heard.
    /// A track that started and ended in that stretch is not reported, nor
    /// is one shown that was called off before the listener got that far;
    /// what else was waiting is sent now, the track to show included,
    /// except that the track the jump goes to is said to have started
    /// when it is heard.
    fn settle_reports(&mut self) {
        let started: Vec<u64> = self
            .timed
            .iter()
            .filter(|t| matches!(t.event, PlayerEvent::Started { .. }))
            .filter_map(|t| t.deck)
            .collect();
        let unheard: Vec<u64> = self
            .timed
            .iter()
            .filter(|t| matches!(t.event, PlayerEvent::Ended { .. }))
            .filter_map(|t| t.deck)
            .filter(|deck| started.contains(deck))
            .collect();
        self.timed.retain(|t| {
            let about_playing = matches!(
                t.event,
                PlayerEvent::Started { .. } | PlayerEvent::NowPlaying { .. } | PlayerEvent::Ended { .. }
            );
            !(about_playing && t.deck.is_some_and(|deck| unheard.contains(&deck)))
        });
        let live = [self.current.as_ref().map(|l| l.deck), self.next.as_ref().map(|l| l.deck)];
        let cut = self.cut_fed;
        let mut waiting = VecDeque::new();
        for mut timed in self.timed.drain(..) {
            let starting = matches!(timed.event, PlayerEvent::Started { .. });
            let gone = timed.deck.is_some() && !live.contains(&timed.deck);
            if gone && matches!(timed.event, PlayerEvent::NowPlaying { .. }) {
                continue;
            }
            if starting && timed.deck.is_some() && live.contains(&timed.deck) {
                timed.due = cut;
                waiting.push_back(timed);
            } else {
                let _ = self.events.send(timed.event);
            }
        }
        self.timed = waiting;
        self.expected = None;
    }


    /// The queue index a mixer id stands for, if it is from this queue.
    fn index_of(&self, mixer_id: u64) -> Option<usize> {
        self.decks.iter().find(|d| d.deck == mixer_id && d.queue == self.generation).map(|d| d.index)
    }

    /// The track's length in frames at the engine's rate.
    fn frames_of(&self, item: &QueueItem) -> u64 {
        match item.analysis.as_ref() {
            // Never faded, and shorter than it was made when its pauses
            // are cut: it ends where it ends.
            _ if item.tag.long_form => UNKNOWN_FRAMES,
            Some(a) if a.profile.rate == self.rate && self.speed == 1.0 => a.profile.frames_total,
            Some(a) if a.profile.rate > 0 => {
                let rate = f64::from(self.rate) / f64::from(a.profile.rate);
                (a.profile.frames_total as f64 * rate / self.speed) as u64
            }
            _ => UNKNOWN_FRAMES,
        }
    }

    /// The leveling gain for the track at `index`, in dB.
    fn gain_db(&self, index: usize) -> f32 {
        self.gain(index).0
    }

    fn gain(&self, index: usize) -> (f32, GainSource) {
        let item = &self.queue[index];
        let mut facts = item.level;
        if let Some(analysis) = item.analysis.as_ref() {
            facts.measured_lufs = facts.measured_lufs.or(analysis.profile.loudness_lufs);
            facts.measured_peak = facts.measured_peak.or(analysis.profile.peak);
        }
        self.options.leveling.gain_db(&facts, self.queue_is_albums)
    }

    /// Has the tracks on the mixer glide to what their gains are now.
    fn follow_gains(&mut self) {
        for (deck, now) in &self.deck_gains {
            let Some(note) = self.decks.iter().find(|d| d.deck == *deck && d.queue == self.generation) else {
                continue;
            };
            if note.index < self.queue.len() {
                let gain = 10f32.powf(self.gain_db(note.index) / 20.0);
                now.store(gain.to_bits(), Ordering::Relaxed);
            }
        }
    }

    fn open(&mut self, index: usize) -> (Box<dyn PcmSource>, Lined) {
        let (open, rate) = (self.queue[index].open.clone(), self.rate);
        // At 0 dB the audio is left exactly as it is.
        let gain = Arc::new(AtomicU32::new(10f32.powf(self.gain_db(index) / 20.0).to_bits()));
        let source = DecodeAhead::start(rate, self.options.ahead, move || open(rate));
        self.deck_serial += 1;
        let deck = self.deck_serial;
        self.decks.push(DeckNote { deck, index, id: self.queue[index].id, queue: self.generation });
        // Those whose track has been let go are forgotten.
        self.deck_gains.retain(|(_, gain)| Arc::strong_count(gain) > 1);
        self.deck_gains.push((deck, gain.clone()));
        let lined = Lined { deck, index, probe: source.probe(), counted: 0 };
        // Turned up or down on this side of what is decoded ahead, so
        // that a change of leveling is heard at once.
        (Box::new(Leveled::new(Box::new(source), gain, rate)), lined)
    }

    /// Drops what is buffered for the output, after a jump of any kind.
    fn cut(&mut self) {
        self.release();
        // The output fades out by itself before it drops what it holds.
        self.mixer.drop_cut_tail();
        // From the middle of a track the audio fades in; a track's own
        // start is played as it is.
        let part_way = self.mixer.shown_position().is_some_and(|(_, frame)| frame > 0);
        self.feed.flush_into(part_way);
        self.cut_fed = self.feed.fed_frames();
        // Notes about audio that will not be heard now are of no use, and
        // where playback goes on from is known at once.
        if let Ok(mut markers) = self.status.markers.lock() {
            markers.retain(|m| m.fed < self.cut_fed);
        }
        // Silence until the new audio is ready is expected, not a fault.
        self.feed.set_pending(true);
        self.limiter = Limiter::new(self.rate);
        self.limiter.enabled = self.options.limiter;
        self.limiter.set_limiting(self.limiting);
        self.lead = self.limiter.latency();
        if !self.sparkle.is_idle() {
            // Nothing of what was playing rings on into what comes now.
            self.renew_sparkle();
        }
        self.tail = 0;
        self.starting = true;
        self.partial = 0;
        self.release_hold();
        self.mark();
        // What the jump itself ended and started is known to the mixer
        // already.
        self.handle_mixer_events();
        self.settle_reports();
    }

    /// Plays from `index` now, dropping what was buffered before.
    fn play(&mut self, index: usize, frame: u64) {
        if index < self.called_off.start {
            self.queue.drain(std::mem::take(&mut self.called_off));
            self.generation += 1;
            self.judge_queue();
        }
        if index >= self.queue.len() {
            self.retire_counts();
            self.mixer.stop();
            self.current = None;
            self.next = None;
            self.halted = true;
            self.cut();
            // Report what the stop ended.
            self.handle_mixer_events();
            return;
        }
        let (ask, rate) = self.rate_for(index);
        if rate != self.rate {
            // The output is to run at this track's rate. `frame` counts
            // at the rate there is now.
            let begun = self.restart_at(ask, rate, Some((index, frame)), true);
            self.settle(begun, rate);
            return;
        }
        self.asked = ask;
        self.output.ask_rate(ask);
        self.start(index, frame);
        self.cut();
    }

    /// What to ask the output for when the track at `index` begins by
    /// itself, and the rate that gives.
    fn rate_for(&mut self, index: usize) -> (Option<u32>, u32) {
        let ask = match self.options.rate_matching {
            RateMatching::Off => None,
            // A track that does not say stays at what there is.
            _ => self.queue.get(index).and_then(|item| item.rate).or(self.asked),
        };
        if ask == self.asked {
            return (ask, self.rate);
        }
        (ask, self.output.rate_if_asked(ask))
    }

    /// Whether the queue is between two tracks, waiting for the first to
    /// be heard out before the output changes rate for the second.
    fn switch_pending(&self) -> bool {
        self.switch_now.is_some() || self.timed.iter().any(|t| t.switch.is_some())
    }

    /// Reports how a restart of the output went.
    fn settle(&mut self, begun: Result<(), String>, rate: u32) {
        match begun {
            Ok(()) if std::mem::take(&mut self.output_lost) => self.emit(PlayerEvent::OutputRestored { rate }),
            Ok(()) => {}
            Err(message) => self.lost(message),
        }
    }

    /// The last track of the queue that has begun on the mixer, which is
    /// ahead of what is heard.
    fn last_begun(&self) -> Option<usize> {
        let coming_in = self.next.as_ref().filter(|_| self.mixer.next_position().is_some_and(|(_, at)| at > 0));
        coming_in.or(self.current.as_ref()).map(|lined| lined.index).or(self.last_ended)
    }

    /// Where the track `id` is, which was the last to be reported as
    /// playing. That may be a moment ago: it is the one heard, or before it.
    /// It is after it only where an output has put its clock back since.
    fn place_of(&self, id: Option<u64>) -> Option<usize> {
        let (heard, _, _) = self.heard()?;
        let begun = self.queue.get(..=self.last_begun().map_or(heard, |last| last.max(heard)))?;
        let is = |item: &QueueItem| Some(item.id) == id;
        begun[..=heard].iter().rposition(is).or_else(|| begun.iter().position(is)).or(Some(heard))
    }

    /// How many tracks have begun after the one at `after`, and how many of
    /// `items`, which are to follow it, are those.
    fn begun_of(&self, items: &[QueueItem], after: Option<usize>) -> (usize, usize) {
        let Some((after, last)) = after.zip(self.last_begun()) else { return (0, 0) };
        let begun = self.queue.get(after + 1..=last).unwrap_or(&[]);
        let same = begun.iter().zip(items).take_while(|(begun, item)| begun.id == item.id).count();
        (begun.len(), same)
    }

    /// Puts `items` after the track at `after`, as far as that can still
    /// be: the engine is ahead of what is heard.
    fn set_upcoming(&mut self, after: Option<usize>, mut items: Vec<QueueItem>) {
        let (begun, same) = self.begun_of(&items, after);
        // One that is only coming in goes again, if it is not to come now.
        if self.next.is_some() && same < begun && self.mixer.drop_next() {
            self.next = None;
        }
        // What else has begun stays, and is not to come again.
        items.drain(..same);
        let keep = match (self.current.as_ref(), self.next.as_ref()) {
            (Some(current), Some(_)) if !self.mixer.clear_next() => current.index + 2,
            (Some(current), _) => current.index + 1,
            (None, _) => self.last_ended.map_or(0, |i| i + 1).min(self.queue.len()),
        };
        if self.next.as_ref().is_some_and(|n| n.index >= keep) {
            self.next = None;
        }
        let was = self.queue.len();
        self.queue.truncate(keep);
        self.queue.extend(items);
        self.called_off = after.map_or(0..0, |after| after + 1 + same..keep);
        self.judge_queue();
        if self.has_run_out()
            && !self.halted
            && keep < self.queue.len()
            && keep == was
            && !self.switch_pending()
        {
            self.carry_on(keep);
        } else {
            self.line_up();
        }
    }

    /// Goes on with the track at `index` after the queue had run out. What
    /// is still to be heard of the track before is heard.
    fn carry_on(&mut self, index: usize) {
        let end = |t: &Timed| matches!(t.event, PlayerEvent::QueueEnded);
        if self.tail == 0 && !self.timed.iter().any(end) {
            self.play(index, 0);
        } else if self.rate_for(index).1 == self.rate {
            self.timed.retain(|t| !end(t));
            self.start(index, 0);
        } else if let Some(ending) = self.timed.iter_mut().find(|t| end(t)) {
            ending.switch = Some(index);
        } else {
            self.switch_after = Some(index);
        }
    }

    /// Whether all of the queue has been rendered, if not to the last of
    /// what the limiter holds.
    fn has_run_out(&self) -> bool {
        self.current.is_none() && (self.idle || self.tail > 0)
    }

    /// Puts the track at `index` on the mixer as the current one.
    fn start(&mut self, index: usize, frame: u64) {
        self.retire_counts();
        self.halted = false;
        self.switch_after = None;
        self.switch_now = None;
        self.timed.retain(|t| t.switch.is_none());
        let (source, lined) = self.open(index);
        let total = self.frames_of(&self.queue[index]);
        self.mixer.play_now(lined.deck, source, total);
        if frame > 0 {
            self.mixer.seek_current(frame);
        }
        self.current = Some(lined);
        self.next = None;
        self.idle = false;
        self.feed.set_finished(false);
        self.line_up();
    }

    /// Hands the mixer the track after the current one, with the plan for
    /// getting there.
    fn line_up(&mut self) {
        let Some(current) = self.current.as_ref().map(|c| c.index) else { return };
        let index = current + 1;
        if self.next.is_some() || index >= self.queue.len() || self.switch_after == Some(index) {
            return;
        }
        let (gain_from, gain_to) = (self.gain_db(current), self.gain_db(index));
        let (from, to) = (&self.queue[current], &self.queue[index]);
        let plan = match (from.analysis.as_ref(), to.analysis.as_ref()) {
            (Some(a), Some(b)) => plan_join(
                &self.options.fades,
                self.queue_is_albums,
                &JoinTrack { analysis: a, tag: &from.tag, gain_db: gain_from },
                &JoinTrack { analysis: b, tag: &to.tag, gain_db: gain_to },
            ),
            _ => Plan::default(),
        }
        .at_speed(self.speed);
        if self.options.rate_matching == RateMatching::EachTrack && plan.overlap <= 0.0 {
            // It begins by itself: at its own rate, if the output has
            // it. It is started when the current one has been heard out.
            if self.rate_for(index).1 != self.rate {
                self.switch_after = Some(index);
                return;
            }
        }
        let (source, lined) = self.open(index);
        let total = self.frames_of(&self.queue[index]);
        let planned = Box::new(plan.clone());
        self.join = (plan.overlap > 0.0).then(|| (plan.kind.clone(), plan.overlap));
        if self.mixer.set_next(lined.deck, source, total, plan) {
            self.next = Some(lined);
            self.emit(PlayerEvent::JoinPlanned { to: index, plan: planned });
        }
    }

    /// Brings the count of decoding bursts up to date.
    fn retire_counts(&mut self) {
        for lined in self.current.iter_mut().chain(self.next.iter_mut()) {
            let bursts = lined.probe.bursts();
            self.status.decode_bursts.fetch_add(bursts - lined.counted, Ordering::Relaxed);
            lined.counted = bursts;
        }
    }

    fn release_hold(&mut self) {
        self.slow_start = None;
        if self.held_since.take().is_some() {
            self.feed.set_hold(false);
        }
        if self.hold_reported {
            self.hold_reported = false;
            self.emit(PlayerEvent::Buffering { waiting: false });
        }
    }

    fn apply(&mut self, command: Command) -> bool {
        let was_ahead = self.far_ahead;
        let taken_back = self.take_back_for(&command);
        if !taken_back && command.is_heard_now(self.power.in_sight) {
            self.come_back(matches!(command, Command::Pause));
        }
        let again = command.is_setting() && was_ahead && (taken_back || !self.far_ahead);
        // Whether the next track is to wait for a change of rate is
        // worked out again with what the command leaves.
        self.switch_after = None;
        match command {
            Command::SetQueue { items, index, frame } => {
                self.queue = items;
                self.called_off = 0..0;
                self.judge_queue();
                self.generation += 1;
                self.play(index, frame);
            }
            Command::Append(items) => {
                self.queue.extend(items);
                self.judge_queue();
                // Carry on if the queue had run out; otherwise the new
                // tracks may include the one to line up next.
                let after = self.last_ended.map_or(0, |i| i + 1);
                if self.has_run_out() && !self.halted && after < self.queue.len() && !self.switch_pending() {
                    self.carry_on(after);
                } else {
                    self.line_up();
                }
            }
            Command::Pause | Command::Resume => {
                self.paused = matches!(command, Command::Pause);
                self.status.paused.store(self.paused, Ordering::Release);
                self.feed.set_paused(self.paused);
                self.resume_ahead = !self.paused && self.resting;
            }
            // The engine renders ahead of what is heard, by up to the length
            // of the output buffer, and may already be in the next track or
            // in a transition the listener has not reached. Seeking and
            // skipping go by what is heard.
            Command::Seek(frame) => match self.heard() {
                Some((index, _, _)) if self.shown_index() != Some(index) => self.play(index, frame),
                _ => {
                    if self.mixer.seek_current(frame) {
                        self.cut();
                    }
                }
            },
            Command::Next => {
                let heard = self.heard();
                let after = heard.map(|(index, _, _)| index + 1).or(self.shown_index().map(|i| i + 1)).unwrap_or(0);
                // How far into the track after this one the listener
                // already is: past zero only inside a transition.
                let ahead = heard.map_or(0, |(_, _, ahead)| ahead);
                let into = [self.mixer.current_position(), self.mixer.next_position()]
                    .into_iter()
                    .flatten()
                    .find(|(id, _)| self.index_of(*id) == Some(after))
                    .map_or(0, |(_, at)| at.saturating_sub(ahead));
                let lined_up = self.next.as_ref().is_some_and(|n| n.index == after);
                if into == 0 {
                    // Not heard yet: it plays from its beginning.
                    let untouched = self.mixer.next_position().is_some_and(|(_, at)| at == 0);
                    if lined_up && untouched && self.mixer.skip_to_next() {
                        self.cut();
                    } else {
                        self.play(after, 0);
                    }
                } else {
                    // Already coming in: it carries on from where the
                    // listener is in it, and the outgoing track is cut.
                    let have = (lined_up && self.mixer.skip_to_next()) || self.shown_index() == Some(after);
                    if have && self.mixer.seek_current(into) {
                        self.cut();
                    } else {
                        self.play(after, into);
                    }
                }
            }
            Command::Jump(index) => self.play(index, 0),
            Command::Audition(lead_secs) => {
                let lead = (lead_secs.max(0.0) * self.rate as f32) as u64;
                if let Some(start) = self.mixer.next_starts_at() {
                    let to = start.saturating_sub(lead);
                    if self.mixer.current_position().is_some_and(|(_, at)| at < to) {
                        self.mixer.skip_current_to(to);
                        self.cut();
                    }
                }
            }
            Command::Stop => {
                let end = self.queue.len();
                self.play(end, 0);
            }
            Command::SetUpcoming(after, mut items) => {
                for item in items.iter_mut().filter(|item| item.analysis.is_none()) {
                    // What was found out about it holds while it is to come.
                    let known = self.queue.iter().rev().find(|known| known.id == item.id);
                    item.analysis = known.and_then(|known| known.analysis.clone());
                }
                self.set_upcoming(self.place_of(after), items);
            }
            Command::SetLeveling(leveling) => {
                self.options.leveling = leveling;
                self.options.fades.leveling = leveling.mode != LevelMode::Off;
                self.follow_gains();
            }
            Command::SetLevel(id, level) => {
                for item in self.queue.iter_mut().filter(|item| item.id == id) {
                    let (lufs, peak) = (item.level.measured_lufs, item.level.measured_peak);
                    item.level = LevelFacts {
                        measured_lufs: level.measured_lufs.or(lufs),
                        measured_peak: level.measured_peak.or(peak),
                        ..level
                    };
                }
                self.follow_gains();
            }
            Command::SetSpeed(speed, frame) => {
                let speed = if speed.is_finite() && speed > 0.0 { speed } else { 1.0 };
                self.speed = speed;
                let heard = self.heard().map(|(index, _, _)| index);
                let lone = self.next.is_none() || self.mixer.clear_next();
                if lone {
                    self.next = None;
                }
                match (heard, frame) {
                    _ if self.idle => {}
                    (Some(index), Some(frame)) => {
                        // In a transition, or already past one the
                        // listener has not heard, it starts afresh.
                        let here = lone && self.current.as_ref().is_some_and(|c| c.index == index);
                        if here {
                            self.mixer.set_current_total(self.frames_of(&self.queue[index]));
                        }
                        if here && self.mixer.seek_current(frame) {
                            self.cut();
                            self.line_up();
                        } else {
                            self.play(index, frame);
                        }
                    }
                    _ => self.line_up(),
                }
            }
            Command::SetAlbums(albums) => {
                let before = self.queue_is_albums;
                self.albums = albums;
                self.judge_queue();
                if before != self.queue_is_albums {
                    self.follow_gains();
                    if self.next.is_some() && self.mixer.clear_next() {
                        self.next = None;
                        self.line_up();
                    }
                }
            }
            Command::SetPauseFades(out, back_in) => {
                self.pause_fades = (out, back_in);
                self.tell_fades();
            }
            Command::Fade(to, secs) => {
                self.fade = (to, secs);
                self.tell_fades();
            }
            Command::Describe(tell) => {
                if let Some(mut signal) = self.describe() {
                    signal.limited_db = self.limiter.take_reduction_db();
                    let _ = tell.send(signal);
                }
            }
            Command::SetEqualizer(settings) => {
                self.equalizer.apply(&settings);
                self.eq = settings;
            }
            Command::SetSparkle(settings) => {
                self.sparkle.apply(settings);
                self.sparkle_set = settings;
            }
            Command::SetHeadroom(db) => {
                let db = if db.is_finite() { db.clamp(-60.0, 0.0) } else { 0.0 };
                self.headroom.set(10f32.powf(db / 20.0), self.rate / 4);
            }
            Command::SetRateMatching(matching) => {
                self.options.rate_matching = matching;
                self.switch_after = None;
                if matching == RateMatching::Off && self.asked.is_some() {
                    // Back to the output's own rate, from where the
                    // listener is.
                    let rate = self.output.rate_if_asked(None);
                    if rate != self.rate {
                        let shown = self.heard().map(|(index, frame, _)| (index, frame));
                        let begun = self.restart_at(None, rate, shown, true);
                        self.settle(begun, rate);
                    } else {
                        self.asked = None;
                        self.output.ask_rate(None);
                    }
                } else {
                    self.line_up();
                }
            }
            Command::SetLimiter(on) => {
                // The look-ahead stays in the path either way, so that
                // nothing moves in time; it is left out altogether only
                // by a player made without a limiter.
                self.limiting = on;
                self.limiter.set_limiting(on);
            }
            Command::SetFades(fades) => {
                let fades = FadeSettings { leveling: self.options.leveling.mode != LevelMode::Off, ..fades };
                if fades == self.options.fades {
                    return true;
                }
                self.options.fades = fades;
                // Plan the coming join again, unless it is already audible.
                if self.next.is_some() && self.mixer.clear_next() {
                    self.next = None;
                    self.line_up();
                }
            }
            Command::SetAnalysis(id, analysis) => {
                let mut touched = Vec::new();
                for (index, item) in self.queue.iter_mut().enumerate() {
                    if item.id == id {
                        item.analysis = Some(analysis.clone());
                        touched.push(index);
                    }
                }
                // Does the coming join have one of them on either side?
                let current = self.current.as_ref().map(|c| c.index);
                let joins = current.is_some_and(|c| touched.contains(&c) || touched.contains(&(c + 1)));
                if joins && (self.next.is_none() || self.mixer.clear_next()) {
                    self.next = None;
                    if let Some(c) = current.filter(|c| touched.contains(c)) {
                        // Where the playing track ends is known now.
                        self.mixer.set_current_total(self.frames_of(&self.queue[c]));
                    }
                    self.line_up();
                }
            }
            Command::SetPower(power) => {
                if power.in_sight && !self.power.in_sight {
                    (self.to_shorten, self.sight_since) = (true, Instant::now());
                } else if !power.in_sight && self.power.in_sight {
                    if std::mem::take(&mut self.to_shorten) {
                        self.feed.shared().seek_quiet(false);
                    } else {
                        self.output.in_sight(false);
                    }
                }
                self.power = power;
                if !power.far_ahead {
                    self.come_back(false);
                }
            }
            // One change is as good as several.
            Command::Volume => self.status.commands.held().retain(|c| !matches!(c, Command::Volume)),
            Command::Shutdown => return false,
        }
        if again {
            self.render_again();
        }
        if taken_back {
            self.output.go_on();
        }
        if self.idle {
            self.feed.set_finished(true);
        }
        if !self.starting {
            // The command led to no jump: audio carries on as it was.
            self.feed.set_pending(false);
        }
        true
    }

    /// The track the listener is hearing, the frame of it, and how many
    /// frames the engine has rendered past that point. Audio dropped by a
    /// jump that the output has not carried out yet counts as gone.
    fn heard(&self) -> Option<(usize, u64, u64)> {
        self.at(self.feed.shared().heard_frames().max(self.cut_fed))
    }

    /// The same for when the output's frame `taken` is heard.
    fn at(&self, taken: u64) -> Option<(usize, u64, u64)> {
        let fed = self.feed.fed_frames() + self.limiter_holds();
        let ahead = fed.saturating_sub(taken);
        let markers = self.status.markers.lock().ok()?;
        let mut live = markers.iter().filter(|m| m.fed >= self.cut_fed);
        let first = live.next();
        let at = markers.iter().rev().find(|m| m.fed >= self.cut_fed && m.fed < taken).or(first);
        match at {
            Some(m) if m.index < self.queue.len() && self.queue[m.index].id == m.id => {
                Some((m.index, m.frame + if m.moving { taken.saturating_sub(m.fed) } else { 0 }, ahead))
            }
            Some(_) => None,
            // Nothing rendered since the jump: the mixer is where the
            // listener will be.
            None => {
                let (id, frame) = self.mixer.shown_position()?;
                Some((self.index_of(id)?, frame, 0))
            }
        }
    }

    /// How many frames the limiter (and the enhancer) is holding: what is fed to it comes
    /// out this much later.
    fn limiter_holds(&self) -> u64 {
        (self.limiter.latency() - self.lead.min(self.limiter.latency()) + self.sparkle.latency()) as u64
    }

    fn shown_index(&self) -> Option<usize> {
        self.mixer.shown_position().and_then(|(id, _)| self.index_of(id))
    }

    /// Notes where the shown track is as of the next frame fed, if that is
    /// not where the last note says it would be.
    fn mark(&mut self) {
        let Some((mixer_id, frame)) = self.mixer.shown_position() else { return };
        let Some(index) = self.index_of(mixer_id) else { return };
        let fed = self.feed.fed_frames() + self.limiter_holds();
        let last = self.status.markers.lock().ok().and_then(|markers| markers.last().copied());
        let agrees = last.is_some_and(|last| {
            last.moving
                && last.index == index
                && last.id == self.queue[index].id
                && fed.checked_sub(last.fed).is_some_and(|since| last.frame + since == frame)
        });
        if !agrees {
            self.note(Marker { fed, id: self.queue[index].id, index, frame, moving: true });
        }
    }

    /// Adds a note, and forgets those before the one the listener is in.
    fn note(&self, marker: Marker) {
        let heard = self.feed.shared().heard_frames();
        let Ok(mut markers) = self.status.markers.lock() else { return };
        if let Some(keep) = markers.iter().rposition(|m| m.fed < heard) {
            markers.drain(..keep);
        }
        markers.push(marker);
    }

    /// Notes the frame at which the track shown became another one, `age`
    /// frames ago: seldom where a block begins, which is all [`Engine::mark`]
    /// sees.
    fn mark_change(&mut self, deck: u64, index: usize, age: u64) {
        let Some((_, frame)) = self.mixer.shown_position().filter(|(shown, _)| *shown == deck) else { return };
        let frame = frame.saturating_sub(age);
        self.note(Marker { fed: self.output_frame(age), id: self.queue[index].id, index, frame, moving: true });
    }

    fn handle_mixer_events(&mut self) {
        let events: Vec<(QueueEvent, u64)> = self.mixer.drain_events_aged().collect();
        self.mixer.drop_retired();
        for (event, age) in events {
            match event {
                QueueEvent::Started { id } => {
                    if let Some(index) = self.index_of(id) {
                        self.emit_heard(Some(id), age, PlayerEvent::Started { id: self.queue[index].id, index });
                    }
                }
                QueueEvent::NowPlaying { id } => {
                    if let Some(index) = self.index_of(id) {
                        self.mark_change(id, index, age);
                        self.emit_heard(Some(id), age, PlayerEvent::NowPlaying { id: self.queue[index].id, index });
                    }
                }
                QueueEvent::Ended { id: deck } => {
                    let Some(note) = self.decks.iter().find(|d| d.deck == deck).copied() else { continue };
                    self.decks.retain(|d| d.deck != deck);
                    self.retire_counts();
                    let (id, index) = (note.id, note.index);
                    let lined = self.current.iter().chain(self.next.iter()).find(|l| l.deck == deck);
                    let gaps = lined.map_or(0, |l| l.probe.gaps());
                    if let Some(error) = lined.and_then(|l| l.probe.error()) {
                        self.emit_heard(None, age, PlayerEvent::TrackError { id, index, error });
                    } else if gaps > 0 {
                        self.emit_heard(None, age, PlayerEvent::TrackDamaged { id, index, gaps });
                    }
                    self.emit_heard(Some(deck), age, PlayerEvent::Ended { id, index });
                    if note.queue == self.generation {
                        self.last_ended = Some(index);
                    }
                    if self.current.as_ref().is_some_and(|c| c.deck == deck) {
                        // The track that was next is the current one now.
                        self.current = self.next.take();
                    } else if self.next.as_ref().is_some_and(|n| n.deck == deck) {
                        self.next = None;
                    }
                }
                // An incoming track that was already sounding, called off
                // by a seek in the outgoing one.
                QueueEvent::NextDropped { id: deck } => {
                    if let Some(note) = self.decks.iter().find(|d| d.deck == deck).copied() {
                        self.emit_heard(Some(deck), age, PlayerEvent::Ended { id: note.id, index: note.index });
                    }
                    if self.next.as_ref().is_some_and(|n| n.deck == deck) {
                        self.next = None;
                    }
                }
                QueueEvent::Idle => {
                    // A track that ended as soon as it began (a broken
                    // one, say) leaves the mixer empty before the one
                    // after it could be lined up. Carry on with that one.
                    let after = self.last_ended.map_or(usize::MAX, |i| i + 1);
                    if after < self.queue.len() && !self.halted && self.switch_after != Some(after) {
                        self.start(after, 0);
                        continue;
                    }
                    // The limiter still holds the last few milliseconds
                    // of the last track: those are played out first.
                    self.end_due = self.output_frame(age);
                    self.tail = self.limiter_holds() as usize;
                    if self.tail == 0 {
                        self.finish_queue();
                    }
                }
            }
        }
        if !self.mixer.has_next() {
            // A seek may have let go of it, to be planned anew.
            self.next = None;
        }
        if !self.idle {
            self.line_up();
        }
        // Every report on a deck that is gone has been dealt with by now.
        let (current, next) = (self.current.as_ref().map(|l| l.deck), self.next.as_ref().map(|l| l.deck));
        self.decks.retain(|d| Some(d.deck) == current || Some(d.deck) == next);
    }

    /// Everything has been played out: says so and goes idle.
    fn finish_queue(&mut self) {
        self.idle = true;
        self.feed.set_finished(true);
        // The position stops where the last track ended.
        let fed = self.feed.fed_frames();
        if let Ok(mut markers) = self.status.markers.lock() {
            if let Some(last) = markers.last().copied().filter(|m| m.moving) {
                let frame = last.frame + fed.saturating_sub(last.fed);
                markers.push(Marker { fed, frame, moving: false, ..last });
            }
        }
        // Said where the audio ends, not where the silence after it does.
        let due = self.end_due.min(fed);
        // The queue goes on at another rate once the listener has heard
        // this track out.
        let switch = self.switch_after.take();
        self.timed.push_back(Timed { switch, due, deck: None, event: PlayerEvent::QueueEnded });
    }

    /// Renders until the output buffer is full, the queue runs out, or a
    /// track's data is not there yet. Returns how long to sleep.
    fn render(&mut self) -> Duration {
        let rate = self.rate as f32;
        while !self.idle && self.feed.room() >= BLOCK_FRAMES {
            // An output that takes audio as fast as it is rendered would
            // keep this loop going for the whole queue: commands come first.
            if self.status.commands.lock().is_ok_and(|q| !q.is_empty()) {
                return Duration::ZERO;
            }
            if self.tail > 0 {
                if self.current.is_some() {
                    // Something to play turned up meanwhile.
                    self.tail = 0;
                    continue;
                }
                let n = self.tail.min(BLOCK_FRAMES);
                let silence = &mut self.block[..n * CHANNELS];
                silence.fill(0.0);
                self.sparkle.process(silence);
                self.limiter.process(silence);
                self.feed.push(&self.block[..n * CHANNELS]);
                self.tail -= n;
                if self.tail == 0 {
                    self.finish_queue();
                }
                continue;
            }
            // A track that is behind: wait for it instead of stalling the
            // whole engine inside a read.
            let need = if self.held_since.is_some() {
                (RESUME_WITH_SECS * rate) as u64
            } else if self.starting {
                // Enough for the output not to run dry again right after
                // the first block, while the decoder is still catching up.
                (START_WITH_SECS * rate) as u64
            } else {
                4 * BLOCK_FRAMES as u64
            };
            if self.mixer.starved(need) {
                // What a jump has left to be dropped is not there to play.
                let shared = self.feed.shared();
                let handed = if shared.is_far_ahead() { shared.latency_frames() as usize } else { 0 };
                let running_dry = self.feed.live_level() + handed < (HOLD_BELOW_SECS * rate) as usize;
                if self.realtime && !self.starting && running_dry {
                    if self.held_since.is_none() {
                        self.held_since = Some(Instant::now());
                        self.feed.set_hold(true);
                    } else if !self.hold_reported
                        && self.held_since.is_some_and(|since| since.elapsed() >= REPORT_HOLD_AFTER)
                    {
                        self.hold_reported = true;
                        self.emit(PlayerEvent::Buffering { waiting: true });
                    }
                }
                if self.realtime && self.starting && !self.paused {
                    let since = *self.slow_start.get_or_insert_with(Instant::now);
                    if !self.hold_reported && since.elapsed() >= REPORT_START_AFTER {
                        self.hold_reported = true;
                        self.emit(PlayerEvent::Buffering { waiting: true });
                    }
                }
                return self.until_more_is_due(handed);
            }
            self.release_hold();

            let plain = self.mixer.is_plain(BLOCK_FRAMES as u64);
            self.limiter.set_passing(
                plain && self.equalizer.is_idle() && self.sparkle.is_idle() && self.headroom.target() == 1.0,
            );
            self.mark();
            // Rendering stops where one track hands over to the next, so
            // that the one after it is lined up before its transition is
            // due, however short the track.
            let mut filled = 0;
            for _ in 0..16 {
                filled += self.mixer.render_part(&mut self.block[filled * CHANNELS..]);
                if filled == BLOCK_FRAMES {
                    break;
                }
                self.partial = filled as u64;
                self.handle_mixer_events();
            }
            self.partial = filled as u64;
            if filled < BLOCK_FRAMES {
                self.mixer.render(&mut self.block[filled * CHANNELS..]);
            }
            self.headroom.process(&mut self.block);
            self.equalizer.process(&mut self.block);
            self.sparkle.process(&mut self.block);
            self.limiter.process(&mut self.block);
            // A limiter just started gives silence for the length of its
            // look-ahead before the audio. That is not passed on: it
            // would put the start off, and take up the fade-in.
            let skip = self.lead.min(BLOCK_FRAMES);
            self.lead -= skip;
            self.feed.push(&self.block[skip * CHANNELS..]);
            if !plain {
                self.mixed_until = self.feed.fed_frames() + self.limiter_holds();
            }
            self.partial = 0;
            if self.starting {
                self.starting = false;
                self.feed.set_pending(false);
            }
            self.status.blocks.fetch_add(1, Ordering::Relaxed);
            if plain {
                self.status.plain_blocks.fetch_add(1, Ordering::Relaxed);
            }
            self.handle_mixer_events();
        }
        self.retire_counts();
        // The output wakes the engine when its buffer runs low; this is
        // only a fallback.
        Duration::from_secs(2)
    }

    /// How long to sleep when a track's data is not there yet. Its decoder
    /// wakes the engine when there is more; the clock is for what has to be
    /// done if there is none. `handed`: frames the output has beyond those
    /// that wait for it.
    fn until_more_is_due(&self, handed: usize) -> Duration {
        const AT_MOST: Duration = Duration::from_secs(2);
        if !self.realtime {
            return Duration::from_millis(5);
        }
        if let Some(since) = self.held_since {
            return if self.hold_reported { AT_MOST } else { REPORT_HOLD_AFTER.saturating_sub(since.elapsed()) };
        }
        if let Some(since) = self.slow_start.filter(|_| !self.hold_reported && !self.paused) {
            return REPORT_START_AFTER.saturating_sub(since.elapsed()).max(Duration::from_millis(1));
        }
        if self.starting || self.paused {
            return AT_MOST;
        }
        // The output plays what there is, and is held before it runs dry.
        let left = (self.feed.live_level() + handed) as f32 / self.rate as f32 - HOLD_BELOW_SECS;
        Duration::from_secs_f32(left.max(0.005)).min(AT_MOST)
    }

    /// The output has come to run at `rate` by itself: carries on at
    /// that rate from where the listener was.
    fn rebuild_for_rate(&mut self, rate: u32) -> Result<(), String> {
        // Not where the engine has got to, which is up to a second
        // further on.
        let shown = self.heard().map(|(index, frame, _)| (index, frame));
        self.restart_at(self.asked, rate, shown, false)
    }

    /// Starts the output anew, at the `rate` it has now. What was waiting
    /// to be played still is, and comes in gently.
    fn start_output(&mut self, rate: u32) -> Result<(), String> {
        if rate != self.rate {
            return self.rebuild_for_rate(rate);
        }
        self.output.stop();
        if let Ok(mut drain) = self.drain.lock() {
            drain.start_from_silence();
        }
        self.has_started_anew();
        self.output.start(self.drain.clone())
    }

    /// Starts the output again at `rate`, having asked it for `ask`, and
    /// plays on from `at`: a track and a frame in it counted at the rate
    /// there was. `gentle`: what is playing is faded out first, as it
    /// can be when the change is the engine's own doing.
    fn restart_at(&mut self, ask: Option<u32>, rate: u32, at: Option<(usize, u64)>, gentle: bool) -> Result<(), String> {
        let old_rate = self.rate;
        if gentle && self.realtime && !self.paused && !self.output_lost && !self.idle {
            // The output fades out by itself over a few milliseconds
            // when what it holds is dropped; it is given the time to.
            self.feed.flush();
            thread::sleep(Duration::from_millis(60));
        }
        self.output.stop();
        self.asked = ask;
        self.output.ask_rate(ask);
        self.rate = rate;
        self.equalizer = Equalizer::new(rate);
        self.equalizer.apply(&self.eq);
        self.renew_sparkle();
        self.status.rate.store(u64::from(rate), Ordering::Release);
        let (feed, drain) =
            output::buffer(rate, self.options.output_buffer_secs, self.options.output_refill_secs, thread::current());
        feed.set_paused(self.paused);
        if let Ok(mut slot) = self.status.output.lock() {
            feed.shared().set_volume(f32::from_bits(self.status.volume.load(Ordering::Acquire)));
            *slot = Some(feed.shared());
        }
        if let Ok(mut markers) = self.status.markers.lock() {
            markers.clear();
        }
        self.feed = feed;
        self.tell_fades();
        (self.cut_fed, self.mixed_until) = (0, 0);
        self.drain = Arc::new(Mutex::new(drain));
        self.mixer = QueueMixer::new(rate);
        self.current = None;
        self.next = None;
        self.switch_after = None;
        self.switch_now = None;
        if let Some((index, frame)) = at {
            let frame = (u128::from(frame) * u128::from(rate) / u128::from(old_rate.max(1))) as u64;
            self.play(index, frame);
        } else {
            self.cut();
            self.feed.set_finished(true);
        }
        let started = self.output.start(self.drain.clone());
        self.has_started_anew();
        self.emit(PlayerEvent::RateChanged { rate });
        started
    }

    /// The output is gone. Said once, however often it fails to come back.
    fn lost(&mut self, message: String) {
        if !std::mem::replace(&mut self.output_lost, true) {
            self.emit(PlayerEvent::OutputLost { message });
        }
    }

    /// The output plays in the ordinary way, from now.
    fn has_started_anew(&mut self) {
        if self.far_ahead {
            self.remember_beginning();
        }
        (self.resting, self.silent_since) = (false, None);
        (self.far_ahead, self.calm_since, self.ahead_ready) = (false, None, None);
        if self.beside.take().is_some() {
            self.drain.held().all_handed_over();
        }
        self.feed.shared().seek_quiet(false);
    }

    /// Keeps how long this output took to begin, once it is known.
    fn remember_beginning(&self) {
        let shared = self.feed.shared();
        let took = shared.began_in().as_micros() as u64;
        if let (true, Some(kept), Some(name)) =
            (shared.began_known(), &self.options.known_outputs, self.output.known_as())
        {
            if kept.get(&name).as_deref() != Some(&took.to_le_bytes()) {
                kept.put(&name, &took.to_le_bytes());
            }
        }
    }

    /// The same, as it was kept.
    fn recall_beginning(&self) {
        let known = self.options.known_outputs.as_ref().zip(self.output.known_as());
        let took = known.and_then(|(kept, name)| kept.get(&name)).and_then(|took| took.try_into().ok());
        if let (false, Some(took)) = (self.feed.shared().began_known(), took) {
            self.drain.held().note_beginning(Duration::from_micros(u64::from_le_bytes(took)));
        }
    }

    /// The output stopped working by itself. If it was far ahead, that is
    /// left alone for a while, and longer each time: going back to it at
    /// once could go on for ever.
    fn output_broke(&mut self) {
        if self.far_ahead || self.beside.is_some() {
            let wait = AHEAD_AGAIN * 2u32.pow(self.broke_ahead.min(6));
            self.broke_ahead += 1;
            self.not_ahead_until = uptime() + wait;
            self.emit(PlayerEvent::Ahead { note: format!("the output broke; not again for {} s", wait.as_secs()) });
        }
    }

    /// Tells the output that it is in sight again. Where that makes it skip
    /// some audio, this waits for the music to be silent, and holds the
    /// music back meanwhile: the silence gets a little longer and nothing
    /// is lost. Until then the output stays as it is.
    fn come_into_sight(&mut self) {
        if !self.to_shorten {
            return;
        }
        let silent = self.paused || self.idle || self.resting;
        if !silent && self.output.skips_into_sight() {
            let shared = self.feed.shared();
            shared.seek_quiet(true);
            if !shared.quiet_now() || self.starting || self.held_since.is_some() {
                return;
            }
            if self.sight_since.elapsed() < LONG_QUIET_IN_SIGHT && !self.is_quiet_for(SHORTENS_WITHIN) {
                return;
            }
            let (since, latency) = (Instant::now(), shared.latency_frames());
            self.feed.set_hold(true);
            self.output.in_sight(true);
            thread::sleep(SHORTENS_WITHIN);
            // What the output passed over was silence as well.
            let passed = latency.saturating_sub(shared.latency_frames());
            self.make_up(since.elapsed(), passed);
            self.feed.set_hold(false);
            shared.seek_quiet(false);
        } else {
            self.output.in_sight(true);
        }
        self.to_shorten = false;
    }

    /// Whether what comes next is silent for `gap`, as far as it is known.
    fn is_quiet_for(&self, gap: Duration) -> bool {
        let frames = (gap.as_secs_f64() * f64::from(self.rate)) as usize;
        self.drain.lock().is_ok_and(|mut drain| {
            let (silent, all) = drain.silence_ahead(frames);
            silent >= frames || (all && silent > 0 && drain.finished())
        })
    }

    /// Takes the silence of a change that took `gap` out of the silence it
    /// was made in, so that the music goes on when it would have. `played`:
    /// frames of the track that were heard, or dropped, meanwhile.
    fn make_up(&mut self, gap: Duration, played: u64) {
        let frames = (gap.as_secs_f64() * f64::from(self.rate)) as u64;
        if let Ok(mut drain) = self.drain.lock() {
            drain.make_up(frames.saturating_sub(played) as usize);
        }
    }

    /// Hands audio over seconds ahead, once it is allowed and nothing has
    /// been asked for in a while. The change makes a short gap, so it is
    /// only made where the music is silent for that long, however long it
    /// takes to come to such a place: music is never interrupted for it.
    fn go_far_ahead(&mut self) {
        let shared = self.feed.shared();
        let calm = self.power.far_ahead
            && !self.power.in_sight
            && !(self.paused || self.idle || self.starting || self.resting || self.output_lost)
            && self.held_since.is_none()
            && self.fade.0 >= 1.0;
        if self.beside.is_some() && self.go_over(calm) {
            return;
        }
        if !calm || self.far_ahead || self.ahead_ready == Some(false) {
            if self.calm_since.take().is_some() {
                shared.seek_quiet(false);
            }
            return;
        }
        let calm_for = self.calm_since.get_or_insert_with(Instant::now).elapsed();
        if calm_for < self.options.ahead_after {
            return;
        }
        if self.ahead_ready.is_none() {
            if uptime() < self.not_ahead_until {
                return;
            }
            if !self.no_beside {
                if self.output.start_beside(self.drain.clone()) {
                    self.beside = Some(Instant::now());
                    return;
                }
                self.no_beside = true;
            }
            self.ahead_ready = Some(self.output.ready_far_ahead());
            self.recall_beginning();
        }
        if self.ahead_ready == Some(false) {
            return;
        }
        shared.seek_quiet(true);
        if !shared.quiet_now() {
            return;
        }
        const TO_BE_SURE: Duration = Duration::from_millis(20);
        let gap = 2 * TO_BE_SURE + shared.began_in();
        if !self.is_quiet_for(gap) {
            return;
        }
        // What the output has is played out first.
        let (since, latency) = (Instant::now(), shared.latency_frames());
        self.feed.set_hold(true);
        let has = Duration::from_secs_f64(shared.latency_frames() as f64 / f64::from(self.rate.max(1)));
        thread::sleep(has.min(Duration::from_secs(1)) + TO_BE_SURE);
        self.output.stop();
        self.make_up(since.elapsed() + shared.began_in(), latency);
        self.feed.set_hold(false);
        shared.seek_quiet(false);
        match self.output.start_far_ahead(self.drain.clone()) {
            Ok(()) => {
                self.far_ahead = true;
                self.emit(PlayerEvent::Ahead {
                    note: format!(
                        "begins: waited {:?}, the output held {latency} frames, takes {:?} to begin, known {}",
                        since.elapsed(),
                        shared.began_in(),
                        shared.began_known()
                    ),
                });
            }
            Err(_) => {
                self.ahead_ready = Some(false);
                let started = self.output.start(self.drain.clone());
                self.settle(started, self.rate);
            }
        }
    }

    /// Out of sight, takes back what was handed over ahead so that the
    /// command is heard at once, and stays ahead. In sight, where more
    /// commands are likely to follow, it is better to come back.
    fn take_back_for(&mut self, command: &Command) -> bool {
        self.far_ahead
            && !(self.power.in_sight || self.paused || self.idle || self.starting)
            && self.held_since.is_none()
            && command.plays_on()
            && self.output.take_back()
    }

    /// After audio handed over ahead was given back: makes it anew from
    /// there, with the settings as they are now. Not where one track goes
    /// over into the next, which would not come out the same; there the
    /// settings are heard when the listener gets to what is rendered now.
    fn render_again(&mut self) {
        let from = self.feed.shared().taken_frames();
        if self.idle || self.starting || from < self.mixed_until || from < self.cut_fed {
            return;
        }
        let Some((index, frame, _)) = self.at(from) else { return };
        if self.shown_index() != Some(index) {
            self.play(index, frame);
            return;
        }
        // The old audio fades out over the first few frames.
        let fade = self.drain.held().fade_frames() as u64;
        if self.mixer.seek_current(frame + fade) {
            self.cut();
        }
    }

    /// Sees to what was started beside the way it plays now. False once
    /// that has failed, so that it is done in a silence.
    fn go_over(&mut self, calm: bool) -> bool {
        let mut handing = self.feed.shared().handing();
        if handing == Handing::Not && !calm {
            handing = self.drain.held().no_handing_over();
        }
        let took = self.beside.map_or(Duration::ZERO, |since| since.elapsed());
        match handing {
            Handing::Not if calm => {}
            Handing::Over => {}
            Handing::Done => {
                self.output.end_beside(true);
                self.drain.held().all_handed_over();
                self.beside = None;
                self.far_ahead = true;
                self.emit(PlayerEvent::Ahead { note: format!("begins: without a gap, after {took:?}") });
            }
            Handing::Not | Handing::Failed => {
                self.output.end_beside(false);
                self.beside = None;
                if handing == Handing::Failed && calm {
                    self.no_beside = true;
                    self.emit(PlayerEvent::Ahead { note: format!("not without a gap: gave up after {took:?}") });
                }
                return false;
            }
        }
        true
    }

    /// Out of a pause and out of sight, hands audio over far ahead from the
    /// start: there is nothing playing that the change could interrupt, and
    /// none has to be made in the music later. Returns whether it did.
    fn resume_far_ahead(&mut self) -> bool {
        let wanted = self.power.far_ahead && !self.power.in_sight && !self.idle && !self.starting && self.fade.0 >= 1.0;
        if !wanted || self.ahead_ready == Some(false) || uptime() < self.not_ahead_until || !self.output.ready_far_ahead() {
            return false;
        }
        if let Ok(mut drain) = self.drain.lock() {
            drain.start_from_silence();
        }
        self.has_started_anew();
        self.far_ahead = self.output.start_far_ahead(self.drain.clone()).is_ok();
        self.far_ahead
    }

    /// Takes back what was handed over ahead and has not been heard.
    /// [`Engine::rest`] starts the output again if there is anything to
    /// hear. Either way it is a while before it goes far ahead again.
    fn come_back(&mut self, to_pause: bool) {
        self.calm_since = None;
        if !self.far_ahead {
            if self.beside.is_none() {
                return;
            }
            if matches!(self.drain.held().no_handing_over(), Handing::Not | Handing::Failed) {
                // Only silence is played beside: that ends, and all is as
                // it was.
                self.output.end_beside(false);
                self.beside = None;
                return;
            }
        }
        let shared = self.feed.shared();
        let was = (shared.taken_frames(), shared.latency_frames());
        self.output.stop();
        self.emit(PlayerEvent::Ahead {
            note: format!(
                "ends: {} frames taken, {} of them not heard, back at {}; takes {:?} to begin, known {}",
                was.0,
                was.1,
                shared.taken_frames(),
                shared.began_in(),
                shared.began_known()
            ),
        });
        self.has_started_anew();
        self.resting = true;
        if to_pause {
            if let Ok(mut drain) = self.drain.lock() {
                drain.be_paused();
            }
        }
    }

    /// Lets go of the output while there is nothing to hear, and takes
    /// it up again when there is: an open output has the system mix
    /// silence and keeps the sound hardware awake, for as long as the
    /// program lives. Returns how long it can still be kept.
    fn rest(&mut self, commanded: bool) -> Option<Duration> {
        // The end of the queue may still wait to be heard.
        let handed = self.far_ahead && self.feed.shared().latency_frames() > 0;
        let played_out = self.idle && self.feed.live_level() == 0 && !handed;
        let silent = played_out || self.paused;
        if !silent || self.output_lost {
            self.silent_since = None;
            if std::mem::take(&mut self.resting) {
                // What there is to play through may have changed since.
                let rate = self.output.look_again();
                if std::mem::take(&mut self.resume_ahead) && rate == self.rate && self.resume_far_ahead() {
                    return None;
                }
                let started = self.start_output(rate);
                self.settle(started, rate);
            }
            return None;
        }
        if self.resting {
            if commanded {
                // A jump leaves what was waiting to be dropped by the
                // taker, and reports on what is heard wait for that.
                // There is no taker now, and nothing to hear.
                if let Ok(mut drain) = self.drain.lock() {
                    drain.fill(&mut [0.0; 16 * CHANNELS]);
                }
            }
            return None;
        }
        let since = *self.silent_since.get_or_insert_with(Instant::now);
        let left = self.options.rest_after?.saturating_sub(since.elapsed());
        if left.is_zero() {
            if !played_out && !self.feed.shared().is_quiet() {
                // Still fading out.
                return Some(Duration::from_millis(500));
            }
            self.output.stop();
            self.has_started_anew();
            self.resting = true;
            return None;
        }
        Some(left)
    }

    fn run(&mut self) {
        loop {
            self.status.engine_wakes.fetch_add(1, Ordering::Relaxed);
            self.release();
            let mut commanded = false;
            loop {
                let command = self.status.commands.lock().ok().and_then(|mut q| q.pop_front());
                match command {
                    Some(command) => {
                        commanded = true;
                        if !self.apply(command) {
                            self.output.stop();
                            return;
                        }
                        if !self.idle {
                            self.line_up();
                        }
                    }
                    None => break,
                }
            }
            match self.output.poll() {
                Some(OutputChange::Chosen(rate)) => {
                    // The output before still plays: what sounds is
                    // faded out on it, and comes in on the new one from
                    // the same moment.
                    let sounding = self.realtime && !self.paused && !self.idle;
                    if sounding {
                        self.feed.set_hold(true);
                        thread::sleep(Duration::from_millis(60));
                    }
                    let started = self.start_output(rate);
                    if sounding && self.held_since.is_none() {
                        self.feed.set_hold(false);
                    }
                    self.settle(started, rate);
                    self.emit(PlayerEvent::OutputMoved);
                }
                Some(OutputChange::Moved) => self.emit(PlayerEvent::OutputMoved),
                Some(OutputChange::Rate(rate)) => {
                    self.output_broke();
                    let started = self.start_output(rate);
                    self.settle(started, rate);
                }
                Some(OutputChange::Lost(message)) => {
                    self.output_broke();
                    self.lost(message);
                }
                None => {}
            }
            let rest = self.rest(commanded);
            self.come_into_sight();
            let sleep = self.render();
            // With all there is rendered, so that it is seen how long a
            // silence is.
            self.go_far_ahead();
            self.release();
            if let Some(index) = self.switch_now.take() {
                // The track before has been heard out: this one begins
                // at its own rate.
                if index < self.queue.len() && !self.halted {
                    self.play(index, 0);
                    continue;
                }
                if !self.halted {
                    // It was taken out of the queue while it waited.
                    self.emit(PlayerEvent::QueueEnded);
                }
            }
            let sleep = self.next_report().map_or(sleep, |until| sleep.min(until));
            let sleep = rest.map_or(sleep, |left| sleep.min(left));
            // With the output let go of there is nothing to look after:
            // whatever is wanted next comes as a command.
            let sleep = if self.resting && !self.output_lost { Duration::from_secs(600) } else { sleep };
            // A command that arrived meanwhile has already unparked us.
            thread::park_timeout(sleep);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::ManualOutput;

    struct Hum(usize);

    impl PcmSource for Hum {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = (out.len() / CHANNELS).min(self.0);
            out[..n * CHANNELS].fill(0.1);
            self.0 -= n;
            n
        }
    }

    #[test]
    fn notes_on_tracks_long_gone_are_forgotten() {
        let (output, out) = ManualOutput::new(48_000);
        let player = Player::new(Box::new(output), PlayerOptions::default()).expect("starts");
        // A tenth of a second each, of which the engine has ten ahead.
        let hum = || Arc::new(|_| Ok(Box::new(Hum(4_800)) as Box<dyn PcmSource>));
        player.set_queue((0..100).map(|id| QueueItem::source(id, hum())).collect(), 0, 0);
        let mut block = vec![0.0; 480 * CHANNELS];
        for _ in 0..900 {
            out.pull(&mut block, Duration::from_secs(5));
        }
        let kept = player.status.markers.lock().expect("held by nobody").len();
        assert!(kept < 20, "{kept} notes");
    }
}
