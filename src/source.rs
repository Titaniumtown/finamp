//! The audio source interface every deck reads from.

use crate::error::Trouble;
use crate::CHANNELS;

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
