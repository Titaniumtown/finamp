//! Converts interleaved stereo between sample rates.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler, WindowFunction};

use super::DecodeError;
use crate::CHANNELS;

/// Blocks a restarted converter runs before its output is the same as if
/// it had run from the start of the track. Each block overlaps the next.
const WARM_UP_BLOCKS: u64 = 2;

/// The converter's block, at the lower of the two rates, is the shortest
/// that is at least a `BLOCK_HZ`th of a second long.
///
/// Measured with tools/decode-check/resample.py: at 75, every change of
/// rate passes tones up to 21 kHz unchanged (within 0.01 dB) and holds
/// what the new rate cannot carry 138 dB down. At 150 the response is
/// 5 dB down at 21 kHz, which is where SoX's best setting is; longer
/// blocks than this change nothing measurable. The length of the block
/// makes no difference to the time taken.
const BLOCK_HZ: usize = 75;

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

pub(super) struct RateConverter {
    inner: Fft<f32>,
    pending: Vec<f32>,
    scratch: Vec<f32>,
    /// Frames the converter's output lags its input by.
    delay: u64,
    /// Frames the converter asks for at a time.
    chunk_in: u64,
    /// The converter works in blocks of this many input frames, each giving
    /// this many output frames, counted from the first frame it is given.
    block_in: u64,
    block_out: u64,
    /// Output frames still to drop.
    skip: u64,
    in_frames: u64,
    out_frames: u64,
    ratio: f64,
}

/// Where to restart decoding so the converter can continue from a frame.
pub(super) struct Restart {
    /// The source frame to decode from.
    pub source_frame: u64,
}

impl RateConverter {
    pub fn new(from: u32, to: u32) -> Result<Self, DecodeError> {
        // The converter works on blocks that hold a whole number of cycles
        // of both rates: multiples of `unit` frames of input. How sharply
        // it separates what the new rate can carry from what it cannot
        // depends on the length of the block at the lower of the two
        // rates, so that is what is fixed.
        let gcd = gcd(from, to);
        let unit = (from / gcd) as usize;
        let low_unit = (from.min(to) / gcd) as usize;
        let low_rate = from.min(to) as usize;
        let blocks = low_rate.div_ceil(BLOCK_HZ).div_ceil(low_unit).max(1);
        // An even number of frames: the converter lags by half a block,
        // and says so in whole frames. With an odd block the half frame
        // is lost, and the output comes late by it (8 kHz and 11.025 kHz
        // sources did, by three frames at 48 kHz).
        let blocks = if (blocks * unit) % 2 == 1 { blocks * 2 } else { blocks };
        let block = blocks * unit;
        // Several blocks at a time, about two thousand frames.
        let at_once = (2048 / block).max(1);
        let inner = Fft::<f32>::new_custom(
            from as usize,
            to as usize,
            block * at_once,
            at_once,
            CHANNELS,
            WindowFunction::BlackmanHarris2,
            FixedSync::Input,
        )
        .map_err(|e| DecodeError::Unsupported(format!("resampler: {e}")))?;
        let delay = inner.output_delay() as u64;
        let chunk_in = inner.input_frames_next() as u64;
        let block_in = inner.fft_size_in() as u64;
        let block_out = inner.fft_size_out() as u64;
        let scratch = vec![0.0; inner.output_frames_max() * CHANNELS];
        Ok(Self {
            inner,
            pending: Vec::new(),
            scratch,
            delay,
            chunk_in,
            block_in,
            block_out,
            skip: delay,
            in_frames: 0,
            out_frames: 0,
            ratio: to as f64 / from as f64,
        })
    }

    /// The length of the output for `frames` of input.
    pub fn output_len(&self, frames: u64) -> u64 {
        (frames as f64 * self.ratio).round() as u64
    }

    /// Starts over so the next output is output frame `frame`. The caller
    /// must feed the source from the returned frame on.
    pub fn restart(&mut self, frame: u64) -> Restart {
        // The block whose output holds the frame, and a few before it so
        // the converter has settled by then. Blocks line up with the start
        // of the track, so every block sees the input it would have seen.
        let block = ((frame + self.delay) / self.block_out).saturating_sub(WARM_UP_BLOCKS);
        self.inner.reset();
        self.pending.clear();
        self.skip = frame + self.delay - block * self.block_out;
        self.in_frames = block * self.block_in;
        self.out_frames = frame;
        Restart { source_frame: self.in_frames }
    }

    fn run(&mut self, out: &mut Vec<f32>, limit: Option<u64>) {
        let need = self.chunk_in as usize;
        let mut used_total = 0;
        while self.pending.len() / CHANNELS - used_total >= need {
            let from = used_total * CHANNELS;
            let input = InterleavedSlice::new(&self.pending[from..from + need * CHANNELS], CHANNELS, need)
                .expect("input buffer sized to request");
            let cap = self.scratch.len() / CHANNELS;
            let mut output = InterleavedSlice::new_mut(&mut self.scratch, CHANNELS, cap)
                .expect("output buffer sized to maximum");
            let (used, made) = self
                .inner
                .process_into_buffer(&input, &mut output, None)
                .expect("resampler accepts its own requested sizes");
            used_total += used;
            let drop = (self.skip as usize).min(made);
            self.skip -= drop as u64;
            let mut keep = made - drop;
            if let Some(limit) = limit {
                keep = keep.min(limit.saturating_sub(self.out_frames) as usize);
            }
            out.extend_from_slice(&self.scratch[drop * CHANNELS..(drop + keep) * CHANNELS]);
            self.out_frames += keep as u64;
        }
        self.pending.drain(..used_total * CHANNELS);
    }

    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.pending.extend_from_slice(input);
        self.in_frames += (input.len() / CHANNELS) as u64;
        self.run(out, None);
    }

    /// Flushes what is still inside the converter so the output length
    /// matches the input length times the rate ratio.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        let total = self.output_len(self.in_frames);
        let mut guard = 0;
        while self.out_frames < total && guard < 64 {
            let need = self.chunk_in as usize * CHANNELS;
            self.pending.resize(self.pending.len().max(need), 0.0);
            self.run(out, Some(total));
            guard += 1;
        }
    }
}
