//! For listening to speech: pauses made short, and quiet voices lifted.
//!
//! [`Spoken`] wraps the source of a track that is spoken word. Smart
//! speed takes the silence out of pauses, so that a talk is over sooner
//! at the pace it was spoken in; voice boost evens out loud and quiet
//! speakers. Both follow the reference player, which offers them for
//! audiobooks and podcasts alone: music has silences that belong to it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use crate::Held as _;
use crate::error::Trouble;
use crate::source::{PcmSource, SourceFormat};
use crate::CHANNELS;

/// Audio is looked at in pieces this long.
const PIECE_SECS: f32 = 0.002;
/// A piece is silent when no sample in it is larger: -42 dB.
const SILENT: f32 = 0.007_943_283;
/// Pieces kept from the start of a pause and from its end.
const KEPT: usize = 2;
/// Pieces read at a time.
const READ_PIECES: usize = 64;
/// Cuts remembered, for telling where in the track the listener is. What
/// is decoded ahead of the listener holds far fewer.
const MOST_CUTS: usize = 16_384;

const CUT: u8 = 1;
const BOOST: u8 = 2;

/// What is done to spoken tracks; it can be changed while they play. As
/// with the speed, what was read ahead is as it was: seek to where the
/// listener is to hear the change at once.
#[derive(Clone, Default)]
pub struct SpeechControl(Arc<AtomicU8>);

impl SpeechControl {
    pub fn set(&self, smart_speed: bool, voice_boost: bool) {
        self.0.store(u8::from(smart_speed) * CUT | u8::from(voice_boost) * BOOST, Ordering::Release);
    }

    pub fn smart_speed(&self) -> bool {
        self.0.load(Ordering::Acquire) & CUT != 0
    }

    pub fn voice_boost(&self) -> bool {
        self.0.load(Ordering::Acquire) & BOOST != 0
    }
}

/// Where pauses have been cut.
#[derive(Clone, Default)]
pub struct Cuts(Arc<Mutex<VecDeque<(u64, u64)>>>);

impl Cuts {
    /// The frame of the track that `frame` of what is left of it is.
    pub fn track_frame(&self, frame: u64) -> u64 {
        let marks = self.0.held();
        let at = marks.partition_point(|(out, _)| *out <= frame);
        match at.checked_sub(1).and_then(|i| marks.get(i)) {
            Some((out, track)) => track + (frame - out),
            None => frame,
        }
    }

    fn mark(&self, out: u64, track: u64) {
        let mut marks = self.0.held();
        if marks.len() >= MOST_CUTS {
            marks.pop_front();
        }
        marks.push_back((out, track));
    }

    fn clear(&self) {
        self.0.held().clear();
    }
}

/// The compressor that lifts quiet voices: loud passages are held down
/// by 2.5 to 1 above -24 dB, and everything is turned up by 9 dB.
struct Boost {
    env: f64,
    held_db: f64,
    env_keep: f64,
    attack: f64,
    release: f64,
}

impl Boost {
    const GAIN_DB: f64 = 9.0;
    const THRESHOLD_DB: f64 = -24.0;
    const RATIO: f64 = 2.5;

    fn new(rate: u32) -> Self {
        let keep = |ms: f64| (-1000.0 / (ms * f64::from(rate.max(1)))).exp();
        Self { env: 0.0, held_db: 0.0, env_keep: keep(4.0), attack: keep(2.0), release: keep(12.0) }
    }

    fn process(&mut self, audio: &mut [f32]) {
        for frame in audio.chunks_exact_mut(CHANNELS) {
            let peak = f64::from(frame.iter().fold(0.0f32, |p, s| p.max(s.abs())));
            let power = peak * peak + 1e-30;
            self.env = power + self.env_keep * (self.env - power);
            let over = (10.0 * self.env.log10() - Self::THRESHOLD_DB).max(0.0);
            let keep = if over > self.held_db { self.attack } else { self.release };
            self.held_db = over + keep * (self.held_db - over);
            let gain = 10f64.powf(0.05 * (self.held_db * (1.0 / Self::RATIO - 1.0) + Self::GAIN_DB)) as f32;
            frame.iter_mut().for_each(|s| *s *= gain);
        }
    }
}

/// A spoken track with what its [`SpeechControl`] says done to it.
pub struct Spoken {
    inner: Box<dyn PcmSource>,
    control: SpeechControl,
    cuts: Cuts,
    boost: Boost,
    rate: u32,
    /// Samples in a piece.
    piece: usize,
    /// The pause in hand: its first pieces, its latest ones, and how
    /// many samples it has come to.
    head: Vec<f32>,
    tail: VecDeque<f32>,
    pause: usize,
    /// Audio on its way out, from `taken` on.
    ready: Vec<f32>,
    taken: usize,
    block: Vec<f32>,
    /// Frames read, and frames made of them.
    read: u64,
    made: u64,
    ended: bool,
}

impl Spoken {
    /// `rate` is the rate `inner` gives its audio at.
    pub fn new(inner: Box<dyn PcmSource>, rate: u32, control: SpeechControl) -> (Self, Cuts) {
        let cuts = Cuts::default();
        let piece = ((rate as f32 * PIECE_SECS) as usize).max(1) * CHANNELS;
        let spoken = Self {
            inner,
            control,
            cuts: cuts.clone(),
            boost: Boost::new(rate),
            rate,
            piece,
            head: Vec::with_capacity(KEPT * piece),
            tail: VecDeque::with_capacity((KEPT + 1) * piece),
            pause: 0,
            ready: Vec::new(),
            taken: 0,
            block: vec![0.0; READ_PIECES * piece],
            read: 0,
            made: 0,
            ended: false,
        };
        (spoken, cuts)
    }

    fn give(&mut self, from: usize, to: usize) {
        self.ready.extend_from_slice(&self.block[from..to]);
        self.made += ((to - from) / CHANNELS) as u64;
    }

    /// The pause is over: puts out what is kept of it.
    fn end_pause(&mut self) {
        if self.pause == 0 {
            return;
        }
        let kept = KEPT * self.piece;
        let cut = self.pause >= 2 * kept;
        if cut {
            // Its beginning and its end laid over each other: the one
            // goes out of the last word, the other into the next.
            for (a, b) in self.head.iter_mut().zip(&self.tail) {
                *a += b;
            }
            self.ready.extend_from_slice(&self.head);
            self.made += (kept / CHANNELS) as u64;
        } else {
            self.ready.extend_from_slice(&self.head);
            self.ready.extend(self.tail.iter());
            self.made += (self.pause / CHANNELS) as u64;
        }
        self.head.clear();
        self.tail.clear();
        self.pause = 0;
        if cut {
            self.cuts.mark(self.made, self.read);
        }
    }

    /// Reads some more of the track. Returns false at its end.
    fn pump(&mut self) -> bool {
        self.ready.clear();
        self.taken = 0;
        let got = self.inner.read(&mut self.block) * CHANNELS;
        let cutting = self.control.smart_speed();
        let mut at = 0;
        while at < got {
            let to = (at + self.piece).min(got);
            let silent = cutting && self.block[at..to].iter().all(|s| s.abs() <= SILENT);
            if silent {
                let kept = KEPT * self.piece;
                let piece = &self.block[at..to];
                if self.head.len() < kept {
                    self.head.extend_from_slice(piece);
                } else {
                    self.tail.extend(piece);
                    let over = self.tail.len().saturating_sub(kept);
                    self.tail.drain(..over);
                }
                self.pause += piece.len();
            } else {
                self.end_pause();
                self.give(at, to);
            }
            self.read += ((to - at) / CHANNELS) as u64;
            at = to;
        }
        if got < self.block.len() {
            self.end_pause();
            self.ended = true;
        }
        if self.control.voice_boost() {
            self.boost.process(&mut self.ready);
        }
        !self.ended
    }
}

impl PcmSource for Spoken {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let mut done = 0;
        loop {
            let n = (out.len() - done).min(self.ready.len() - self.taken);
            out[done..done + n].copy_from_slice(&self.ready[self.taken..self.taken + n]);
            self.taken += n;
            done += n;
            if done == out.len() || self.ended {
                return done / CHANNELS;
            }
            self.pump();
        }
    }

    /// `frame` is a frame of the track as it was made; from there on
    /// frames are counted from it.
    fn seek(&mut self, frame: u64) -> bool {
        if !self.inner.seek(frame) {
            return false;
        }
        self.cuts.clear();
        self.boost = Boost::new(self.rate);
        self.head.clear();
        self.tail.clear();
        self.pause = 0;
        self.ready.clear();
        self.taken = 0;
        (self.read, self.made) = (frame, frame);
        self.ended = false;
        true
    }

    fn buffered(&self) -> Option<u64> {
        self.inner.buffered()
    }

    fn lacks(&self, frames: u64) -> bool {
        self.inner.lacks(frames)
    }

    fn trouble(&self) -> Trouble {
        self.inner.trouble()
    }

    fn format(&self) -> Option<SourceFormat> {
        self.inner.format()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    struct Tape(Vec<f32>, usize);

    impl PcmSource for Tape {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = out.len().min(self.0.len() - self.1);
            out[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            n / CHANNELS
        }

        fn seek(&mut self, frame: u64) -> bool {
            self.1 = (frame as usize * CHANNELS).min(self.0.len());
            true
        }
    }

    /// Stretches of a level, as (milliseconds, level).
    fn tape(stretches: &[(usize, f32)]) -> Box<Tape> {
        let mut audio = Vec::new();
        for (ms, level) in stretches {
            audio.resize(audio.len() + ms * 48 * CHANNELS, *level);
        }
        Box::new(Tape(audio, 0))
    }

    fn all(source: &mut dyn PcmSource) -> Vec<f32> {
        let (mut audio, mut buf) = (Vec::new(), vec![0.0f32; 700 * CHANNELS]);
        loop {
            let n = source.read(&mut buf);
            audio.extend_from_slice(&buf[..n * CHANNELS]);
            if n < 700 {
                return audio;
            }
        }
    }

    fn ms(audio: &[f32]) -> f32 {
        (audio.len() / CHANNELS) as f32 / 48.0
    }

    #[test]
    fn with_nothing_asked_for_the_audio_is_as_it_was() {
        let tape = tape(&[(100, 0.3), (900, 0.001), (100, -0.2)]);
        let before = tape.0.clone();
        let (mut spoken, _) = Spoken::new(tape, RATE, SpeechControl::default());
        assert_eq!(all(&mut spoken), before);
    }

    #[test]
    fn pauses_are_cut_and_short_gaps_are_left() {
        let control = SpeechControl::default();
        control.set(true, false);
        let (mut spoken, _) = Spoken::new(tape(&[(100, 0.3), (900, 0.001), (100, 0.2)]), RATE, control.clone());
        assert_eq!(ms(&all(&mut spoken)), 204.0);
        let (mut spoken, _) = Spoken::new(tape(&[(100, 0.3), (6, 0.001), (100, 0.2)]), RATE, control);
        assert_eq!(ms(&all(&mut spoken)), 206.0);
    }

    #[test]
    fn the_place_in_the_track_is_known_past_the_cuts() {
        let control = SpeechControl::default();
        control.set(true, false);
        let stretches = [(100, 0.3), (900, 0.0), (100, 0.2), (400, 0.0), (100, 0.1)];
        let (mut spoken, cuts) = Spoken::new(tape(&stretches), RATE, control);
        all(&mut spoken);
        let at = |ms: u64| cuts.track_frame(ms * 48) / 48;
        assert_eq!((at(50), at(104 + 10), at(208 + 10)), (50, 1010, 1510));
        // And after a jump: 20 ms before the second pause.
        assert!(spoken.seek(1080 * 48));
        all(&mut spoken);
        assert_eq!((at(1080 + 10), at(1080 + 24 + 10)), (1090, 1510));
    }

    #[test]
    fn quiet_voices_come_up_and_loud_ones_are_held() {
        let control = SpeechControl::default();
        control.set(false, true);
        let level = |level: f32| {
            let (mut spoken, _) = Spoken::new(tape(&[(500, level)]), RATE, control.clone());
            let audio = all(&mut spoken);
            20.0 * (audio[audio.len() - 1] / level).log10()
        };
        // Below the threshold it is 9 dB; at -6 dB, 18 over it, 10.8 of
        // those 18 are taken back.
        assert!((level(0.01) - 9.0).abs() < 0.01, "{}", level(0.01));
        assert!((level(0.5) + 1.8).abs() < 0.05, "{}", level(0.5));
    }
}
