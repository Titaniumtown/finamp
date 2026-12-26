//! Decodes a track ahead of playback on a thread of its own.
//!
//! [`DecodeAhead`] wraps any [`PcmSource`]. A worker thread opens the
//! source and fills a buffer several seconds long in one burst, then sleeps
//! until the buffer has run half down. Reading only copies from the buffer,
//! so the thread that mixes never opens a file, decodes or waits on a slow
//! source while the buffer holds out, and the processor is woken a few
//! times a minute instead of for every block.

use std::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, Thread};
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};

use crate::error::{Error, ErrorKind, Trouble};
use crate::source::PcmSource;
use crate::CHANNELS;

/// Frames decoded at a time within a burst.
const CHUNK_FRAMES: usize = 8192;
/// See [`Shared::announce`].
const ENOUGH: u64 = u64::MAX;
/// How long the fade is that ends a source that was cut short.
const CUT_FADE_MS: usize = 12;

/// How the buffer is sized.
#[derive(Clone, Copy, Debug)]
pub struct AheadOptions {
    /// Seconds of audio the buffer holds when full.
    pub buffer_secs: f32,
    /// The worker refills once less than this is left.
    pub refill_below_secs: f32,
    /// The most frames the buffer holds, to bound its memory at high
    /// sample rates: both times above shrink together to fit, though the
    /// buffer never holds less than [`LEAST_SECS`] seconds.
    pub max_frames: usize,
}

/// However high the sample rate, the buffer holds this many seconds.
pub const LEAST_SECS: f32 = 2.0;

impl Default for AheadOptions {
    fn default() -> Self {
        // Eight seconds up to 48 kHz, 3 MB; four at 96 kHz, two at 192 kHz.
        Self { buffer_secs: 8.0, refill_below_secs: 4.0, max_frames: 384_000 }
    }
}

struct Shared {
    stop: AtomicBool,
    /// The source has given its last frame and all of it is in the buffer.
    ended: AtomicBool,
    failed: AtomicBool,
    /// The source ended before its end; why is in `error`. Unlike
    /// `failed`, what was decoded is still played and a seek may mend it.
    cut_short: AtomicBool,
    /// Counts seek requests; `seek_to` is the latest target.
    seek_gen: AtomicU64,
    seek_to: AtomicU64,
    /// The last seek request the worker has carried out, and how many
    /// samples it had put in the buffer before that: those are stale.
    ack_gen: AtomicU64,
    boundary: AtomicU64,
    /// For a reader waiting on an empty buffer.
    gate: Mutex<()>,
    more: Condvar,
    bursts: AtomicU64,
    /// The worker is asleep.
    parked: AtomicBool,
    /// The thread the source was started on, which reads it, and how many
    /// frames it waits for, if it was last told that there are too few: it
    /// is woken when they are there. 0 when it does not wait.
    reader: Thread,
    awaited: AtomicU64,
    error: Mutex<Option<Error>>,
    /// Stretches of damage the source has played as silence.
    gaps: AtomicU64,
}

impl Shared {
    fn said(&self) -> Option<Error> {
        if !self.failed.load(Ordering::Acquire) && !self.cut_short.load(Ordering::Acquire) {
            return None;
        }
        self.error.lock().ok().and_then(|e| e.clone())
    }

    /// Says that something has changed. `ready`: the frames there are now,
    /// or [`ENOUGH`] when waiting for more is no use.
    fn announce(&self, ready: u64) {
        {
            let _held = self.gate.lock();
            self.more.notify_all();
        }
        // Either this sees that more is awaited, or the reader sees what
        // has just been added.
        fence(Ordering::SeqCst);
        let awaited = self.awaited.load(Ordering::Relaxed);
        if awaited > 0 && ready >= awaited {
            // Unless it has come to wait for something else meanwhile.
            let _ = self.awaited.compare_exchange(awaited, 0, Ordering::Relaxed, Ordering::Relaxed);
            self.reader.unpark();
        }
    }
}

/// A [`PcmSource`] read through a buffer that a worker thread keeps filled.
pub struct DecodeAhead {
    rx: Consumer<f32>,
    shared: Arc<Shared>,
    worker: Thread,
    /// The seek request this side is waiting to see carried out.
    seek_gen: u64,
    settled: bool,
    /// Samples taken from the buffer, and the count up to which they are
    /// from before the last seek.
    popped: u64,
    stale_until: u64,
    /// Frames handed out, counted from the start of the track.
    pos: u64,
    refill_below: usize,
}

/// The buffer's size and the level it is refilled below, in samples.
fn sizes(rate: u32, options: &AheadOptions) -> (usize, usize) {
    let most = (options.max_frames as f32 / rate.max(1) as f32).max(LEAST_SECS);
    let fit = (most / options.buffer_secs.max(0.05)).min(1.0);
    let samples = |secs: f32| ((secs.max(0.05) * fit * rate as f32) as usize).max(CHUNK_FRAMES) * CHANNELS;
    let capacity = samples(options.buffer_secs);
    (capacity, samples(options.refill_below_secs).min(capacity))
}

impl DecodeAhead {
    /// Starts a worker that opens the source with `open` and decodes ahead.
    /// `rate` is the rate the source plays at, to size the buffer.
    pub fn start<F>(rate: u32, options: AheadOptions, open: F) -> Self
    where
        F: FnOnce() -> Result<Box<dyn PcmSource>, Error> + Send + 'static,
    {
        let (capacity, refill_below) = sizes(rate, &options);
        let (tx, rx) = RingBuffer::<f32>::new(capacity);
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            cut_short: AtomicBool::new(false),
            seek_gen: AtomicU64::new(0),
            seek_to: AtomicU64::new(0),
            ack_gen: AtomicU64::new(0),
            boundary: AtomicU64::new(0),
            gate: Mutex::new(()),
            more: Condvar::new(),
            bursts: AtomicU64::new(0),
            parked: AtomicBool::new(false),
            reader: thread::current(),
            awaited: AtomicU64::new(0),
            error: Mutex::new(None),
            gaps: AtomicU64::new(0),
        });
        let for_worker = shared.clone();
        let handle = thread::Builder::new()
            .name("rustyamp-decode".into())
            .spawn(move || work(tx, for_worker, open, capacity - refill_below, rate))
            .expect("a thread can be started");
        Self {
            rx,
            shared,
            worker: handle.thread().clone(),
            seek_gen: 0,
            settled: true,
            popped: 0,
            stale_until: 0,
            pos: 0,
            refill_below,
        }
    }

    /// Wraps a source that is already open.
    pub fn wrap(rate: u32, options: AheadOptions, source: Box<dyn PcmSource>) -> Self {
        Self::start(rate, options, move || Ok(source))
    }

    /// Stretches of damaged audio the source has played as silence.
    pub fn gaps(&self) -> u64 {
        self.shared.gaps.load(Ordering::Relaxed)
    }

    /// Why the source could not be opened or continued, if that happened.
    pub fn error(&self) -> Option<Error> {
        self.shared.said()
    }

    /// A handle for asking about failures after the source has been
    /// handed to the mixer.
    pub fn probe(&self) -> AheadProbe {
        AheadProbe { shared: self.shared.clone() }
    }

    /// How many times the worker has woken to refill the buffer.
    pub fn bursts(&self) -> u64 {
        self.shared.bursts.load(Ordering::Relaxed)
    }

    /// Catches up with the worker after a seek. Returns false while the
    /// worker has not carried it out yet.
    fn settle(&mut self) -> bool {
        if !self.settled {
            if self.shared.ack_gen.load(Ordering::Acquire) != self.seek_gen {
                return false;
            }
            self.stale_until = self.shared.boundary.load(Ordering::Acquire);
            self.settled = true;
        }
        // Everything from before the seek is already in the buffer.
        while self.popped < self.stale_until {
            let n = ((self.stale_until - self.popped) as usize).min(self.rx.slots());
            match self.rx.read_chunk(n) {
                Ok(chunk) if n > 0 => chunk.commit_all(),
                _ => break,
            }
            self.popped += n as u64;
        }
        self.popped >= self.stale_until
    }

    fn wait(&self) {
        if let Ok(held) = self.shared.gate.lock() {
            let _ = self.shared.more.wait_timeout(held, Duration::from_millis(20));
        }
    }
}

/// Reports on a [`DecodeAhead`] from elsewhere.
#[derive(Clone)]
pub struct AheadProbe {
    shared: Arc<Shared>,
}

impl AheadProbe {
    /// Stretches of damaged audio the source has played as silence.
    pub fn gaps(&self) -> u64 {
        self.shared.gaps.load(Ordering::Relaxed)
    }

    /// Why the source could not be opened or continued, if that happened.
    pub fn error(&self) -> Option<Error> {
        self.shared.said()
    }

    /// How many times the worker has woken to refill the buffer.
    pub fn bursts(&self) -> u64 {
        self.shared.bursts.load(Ordering::Relaxed)
    }
}

impl PcmSource for DecodeAhead {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let mut done = 0;
        while done < out.len() {
            if !self.settle() {
                self.worker.unpark();
                self.wait();
                continue;
            }
            // Read the flag before looking, so audio put in just before it
            // was raised is not missed.
            let ended = self.shared.ended.load(Ordering::Acquire);
            let (taken, _) = self.rx.pop_partial_slice(&mut out[done..]);
            let n = taken.len();
            done += n;
            self.popped += n as u64;
            if n == 0 {
                if ended {
                    break;
                }
                self.worker.unpark();
                self.wait();
            }
        }
        // Ask for more when running low, unless there is no more, or the
        // worker is already at it.
        if self.rx.slots() < self.refill_below
            && self.shared.parked.load(Ordering::Relaxed)
            && !self.shared.ended.load(Ordering::Relaxed)
        {
            self.worker.unpark();
        }
        // Whole frames only; the worker always adds whole frames.
        let frames = done / CHANNELS;
        self.pos += frames as u64;
        frames
    }

    fn trouble(&self) -> Trouble {
        let cut_short = if self.shared.cut_short.load(Ordering::Acquire) { self.shared.said() } else { None };
        Trouble { gaps: self.shared.gaps.load(Ordering::Relaxed), cut_short }
    }

    fn seek(&mut self, frame: u64) -> bool {
        if self.shared.failed.load(Ordering::Acquire) {
            return false;
        }
        self.seek_gen += 1;
        self.settled = false;
        self.shared.seek_to.store(frame, Ordering::Release);
        self.shared.seek_gen.store(self.seek_gen, Ordering::Release);
        // Everything in the buffer is from before the seek. Out with it
        // now, not at the next read: the worker needs the room, and a
        // caller that waits for enough to be decoded before it reads
        // would otherwise wait for ever on a buffer full of old audio.
        let old = self.rx.slots();
        if let Ok(chunk) = self.rx.read_chunk(old) {
            chunk.commit_all();
            self.popped += old as u64;
        }
        self.worker.unpark();
        self.pos = frame;
        true
    }

    fn skip(&mut self, frames: u64) {
        if frames > 0 {
            self.seek(self.pos + frames);
        }
    }

    fn buffered(&self) -> Option<u64> {
        // After a seek, what is in the buffer from before does not count.
        let stale_until = if self.settled {
            self.stale_until
        } else if self.shared.ack_gen.load(Ordering::Acquire) == self.seek_gen {
            self.shared.boundary.load(Ordering::Acquire)
        } else if self.shared.failed.load(Ordering::Acquire) {
            return None;
        } else {
            return Some(0);
        };
        let stale = stale_until.saturating_sub(self.popped) as usize;
        let fresh = self.rx.slots().saturating_sub(stale);
        if self.shared.ended.load(Ordering::Acquire) || self.shared.failed.load(Ordering::Acquire) {
            // Everything there will ever be is ready.
            return None;
        }
        Some((fresh / CHANNELS) as u64)
    }

    fn lacks(&self, frames: u64) -> bool {
        let short = || self.buffered().is_some_and(|ready| ready < frames);
        if !short() {
            return false;
        }
        // Look once more after asking: more may have come in between.
        self.shared.awaited.store(frames, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        let still = short();
        if !still {
            self.shared.awaited.store(0, Ordering::Relaxed);
        }
        still
    }
}

impl Drop for DecodeAhead {
    fn drop(&mut self) {
        // The worker frees the source in its own time.
        self.shared.stop.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

fn work<F>(mut tx: Producer<f32>, shared: Arc<Shared>, open: F, start_when_free: usize, rate: u32)
where
    F: FnOnce() -> Result<Box<dyn PcmSource>, Error>,
{
    let fail = |error: Error| {
        if let Ok(mut slot) = shared.error.lock() {
            *slot = Some(error);
        }
        shared.failed.store(true, Ordering::Release);
        shared.ended.store(true, Ordering::Release);
        shared.announce(ENOUGH);
    };
    let mut source = match open() {
        Ok(source) => source,
        Err(message) => {
            fail(message);
            // Keep acknowledging seeks until the reader goes away.
            while !shared.stop.load(Ordering::Acquire) {
                shared.ack_gen.store(shared.seek_gen.load(Ordering::Acquire), Ordering::Release);
                shared.announce(ENOUGH);
                thread::park();
            }
            return;
        }
    };
    // The newest few milliseconds are kept back until more has come, so
    // that a source that turns out to have been cut short (a download
    // that dropped) can be faded out and not end on a click.
    let hold = (rate as usize * CUT_FADE_MS / 1000).max(1);
    let mut scratch = vec![0.0f32; (hold + CHUNK_FRAMES) * CHANNELS];
    // Frames kept back, at the start of `scratch`.
    let mut held = 0usize;
    let mut seen_gen = 0u64;
    let capacity = tx.slots();
    let mut pushed = 0u64;
    // What `pushed` was at the last seek.
    let mut boundary = 0u64;
    let mut at_end = false;
    let mut filling = true;
    shared.bursts.fetch_add(1, Ordering::Relaxed);
    loop {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let gen = shared.seek_gen.load(Ordering::Acquire);
        if gen != seen_gen {
            seen_gen = gen;
            let to = shared.seek_to.load(Ordering::Acquire);
            held = 0;
            shared.cut_short.store(false, Ordering::Release);
            at_end = !source.seek(to);
            shared.ended.store(false, Ordering::Release);
            boundary = pushed;
            shared.boundary.store(boundary, Ordering::Release);
            shared.ack_gen.store(gen, Ordering::Release);
            filling = true;
            shared.announce(0);
            if at_end {
                fail(Error::new(ErrorKind::CannotSeek, "the track cannot be moved about in"));
            }
            continue;
        }
        let free = tx.slots();
        if at_end || (!filling && free < start_when_free) || free < (hold + 1) * CHANNELS {
            filling = false;
            shared.parked.store(true, Ordering::Release);
            thread::park();
            shared.parked.store(false, Ordering::Release);
            if !at_end && tx.slots() >= start_when_free {
                filling = true;
                shared.bursts.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }
        let want = (free / CHANNELS - held).min(CHUNK_FRAMES);
        let got = source.read(&mut scratch[held * CHANNELS..(held + want) * CHANNELS]);
        let have = held + got;
        let ending = got < want;
        let mut cut_short = None;
        if ending {
            // An end that came too soon is said, not passed over.
            let trouble = source.trouble();
            shared.gaps.store(trouble.gaps, Ordering::Relaxed);
            cut_short = trouble.cut_short;
        }
        if cut_short.is_some() {
            let fade = have.min(hold);
            let from = have - fade;
            for (i, frame) in scratch[from * CHANNELS..have * CHANNELS].chunks_exact_mut(CHANNELS).enumerate() {
                let gain = (fade - 1 - i) as f32 / fade as f32;
                frame.iter_mut().for_each(|s| *s *= gain);
            }
        }
        let push = if ending { have } else { have.saturating_sub(hold) };
        if let Ok(chunk) = tx.write_chunk_uninit(push * CHANNELS) {
            chunk.fill_from_iter(scratch[..push * CHANNELS].iter().copied());
        }
        scratch.copy_within(push * CHANNELS..have * CHANNELS, 0);
        held = have - push;
        pushed += (push * CHANNELS) as u64;
        if ending {
            at_end = true;
            if let Some(error) = cut_short {
                if let Ok(mut slot) = shared.error.lock() {
                    *slot = Some(error);
                }
                shared.cut_short.store(true, Ordering::Release);
            }
            shared.ended.store(true, Ordering::Release);
        }
        // What was there before a seek does not count.
        let there = ((capacity - tx.slots()) as u64).min(pushed - boundary) / CHANNELS as u64;
        let no_more = ending || tx.slots() < CHUNK_FRAMES * CHANNELS;
        shared.announce(if no_more { ENOUGH } else { there });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A steady level that stops before its time, and says so.
    struct CutShort {
        left: usize,
        whole: bool,
    }

    impl PcmSource for CutShort {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = (out.len() / CHANNELS).min(self.left);
            out[..n * CHANNELS].fill(0.5);
            self.left -= n;
            n
        }

        fn trouble(&self) -> Trouble {
            let cut = (self.left == 0 && !self.whole).then(|| Error::new(ErrorKind::Io, "the connection dropped"));
            Trouble { gaps: 0, cut_short: cut }
        }
    }

    #[test]
    fn a_source_that_is_cut_short_ends_in_a_fade_and_a_whole_one_does_not() {
        for (frames, whole) in [(30_000, false), (30_000, true), (8_192, false), (100, false), (16_384, true)] {
            let source = Box::new(CutShort { left: frames, whole });
            let mut ahead = DecodeAhead::wrap(48_000, AheadOptions::default(), source);
            let mut out = vec![0.0f32; 40_000 * CHANNELS];
            let got = ahead.read(&mut out);
            assert_eq!(got, frames, "every frame is delivered");
            let left: Vec<f32> = out[..got * CHANNELS].chunks(CHANNELS).map(|f| f[0]).collect();
            if whole {
                assert!(left.iter().all(|&s| s == 0.5));
                assert_eq!(ahead.error(), None);
                continue;
            }
            let fade = 576.min(frames);
            assert!(left[..frames - fade].iter().all(|&s| s == 0.5), "untouched before the fade");
            assert!(left[frames - fade..].windows(2).all(|w| w[1] < w[0]), "then down all the way");
            assert_eq!(left[frames - 1], 0.0);
            assert!(0.5 - left[frames - fade] <= 0.5 / fade as f32 + 1e-6, "starting from where it was");
            assert_eq!(ahead.error().map(|e| e.kind), Some(ErrorKind::Io));
        }
    }

    /// Counts frames: frame `n` holds `n` on the left and `-n` on the right.
    struct Counter {
        at: u64,
        total: u64,
        seekable: bool,
    }

    impl PcmSource for Counter {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = ((out.len() / CHANNELS) as u64).min(self.total - self.at) as usize;
            for (i, frame) in out[..n * CHANNELS].chunks_exact_mut(CHANNELS).enumerate() {
                let v = (self.at + i as u64) as f32;
                frame[0] = v;
                frame[1] = -v;
            }
            self.at += n as u64;
            n
        }

        fn seek(&mut self, frame: u64) -> bool {
            if self.seekable {
                self.at = frame.min(self.total);
            }
            self.seekable
        }
    }

    fn counter(total: u64) -> DecodeAhead {
        let options = AheadOptions { buffer_secs: 0.5, refill_below_secs: 0.25, ..Default::default() };
        DecodeAhead::wrap(48_000, options, Box::new(Counter { at: 0, total, seekable: true }))
    }

    #[test]
    fn who_finds_little_ready_is_woken_when_there_is_more() {
        struct Slow;
        impl PcmSource for Slow {
            fn read(&mut self, out: &mut [f32]) -> usize {
                thread::sleep(Duration::from_millis(200));
                out.fill(0.0);
                out.len() / CHANNELS
            }
        }
        let source = DecodeAhead::wrap(48_000, AheadOptions::default(), Box::new(Slow));
        let begun = std::time::Instant::now();
        while source.lacks(1) {
            thread::park_timeout(Duration::from_secs(5));
        }
        assert!(begun.elapsed() < Duration::from_secs(2), "{:?}", begun.elapsed());
        assert!(!source.lacks(1), "there is enough");
        assert!(source.shared.awaited.load(Ordering::Relaxed) == 0, "so it is not waited for");
    }

    fn read_frames(source: &mut DecodeAhead, frames: usize) -> Vec<f32> {
        let mut buf = vec![0.0f32; frames * CHANNELS];
        let got = source.read(&mut buf);
        buf.truncate(got * CHANNELS);
        buf
    }

    #[test]
    fn everything_comes_through_in_order() {
        let mut source = counter(200_000);
        let mut next = 0u64;
        loop {
            // Odd sizes, so reads straddle the worker's chunks.
            let block = read_frames(&mut source, 777);
            for frame in block.chunks_exact(CHANNELS) {
                assert_eq!(frame[0], next as f32);
                assert_eq!(frame[1], -(next as f32));
                next += 1;
            }
            if block.len() < 777 * CHANNELS {
                break;
            }
        }
        assert_eq!(next, 200_000);
        assert_eq!(source.read(&mut [0.0; 64]), 0);
    }

    #[test]
    fn a_seek_drops_what_was_buffered() {
        let mut source = counter(1_000_000);
        assert_eq!(read_frames(&mut source, 100)[0], 0.0);
        for target in [500_000u64, 10, 999_990, 123_456] {
            assert!(source.seek(target));
            let block = read_frames(&mut source, 64);
            assert_eq!(block[0], target as f32, "first frame after seeking to {target}");
            let frames = block.len() / CHANNELS;
            assert_eq!(frames as u64, 64.min(1_000_000 - target));
        }
        // Past the end, then back.
        assert!(source.seek(2_000_000));
        assert_eq!(read_frames(&mut source, 64).len(), 0);
        assert!(source.seek(5));
        assert_eq!(read_frames(&mut source, 1)[0], 5.0);
    }

    #[test]
    fn after_a_seek_the_buffer_fills_again_without_being_read() {
        // A caller may wait for enough to be decoded before it reads. The
        // old audio must not sit in the buffer and keep the new out.
        let mut source = counter(1_000_000);
        read_frames(&mut source, 100);
        let full_enough = |source: &DecodeAhead| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while source.buffered().is_some_and(|b| b < 20_000) {
                assert!(std::time::Instant::now() < deadline, "only {:?} frames ready", source.buffered());
                thread::sleep(Duration::from_millis(1));
            }
        };
        full_enough(&source);
        for target in [500_000u64, 7, 900_000] {
            assert!(source.seek(target));
            full_enough(&source);
            assert_eq!(read_frames(&mut source, 1)[0], target as f32);
        }
    }

    #[test]
    fn the_buffer_is_bounded_at_high_sample_rates() {
        let o = AheadOptions::default();
        let seconds = |rate: u32| {
            let (capacity, refill) = sizes(rate, &o);
            (capacity as f32 / (rate as usize * CHANNELS) as f32, refill as f32 / (rate as usize * CHANNELS) as f32)
        };
        assert_eq!(seconds(44_100), (8.0, 4.0));
        assert_eq!(seconds(48_000), (8.0, 4.0));
        assert_eq!(seconds(96_000), (4.0, 2.0));
        assert_eq!(seconds(192_000), (2.0, 1.0));
        // Never less than two seconds.
        assert_eq!(seconds(384_000), (2.0, 1.0));
        // A smaller buffer asked for is left as asked.
        let small = AheadOptions { buffer_secs: 0.5, refill_below_secs: 0.25, ..o };
        assert_eq!(sizes(48_000, &small), (48_000, 24_000));
    }

    #[test]
    fn skipping_moves_ahead_from_the_read_position() {
        let mut source = counter(1_000_000);
        read_frames(&mut source, 1000);
        source.skip(4000);
        assert_eq!(read_frames(&mut source, 1)[0], 5000.0);
    }

    #[test]
    fn the_worker_sleeps_between_bursts() {
        let mut source = counter(48_000 * 20);
        // Half a second buffered, refilled when a quarter is left: reading
        // five seconds takes about twenty refills, not one per read.
        for _ in 0..(5 * 48_000 / 480) {
            read_frames(&mut source, 480);
            // As a player would: the worker has long finished its burst by
            // the time the next block is wanted.
            while source.buffered().is_some_and(|b| b > 0) && !source.shared.parked.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
        }
        let bursts = source.bursts();
        assert!((10..=40).contains(&bursts), "{bursts} bursts");
    }

    #[test]
    fn a_source_that_fails_to_open_ends_at_once() {
        let mut source = DecodeAhead::start(48_000, AheadOptions::default(), || Err("no such file".into()));
        assert_eq!(source.read(&mut [0.0; 64]), 0);
        assert_eq!(source.error().map(|e| e.message).as_deref(), Some("no such file"));
        assert!(!source.seek(10));
    }

    #[test]
    fn a_source_that_cannot_seek_reports_it() {
        let options = AheadOptions::default();
        let inner = Counter { at: 0, total: 1000, seekable: false };
        let mut source = DecodeAhead::wrap(48_000, options, Box::new(inner));
        assert_eq!(read_frames(&mut source, 10).len(), 10 * CHANNELS);
        assert!(source.seek(500));
        assert_eq!(source.read(&mut [0.0; 64]), 0);
        assert!(source.error().is_some());
    }
}
