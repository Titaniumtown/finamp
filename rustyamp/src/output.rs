//! The buffer between the engine and whatever plays its audio.
//!
//! The engine renders into a [`Feed`] in bursts; the output takes audio out
//! of the matching [`Drain`] a little at a time, usually from a real-time
//! callback. Pausing, and throwing away what is buffered after a seek, are
//! done on the drain side, so they take effect within milliseconds however
//! much audio is buffered.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use crate::offload::uptime;

use rtrb::{Consumer, Producer, RingBuffer};

use crate::Held as _;
use crate::CHANNELS;

/// Length of the fade when pausing, resuming or dropping buffered audio.
const FADE_SECS: f32 = 0.012;

pub(crate) struct Shared {
    paused: AtomicBool,
    /// Set by the engine while it waits for a source to catch up.
    hold: AtomicBool,
    /// Counts requests to drop what is buffered; `flush_boundary` is how
    /// many samples had been fed when the latest was made.
    flush_gen: AtomicU64,
    flush_boundary: AtomicU64,
    /// Whether what follows the latest request to drop is to fade in.
    fade_next_in: AtomicBool,
    /// Samples taken out so far, played or dropped.
    taken: AtomicU64,
    /// Frames of silence played because the buffer was empty.
    underrun_frames: AtomicU64,
    /// The engine has nothing more to play, so an empty buffer is expected.
    finished: AtomicBool,
    /// The engine is getting the audio after a jump ready, so an empty
    /// buffer is expected for a moment.
    pending: AtomicBool,
    /// Delay between taking audio out and hearing it, in frames.
    latency_frames: AtomicU64,
    /// The latest frame something was reported for. The output takes audio
    /// a block at a time, and in between, reports go by the clock.
    reported: AtomicU64,
    /// How many times the output has asked for audio.
    pulls: AtomicU64,
    /// The listener's volume, as the bits of an `f32`: 1.0 leaves the
    /// audio untouched.
    volume: AtomicU32,
    /// Over how many frames a pause fades out and a resume fades in; 0
    /// is the few milliseconds it takes not to click.
    pause_out: AtomicU32,
    pause_in: AtomicU32,
    /// Where a fade that is not a pause goes (0 or 1, as the bits of an
    /// `f32`) and how many frames all the way takes.
    fade_to: AtomicU32,
    fade_frames: AtomicU32,
    /// The output gives silence because it was paused, and its fade is
    /// over.
    quiet: AtomicBool,
    /// While audio is handed over far ahead (see [`crate::offload`]): the
    /// frame heard, and when, if playback has begun. It moves on by itself
    /// from there. `clocked` says whether this holds, and not the delay.
    clocked: AtomicBool,
    clock: Mutex<(u64, Option<Duration>)>,
    rate: u32,
    /// Whether to look for a quiet moment, and whether there is one now.
    seek_quiet: AtomicBool,
    quiet_now: AtomicBool,
    /// How long hardware that is handed audio far ahead took to begin,
    /// the last time, in microseconds.
    began_in: AtomicU64,
    began_known: AtomicBool,
    /// See [`Handing`].
    handing: AtomicU8,
    /// The output that calls [`Drain::fill`] is not the one that is heard
    /// any more, and its delay says nothing.
    cut: AtomicBool,
}

/// The engine's end of the output buffer.
pub struct Feed {
    tx: Producer<f32>,
    shared: Arc<Shared>,
    fed: u64,
}

/// The output's end of the buffer.
pub struct Drain {
    rx: Consumer<f32>,
    shared: Arc<Shared>,
    engine: Thread,
    wake_below: usize,
    /// The output gain as a step count: `steps` is full, 0 is silent.
    level: u32,
    steps: u32,
    seen_flush: u64,
    drop_until: u64,
    dropping: bool,
    /// The buffer is running out and what is left is being faded away.
    drying: bool,
    /// Whether what follows the drop in hand fades in.
    fade_in_after_drop: bool,
    taken: u64,
    /// The volume the last call ended at.
    volume: f32,
    /// How far in the audio is as far as pausing goes: 1 is playing, 0
    /// is paused. Not known before the first call.
    pause_at: Option<f32>,
    /// A track's own start is waiting behind the pause: it is not faded
    /// in when playback goes on.
    start_waits: bool,
    /// The same for the other fade: see [`Shared::fade_to`].
    fade_at: f32,
    /// What was taken last, for giving it back: see [`Drain::remember`].
    past: Past,
    /// How many samples at the end of `past` were given back, and are
    /// taken again before anything new.
    again: usize,
    /// Frames that have passed without anything to hear.
    quiet_for: usize,
    /// What the output that plays now still gets, once another has taken
    /// over behind it, and how much of that it has had.
    last: Option<(Vec<f32>, usize)>,
}

/// How far a [`Drain`] had got, in samples, and how loud it was there.
#[derive(Clone, Copy)]
pub(crate) struct Point {
    taken: u64,
    level: u32,
    drying: bool,
    volume: f32,
    pause_at: Option<f32>,
    fade_at: f32,
}

/// The last samples taken, the oldest overwritten first.
#[derive(Default)]
struct Past {
    ring: Vec<f32>,
    /// Whether what is taken is kept at the moment.
    keeping: bool,
    /// Where the next sample goes.
    end: usize,
    held: usize,
}

impl Past {
    fn push(&mut self, audio: &[f32]) {
        let size = self.ring.len();
        let audio = &audio[audio.len().saturating_sub(size)..];
        let first = audio.len().min(size - self.end);
        self.ring[self.end..self.end + first].copy_from_slice(&audio[..first]);
        self.ring[..audio.len() - first].copy_from_slice(&audio[first..]);
        self.end = (self.end + audio.len()) % size.max(1);
        self.held = (self.held + audio.len()).min(size);
    }

    /// Copies out what begins `back` samples before the end.
    fn copy(&self, back: usize, out: &mut [f32]) {
        let size = self.ring.len();
        let from = (self.end + size - back) % size;
        let first = out.len().min(size - from);
        out[..first].copy_from_slice(&self.ring[from..from + first]);
        let rest = out.len() - first;
        out[first..].copy_from_slice(&self.ring[..rest]);
    }
}

/// A drain that survives the output being rebuilt, for instance when the
/// audio device changes.
pub type SharedDrain = Arc<Mutex<Drain>>;

/// Makes a buffer holding `buffer_secs` of audio at `rate`. The engine
/// thread, which must be the calling thread's handle `engine`, is woken
/// when less than `wake_below_secs` is left.
pub fn buffer(rate: u32, buffer_secs: f32, wake_below_secs: f32, engine: Thread) -> (Feed, Drain) {
    let samples = |secs: f32| ((secs.max(0.02) * rate as f32) as usize).max(2048) * CHANNELS;
    let capacity = samples(buffer_secs);
    let (tx, rx) = RingBuffer::<f32>::new(capacity);
    let shared = Arc::new(Shared {
        paused: AtomicBool::new(false),
        hold: AtomicBool::new(false),
        flush_gen: AtomicU64::new(0),
        flush_boundary: AtomicU64::new(0),
        fade_next_in: AtomicBool::new(true),
        taken: AtomicU64::new(0),
        underrun_frames: AtomicU64::new(0),
        // Nothing to play yet: silence is no fault.
        finished: AtomicBool::new(true),
        pending: AtomicBool::new(false),
        latency_frames: AtomicU64::new(0),
        reported: AtomicU64::new(0),
        pulls: AtomicU64::new(0),
        volume: AtomicU32::new(1f32.to_bits()),
        pause_out: AtomicU32::new(0),
        pause_in: AtomicU32::new(0),
        fade_to: AtomicU32::new(1f32.to_bits()),
        fade_frames: AtomicU32::new(0),
        quiet: AtomicBool::new(false),
        clocked: AtomicBool::new(false),
        clock: Mutex::new((0, None)),
        rate,
        seek_quiet: AtomicBool::new(false),
        quiet_now: AtomicBool::new(false),
        began_in: AtomicU64::new(100_000),
        began_known: AtomicBool::new(false),
        handing: AtomicU8::new(0),
        cut: AtomicBool::new(false),
    });
    let feed = Feed { tx, shared: shared.clone(), fed: 0 };
    let steps = ((FADE_SECS * rate as f32) as u32).max(1);
    let drain = Drain {
        rx,
        shared,
        engine,
        wake_below: samples(wake_below_secs).min(capacity),
        level: steps,
        steps,
        seen_flush: 0,
        drop_until: 0,
        dropping: false,
        drying: false,
        fade_in_after_drop: true,
        taken: 0,
        volume: 1.0,
        pause_at: None,
        start_waits: false,
        fade_at: 1.0,
        past: Past::default(),
        again: 0,
        quiet_for: 0,
        last: None,
    };
    (feed, drain)
}

impl Feed {
    /// Frames there is room for.
    pub fn room(&self) -> usize {
        self.tx.slots() / CHANNELS
    }

    /// Frames waiting to be played.
    pub fn level(&self) -> usize {
        (self.tx.buffer().capacity() - self.tx.slots()) / CHANNELS
    }

    /// Frames waiting that will be played: what is still to be dropped
    /// after a [`Feed::flush`] does not count.
    pub fn live_level(&self) -> usize {
        let taken = self.shared.taken.load(Ordering::Acquire);
        let boundary = self.shared.flush_boundary.load(Ordering::Acquire);
        (self.fed.saturating_sub(taken.max(boundary)) / CHANNELS as u64) as usize
    }

    /// Adds audio. The caller checks [`Feed::room`] first; what does not
    /// fit is dropped.
    pub fn push(&mut self, block: &[f32]) {
        let n = block.len().min(self.tx.slots());
        if let Ok(chunk) = self.tx.write_chunk_uninit(n) {
            chunk.fill_from_iter(block[..n].iter().copied());
        }
        self.fed += n as u64;
    }

    /// Frames fed so far.
    pub fn fed_frames(&self) -> u64 {
        self.fed / CHANNELS as u64
    }

    /// Frames the output has taken so far, played or dropped.
    pub fn taken_frames(&self) -> u64 {
        self.shared.taken.load(Ordering::Acquire) / CHANNELS as u64
    }

    /// Drops everything fed so far that has not been played yet. The output
    /// fades out over a few milliseconds first.
    pub fn flush(&mut self) {
        self.flush_into(true);
    }

    /// Like [`Feed::flush`], saying how what is fed next should come in.
    /// `fading`: faded in, as audio from the middle of a track must be.
    /// Otherwise it is the start of a track, which is played as it is,
    /// unless the output is paused or held at the time.
    pub fn flush_into(&mut self, fading: bool) {
        self.shared.fade_next_in.store(fading, Ordering::Release);
        self.shared.flush_boundary.store(self.fed, Ordering::Release);
        self.shared.flush_gen.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Release);
    }

    pub fn set_hold(&self, hold: bool) {
        self.shared.hold.store(hold, Ordering::Release);
    }

    pub fn set_finished(&self, finished: bool) {
        self.shared.finished.store(finished, Ordering::Release);
    }

    pub fn set_pending(&self, pending: bool) {
        self.shared.pending.store(pending, Ordering::Release);
    }

    pub fn stats(&self) -> OutputStats {
        OutputStats {
            underrun_frames: self.shared.underrun_frames.load(Ordering::Relaxed),
            pulls: self.shared.pulls.load(Ordering::Relaxed),
            latency_frames: self.shared.latency_frames(),
        }
    }

    pub(crate) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }
}

impl Shared {
    /// Says that audio is on its way, from outside the engine thread.
    pub(crate) fn expect_audio(&self) {
        // Until the engine has taken the command in, silence is still
        // what to expect.
        self.pending.store(true, Ordering::Release);
        self.finished.store(false, Ordering::Release);
    }

    fn silence_expected(&self) -> bool {
        self.finished.load(Ordering::Acquire) || self.pending.load(Ordering::Acquire)
    }

    /// Sets the volume: 1.0 leaves the audio as it is, 0.0 is silence.
    pub(crate) fn set_volume(&self, volume: f32) {
        let volume = if volume.is_finite() { volume.clamp(0.0, 4.0) } else { 1.0 };
        self.volume.store(volume.to_bits(), Ordering::Relaxed);
    }

    /// Over how many frames a pause fades out and a resume fades in.
    pub(crate) fn set_pause_fades(&self, out: u32, back_in: u32) {
        self.pause_out.store(out, Ordering::Relaxed);
        self.pause_in.store(back_in, Ordering::Relaxed);
    }

    /// Fades to silence (0) or back to full (1); `frames` is what all
    /// the way takes.
    pub(crate) fn fade(&self, to: f32, frames: u32) {
        self.fade_frames.store(frames, Ordering::Relaxed);
        self.fade_to.store(to.clamp(0.0, 1.0).to_bits(), Ordering::Release);
    }

    /// Whether a pause has been faded out to its end.
    pub(crate) fn is_quiet(&self) -> bool {
        self.quiet.load(Ordering::Acquire)
    }

    pub(crate) fn taken_frames(&self) -> u64 {
        self.taken.load(Ordering::Acquire) / CHANNELS as u64
    }

    /// Everything fed before this frame was, or is about to be, dropped
    /// by a jump.
    pub(crate) fn cut_frames(&self) -> u64 {
        self.flush_boundary.load(Ordering::Acquire) / CHANNELS as u64
    }

    /// How far what is heard is behind what has been taken.
    pub(crate) fn latency_frames(&self) -> u64 {
        if self.is_far_ahead() {
            return self.taken_frames().saturating_sub(self.heard_by_clock());
        }
        self.latency_frames.load(Ordering::Relaxed)
    }

    /// What the listener has got to. That is never before what has been
    /// reported: whoever is told that a track plays finds it playing. Far
    /// ahead it goes by a clock in any case, which may yet be put right.
    pub(crate) fn heard_frames(&self) -> u64 {
        let by_output = self.taken_frames().saturating_sub(self.latency_frames());
        if self.is_far_ahead() {
            return by_output;
        }
        by_output.max(self.reported.load(Ordering::Acquire))
    }

    pub(crate) fn set_reported(&self, frame: u64) {
        if !self.is_far_ahead() {
            self.reported.fetch_max(frame, Ordering::AcqRel);
        }
    }

    /// Audio is being handed over seconds ahead of what is heard.
    pub(crate) fn is_far_ahead(&self) -> bool {
        self.clocked.load(Ordering::Acquire)
    }

    fn heard_by_clock(&self) -> u64 {
        let (frame, since) = *self.clock.held();
        let moved = since.map_or(0, |since| (uptime().saturating_sub(since).as_secs_f64() * f64::from(self.rate)) as u64);
        (frame + moved).min(self.taken_frames())
    }

    /// Has the output look for a moment of silence, and wake the engine
    /// when it comes.
    pub(crate) fn seek_quiet(&self, on: bool) {
        self.seek_quiet.store(on, Ordering::Relaxed);
        if !on {
            self.quiet_now.store(false, Ordering::Relaxed);
        }
    }

    /// Whether [`Shared::began_in`] is known, and not only supposed.
    pub(crate) fn began_known(&self) -> bool {
        self.began_known.load(Ordering::Acquire)
    }

    pub(crate) fn began_in(&self) -> Duration {
        Duration::from_micros(self.began_in.load(Ordering::Relaxed))
    }

    pub(crate) fn handing(&self) -> Handing {
        match self.handing.load(Ordering::Acquire) {
            1 => Handing::Over,
            2 => Handing::Done,
            3 => Handing::Failed,
            _ => Handing::Not,
        }
    }

    fn set_latency_frames(&self, frames: u64) {
        if !self.cut.load(Ordering::Acquire) {
            self.latency_frames.store(frames, Ordering::Relaxed);
        }
    }

    pub(crate) fn set_handing(&self, handing: Handing) {
        self.handing.store(handing as u8, Ordering::Release);
    }

    pub(crate) fn quiet_now(&self) -> bool {
        self.quiet_now.load(Ordering::Relaxed)
    }

    pub(crate) fn stats(&self) -> OutputStats {
        OutputStats {
            underrun_frames: self.underrun_frames.load(Ordering::Relaxed),
            pulls: self.pulls.load(Ordering::Relaxed),
            latency_frames: self.latency_frames(),
        }
    }
}

/// How far one output is with taking over from another that still plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Handing {
    /// Nothing of the kind, or it still finds out where the other one is.
    Not = 0,
    /// What comes next goes to the new one; the old one plays its last.
    Over = 1,
    /// The old one has nothing more to play.
    Done = 2,
    /// It could not be done, and nothing has changed.
    Failed = 3,
}

/// See [`Drain::set_latency_frames`].
#[cfg(target_os = "android")]
pub(crate) struct Delay(Arc<Shared>);

#[cfg(target_os = "android")]
impl Delay {
    pub(crate) fn set(&self, frames: u64) {
        self.0.set_latency_frames(frames);
    }
}

/// Counters kept by the output side.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputStats {
    pub underrun_frames: u64,
    pub pulls: u64,
    pub latency_frames: u64,
}

impl Drain {
    /// Tells the engine how long audio takes from here to the listener.
    pub fn set_latency_frames(&self, frames: u64) {
        self.shared.set_latency_frames(frames);
    }

    /// For telling the delay without holding the drain, which the output
    /// may want at that moment.
    #[cfg(target_os = "android")]
    pub(crate) fn delay(&self) -> Delay {
        Delay(self.shared.clone())
    }

    /// Wakes the engine thread, for news it should not wait to hear.
    pub fn wake_engine(&self) {
        self.engine.unpark();
    }

    /// Frames that can be taken right now.
    pub fn available(&self) -> usize {
        self.ready() / CHANNELS
    }

    /// Frames waiting that a jump has done away with: they are dropped when
    /// audio is next taken.
    pub(crate) fn to_be_dropped(&self) -> usize {
        (self.shared.flush_boundary.load(Ordering::Acquire).saturating_sub(self.taken) / CHANNELS as u64) as usize
    }

    /// Frames taken so far, played or dropped.
    pub fn taken_frames(&self) -> u64 {
        self.taken / CHANNELS as u64
    }

    /// From now on keeps the last `frames` taken, so that they can be
    /// given back. Allocates: not for a real-time callback.
    pub fn remember(&mut self, frames: usize) {
        let mut waiting = vec![0.0; self.again];
        if self.again > 0 {
            self.past.copy(self.again, &mut waiting);
        }
        let size = (frames * CHANNELS).max(waiting.len());
        self.past = Past { ring: vec![0.0; size], keeping: true, end: 0, held: 0 };
        self.past.push(&waiting);
    }

    /// Gives back everything taken from `frame` on, as far as it was
    /// kept: it is taken again next, before anything new. For an output
    /// that has let go of audio before it was heard. Nothing more is kept
    /// after this.
    pub fn rewind_to(&mut self, frame: u64) {
        let kept = self.past.held - self.again;
        let back = self.taken.saturating_sub(frame * CHANNELS as u64).min(kept as u64);
        self.past.keeping = false;
        self.again += back as usize;
        self.taken -= back;
        self.shared.taken.store(self.taken, Ordering::Release);
        self.shared.latency_frames.store(0, Ordering::Relaxed);
        self.shared.clocked.store(false, Ordering::Release);
    }

    /// Where it is now, for [`Drain::go_back_to`].
    pub(crate) fn point(&self) -> Point {
        Point {
            taken: self.taken,
            level: self.level,
            drying: self.drying,
            volume: self.volume,
            pause_at: self.pause_at,
            fade_at: self.fade_at,
        }
    }

    /// Whether everything since `point` can be given back: it is still
    /// kept, and none of it was dropped by a jump.
    pub(crate) fn has_since(&self, point: &Point) -> bool {
        let kept = (self.past.held - self.again) as u64;
        !self.dropping && point.taken >= self.drop_until.min(self.taken) && self.taken - point.taken <= kept
    }

    /// Gives back everything since `point`, for an output that dropped it
    /// and plays on without a break: what is taken next follows the audio
    /// before that point as if nothing had come in between.
    pub(crate) fn go_back_to(&mut self, point: &Point) {
        self.again += (self.taken - point.taken) as usize;
        self.taken = point.taken;
        self.shared.taken.store(self.taken, Ordering::Release);
        (self.level, self.drying) = (point.level, point.drying);
        (self.volume, self.pause_at, self.fade_at) = (point.volume, point.pause_at, point.fade_at);
    }

    /// Says which frame is heard, and when that was, in place of a delay:
    /// for an output that takes audio seconds ahead. `None`: playback has
    /// not begun, and what is heard stays where it is.
    /// The time is by [`uptime`].
    pub fn set_clock(&self, heard: Option<(u64, Duration)>) {
        let clock = heard.map_or_else(
            || (self.taken_frames().saturating_sub(self.shared.latency_frames()), None),
            |(frame, at)| (frame, Some(at)),
        );
        *self.shared.clock.held() = clock;
        self.shared.clocked.store(true, Ordering::Release);
    }

    pub(crate) fn heard_by_clock(&self) -> u64 {
        self.shared.heard_by_clock()
    }

    /// Hardware that is handed audio far ahead has begun, `took` after it
    /// was asked to.
    pub(crate) fn note_beginning(&self, took: Duration) {
        self.shared.began_in.store(took.as_micros().min(1_000_000) as u64, Ordering::Relaxed);
        self.shared.began_known.store(true, Ordering::Release);
    }

    /// Paused, and silent already.
    pub(crate) fn be_paused(&mut self) {
        self.level = 0;
        self.pause_at = Some(0.0);
    }

    /// Samples that can be taken right now.
    fn ready(&self) -> usize {
        self.again + self.rx.slots()
    }

    /// Takes samples, as many as there are up to the length of `out`:
    /// what was given back first.
    fn take(&mut self, out: &mut [f32]) -> usize {
        let old = self.again.min(out.len());
        if old > 0 {
            self.past.copy(self.again, &mut out[..old]);
            self.again -= old;
        }
        let (got, _) = self.rx.pop_partial_slice(&mut out[old..]);
        let n = got.len();
        if self.past.keeping {
            self.past.push(&out[old..old + n]);
        }
        self.taken += (old + n) as u64;
        old + n
    }

    /// Passes over `n` samples, or as many as there are.
    fn skip(&mut self, n: usize) -> usize {
        let old = self.again.min(n);
        self.again -= old;
        let new = (n - old).min(self.rx.slots());
        if let Ok(chunk) = self.rx.read_chunk(new) {
            chunk.commit_all();
        }
        if new > 0 {
            // What is kept has to be what came right before.
            (self.past.end, self.past.held) = (0, 0);
        }
        self.taken += (old + new) as u64;
        old + new
    }

    /// How many of the frames that wait, up to `most`, are silent from the
    /// next one on; and whether all that wait are.
    pub(crate) fn silence_ahead(&mut self, most: usize) -> (usize, bool) {
        let most = most * CHANNELS;
        let mut old = vec![0.0; self.again.min(most)];
        if !old.is_empty() {
            self.past.copy(self.again, &mut old);
        }
        let new = (most - old.len()).min(self.rx.slots());
        let ready = self.ready();
        // Looked at and left there.
        let Ok(chunk) = self.rx.read_chunk(new) else { return (0, false) };
        let (first, second) = chunk.as_slices();
        let silent = old.iter().chain(first).chain(second).take_while(|s| s.abs() <= NOTHING).count();
        (silent / CHANNELS, silent == ready)
    }

    /// Passes over up to `frames` of silence that are next, to make up for
    /// silence of that length that was heard while the output changed. What
    /// comes after it still fades in before it is loud.
    pub(crate) fn make_up(&mut self, frames: usize) {
        let fade = self.fade_frames();
        let (silent, _) = self.silence_ahead(frames + fade);
        self.skip(silent.saturating_sub(fade).min(frames) * CHANNELS);
        self.shared.taken.store(self.taken, Ordering::Release);
    }

    /// Looks for a moment of silence in what is played.
    fn note_quiet(&mut self, out: &[f32], silent: bool) {
        let loud = silent || out.iter().any(|s| s.abs() > NOTHING);
        self.quiet_for = if loud { 0 } else { self.quiet_for + out.len() / CHANNELS };
        // Long enough not to be a wave passing through zero.
        let quiet = self.quiet_for >= 5 * self.steps as usize;
        if self.shared.quiet_now.swap(quiet, Ordering::Relaxed) != quiet && quiet {
            self.engine.unpark();
        }
    }

    /// Makes the next audio fade in from silence: for an output that is
    /// starting again after it had stopped.
    pub fn start_from_silence(&mut self) {
        self.level = 0;
        self.drying = false;
    }

    /// The length of the fades this side makes by itself, in frames. With
    /// fewer than a call's worth and this many more waiting, and more to
    /// come, the level starts to fall.
    pub fn fade_frames(&self) -> usize {
        self.steps as usize
    }

    /// Whether the engine has said it has nothing more to play.
    pub fn finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    /// Fills `out` (interleaved stereo) with the next audio, or silence
    /// where there is none. Safe to call from a real-time callback: it
    /// never waits, allocates or frees.
    pub fn fill(&mut self, out: &mut [f32]) {
        let Some((last, at)) = self.last.as_mut() else { return self.fill_next(out) };
        let from = (*at).min(last.len());
        let n = out.len().min(last.len() - from);
        out[..n].copy_from_slice(&last[from..from + n]);
        out[n..].fill(0.0);
        *at += out.len();
        // Only ended once its last has surely been heard: some hardware
        // drops what it still has when it is stopped.
        let quiet = at.saturating_sub(last.len()) / CHANNELS;
        if quiet >= self.shared.rate as usize / 2 && self.shared.handing() == Handing::Over {
            self.shared.set_handing(Handing::Done);
            self.engine.unpark();
        }
    }

    /// Has another output take over `ahead` frames from here, while the
    /// one that calls [`Drain::fill`] still plays: that one gets those
    /// frames and then `fade` more in which it goes silent, and nothing
    /// after. The other, by [`Drain::fill_next`], goes on after `ahead`,
    /// and has to come in over the same `fade` frames. False if there is
    /// not enough audio yet; nothing has changed then.
    pub(crate) fn hand_over(&mut self, ahead: usize, fade: usize) -> bool {
        let shared = &self.shared;
        let undisturbed = self.level == self.steps
            && !self.dropping
            && self.to_be_dropped() == 0
            && self.seen_flush == shared.flush_gen.load(Ordering::Acquire)
            && !shared.paused.load(Ordering::Acquire)
            && !shared.hold.load(Ordering::Acquire);
        if !undisturbed || shared.handing() != Handing::Not || self.last.is_some() || self.available() < ahead + fade + 2 * self.fade_frames() {
            return false;
        }
        let mut last = vec![0.0; (ahead + fade) * CHANNELS];
        let (whole, going) = last.split_at_mut(ahead * CHANNELS);
        self.fill_next(whole);
        let point = self.point();
        self.fill_next(going);
        self.go_back_to(&point);
        for (i, frame) in going.chunks_exact_mut(CHANNELS).enumerate() {
            let gain = 1.0 - (i as f32 + 0.5) / fade as f32;
            frame.iter_mut().for_each(|s| *s *= gain);
        }
        self.last = Some((last, 0));
        self.shared.set_handing(Handing::Over);
        true
    }

    /// The other output is the only one now, or there is none.
    pub(crate) fn all_handed_over(&mut self) {
        self.last = None;
        self.shared.cut.store(false, Ordering::Release);
        self.shared.set_handing(Handing::Not);
    }

    /// Has the other output not take over any more, and says how far it had
    /// come: with [`Handing::Over`] or [`Handing::Done`] it has already.
    pub(crate) fn no_handing_over(&self) -> Handing {
        let come = self.shared.handing();
        if come == Handing::Not {
            self.shared.set_handing(Handing::Failed);
        }
        come
    }

    /// The other output, that took over, has ended: what is left for this
    /// one is not to be heard, nor is anything new until it has ended too.
    pub(crate) fn cut_last(&mut self) {
        if self.last.is_some() {
            self.last = Some((Vec::new(), 0));
            self.shared.cut.store(true, Ordering::Release);
        }
    }

    /// Could not take over: see [`Handing::Failed`].
    pub(crate) fn not_handed_over(&self) {
        self.shared.set_handing(Handing::Failed);
        self.engine.unpark();
    }

    pub(crate) fn wants_no_audio(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire) || self.shared.hold.load(Ordering::Acquire) || self.finished()
    }

    /// [`Drain::fill`] for the output that has taken over.
    pub(crate) fn fill_next(&mut self, out: &mut [f32]) {
        self.shared.pulls.fetch_add(1, Ordering::Relaxed);
        // A pause that ends within this call takes no more audio than
        // is heard of it, so that playback goes on from there.
        let last = if self.shared.paused.load(Ordering::Acquire) {
            let whole = self.shared.pause_out.load(Ordering::Relaxed) as f32;
            (self.pause_at.unwrap_or(0.0) * whole).ceil() as usize * CHANNELS
        } else {
            0
        };
        if last > 0 && last < out.len() {
            let (fading, rest) = out.split_at_mut(last);
            self.fill_some(fading);
            self.pause_at = Some(0.0);
            self.fill_some(rest);
        } else {
            self.fill_some(out);
        }
    }

    fn fill_some(&mut self, out: &mut [f32]) {
        let shared = self.shared.clone();
        let paused = shared.paused.load(Ordering::Acquire);
        let gen = shared.flush_gen.load(Ordering::Acquire);
        if gen != self.seen_flush {
            self.seen_flush = gen;
            self.drop_until = shared.flush_boundary.load(Ordering::Acquire);
            self.dropping = self.taken < self.drop_until;
            self.fade_in_after_drop = shared.fade_next_in.load(Ordering::Acquire);
            if !self.dropping && self.fade_in_after_drop {
                // Nothing to fade out and drop first: what comes next
                // starts from silence right away.
                self.level = 0;
            }
            self.start_waits = !self.fade_in_after_drop;
        }
        let (pause_out, pause_in) = (shared.pause_out.load(Ordering::Relaxed), shared.pause_in.load(Ordering::Relaxed));
        if paused && (self.pause_at.is_none() || (pause_out > 0 && self.pause_at == Some(0.0))) {
            // Silent already: there is nothing left to fade out.
            self.level = 0;
        }
        let mut pause_at = self.pause_at.unwrap_or(if paused { 0.0 } else { 1.0 });
        if paused && pause_out == 0 {
            pause_at = 0.0;
        } else if !paused && (std::mem::take(&mut self.start_waits) || pause_in == 0) {
            pause_at = 1.0;
        }
        self.pause_at = Some(pause_at);
        let quiet = paused && pause_at <= 0.0;
        shared.quiet.store(quiet, Ordering::Release);
        let silent = quiet || shared.hold.load(Ordering::Acquire);

        // Enough for this call and a fade after it? If not, and more audio
        // is meant to come, the engine has fallen behind: what is left is
        // faded away, so that running dry is a dip and not a click.
        let enough = self.ready() >= out.len() + self.fade_frames() * CHANNELS || shared.silence_expected();
        if self.level == self.steps && !silent && !self.dropping && enough {
            // The usual case: a plain copy, nothing touched.
            let n = self.take(out);
            if n < out.len() {
                out[n..].fill(0.0);
                if !shared.silence_expected() {
                    shared.underrun_frames.fetch_add(((out.len() - n) / CHANNELS) as u64, Ordering::Relaxed);
                }
            }
        } else {
            self.fill_ramped(out, silent);
        }

        // The volume is applied here, after the buffer, so that a change
        // is heard at once. It moves across one call's worth of audio.
        let volume = f32::from_bits(shared.volume.load(Ordering::Relaxed));
        if volume != 1.0 || self.volume != 1.0 {
            let frames = (out.len() / CHANNELS).max(1);
            let step = (volume - self.volume) / frames as f32;
            let mut gain = self.volume;
            for frame in out.chunks_exact_mut(CHANNELS) {
                gain += step;
                frame.iter_mut().for_each(|s| *s *= gain);
            }
            self.volume = volume;
        }
        if !quiet {
            let (to, frames) = if paused { (0.0, pause_out) } else { (1.0, pause_in) };
            self.pause_at = Some(glide(out, pause_at, to, frames));
        }
        let fade_to = f32::from_bits(shared.fade_to.load(Ordering::Acquire));
        self.fade_at = glide(out, self.fade_at, fade_to, shared.fade_frames.load(Ordering::Relaxed));

        if shared.seek_quiet.load(Ordering::Relaxed) {
            self.note_quiet(out, silent);
        }
        shared.taken.store(self.taken, Ordering::Release);
        // Ask for more when running low, but not when there is none to be
        // had: the engine wakes itself when that changes.
        if self.rx.slots() < self.wake_below
            && !shared.finished.load(Ordering::Relaxed)
            && !silent
        {
            self.engine.unpark();
        }
    }

    /// The path taken while fading: into or out of silence, or out of
    /// audio that is about to be dropped.
    fn fill_ramped(&mut self, out: &mut [f32], silent: bool) {
        let mut at = 0;
        // Fade out what is playing, if anything is.
        let scale = 1.0 / self.steps as f32;
        if (silent || self.dropping) && self.level > 0 {
            let frames = (self.level as usize).min(out.len() / CHANNELS);
            let n = self.take(&mut out[..frames * CHANNELS]);
            for frame in out[..n].chunks_exact_mut(CHANNELS) {
                self.level -= 1;
                let gain = self.level as f32 * scale;
                frame.iter_mut().for_each(|s| *s *= gain);
            }
            at = n;
            if n < frames * CHANNELS {
                // Nothing left to fade.
                self.level = 0;
            }
        }
        if self.level == 0 && self.dropping {
            while self.taken < self.drop_until {
                if self.skip((self.drop_until - self.taken) as usize) == 0 {
                    break;
                }
            }
            // What was fed before the request is always in the buffer, so
            // this is complete. There is room for the new audio now.
            self.dropping = false;
            if !self.fade_in_after_drop && !silent {
                // The start of a track: as it is.
                self.level = self.steps;
            }
            self.engine.unpark();
        }
        if silent || self.dropping {
            self.drying = false;
        }
        // Fade back in with what follows.
        if !silent && !self.dropping && at < out.len() {
            // What is there now; anything added while this runs waits for
            // the next call.
            let there = self.available();
            let want = (out.len() - at) / CHANNELS;
            // With too little left, and more meant to come, the level
            // goes down with it: it reaches silence on the last frame. A
            // fade-in under way from silence is left to finish.
            let short = there < want + self.steps as usize && !self.shared.silence_expected();
            let guard = short && (self.drying || self.level == self.steps);
            let n = self.take(&mut out[at..at + want.min(there) * CHANNELS]);
            for (i, frame) in out[at..at + n].chunks_exact_mut(CHANNELS).enumerate() {
                let left = if guard { (there - i - 1).min(self.steps as usize) as u32 } else { self.steps };
                if self.level > left {
                    self.level = left;
                } else if self.level < left {
                    self.level += 1;
                }
                if self.level < self.steps {
                    let gain = self.level as f32 * scale;
                    frame.iter_mut().for_each(|s| *s *= gain);
                }
            }
            self.drying = guard && self.level < self.steps;
            if n < out.len() - at && !self.shared.silence_expected() {
                self.shared.underrun_frames.fetch_add(((out.len() - at - n) / CHANNELS) as u64, Ordering::Relaxed);
            }
            at += n;
        }
        out[at..].fill(0.0);
    }
}

/// What is no louder than this counts as silence: about -60 dB.
const NOTHING: f32 = 0.001;

/// Fades `out` from `at` towards `to`, both between 0 (silence) and 1
/// (as it is), at a pace that takes `frames` for all the way. Returns
/// how far it got. The loudness follows the square, which is heard as an
/// even fade; at 1 the audio is not touched.
fn glide(out: &mut [f32], mut at: f32, to: f32, frames: u32) -> f32 {
    if at == to && at == 1.0 {
        return at;
    }
    let step = if frames == 0 { 1.0 } else { 1.0 / frames as f32 };
    for frame in out.chunks_exact_mut(CHANNELS) {
        at = if at < to { (at + step).min(to) } else { (at - step).max(to) };
        let gain = at * at;
        frame.iter_mut().for_each(|s| *s *= gain);
    }
    at
}

/// Something that plays what the engine renders.
pub trait Output: Send {
    /// The sample rate the output runs at, which the engine then uses.
    fn rate(&self) -> u32;

    /// Starts taking audio from `drain`. Called again with the same drain
    /// after [`Output::rate`] has changed.
    fn start(&mut self, drain: SharedDrain) -> Result<(), String>;

    /// Stops taking audio.
    fn stop(&mut self);

    /// Whether audio is taken at the pace it plays. If not, the engine
    /// lets the taker wait for a slow track instead of covering the wait
    /// with silence.
    fn realtime(&self) -> bool {
        true
    }

    /// A change the engine should react to since the last call, if any.
    fn poll(&mut self) -> Option<OutputChange> {
        None
    }

    /// Looks at what there is to play through now, before an output that
    /// was stopped for a while is started again. Returns the rate.
    fn look_again(&mut self) -> u32 {
        self.rate()
    }

    /// Whether the listener has the application in sight. Out of sight, a
    /// change of volume or a pause may be heard a little later if that
    /// lets the processor sleep. Going out of sight makes no gap.
    fn in_sight(&mut self, _seen: bool) {}

    /// Whether some audio is lost when a playing output is told that it is
    /// in sight again. The player then tells it while the music is silent.
    fn skips_into_sight(&self) -> bool {
        false
    }

    /// Gets ready to hand audio over seconds ahead, to hardware that plays
    /// it by itself; what plays now carries on. False where that is not
    /// to be had.
    fn ready_far_ahead(&mut self) -> bool {
        false
    }

    /// Has the hardware that takes audio far ahead start beside what plays
    /// now, with silence, find out which moment of the music it would come
    /// in at, and take over there by itself: nothing is heard of it. It
    /// lets the drain know how that goes. False where it cannot be tried.
    fn start_beside(&mut self, _drain: SharedDrain) -> bool {
        false
    }

    /// Ends what is started beside: `over` says that it has taken over,
    /// and then what played before is what ends.
    fn end_beside(&mut self, _over: bool) {}

    /// Goes on in the way made ready. Stopping, by [`Output::stop`], gives
    /// back to the drain what has not been heard.
    fn start_far_ahead(&mut self, _drain: SharedDrain) -> Result<(), String> {
        Err("this output does not play ahead".into())
    }

    /// A name for what is played through now, to remember something of it
    /// by: the same whenever that is in use.
    fn known_as(&self) -> Option<String> {
        None
    }

    /// While playing far ahead: takes back what was handed over, all but
    /// the next moment of it, and plays on without a break. What is taken
    /// from the drain next is heard right after that moment; little or
    /// nothing is taken before [`Output::go_on`]. False where that cannot
    /// be done, and then nothing has changed.
    fn take_back(&mut self) -> bool {
        false
    }

    /// What was taken back is ready to be handed over anew.
    fn go_on(&mut self) {}

    /// The rate the output would run at if asked for `wanted`, a track's
    /// own rate: that rate where it can be had, the output's own where
    /// not. `None` asks what it runs at when nothing is asked of it.
    /// Nothing changes by asking this.
    fn rate_if_asked(&mut self, _wanted: Option<u32>) -> u32 {
        self.rate()
    }

    /// Asks for `wanted` from the next [`Output::start`] on;
    /// [`Output::rate`] says at once what that will give.
    fn ask_rate(&mut self, _wanted: Option<u32>) {}
}

/// Something that happened to an output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputChange {
    /// The output now runs at this rate and must be started again.
    Rate(u32),
    /// The system moved playback to another output by itself, and it
    /// carried on: there is nothing to do but say so.
    Moved,
    /// Another output was chosen, which runs at this rate. The one
    /// before still plays, so what is sounding can be faded out before
    /// the output is started again.
    Chosen(u32),
    /// The output stopped working and could not be brought back yet.
    Lost(String),
}

/// An output that plays to nowhere at the pace of a real device, for tests
/// and for measuring the engine.
pub struct NullOutput {
    rate: u32,
    period_frames: usize,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl NullOutput {
    /// `period_frames` is how much audio it takes at a time.
    pub fn new(rate: u32, period_frames: usize) -> Self {
        Self { rate, period_frames: period_frames.max(1), stop: Arc::new(AtomicBool::new(false)), thread: None }
    }
}

impl Output for NullOutput {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn start(&mut self, drain: SharedDrain) -> Result<(), String> {
        self.stop();
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        let (rate, period) = (self.rate, self.period_frames);
        let handle = thread::Builder::new()
            .name("rustyamp-null-out".into())
            .spawn(move || {
                let mut block = vec![0.0f32; period * CHANNELS];
                let tick = Duration::from_secs_f64(period as f64 / rate as f64);
                let mut due = Instant::now() + tick;
                while !stop.load(Ordering::Acquire) {
                    if let Ok(mut drain) = drain.try_lock() {
                        drain.fill(&mut block);
                    }
                    let now = Instant::now();
                    if due > now {
                        thread::sleep(due - now);
                    }
                    due += tick;
                }
            })
            .map_err(|e| e.to_string())?;
        self.thread = Some(handle);
        Ok(())
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for NullOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

/// An output the caller pulls by hand, as fast as it likes. For tests and
/// for rendering to a file.
pub struct ManualOutput {
    rate: u32,
    /// The rate it runs at when nothing is asked of it.
    own: u32,
    /// The other rates it can be asked for.
    rates: Vec<u32>,
    realtime: bool,
    drain: Arc<Mutex<Option<SharedDrain>>>,
    happenings: Arc<Mutex<std::collections::VecDeque<Happening>>>,
    lost: bool,
}

/// What a test makes happen to a [`ManualOutput`].
enum Happening {
    /// The device is gone.
    Lost(String),
    /// A device is there (again), running at this rate.
    Device(u32),
    /// The listener chose another device, running at this rate.
    Chosen(u32),
}

/// The pulling end of a [`ManualOutput`].
#[derive(Clone)]
pub struct ManualPull {
    drain: Arc<Mutex<Option<SharedDrain>>>,
    happenings: Arc<Mutex<std::collections::VecDeque<Happening>>>,
}

impl ManualOutput {
    pub fn new(rate: u32) -> (Self, ManualPull) {
        let drain = Arc::new(Mutex::new(None));
        let happenings = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        (
            Self {
                rate,
                own: rate,
                rates: Vec::new(),
                realtime: false,
                drain: drain.clone(),
                happenings: happenings.clone(),
                lost: false,
            },
            ManualPull { drain, happenings },
        )
    }

    /// Makes it an output that can be asked for these rates, as a device
    /// that takes more than one is.
    pub fn with_rates(mut self, rates: &[u32]) -> Self {
        self.rates = rates.to_vec();
        self
    }

    /// Makes the engine treat this output as one that plays in real time.
    pub fn paced(mut self) -> Self {
        self.realtime = true;
        self
    }
}

impl ManualPull {
    /// Stands in for the device going away, as when it is unplugged. The
    /// engine hears of it the next time it looks: within two seconds, or
    /// as soon as it is given a command.
    pub fn lose_device(&self, message: &str) {
        if let Ok(mut h) = self.happenings.lock() {
            h.push_back(Happening::Lost(message.to_string()));
        }
    }

    /// Whether the engine has the output open.
    pub fn is_open(&self) -> bool {
        self.drain.lock().is_ok_and(|slot| slot.is_some())
    }

    /// Stands in for a device appearing, or the system's choice of device
    /// changing, to one that runs at `rate`.
    pub fn device_at(&self, rate: u32) {
        if let Ok(mut h) = self.happenings.lock() {
            h.push_back(Happening::Device(rate));
        }
    }

    /// Stands in for the listener choosing another device, one that
    /// runs at `rate`, while this one still plays.
    pub fn choose_device_at(&self, rate: u32) {
        if let Ok(mut h) = self.happenings.lock() {
            h.push_back(Happening::Chosen(rate));
        }
    }

    /// Whether the engine has the output running.
    pub fn is_running(&self) -> bool {
        self.drain.lock().is_ok_and(|slot| slot.is_some())
    }

    /// Takes the next audio into `out`. Returns false until the engine has
    /// started the output.
    pub fn fill(&self, out: &mut [f32]) -> bool {
        let Ok(slot) = self.drain.lock() else { return false };
        let Some(drain) = slot.as_ref() else {
            out.fill(0.0);
            return false;
        };
        match drain.lock() {
            Ok(mut drain) => drain.fill(out),
            Err(_) => return false,
        }
        true
    }
}

impl ManualPull {
    /// Like [`ManualPull::fill`], but first waits, up to `patience`, until
    /// the engine has rendered enough to fill `out` or has nothing more.
    /// Returns how many of the frames are real audio.
    pub fn pull(&self, out: &mut [f32], patience: Duration) -> usize {
        let want = out.len() / CHANNELS;
        let deadline = Instant::now() + patience;
        let state = || -> Option<(usize, bool)> {
            let slot = self.drain.lock().ok()?;
            let drain = slot.as_ref()?.lock().ok()?;
            // Enough for the audio to pass untouched.
            Some((drain.available().saturating_sub(drain.fade_frames()), drain.finished()))
        };
        let mut ready = 0;
        loop {
            if let Some((available, finished)) = state() {
                ready = available.min(want);
                // Finished with audio still arriving means it is draining.
                if available >= want || (finished && Instant::now() + patience > deadline + Duration::from_millis(30)) {
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
        self.fill(out);
        ready
    }
}

impl Output for ManualOutput {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn realtime(&self) -> bool {
        self.realtime
    }

    fn start(&mut self, drain: SharedDrain) -> Result<(), String> {
        if let Ok(mut slot) = self.drain.lock() {
            *slot = Some(drain);
        }
        Ok(())
    }

    fn stop(&mut self) {
        if let Ok(mut slot) = self.drain.lock() {
            *slot = None;
        }
    }

    fn poll(&mut self) -> Option<OutputChange> {
        let happening = self.happenings.lock().ok()?.pop_front()?;
        match happening {
            Happening::Lost(message) => {
                self.stop();
                let first = !self.lost;
                self.lost = true;
                first.then_some(OutputChange::Lost(message))
            }
            Happening::Device(rate) => {
                self.lost = false;
                self.rate = rate;
                self.own = rate;
                Some(OutputChange::Rate(rate))
            }
            Happening::Chosen(rate) => {
                self.rate = rate;
                self.own = rate;
                Some(OutputChange::Chosen(rate))
            }
        }
    }

    fn rate_if_asked(&mut self, wanted: Option<u32>) -> u32 {
        wanted.filter(|rate| self.rates.contains(rate)).unwrap_or(self.own)
    }

    fn ask_rate(&mut self, wanted: Option<u32>) {
        self.rate = self.rate_if_asked(wanted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(from: usize, frames: usize) -> Vec<f32> {
        (from..from + frames).flat_map(|i| [i as f32, -(i as f32)]).collect()
    }

    fn pair() -> (Feed, Drain) {
        buffer(48_000, 0.5, 0.25, thread::current())
    }

    #[test]
    fn audio_passes_through_untouched() {
        let (mut feed, mut drain) = pair();
        feed.push(&ramp(0, 5000));
        let mut out = vec![9.0f32; 3000 * CHANNELS];
        drain.fill(&mut out);
        assert_eq!(out, ramp(0, 3000));
        assert_eq!(feed.taken_frames(), 3000);
        assert_eq!(feed.level(), 2000);
    }

    #[test]
    fn an_empty_buffer_gives_silence_and_is_counted() {
        let (mut feed, mut drain) = pair();
        // Before anything is to be played, silence is no fault.
        let mut out = vec![9.0f32; 300 * CHANNELS];
        drain.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(feed.stats().underrun_frames, 0);
        // With audio under way it is.
        feed.set_finished(false);
        feed.push(&ramp(0, 100));
        drain.fill(&mut out);
        assert!(out[200..].iter().all(|&s| s == 0.0));
        assert_eq!(feed.stats().underrun_frames, 200);
        // Not counted once the engine says it is done.
        feed.set_finished(true);
        drain.fill(&mut out);
        assert_eq!(feed.stats().underrun_frames, 200);
    }

    #[test]
    fn the_delay_of_an_output_that_is_not_heard_any_more_says_nothing() {
        let (mut feed, mut drain) = pair();
        feed.set_finished(false);
        feed.push(&ramp(0, 10_000));
        drain.set_latency_frames(500);
        drain.fill(&mut vec![0.0; 1_000 * CHANNELS]);
        assert!(drain.hand_over(1_000, 100));
        // The other one has taken over and ended, and the old one, not
        // stopped yet, still says how it stands.
        drain.cut_last();
        drain.rewind_to(1_500);
        drain.set_latency_frames(500);
        assert_eq!(feed.stats().latency_frames, 0);
        // When it is started again it counts.
        drain.all_handed_over();
        drain.set_latency_frames(500);
        assert_eq!(feed.stats().latency_frames, 500);
    }

    #[test]
    fn running_dry_is_a_dip_not_a_click() {
        // The engine has fallen behind: the buffer empties in the middle
        // of a call. What is left fades away, to silence on its last
        // frame; when audio comes again it fades back in.
        let (mut feed, mut drain) = pair();
        let fade = drain.fade_frames();
        assert_eq!(fade, 576, "12 ms");
        feed.set_finished(false);
        let steady = vec![1.0f32; 4000 * CHANNELS];
        feed.push(&steady);
        let mut out = vec![9.0f32; 3000 * CHANNELS];
        drain.fill(&mut out);
        assert!(out.iter().all(|&s| s == 1.0), "plenty left: untouched");
        // A thousand frames left for a call of three thousand.
        drain.fill(&mut out);
        let left: Vec<f32> = out.chunks(CHANNELS).map(|f| f[0]).collect();
        assert!(left[..1000 - fade].iter().all(|&s| s == 1.0), "untouched until the fade");
        let step = 1.0 / fade as f32;
        for (i, pair) in left[1000 - fade - 1..1000].windows(2).enumerate() {
            assert!((pair[0] - pair[1] - step).abs() < 1e-6, "step {i}: {} to {}", pair[0], pair[1]);
        }
        assert_eq!(left[999], 0.0, "silent on the last frame there was");
        assert!(left[1000..].iter().all(|&s| s == 0.0));
        assert_eq!(feed.stats().underrun_frames, 2000);
        // Audio again: in from silence, then untouched.
        feed.push(&steady);
        drain.fill(&mut out);
        let left: Vec<f32> = out.chunks(CHANNELS).map(|f| f[0]).collect();
        assert!((left[0] - step).abs() < 1e-6 && left[fade - 2] < 1.0);
        assert!(left.windows(2).all(|p| p[1] >= p[0]), "rises without a step back");
        assert!(left[fade - 1..].iter().all(|&s| s == 1.0));
    }

    #[test]
    fn a_buffer_that_gets_low_and_is_topped_up_recovers_without_reaching_silence() {
        let (mut feed, mut drain) = pair();
        let fade = drain.fade_frames();
        feed.set_finished(false);
        feed.push(&vec![1.0f32; (480 + 300) * CHANNELS]);
        let mut out = vec![0.0f32; 480 * CHANNELS];
        // After this call 300 frames are left: the level is down to match.
        drain.fill(&mut out);
        let low = out[out.len() - 1];
        assert!((low - 300.0 / fade as f32).abs() < 1e-6, "level {low}");
        // More arrives in time.
        feed.push(&vec![1.0f32; 4000 * CHANNELS]);
        drain.fill(&mut out);
        let left: Vec<f32> = out.chunks(CHANNELS).map(|f| f[0]).collect();
        assert!(left[0] > low && left.windows(2).all(|p| p[1] >= p[0]));
        assert_eq!(left[fade - 300], 1.0);
        assert_eq!(feed.stats().underrun_frames, 0);
    }

    #[test]
    fn the_end_of_the_music_is_not_faded() {
        // Running out is what should happen when the engine has said
        // there is no more.
        let (mut feed, mut drain) = pair();
        feed.set_finished(false);
        feed.push(&ramp(1, 1000));
        feed.set_finished(true);
        let mut out = vec![9.0f32; 3000 * CHANNELS];
        drain.fill(&mut out);
        assert_eq!(&out[..2000], &ramp(1, 1000)[..]);
        assert!(out[2000..].iter().all(|&s| s == 0.0));
        assert_eq!(feed.stats().underrun_frames, 0);
    }

    #[test]
    fn pausing_fades_out_and_keeps_the_rest() {
        let (mut feed, mut drain) = pair();
        feed.push(&vec![1.0f32; 20_000 * CHANNELS]);
        let mut out = vec![0.0f32; 2000 * CHANNELS];
        drain.fill(&mut out);
        feed.set_paused(true);
        drain.fill(&mut out);
        // A fade of about 12 ms, then silence.
        assert!(out[0] < 1.0 && out[0] > 0.9);
        assert!(out[..400 * CHANNELS].windows(2).all(|w| w[1] <= w[0]));
        assert!(out[700 * CHANNELS..].iter().all(|&s| s == 0.0));
        let held = feed.level();
        drain.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(feed.level(), held, "nothing is taken while paused");
        feed.set_paused(false);
        drain.fill(&mut out);
        assert!(out[0] > 0.0 && out[0] < 0.1);
        assert_eq!(out[1000 * CHANNELS], 1.0);
    }

    #[test]
    fn a_flush_drops_the_old_audio_and_moves_to_the_new() {
        let (mut feed, mut drain) = pair();
        feed.push(&vec![1.0f32; 10_000 * CHANNELS]);
        let mut out = vec![0.0f32; 1000 * CHANNELS];
        drain.fill(&mut out);
        feed.flush();
        feed.push(&vec![-0.5f32; 10_000 * CHANNELS]);
        drain.fill(&mut out);
        // The old audio fades out, then the new fades in, in one call.
        assert!(out[0] > 0.9);
        assert!(out.iter().any(|&s| s < 0.0));
        assert_eq!(feed.taken_frames(), 10_000 + (out.iter().filter(|&&s| s < 0.0).count() / CHANNELS) as u64);
        drain.fill(&mut out);
        assert_eq!(out[999 * CHANNELS], -0.5);
        assert_eq!(feed.stats().underrun_frames, 0);
    }

    #[test]
    fn a_flush_while_paused_is_silent() {
        let (mut feed, mut drain) = pair();
        feed.push(&vec![1.0f32; 10_000 * CHANNELS]);
        let mut out = vec![0.0f32; 1000 * CHANNELS];
        feed.set_paused(true);
        drain.fill(&mut out);
        drain.fill(&mut out);
        feed.flush();
        feed.push(&vec![0.25f32; 4000 * CHANNELS]);
        drain.fill(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(feed.level(), 4000);
        feed.set_paused(false);
        drain.fill(&mut out);
        assert_eq!(out[999 * CHANNELS], 0.25);
    }
}
