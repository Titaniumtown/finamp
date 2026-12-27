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
use std::time::Duration;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
use std::time::Instant;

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

/// Starting beside another output, this much silence is kept waiting to be
/// played: less, and more if that turns out not to be enough.
const SILENCE_SECS: [f64; 2] = [0.4, 0.75];
/// How often the two are compared, how many times it has to come out the
/// same, and how close that has to be.
const COMPARED_EVERY: Duration = Duration::from_millis(60);
const COMPARED: usize = 6;
const COMPARED_WITHIN_SECS: f64 = 0.002;
/// How long that may take, with each amount of silence.
const FOUND_WITHIN: Duration = Duration::from_secs(3);
/// Over how long one comes in and the other goes.
const CROSS_SECS: f64 = 0.01;

/// Says how many frames ago what an output has taken from the drain so far
/// was, or will be, heard: how far it is behind. Called with the drain in
/// hand, so that nothing is taken meanwhile.
pub type Behind = Arc<dyn Fn() -> Option<f64> + Send + Sync>;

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

/// Time since the machine was started, with the time it was asleep: the
/// hardware plays on then, and [`std::time::Instant`] stands still.
pub fn uptime() -> Duration {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        clock(libc::CLOCK_BOOTTIME)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        static SINCE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        SINCE.get_or_init(Instant::now).elapsed()
    }
}

/// What a clock of the system says.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn clock(which: libc::clockid_t) -> Duration {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a clock there always is, and a place for the time.
    unsafe { libc::clock_gettime(which, &mut now) };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

/// Works out what is heard now from the times that hardware gives, each
/// saying which frame was heard when. Such a time can be from before the
/// processor went to sleep, and by a clock that stood still meanwhile.
/// What plays without a break is where it has to be by a clock that did
/// not: that tells which way to read a time.
#[derive(Default)]
pub struct Timeline {
    /// The frame that was heard at an earlier look, and when that was.
    last: Option<(f64, Duration)>,
    /// How long the machine had slept by then.
    slept: Duration,
    /// The time last given, and how long it had slept by that time.
    stamp: Option<(i64, Duration)>,
}

impl Timeline {
    /// `stamp`: a frame and when it was heard, in nanoseconds, by one of
    /// the two clocks. `awake` stands still while the machine sleeps and
    /// `up` does not. `written`: more than that cannot have been heard.
    pub fn heard(
        &mut self,
        stamp: Option<(i64, i64)>,
        awake: Duration,
        up: Duration,
        rate: u32,
        written: i64,
    ) -> Option<u64> {
        let rate = f64::from(rate);
        let slept = up.saturating_sub(awake);
        let due = self.last.map(|(frame, at)| frame + up.saturating_sub(at).as_secs_f64() * rate);
        let heard = match stamp {
            Some((frame, at)) => {
                // How long it had slept when that was: as long as now, or as
                // at the last look; none of it if it is by the other clock.
                let ways = match self.stamp {
                    Some((before, slept)) if before == at => [slept; 3],
                    _ => [slept, self.slept.min(slept), Duration::ZERO],
                };
                let age = |by: Duration| up.as_secs_f64() - by.as_secs_f64() - at as f64 / 1e9;
                let off = |by: Duration| {
                    let age = age(by);
                    let wrong = due.map_or(age, |due| ((frame as f64 + age * rate - due) / rate).abs());
                    if age < -0.05 { f64::INFINITY } else { wrong }
                };
                let by = ways.into_iter().min_by(|a, b| off(*a).total_cmp(&off(*b))).unwrap_or(slept);
                self.stamp = Some((at, by));
                frame as f64 + age(by) * rate
            }
            None => due?,
        };
        let heard = heard.clamp(0.0, written.max(0) as f64);
        (self.last, self.slept) = (Some((heard, up)), slept);
        Some(heard as u64)
    }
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
        if heard < at {
            // Still by way of the output before.
            return taken.saturating_sub(at - heard);
        }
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
    /// The music goes to it, and not only silence.
    plays: Arc<AtomicBool>,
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
        Self::start_with(track, drain, rate, None, trouble)
    }

    /// The same beside an output that plays now and is `behind` the drain
    /// by so much. Silent at first; it takes over from that one by itself,
    /// in the middle of the music and with nothing to be heard of it.
    pub fn start_beside(
        track: Arc<dyn Track>,
        drain: SharedDrain,
        rate: u32,
        behind: Behind,
        trouble: impl Fn(String) + Send + 'static,
    ) -> Result<Self, String> {
        Self::start_with(track, drain, rate, Some(behind), trouble)
    }

    fn start_with(
        track: Arc<dyn Track>,
        drain: SharedDrain,
        rate: u32,
        behind: Option<Behind>,
        trouble: impl Fn(String) + Send + 'static,
    ) -> Result<Self, String> {
        let taken = {
            let mut drain = drain.lock().map_err(|_| "the engine's buffer is gone")?;
            drain.remember((MOST_AHEAD_SECS * 1.3 * rate as f32) as usize);
            if behind.is_none() {
                drain.set_clock(None);
            }
            drain.taken_frames()
        };
        let ledger = Arc::new(Mutex::new(Ledger { begun: (0, taken), ..Ledger::default() }));
        let stop = Arc::new(AtomicBool::new(false));
        let plays = Arc::new(AtomicBool::new(behind.is_none()));
        let (wanted_back, held) = (Arc::new(Mutex::new(None)), Arc::new(AtomicBool::new(false)));
        let mut writer = Writer {
            plays: plays.clone(),
            coming_in: 0,
            wanted_back: wanted_back.clone(),
            held: held.clone(),
            track: track.clone(),
            stop: stop.clone(),
            ledger: ledger.clone(),
            drain: drain.clone(),
            rate,
            handed: 0,
            started: false,
            asked: Some(uptime()),
            looked: None,
        };
        let thread = thread::Builder::new()
            .name("rustyamp-offload".into())
            .spawn(move || {
                match behind.map_or(Ok(true), |behind| writer.take_over(&behind)) {
                    Ok(true) => {}
                    // What played before goes on as if nothing had been.
                    Ok(false) | Err(_) => {
                        if let Ok(drain) = writer.drain.lock() {
                            drain.not_handed_over();
                        }
                        return;
                    }
                }
                if let Err(message) = writer.run() {
                    trouble(message);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { track, stop, ledger, drain, thread: Some(thread), wanted_back, held, plays })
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
        if !self.plays.load(Ordering::Acquire) {
            if let Ok(mut drain) = self.drain.lock() {
                drain.all_handed_over();
            }
            return;
        }
        if let (Ok(mut ledger), Ok(mut drain)) = (self.ledger.lock(), self.drain.lock()) {
            // A device that has gone does not say: by the clock, then.
            let frame = heard.map_or_else(|| drain.heard_by_clock(), |heard| ledger.frame(heard));
            drain.cut_last();
            drain.rewind_to(frame);
        }
    }
}

struct Writer {
    plays: Arc<AtomicBool>,
    /// How many frames of its coming in are left.
    coming_in: usize,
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
    asked: Option<Duration>,
    looked: Option<(u64, Duration)>,
    wanted_back: Arc<Mutex<Option<Sender<bool>>>>,
    held: Arc<AtomicBool>,
}

impl Writer {
    /// Hands over `frames` of silence, as far as there is room.
    fn write_silence(&mut self, frames: u64) -> Result<u64, String> {
        let n = self.track.write(&vec![0.0; frames as usize * CHANNELS], false)? as u64;
        self.handed += n;
        Ok(n)
    }

    /// Plays silence beside the output that plays now until it is known
    /// which moment of the music that output is at when this track is at
    /// one of its own; then takes over in time. False if that is not to be
    /// had, or this is stopped.
    fn take_over(&mut self, behind: &Behind) -> Result<bool, String> {
        let rate = f64::from(self.rate);
        let cross = (CROSS_SECS * rate) as usize;
        for silence in SILENCE_SECS {
            let lead = (silence * rate) as u64;
            if !self.started {
                self.write_silence(lead)?;
                self.begin()?;
            }
            // The frame of the music heard, less that of this track.
            let mut apart: Vec<f64> = Vec::new();
            let until = uptime() + FOUND_WITHIN;
            while uptime() < until {
                thread::park_timeout(COMPARED_EVERY);
                if self.stop.load(Ordering::Acquire) {
                    return Ok(false);
                }
                let Some(heard) = self.track.heard_for_sure().filter(|heard| *heard > 0) else { continue };
                let ahead = self.handed.saturating_sub(heard);
                if ahead < lead {
                    self.write_silence(lead - ahead)?;
                }
                let Ok(mut drain) = self.drain.lock() else { return Ok(false) };
                if drain.wants_no_audio() {
                    return Ok(false);
                }
                let (Some(behind), Some(heard)) = (behind(), self.track.heard_for_sure()) else {
                    apart.clear();
                    continue;
                };
                if heard >= self.handed {
                    // It ran out of silence: where it is means nothing.
                    apart.clear();
                    continue;
                }
                apart.push(drain.taken_frames() as f64 - behind - heard as f64);
                if apart.len() > COMPARED {
                    apart.remove(0);
                }
                let mut sorted = apart.clone();
                sorted.sort_by(f64::total_cmp);
                let steady = apart.len() == COMPARED
                    && sorted[COMPARED - 1] - sorted[0] < COMPARED_WITHIN_SECS * rate;
                if !steady {
                    continue;
                }
                // The music's frame that is due where the silence ends.
                let due = (sorted[COMPARED / 2 - 1] + sorted[COMPARED / 2]) / 2.0 + self.handed as f64;
                let taken = drain.taken_frames();
                let ahead = due.round() as i64 - taken as i64;
                if ahead < cross as i64 {
                    // That is given to the other already: a little later.
                    drop(drain);
                    self.write_silence((2 * cross as i64 - ahead) as u64)?;
                    continue;
                }
                if !drain.hand_over(ahead as usize, cross) {
                    drain.wake_engine();
                    continue;
                }
                let next = taken + ahead as u64;
                let mut ledger = self.ledger.held();
                *ledger = Ledger { begun: (self.handed, next), ..Ledger::default() };
                drain.set_clock(Some((ledger.frame(heard), uptime())));
                self.coming_in = cross;
                self.asked = None;
                self.plays.store(true, Ordering::Release);
                drain.wake_engine();
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The first of the music comes in as the other output goes silent.
    fn come_in(&mut self, piece: &mut [f32]) {
        let whole = (CROSS_SECS * f64::from(self.rate)) as usize;
        let left = self.coming_in;
        for frame in piece.chunks_exact_mut(CHANNELS).take(left) {
            let gain = ((whole - self.coming_in) as f32 + 0.5) / whole as f32;
            frame.iter_mut().for_each(|s| *s *= gain);
            self.coming_in -= 1;
        }
    }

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
                drain.fill_next(piece);
                let (taken, point) = (drain.taken_frames(), drain.point());
                drop(drain);
                if self.coming_in > 0 {
                    self.come_in(piece);
                }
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
        const OFF_BY: f64 = 0.02;
        let Some(asked) = self.asked else { return };
        let Some(heard) = self.track.heard_for_sure().filter(|heard| *heard > 0) else { return };
        let now = uptime();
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
            drain.set_clock(Some((frame, uptime())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Hardware that began at 1000 s of uptime, on a machine that had slept
    /// for 600 s by then, looked at after so many seconds of which it slept
    /// some. `stamped`: how many seconds in the time it gives is from.
    fn look(timeline: &mut Timeline, at: f64, slept: f64, stamped: Option<(f64, f64)>, by_uptime: bool) -> f64 {
        let up = Duration::from_secs_f64(1_000.0 + at);
        let awake = up - Duration::from_secs_f64(600.0 + slept);
        let stamp = stamped.map(|(at, slept)| {
            let by = if by_uptime { 1_000.0 + at } else { 1_000.0 + at - 600.0 - slept };
            ((at * 48_000.0) as i64, (by * 1e9) as i64)
        });
        timeline.heard(stamp, awake, up, 48_000, i64::MAX / 4).unwrap() as f64 / 48_000.0
    }

    #[test]
    fn what_is_heard_goes_on_while_the_processor_sleeps() {
        for by_uptime in [false, true] {
            let mut timeline = Timeline::default();
            let mut check = |at: f64, slept: f64, stamped: Option<(f64, f64)>| {
                let heard = look(&mut timeline, at, slept, stamped, by_uptime);
                assert!((heard - at).abs() < 0.002, "{heard} at {at}, stamped {stamped:?}, by uptime: {by_uptime}");
            };
            check(0.3, 0.0, Some((0.2, 0.0)));
            // Asleep for nine seconds, and the time given is from before.
            check(10.0, 9.0, Some((0.9, 0.0)));
            // The very same again, after more sleep.
            check(18.0, 16.5, Some((0.9, 0.0)));
            // From after waking; and from between two sleeps.
            check(19.0, 16.5, Some((18.9, 16.5)));
            check(30.0, 26.0, Some((29.0, 26.0)));
            // None at all: it plays on all the same.
            check(41.0, 36.0, None);
            check(50.0, 44.0, Some((42.0, 36.0)));
        }
    }

    #[test]
    fn no_more_is_heard_than_was_handed_over() {
        let mut timeline = Timeline::default();
        assert_eq!(timeline.heard(None, MS, MS, 48_000, 9), None);
        assert_eq!(timeline.heard(Some((0, 0)), 5_000 * MS, 5_000 * MS, 48_000, 4_800), Some(4_800));
        assert_eq!(timeline.heard(None, 6_000 * MS, 6_000 * MS, 48_000, 480_000), Some(52_800));
    }

    #[test]
    fn the_ledger_leaves_out_the_silence_between() {
        // 100 frames, of which the last 40 were silence, then 100 more.
        let mut ledger = Ledger { begun: (0, 1_000), pieces: [(100, 1_060), (200, 1_160)].into(), ..Ledger::default() };
        let heard: Vec<u64> = [0, 30, 60, 90, 100, 130, 200, 500].into_iter().map(|h| ledger.frame(h)).collect();
        assert_eq!(heard, [1_000, 1_030, 1_060, 1_060, 1_060, 1_090, 1_160, 1_160]);
    }
}
