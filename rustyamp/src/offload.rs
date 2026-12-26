//! Playing far ahead: seconds of finished audio handed to hardware that
//! plays them by itself while the processor sleeps.
//!
//! What has been handed over cannot be changed any more, and a listener who
//! pauses expects silence now. So it is kept track of which of it has been
//! heard, and stopping gives the rest back to the engine's buffer (see
//! [`Drain::rewind_to`]), from where another way of playing carries on at
//! the very frame.
//!
//! Some hardware (from Android 17 on) can drop what it was handed from a
//! frame on and play up to there meanwhile. Then a change is heard at once
//! without stopping: see [`Offload::take_back`].
//!
//! [`Drain::rewind_to`]: crate::output::Drain::rewind_to

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::output::{Point, SharedDrain};
use crate::{Held as _, CHANNELS};

/// The most that is handed over ahead of what is heard. All of it can be
/// given back.
pub const MOST_AHEAD_SECS: f32 = 15.0;
/// With less than this left to play, silence is handed over where the
/// engine has no audio ready, and not waited any longer.
const LEAST_AHEAD_SECS: f32 = 0.3;
/// How much is handed over at a time.
const PIECE_SECS: f32 = 0.1;
/// How much is left to play when the rest is taken back: enough to get the
/// new audio there in time.
const KEPT_SECS: f32 = 0.25;
/// With less than this left, it is not waited for the engine to say that
/// the new audio is ready.
const HELD_SECS: f32 = 0.12;
/// How long to wait for it to be taken back. A write that is waiting for
/// room ends first, which takes about as long as a piece plays.
const TAKEN_BACK_WITHIN: Duration = Duration::from_millis(400);

/// What came of [`Track::drop_from`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// What is written next is heard at the frame asked for.
    Yes,
    /// Nothing was: that frame is about to be heard. From this one on it
    /// can be.
    NotBefore(u64),
    No,
}

/// Hardware that takes audio far ahead.
pub trait Track: Send + Sync {
    /// Hands over interleaved stereo and returns how many frames were
    /// taken. `wait`: until there is room, or [`Track::halt`] is called.
    fn write(&self, audio: &[f32], wait: bool) -> Result<usize, String>;

    /// Begins to play what is handed over.
    fn start(&self) -> Result<(), String>;

    /// Frames heard since the start, as of now. `None` while unknown.
    fn heard(&self) -> Option<u64>;

    /// The same, but only where the hardware says so itself: a count of
    /// what it has taken in runs ahead of what is heard.
    fn heard_for_sure(&self) -> Option<u64> {
        self.heard()
    }

    /// Whether [`Track::drop_from`] may work.
    fn can_drop(&self) -> bool {
        false
    }

    /// Drops everything from this frame on, counted from the start, and
    /// goes on playing. Not while a [`Track::write`] is under way.
    fn drop_from(&self, _frame: u64) -> Dropped {
        Dropped::No
    }

    /// Silence at once; what has not been heard is dropped, and a waiting
    /// [`Track::write`] returns.
    fn halt(&self);
}

/// Which of the engine's frames each frame handed over was. They are not
/// the same count: there is silence between them where the engine had
/// nothing.
#[derive(Default)]
struct Ledger {
    /// For each piece, what had been handed over, and taken from the
    /// engine, by its end. Any silence in a piece is at its end.
    pieces: VecDeque<(u64, u64)>,
    /// As long as they can be taken back, how the engine's buffer was at
    /// the end of each of the pieces.
    points: VecDeque<(u64, Point)>,
    begun: (u64, u64),
}

impl Ledger {
    /// The engine's frame that is heard when `heard` frames have been.
    /// Forgets what is long past.
    fn frame(&mut self, heard: u64) -> u64 {
        while self.pieces.front().is_some_and(|(end, _)| *end <= heard) {
            self.begun = self.pieces.pop_front().unwrap_or(self.begun);
        }
        while self.points.front().is_some_and(|(end, _)| *end <= heard) {
            self.points.pop_front();
        }
        let (at, taken) = self.begun;
        let most = self.pieces.front().map_or(taken, |(_, end)| *end);
        (taken + heard.saturating_sub(at)).min(most)
    }
}

/// Playback through a [`Track`], from when it is made until it is dropped.
pub struct Offload {
    track: Arc<dyn Track>,
    stop: Arc<AtomicBool>,
    ledger: Arc<Mutex<Ledger>>,
    drain: SharedDrain,
    thread: Option<JoinHandle<()>>,
    /// Who waits for what was handed over to be taken back.
    wanted_back: Arc<Mutex<Option<Sender<bool>>>>,
    /// It was, and the engine has not said yet that it is ready.
    held: Arc<AtomicBool>,
}

impl Offload {
    /// Hands `track` what the engine puts in `drain`. `trouble` is told if
    /// the track stops working.
    pub fn start(
        track: Arc<dyn Track>,
        drain: SharedDrain,
        rate: u32,
        trouble: impl Fn(String) + Send + 'static,
    ) -> Result<Self, String> {
        let taken = {
            let mut drain = drain.lock().map_err(|_| "the engine's buffer is gone")?;
            drain.remember((MOST_AHEAD_SECS * 1.3 * rate as f32) as usize);
            drain.set_clock(None);
            drain.taken_frames()
        };
        let ledger = Arc::new(Mutex::new(Ledger { begun: (0, taken), ..Ledger::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let (wanted_back, held) = (Arc::new(Mutex::new(None)), Arc::new(AtomicBool::new(false)));
        let writer = Writer {
            wanted_back: wanted_back.clone(),
            held: held.clone(),
            track: track.clone(),
            stop: stop.clone(),
            ledger: ledger.clone(),
            drain: drain.clone(),
            rate,
            handed: 0,
            started: false,
            asked: Some(Instant::now()),
            looked: None,
        };
        let thread = thread::Builder::new()
            .name("rustyamp-offload".into())
            .spawn(move || {
                if let Err(message) = writer.run() {
                    trouble(message);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { track, stop, ledger, drain, thread: Some(thread), wanted_back, held })
    }

    /// Gives everything back to the engine's buffer but the next moment,
    /// which plays on. Little is handed over then until [`Offload::go_on`].
    /// False if the hardware cannot do that, or not now.
    pub fn take_back(&self) -> bool {
        let Some(thread) = self.thread.as_ref().filter(|_| self.track.can_drop()) else { return false };
        let (done, answer) = channel();
        *self.wanted_back.held() = Some(done);
        thread.thread().unpark();
        let taken = answer.recv_timeout(TAKEN_BACK_WITHIN).unwrap_or(false);
        *self.wanted_back.held() = None;
        taken
    }

    pub fn go_on(&self) {
        self.held.store(false, Ordering::Release);
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }
}

impl Drop for Offload {
    /// Stops, and gives back what was not heard.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let heard = self.track.heard();
        self.track.halt();
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
        if let (Ok(mut ledger), Ok(mut drain)) = (self.ledger.lock(), self.drain.lock()) {
            // A device that has gone does not say: by the clock, then.
            let frame = heard.map_or_else(|| drain.heard_by_clock(), |heard| ledger.frame(heard));
            drain.rewind_to(frame);
        }
    }
}

struct Writer {
    track: Arc<dyn Track>,
    stop: Arc<AtomicBool>,
    ledger: Arc<Mutex<Ledger>>,
    drain: SharedDrain,
    rate: u32,
    /// Frames made ready for the track so far.
    handed: u64,
    started: bool,
    /// When this was started, until it is known when the track began; and
    /// what was heard at an earlier look, and when that was.
    asked: Option<Instant>,
    looked: Option<(u64, Instant)>,
    wanted_back: Arc<Mutex<Option<Sender<bool>>>>,
    held: Arc<AtomicBool>,
}

impl Writer {
    fn run(mut self) -> Result<(), String> {
        let rate = self.rate as f32;
        let frames = |secs: f32| (secs * rate) as u64;
        let (most, least) = (frames(MOST_AHEAD_SECS), frames(LEAST_AHEAD_SECS));
        let mut piece = vec![0.0f32; frames(PIECE_SECS) as usize * CHANNELS];
        let mut left = 0..0;
        let mut joining = false;
        while !self.stop.load(Ordering::Acquire) {
            let heard = self.track.heard();
            let ahead = self.handed.saturating_sub(heard.unwrap_or(0));
            self.tell_time(heard);
            let wanted_back = self.wanted_back.held().take();
            if let Some(done) = wanted_back {
                let taken = self.take_back(heard, (left.len() / CHANNELS) as u64);
                if taken {
                    left = 0..0;
                }
                let _ = done.send(taken);
                continue;
            }
            if self.held.load(Ordering::Acquire) && ahead > frames(HELD_SECS) {
                let rest = Duration::from_secs_f64((ahead - frames(HELD_SECS)) as f64 / f64::from(self.rate));
                thread::park_timeout(rest);
                continue;
            }
            if !left.is_empty() {
                // Waiting for room is the system's to end, which wakes the
                // processor for it if it has to.
                let n = self.track.write(&piece[left.clone()], self.started)?;
                left.start += n * CHANNELS;
                if n == 0 && !self.started {
                    // As much as it takes before it plays.
                    self.begin()?;
                } else if n == 0 {
                    thread::park_timeout(Duration::from_millis(20));
                }
                continue;
            }
            if self.started && ahead > most {
                let rest = Duration::from_secs_f64((ahead - most / 2) as f64 / f64::from(self.rate));
                thread::park_timeout(rest);
                continue;
            }
            let Ok(mut drain) = self.drain.lock() else { return Err("the engine's buffer is gone".into()) };
            // After a jump the old audio fades out and makes room, and the
            // new is waited for as long as can be, to follow without a gap.
            let jump = self.started && drain.to_be_dropped() > 0;
            joining |= jump;
            let least = if joining { frames(HELD_SECS) } else { least };
            let ready = drain.available() >= piece.len() / CHANNELS + drain.fade_frames() || drain.finished();
            if jump || ready || (self.started && ahead < least) {
                joining &= jump;
                let length = if jump { drain.fade_frames() * CHANNELS } else { piece.len() };
                let piece = &mut piece[..length];
                drain.fill(piece);
                let (taken, point) = (drain.taken_frames(), drain.point());
                drop(drain);
                self.handed += (piece.len() / CHANNELS) as u64;
                if let Ok(mut ledger) = self.ledger.lock() {
                    ledger.pieces.push_back((self.handed, taken));
                    if self.track.can_drop() {
                        ledger.points.push_back((self.handed, point));
                    }
                }
                left = 0..piece.len();
            } else {
                drain.wake_engine();
                drop(drain);
                if !self.started && self.handed > 0 {
                    // Everything there was to begin with.
                    self.begin()?;
                }
                thread::park_timeout(Duration::from_millis(10));
            }
        }
        Ok(())
    }

    /// See [`Offload::take_back`]. `unsent`: frames made ready that the
    /// track has not taken. The cut is made between two pieces, where it
    /// is known how loud the audio was.
    fn take_back(&mut self, heard: Option<u64>, unsent: u64) -> bool {
        let Some(heard) = heard.filter(|_| self.started) else { return false };
        let sent = self.handed - unsent;
        let (Ok(mut ledger), Ok(mut drain)) = (self.ledger.lock(), self.drain.lock()) else { return false };
        let mut from = heard + (KEPT_SECS * self.rate as f32) as u64;
        for _ in 0..4 {
            let fits = |(end, point): &&(u64, Point)| *end >= from && *end <= sent && drain.has_since(point);
            let Some((end, point)) = ledger.points.iter().find(fits).copied() else { return false };
            match self.track.drop_from(end) {
                Dropped::Yes => {
                    ledger.pieces.retain(|(e, _)| *e <= end);
                    ledger.points.retain(|(e, _)| *e <= end);
                    drain.go_back_to(&point);
                    self.handed = end;
                    self.held.store(true, Ordering::Release);
                    return true;
                }
                Dropped::NotBefore(frame) => from = frame.max(end + 1),
                Dropped::No => return false,
            }
        }
        false
    }

    fn begin(&mut self) -> Result<(), String> {
        self.started = true;
        self.track.start()
    }

    /// Finds out how long the track took to begin. The first times that
    /// hardware gives can be anything: they count once they move on as the
    /// clock does.
    fn time_beginning(&mut self) {
        const APART: Duration = Duration::from_millis(200);
        const OFF_BY: f64 = 0.01;
        let Some(asked) = self.asked else { return };
        let Some(heard) = self.track.heard_for_sure().filter(|heard| *heard > 0) else { return };
        let now = Instant::now();
        let secs = |frames: u64| frames as f64 / f64::from(self.rate);
        match self.looked {
            Some((_, at)) if now - at < APART => {}
            Some((before, at)) if (secs(heard.saturating_sub(before)) - (now - at).as_secs_f64()).abs() < OFF_BY => {
                let took = (now - asked).saturating_sub(Duration::from_secs_f64(secs(heard)));
                if let Ok(drain) = self.drain.lock() {
                    drain.note_beginning(took);
                }
                self.asked = None;
            }
            _ => self.looked = Some((heard, now)),
        }
    }

    /// Lets the engine know what is being heard, and that it moves on by
    /// itself.
    fn tell_time(&mut self, heard: Option<u64>) {
        let Some(heard) = heard.filter(|_| self.started) else { return };
        self.time_beginning();
        let frame = self.ledger.lock().map(|mut ledger| ledger.frame(heard));
        if let (Ok(frame), Ok(drain)) = (frame, self.drain.lock()) {
            drain.set_clock(Some((frame, Instant::now())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ledger_leaves_out_the_silence_between() {
        // 100 frames, of which the last 40 were silence, then 100 more.
        let mut ledger = Ledger { begun: (0, 1_000), pieces: [(100, 1_060), (200, 1_160)].into(), ..Ledger::default() };
        let heard: Vec<u64> = [0, 30, 60, 90, 100, 130, 200, 500].into_iter().map(|h| ledger.frame(h)).collect();
        assert_eq!(heard, [1_000, 1_030, 1_060, 1_060, 1_060, 1_090, 1_160, 1_160]);
    }
}
