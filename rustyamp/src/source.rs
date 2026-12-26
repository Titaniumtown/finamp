//! The audio source interface every deck reads from.

use crate::error::Trouble;
use crate::CHANNELS;

/// What a track is stored as.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceFormat {
    /// The codec's name, as "flac" or "opus".
    pub codec: String,
    pub rate: u32,
    pub channels: usize,
    /// Bits to a sample, where the format has such a thing.
    pub bits: Option<u32>,
}

/// A stream of interleaved stereo audio at the engine's output rate.
pub trait PcmSource: Send {
    /// Fills `out` and returns the number of frames written. Fewer frames than
    /// requested means the source has ended.
    fn read(&mut self, out: &mut [f32]) -> usize;

    /// Jumps to `frame`, counted from the start of the track. Returns false
    /// if the source cannot seek; it is then left where it was.
    fn seek(&mut self, _frame: u64) -> bool {
        false
    }

    /// How many frames can be read right now without waiting for them to
    /// be decoded or fetched. `None` when reading never waits.
    fn buffered(&self) -> Option<u64> {
        None
    }

    /// What has gone wrong while reading, so far: damage played as
    /// silence, and why the source ended early if it did. A source that
    /// wraps another passes on what that one says.
    fn trouble(&self) -> Trouble {
        Trouble::default()
    }

    /// What the audio being read is stored as, if that is known. It can
    /// change on the way, when a stream changes quality.
    fn format(&self) -> Option<SourceFormat> {
        None
    }

    /// Discards `frames` frames. Sources that can seek should override this.
    fn skip(&mut self, mut frames: u64) {
        let mut buf = [0.0f32; 4096];
        while frames > 0 {
            let want = (frames as usize).min(buf.len() / CHANNELS);
            let got = self.read(&mut buf[..want * CHANNELS]);
            if got == 0 {
                break;
            }
            frames -= got as u64;
        }
    }
}

/// A source turned up or down by an amount that can be changed while it
/// plays: the change glides in over a quarter of a second, as in the
/// reference player, so it does not click. At exactly 1 the audio is
/// left as it is.
pub struct Leveled {
    inner: Box<dyn PcmSource>,
    /// The gain to play at, as the bits of an `f32`.
    target: std::sync::Arc<std::sync::atomic::AtomicU32>,
    now: f32,
    /// Where it is going, and by how much a frame.
    goal: f32,
    step: f32,
    glide_frames: f32,
}

impl Leveled {
    /// `rate` is the rate `inner` gives its audio at.
    pub fn new(inner: Box<dyn PcmSource>, target: std::sync::Arc<std::sync::atomic::AtomicU32>, rate: u32) -> Self {
        let now = f32::from_bits(target.load(std::sync::atomic::Ordering::Relaxed));
        Self { inner, target, now, goal: now, step: 0.0, glide_frames: (rate as f32 * 0.25).max(1.0) }
    }
}

impl PcmSource for Leveled {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let frames = self.inner.read(out);
        let target = f32::from_bits(self.target.load(std::sync::atomic::Ordering::Relaxed));
        let out = &mut out[..frames * CHANNELS];
        if target != self.goal {
            self.goal = target;
            self.step = (target - self.now) / self.glide_frames;
        }
        if self.now == self.goal {
            if self.now != 1.0 {
                for sample in out {
                    *sample *= self.now;
                }
            }
            return frames;
        }
        for frame in out.chunks_exact_mut(CHANNELS) {
            if self.now != self.goal {
                self.now += self.step;
                if (self.step > 0.0) == (self.now > self.goal) {
                    self.now = self.goal;
                }
            }
            for sample in frame {
                *sample *= self.now;
            }
        }
        frames
    }

    fn seek(&mut self, frame: u64) -> bool {
        self.inner.seek(frame)
    }

    fn skip(&mut self, frames: u64) {
        self.inner.skip(frames);
    }

    fn buffered(&self) -> Option<u64> {
        self.inner.buffered()
    }

    fn trouble(&self) -> Trouble {
        self.inner.trouble()
    }
}

/// A source turned up or down by a fixed amount.
pub struct Scaled {
    inner: Box<dyn PcmSource>,
    gain: f32,
}

impl Scaled {
    /// `inner` with every sample multiplied by `gain`.
    pub fn new(inner: Box<dyn PcmSource>, gain: f32) -> Self {
        Self { inner, gain }
    }
}

impl PcmSource for Scaled {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let frames = self.inner.read(out);
        for sample in &mut out[..frames * CHANNELS] {
            *sample *= self.gain;
        }
        frames
    }

    fn seek(&mut self, frame: u64) -> bool {
        self.inner.seek(frame)
    }

    fn skip(&mut self, frames: u64) {
        self.inner.skip(frames);
    }

    fn buffered(&self) -> Option<u64> {
        self.inner.buffered()
    }

    fn trouble(&self) -> Trouble {
        self.inner.trouble()
    }
}
