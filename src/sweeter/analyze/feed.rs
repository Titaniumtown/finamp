//! Getting audio to the analysis: a resampler to mono 11025 Hz and a
//! collector that keeps the first and last minute of a track.

use super::vocal::VocalEstimator;
use super::analyze_edges_with;
use crate::sweeter::types::{TrackEdges, ANALYSIS_RATE};

/// Entries of the kernel table per input sample.
const TABLE_STEPS: usize = 512;

/// Converts interleaved stereo at any sample rate to mono at 11025 Hz.
///
/// Each output sample is a Blackman-windowed sinc centred exactly on its
/// own instant, so there is no delay: output `k` is the input at time
/// `k / 11025` s. The low-pass sits at 92 % of the lower of the two Nyquist
/// frequencies (5071.5 Hz when downsampling).
pub struct Downsampler {
    /// Input samples per output sample.
    step: f64,
    /// Kernel half-width in input samples.
    half: usize,
    table: Vec<f32>,
    /// Mono input not yet fully consumed.
    pending: Vec<f32>,
    /// Absolute index of `pending[0]`.
    base: i64,
    /// Absolute input position of the next output.
    pos: f64,
    /// First half of a stereo frame split across two `push` calls.
    carry: Option<f32>,
    /// The kernel as it falls on the input when an output sits exactly on
    /// an input sample: one weight per input from `-half` to `half`. Set
    /// when the step is a whole number (44.1, 88.2 and 22.05 kHz, the
    /// usual case), where every output does. Empty otherwise.
    whole: Vec<f32>,
}

impl Downsampler {
    /// `in_rate` is the sample rate of the stereo input in Hz. A rate of
    /// zero gives a resampler that produces nothing.
    pub fn new(in_rate: u32) -> Self {
        let out_rate = ANALYSIS_RATE as f64;
        if in_rate == 0 {
            return Self {
                step: 0.0,
                half: 0,
                table: Vec::new(),
                pending: Vec::new(),
                base: 0,
                pos: 0.0,
                carry: None,
                whole: Vec::new(),
            };
        }
        let in_rate = in_rate as f64;
        let ratio = out_rate / in_rate;
        let (cutoff, half) = if ratio < 1.0 {
            let c = ratio * 0.92;
            (c, (8.0 / c).ceil() as usize)
        } else {
            (0.92, 9)
        };
        let size = half * TABLE_STEPS + 2;
        let pi = std::f64::consts::PI;
        let table = (0..size)
            .map(|i| {
                let x = i as f64 / TABLE_STEPS as f64;
                let sinc = if x != 0.0 {
                    let a = cutoff * x * pi;
                    a.sin() / a * cutoff
                } else {
                    cutoff
                };
                let window = if x < half as f64 {
                    let t = x / half as f64;
                    (pi * t).cos() * 0.5 + 0.42 + (2.0 * pi * t).cos() * 0.08
                } else {
                    0.0
                };
                (window * sinc) as f32
            })
            .collect();
        let step = in_rate / out_rate;
        let mut made = Self { step, half, table, pending: Vec::new(), base: 0, pos: 0.0, carry: None, whole: Vec::new() };
        if step.fract() == 0.0 {
            let half = half as i64;
            made.whole = (-half..=half).map(|j| made.weight(0.0, j).unwrap_or(0.0)).collect();
        }
        made
    }

    /// The same resampler, working every weight out afresh.
    #[cfg(test)]
    pub(super) fn the_long_way(mut self) -> Self {
        self.whole.clear();
        self
    }

    /// The kernel's weight for input `j` in an output at `pos`.
    #[inline]
    fn weight(&self, pos: f64, j: i64) -> Option<f32> {
        let d = (pos - j as f64).abs() * TABLE_STEPS as f64;
        let idx = d as usize;
        (idx + 1 < self.table.len())
            .then(|| self.table[idx] + (self.table[idx + 1] - self.table[idx]) * (d - idx as f64) as f32)
    }

    /// Feeds interleaved stereo samples and appends the mono 11025 Hz
    /// output that is ready to `out`. The last few milliseconds are held
    /// back until more input (or [`Downsampler::flush`]) arrives.
    pub fn push(&mut self, interleaved_stereo: &[f32], out: &mut Vec<f32>) {
        if self.table.is_empty() {
            return;
        }
        let clean = |v: f32| if v.is_finite() { v } else { 0.0 };
        let mut input = interleaved_stereo;
        if let Some(left) = self.carry.take() {
            match input.split_first() {
                Some((&right, rest)) => {
                    self.pending.push((left + clean(right)) / 2.0);
                    input = rest;
                }
                None => {
                    self.carry = Some(left);
                    return;
                }
            }
        }
        let frames = input.chunks_exact(2);
        if let [left] = frames.remainder() {
            self.carry = Some(clean(*left));
        }
        self.pending.extend(frames.map(|f| (clean(f[0]) + clean(f[1])) / 2.0));
        self.produce(out, false);
    }

    /// Call once at the end of the stream to get the remaining output.
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        if self.table.is_empty() {
            return;
        }
        self.carry = None;
        self.produce(out, true);
    }

    fn produce(&mut self, out: &mut Vec<f32>, flush: bool) {
        let end = self.base + self.pending.len() as i64;
        let half = self.half as f64;
        loop {
            // Outside a flush an output waits for its full right-hand side.
            let needed = if flush { self.pos } else { self.pos + half };
            if end as f64 <= needed {
                break;
            }
            let lo = ((self.pos - half).ceil() as i64).max(self.base);
            let hi = ((self.pos + half).floor() as i64).min(end - 1);
            let mut acc = 0.0f32;
            if !self.whole.is_empty() && lo <= hi {
                // The weights are the same for every output: no need to
                // work them out again. Added up in the same order, so the
                // result is the same to the last bit.
                let first = self.pos as i64 - self.half as i64;
                let inputs = &self.pending[(lo - self.base) as usize..=(hi - self.base) as usize];
                let weights = &self.whole[(lo - first) as usize..=(hi - first) as usize];
                for (x, k) in inputs.iter().zip(weights) {
                    acc += x * k;
                }
            } else {
                for j in lo..=hi {
                    if let Some(k) = self.weight(self.pos, j) {
                        acc += self.pending[(j - self.base) as usize] * k;
                    }
                }
            }
            out.push(acc);
            self.pos += self.step;
        }
        // Drop input no later output can reach.
        let target = (self.pos - half).floor() as i64;
        if self.base < target {
            let drop = ((target - self.base) as usize).min(self.pending.len());
            self.pending.drain(..drop);
            self.base += drop as i64;
        }
    }
}

/// One minute at the analysis rate.
const CAPACITY: usize = 661_500;

/// Collects a track's mono 11025 Hz audio, keeping only its first and
/// last minute, and analyses them when the track is complete.
pub struct EdgeCollector {
    head: Vec<f32>,
    /// The latest samples, written round-robin.
    ring: Vec<f32>,
    total: u64,
}

impl Default for EdgeCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl EdgeCollector {
    pub fn new() -> Self {
        Self { head: Vec::new(), ring: Vec::new(), total: 0 }
    }

    /// Number of samples pushed so far.
    pub fn total_samples(&self) -> u64 {
        self.total
    }

    /// Feeds the next samples of the track. The whole track must be pushed,
    /// in order.
    pub fn push(&mut self, samples: &[f32]) {
        let room = CAPACITY - self.head.len();
        self.head.extend_from_slice(&samples[..samples.len().min(room)]);
        // Only the last minute of a long block can survive in the ring.
        let skip = samples.len().saturating_sub(CAPACITY);
        self.total += skip as u64;
        if self.ring.is_empty() && !samples.is_empty() {
            self.ring = vec![0.0; CAPACITY];
        }
        for &s in &samples[skip..] {
            let at = (self.total % CAPACITY as u64) as usize;
            self.ring[at] = s;
            self.total += 1;
        }
    }

    /// Counts `samples` of the track as passed without their being
    /// pushed: for a track of which only the two ends are at hand. At
    /// least a minute has to be pushed after it.
    pub fn skip(&mut self, samples: u64) {
        self.total += samples;
    }

    /// The last `min(total, one minute)` samples in playing order.
    fn tail(&self) -> Vec<f32> {
        let n = self.total.min(CAPACITY as u64) as usize;
        let first = self.total - n as u64;
        (0..n).map(|i| self.ring[((first + i as u64) % CAPACITY as u64) as usize]).collect()
    }

    /// Analyses what was collected.
    pub fn finish(self) -> TrackEdges {
        self.finish_with(super::default_vocal_estimator())
    }

    /// Like [`EdgeCollector::finish`] with a chosen vocal estimator.
    pub fn finish_with(self, vocal: &dyn VocalEstimator) -> TrackEdges {
        if self.total == 0 {
            return TrackEdges::default();
        }
        let tail = self.tail();
        analyze_edges_with(&self.head, &tail, self.total, vocal)
    }

    #[cfg(test)]
    pub(crate) fn parts(&self) -> (&[f32], Vec<f32>) {
        (&self.head, self.tail())
    }
}
