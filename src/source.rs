//! The audio source interface every deck reads from.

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
