//! Playing a track faster or slower at its own pitch.
//!
//! [`Speeded`] wraps a track's source and gives it out stretched in
//! time, with the stretcher the joins between tracks use. To whoever
//! plays it, it is a track of another length; [`Place`] says where in
//! the track as it was made a frame of what is played lies.
//!
//! At a speed of exactly 1 nothing is in the way: the audio is handed
//! through untouched.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::Held as _;
use crate::error::Trouble;
use crate::source::{PcmSource, SourceFormat};
use crate::speech::Cuts;
use crate::sweeter::render::TimeStretcher;
use crate::CHANNELS;

/// The slowest and the fastest the stretcher goes.
pub const SLOWEST: f64 = 0.5;
pub const FASTEST: f64 = 2.0;

/// The speed every [`Speeded`] made with it plays at; it can be changed
/// while they play. What has been read ahead of the listener was made
/// at the old speed: seek to where the listener is to hear the new one
/// at once.
#[derive(Clone)]
pub struct SpeedControl(Arc<AtomicU64>);

impl Default for SpeedControl {
    fn default() -> Self {
        Self(Arc::new(AtomicU64::new(1.0f64.to_bits())))
    }
}

impl SpeedControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// 1 is the track as it is; kept within [`SLOWEST`] and [`FASTEST`].
    pub fn set(&self, speed: f64) {
        let speed = if speed.is_finite() { speed.clamp(SLOWEST, FASTEST) } else { 1.0 };
        self.0.store(speed.to_bits(), Ordering::Release);
    }

    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Ordering::Acquire))
    }
}

/// Where a [`Speeded`] is in its track.
#[derive(Clone)]
pub struct Place {
    /// A frame given out, the frame of what it was made from, and the
    /// speed there.
    at: Arc<Mutex<(u64, u64, f64)>>,
    /// Where pauses have been cut out before that, if they are.
    cuts: Option<Cuts>,
    format: Arc<Mutex<Option<SourceFormat>>>,
}

impl Place {
    /// The frame of the track as it was made that frame `played` of
    /// what the source gives out is.
    pub fn track_frame(&self, played: u64) -> u64 {
        let frame = self.uncut_frame(played);
        self.cuts.as_ref().map_or(frame, |cuts| cuts.track_frame(frame))
    }

    /// The same before what was cut is put back.
    fn uncut_frame(&self, played: u64) -> u64 {
        let (out, track, speed) = *self.at.held();
        if played >= out {
            track + ((played - out) as f64 * speed).round() as u64
        } else {
            track.saturating_sub(((out - played) as f64 * speed).round() as u64)
        }
    }

    /// What the track is stored as, once some of it has been read.
    pub fn format(&self) -> Option<SourceFormat> {
        self.format.lock().ok()?.clone()
    }

    fn set(&self, out: u64, track: u64, speed: f64) {
        *self.at.held() = (out, track, speed);
    }
}

/// A source played at the speed its [`SpeedControl`] says.
pub struct Speeded {
    inner: Box<dyn PcmSource>,
    control: SpeedControl,
    place: Place,
    rate: u32,
    speed: f64,
    stretcher: Option<TimeStretcher>,
    /// Frames given out, counted as the player counts them.
    out_pos: u64,
    ended: bool,
    block: Vec<f32>,
}

impl Speeded {
    /// `rate` is the rate `inner` gives its audio at.
    pub fn new(inner: Box<dyn PcmSource>, rate: u32, control: SpeedControl) -> (Self, Place) {
        Self::with_cuts(inner, rate, control, None)
    }

    /// `cuts`: those `inner` makes, when it is a [`Spoken`](crate::speech::Spoken).
    pub fn with_cuts(
        inner: Box<dyn PcmSource>,
        rate: u32,
        control: SpeedControl,
        cuts: Option<Cuts>,
    ) -> (Self, Place) {
        let speed = control.get();
        let format = Arc::new(Mutex::new(inner.format()));
        let place = Place { at: Arc::new(Mutex::new((0, 0, speed))), cuts, format };
        let mut source = Self {
            inner,
            control,
            place: place.clone(),
            rate,
            speed,
            stretcher: None,
            out_pos: 0,
            ended: false,
            block: vec![0.0; 4096 * CHANNELS],
        };
        source.stretcher = source.fresh(speed);
        (source, place)
    }

    fn fresh(&self, speed: f64) -> Option<TimeStretcher> {
        (speed != 1.0).then(|| {
            let mut stretcher = TimeStretcher::new(self.rate);
            stretcher.set_rate(speed);
            stretcher
        })
    }
}

impl PcmSource for Speeded {
    fn read(&mut self, out: &mut [f32]) -> usize {
        // A stream may have changed quality since the last time.
        if let Ok(mut format) = self.place.format.lock() {
            *format = self.inner.format();
        }
        let speed = self.control.get();
        if speed != self.speed {
            // From here on at the new speed. What the stretcher held is
            // let go: a seek to where the listener is follows, if the
            // change is to be clean.
            self.place.set(self.out_pos, self.place.uncut_frame(self.out_pos), speed);
            self.speed = speed;
            self.stretcher = self.fresh(speed);
        }
        let Some(stretcher) = self.stretcher.as_mut() else {
            let n = self.inner.read(out);
            self.out_pos += n as u64;
            return n;
        };
        let want = out.len() / CHANNELS;
        let mut done = 0;
        while done < want {
            let n = stretcher.pull(&mut out[done * CHANNELS..]);
            done += n;
            if n > 0 {
                continue;
            }
            if self.ended {
                if stretcher.is_drained() {
                    break;
                }
                // Nothing to pull and not drained: it has no more to give.
                if stretcher.available() == 0 {
                    break;
                }
                continue;
            }
            let got = self.inner.read(&mut self.block);
            stretcher.push(&self.block[..got * CHANNELS]);
            if got < self.block.len() / CHANNELS {
                self.ended = true;
                stretcher.finish();
            }
        }
        self.out_pos += done as u64;
        done
    }

    /// `frame` is counted as the player counts: at the speed now set,
    /// frame `frame * speed` of the track.
    fn seek(&mut self, frame: u64) -> bool {
        let speed = self.control.get();
        let track = (frame as f64 * speed).round() as u64;
        if !self.inner.seek(track) {
            return false;
        }
        self.speed = speed;
        self.stretcher = self.fresh(speed);
        self.ended = false;
        self.out_pos = frame;
        self.place.set(frame, track, speed);
        true
    }

    fn buffered(&self) -> Option<u64> {
        let inner = self.inner.buffered()?;
        Some(if self.speed == 1.0 { inner } else { (inner as f64 / self.speed) as u64 })
    }

    fn lacks(&self, frames: u64) -> bool {
        self.inner.lacks(if self.speed == 1.0 { frames } else { (frames as f64 * self.speed).ceil() as u64 })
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

    struct Tone {
        at: u64,
        frames: u64,
    }

    impl PcmSource for Tone {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = ((out.len() / CHANNELS) as u64).min(self.frames - self.at) as usize;
            for i in 0..n {
                let t = (self.at + i as u64) as f64 / 48_000.0;
                let s = ((std::f64::consts::TAU * 440.0 * t).sin() * 0.5) as f32;
                out[i * CHANNELS] = s;
                out[i * CHANNELS + 1] = s;
            }
            self.at += n as u64;
            n
        }

        fn seek(&mut self, frame: u64) -> bool {
            self.at = frame.min(self.frames);
            true
        }
    }

    fn all(source: &mut dyn PcmSource) -> Vec<f32> {
        let mut audio = Vec::new();
        let mut buf = vec![0.0f32; 1000 * CHANNELS];
        loop {
            let n = source.read(&mut buf);
            audio.extend_from_slice(&buf[..n * CHANNELS]);
            if n < 1000 {
                return audio;
            }
        }
    }

    /// The tone's frequency, from how often it crosses zero going up.
    fn pitch(audio: &[f32]) -> f64 {
        let left: Vec<f32> = audio.chunks_exact(CHANNELS).map(|f| f[0]).collect();
        let body = &left[left.len() / 4..left.len() * 3 / 4];
        let crossings = body.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        crossings as f64 / (body.len() as f64 / 48_000.0)
    }

    #[test]
    fn at_its_own_speed_a_track_is_handed_through_untouched() {
        let frames = 48_000 * 2;
        let (mut source, place) = Speeded::new(Box::new(Tone { at: 0, frames }), 48_000, SpeedControl::new());
        let plain = all(&mut Tone { at: 0, frames });
        assert!(all(&mut source) == plain);
        assert_eq!(place.track_frame(12_345), 12_345);
    }

    #[test]
    fn faster_and_slower_it_is_shorter_and_longer_at_the_same_pitch() {
        for speed in [0.5, 0.8, 1.25, 2.0] {
            let frames = 48_000 * 10;
            let control = SpeedControl::new();
            control.set(speed);
            let (mut source, place) = Speeded::new(Box::new(Tone { at: 0, frames }), 48_000, control);
            let audio = all(&mut source);
            let got = (audio.len() / CHANNELS) as f64;
            let expected = frames as f64 / speed;
            assert!((got - expected).abs() < 48_000.0 * 0.1, "at {speed}: {got} frames for {expected}");
            let hz = pitch(&audio);
            assert!((hz - 440.0).abs() < 2.0, "at {speed}: {hz} Hz");
            assert_eq!(place.track_frame(48_000), (48_000.0 * speed) as u64);
        }
    }

    #[test]
    fn a_seek_goes_to_the_place_in_the_track_and_a_change_is_followed() {
        let control = SpeedControl::new();
        control.set(2.0);
        let frames = 48_000 * 20;
        let (mut source, place) = Speeded::new(Box::new(Tone { at: 0, frames }), 48_000, control.clone());
        // Five seconds of what is played, at double speed: ten of the track.
        assert!(source.seek(48_000 * 5));
        assert_eq!(place.track_frame(48_000 * 5), 48_000 * 10);
        let rest = all(&mut source);
        let seconds = rest.len() as f64 / CHANNELS as f64 / 48_000.0;
        assert!((seconds - 5.0).abs() < 0.1, "{seconds}");
        // A change: from where it is, at the new speed.
        let (mut source, place) = Speeded::new(Box::new(Tone { at: 0, frames }), 48_000, control.clone());
        let mut buf = vec![0.0f32; 48_000 * CHANNELS];
        assert_eq!(source.read(&mut buf), 48_000);
        control.set(1.0);
        assert_eq!(source.read(&mut buf), 48_000);
        assert_eq!(place.track_frame(48_000 * 2), 48_000 * 2 + 48_000);
        control.set(9.0);
        assert_eq!(control.get(), FASTEST);
    }
}
