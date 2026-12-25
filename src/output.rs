//! The buffer between the engine and whatever plays its audio.
//!
//! The engine renders into a [`Feed`] in bursts; the output takes audio out
//! of the matching [`Drain`] a little at a time, usually from a real-time
//! callback. Pausing, and throwing away what is buffered after a seek, are
//! done on the drain side, so they take effect within milliseconds however
//! much audio is buffered.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer, RingBuffer};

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
    /// How many times the output has asked for audio.
    pulls: AtomicU64,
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
    taken: u64,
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
        taken: AtomicU64::new(0),
        underrun_frames: AtomicU64::new(0),
        // Nothing to play yet: silence is no fault.
        finished: AtomicBool::new(true),
        pending: AtomicBool::new(false),
        latency_frames: AtomicU64::new(0),
        pulls: AtomicU64::new(0),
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
        taken: 0,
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
            latency_frames: self.shared.latency_frames.load(Ordering::Relaxed),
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

    pub(crate) fn taken_frames(&self) -> u64 {
        self.taken.load(Ordering::Acquire) / CHANNELS as u64
    }

    pub(crate) fn latency_frames(&self) -> u64 {
        self.latency_frames.load(Ordering::Relaxed)
    }

    pub(crate) fn stats(&self) -> OutputStats {
        OutputStats {
            underrun_frames: self.underrun_frames.load(Ordering::Relaxed),
            pulls: self.pulls.load(Ordering::Relaxed),
            latency_frames: self.latency_frames.load(Ordering::Relaxed),
        }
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
        self.shared.latency_frames.store(frames, Ordering::Relaxed);
    }

    /// Wakes the engine thread, for news it should not wait to hear.
    pub fn wake_engine(&self) {
        self.engine.unpark();
    }

    /// Frames that can be taken right now.
    pub fn available(&self) -> usize {
        self.rx.slots() / CHANNELS
    }

    /// Whether the engine has said it has nothing more to play.
    pub fn finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    /// Fills `out` (interleaved stereo) with the next audio, or silence
    /// where there is none. Safe to call from a real-time callback: it
    /// never waits, allocates or frees.
    pub fn fill(&mut self, out: &mut [f32]) {
        let shared = self.shared.clone();
        shared.pulls.fetch_add(1, Ordering::Relaxed);
        let gen = shared.flush_gen.load(Ordering::Acquire);
        if gen != self.seen_flush {
            self.seen_flush = gen;
            self.drop_until = shared.flush_boundary.load(Ordering::Acquire);
            self.dropping = self.taken < self.drop_until;
        }
        let silent = shared.paused.load(Ordering::Acquire) || shared.hold.load(Ordering::Acquire);

        if self.level == self.steps && !silent && !self.dropping {
            // The usual case: a plain copy, nothing touched.
            let (got, _) = self.rx.pop_partial_slice(out);
            let n = got.len();
            self.taken += n as u64;
            if n < out.len() {
                out[n..].fill(0.0);
                if !shared.silence_expected() {
                    shared.underrun_frames.fetch_add(((out.len() - n) / CHANNELS) as u64, Ordering::Relaxed);
                }
            }
        } else {
            self.fill_ramped(out, silent);
        }

        shared.taken.store(self.taken, Ordering::Release);
        // Ask for more when running low, but not when there is none to be
        // had: the engine wakes itself when that changes.
        if self.rx.slots() < self.wake_below
            && !shared.finished.load(Ordering::Relaxed)
            && !shared.hold.load(Ordering::Relaxed)
            && !shared.paused.load(Ordering::Relaxed)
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
            let (got, _) = self.rx.pop_partial_slice(&mut out[..frames * CHANNELS]);
            let n = got.len();
            self.taken += n as u64;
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
                let n = ((self.drop_until - self.taken) as usize).min(self.rx.slots());
                match self.rx.read_chunk(n) {
                    Ok(chunk) if n > 0 => chunk.commit_all(),
                    _ => break,
                }
                self.taken += n as u64;
            }
            // What was fed before the request is always in the buffer, so
            // this is complete. There is room for the new audio now.
            self.dropping = false;
            self.engine.unpark();
        }
        // Fade back in with what follows.
        if !silent && !self.dropping && at < out.len() {
            let (got, _) = self.rx.pop_partial_slice(&mut out[at..]);
            let n = got.len();
            self.taken += n as u64;
            for frame in out[at..at + n].chunks_exact_mut(CHANNELS) {
                if self.level < self.steps {
                    self.level += 1;
                    let gain = self.level as f32 * scale;
                    frame.iter_mut().for_each(|s| *s *= gain);
                }
            }
            if n < out.len() - at && !self.shared.silence_expected() {
                self.shared.underrun_frames.fetch_add(((out.len() - at - n) / CHANNELS) as u64, Ordering::Relaxed);
            }
            at += n;
        }
        out[at..].fill(0.0);
    }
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
}

/// Something that happened to an output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputChange {
    /// The output now runs at this rate and must be started again.
    Rate(u32),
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
    realtime: bool,
    drain: Arc<Mutex<Option<SharedDrain>>>,
}

/// The pulling end of a [`ManualOutput`].
#[derive(Clone)]
pub struct ManualPull {
    drain: Arc<Mutex<Option<SharedDrain>>>,
}

impl ManualOutput {
    pub fn new(rate: u32) -> (Self, ManualPull) {
        let drain = Arc::new(Mutex::new(None));
        (Self { rate, realtime: false, drain: drain.clone() }, ManualPull { drain })
    }

    /// Makes the engine treat this output as one that plays in real time.
    pub fn paced(mut self) -> Self {
        self.realtime = true;
        self
    }
}

impl ManualPull {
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
            Some((drain.available(), drain.finished()))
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
        assert_eq!(&out[..200], &ramp(0, 100)[..]);
        assert!(out[200..].iter().all(|&s| s == 0.0));
        assert_eq!(feed.stats().underrun_frames, 200);
        // Not counted once the engine says it is done.
        feed.set_finished(true);
        drain.fill(&mut out);
        assert_eq!(feed.stats().underrun_frames, 200);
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
