//! Streaming time stretcher: a two-band phase vocoder with a fixed analysis
//! hop and a variable synthesis hop, phase locking around spectral peaks,
//! phase resets on transients, and a one-way switch to plain passthrough
//! once the rate has settled at exactly 1.

use std::f64::consts::PI as PI64;
use std::sync::Arc;

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};

use super::simd;
use crate::CHANNELS;

/// The number type the two vocoders work in. Double precision follows the
/// reference player's output most closely; the `fast-stretch` feature
/// switches to single precision, which is quicker and differs only far
/// below audibility.
#[cfg(not(feature = "fast-stretch"))]
pub(super) type Real = f64;
#[cfg(feature = "fast-stretch")]
pub(super) type Real = f32;
pub(super) type Cx = Complex<Real>;
const PI: Real = PI64 as Real;

/// Input frames between analysis frames.
const HOP: i64 = 256;
/// Frame length of the vocoder for the band below the split.
const LOW_FFT: usize = 4096;
/// Frame length of the vocoder for the band above the split.
const HIGH_FFT: usize = 2048;
/// Input frames a frame needs beyond its centre.
const LOOKAHEAD: i64 = 2048;
/// Output this far behind the newest frame's centre can no longer change.
const SETTLED_BEHIND: i64 = 1984;
/// Past this distance from the first all-identity frame the vocoder output
/// equals the input.
const IDENTITY_FROM: i64 = 1792;
/// All-identity frames in a row needed before switching to passthrough.
const IDENTITY_FRAMES: u32 = 18;
/// Frequency of the band split, in Hz.
const SPLIT_HZ: f64 = 500.0;
/// Bins below this frequency are never locked to a peak.
const LOCK_FROM_HZ: f64 = 600.0;
/// Where the identity region starts when the rate first reaches 1.
const LOCK_START_HZ: f64 = 16000.0;
const MIN_RATE: f64 = 0.5;
const MAX_RATE: f64 = 2.0;
/// Frames a high / low transient holds the stretch off for.
/// The lower vocoder ignores its bins from this frequency up.
const LOW_BAND_LIVE_HZ: f64 = 2000.0;
const HIGH_HOLD_FRAMES: u32 = 4;
const LOW_HOLD_FRAMES: u32 = 16;
/// Dead data is dropped from the buffers once this many frames have built up.
const TRIM_SLACK: i64 = 16384;
/// Raw input kept behind the analysis position so that passthrough can
/// start reading it. The switch needs 2560 frames; the rest is margin.
const RAW_KEEP_BEHIND: i64 = LOOKAHEAD + 8192;
/// Frames the buffers are sized for up front. Pushing at most a few
/// thousand frames between pulls never grows them.
const RESERVE_FRAMES: usize = 65536;

/// A growable run of samples addressed by absolute position.
struct SlideBuf<T> {
    data: Vec<T>,
    /// Absolute index of `data[0]`, in elements.
    base: i64,
}

impl<T: Copy + Default> SlideBuf<T> {
    fn new(capacity: usize) -> Self {
        Self { data: Vec::with_capacity(capacity), base: 0 }
    }

    fn clear(&mut self) {
        self.data.clear();
        self.base = 0;
    }

    fn end(&self) -> i64 {
        self.base + self.data.len() as i64
    }

    /// The element at `at`, or the default outside the stored range.
    #[inline]
    fn get(&self, at: i64) -> T {
        let i = at - self.base;
        if i >= 0 && (i as usize) < self.data.len() {
            self.data[i as usize]
        } else {
            T::default()
        }
    }

    /// Makes positions up to (not including) `end` addressable.
    fn extend_to(&mut self, end: i64) {
        let len = (end - self.base).max(0) as usize;
        if len > self.data.len() {
            self.data.resize(len, T::default());
        }
    }

    /// Drops elements before `keep_from` once enough of them have built up.
    fn trim(&mut self, keep_from: i64, slack: i64) {
        let dead = keep_from - self.base;
        if dead > slack {
            let n = (dead as usize).min(self.data.len());
            self.data.drain(..n);
            self.base = keep_from;
        }
    }
}

/// Direct form I biquad state.
#[derive(Clone, Copy, Default)]
struct Lp {
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

/// What the frame scheduler tells the two vocoders about one frame.
#[derive(Clone, Copy)]
struct FrameFlags {
    first: bool,
    any_hold: bool,
    low_hold: bool,
    /// Bins at or above this frequency take their input phase; zero when
    /// the frame is not an identity candidate.
    lock_hz: f64,
}

/// One of the two vocoders.
struct Vocoder {
    n: usize,
    bins: usize,
    /// Bins that are worked on. The lower vocoder's input has been through
    /// an eighth-order low-pass at 500 Hz, so everything from
    /// [`LOW_BAND_LIVE_HZ`] up is at least 96 dB down and is left out.
    live: usize,
    is_low: bool,
    window: Vec<Real>,
    fwd: Arc<dyn RealToComplex<Real>>,
    inv: Arc<dyn ComplexToReal<Real>>,
    time: Vec<Real>,
    /// One frame of input in its natural order.
    frame: Vec<Real>,
    work: Vec<Cx>,
    fwd_scratch: Vec<Cx>,
    inv_scratch: Vec<Cx>,
    /// This frame's input spectrum, per channel.
    spec: [Vec<Cx>; CHANNELS],
    mag: [Vec<Real>; CHANNELS],
    /// The previous frame's input and output spectra.
    prev_in: [Vec<Cx>; CHANNELS],
    prev_out: [Vec<Cx>; CHANNELS],
    /// Rotation applied to each bin (output phase minus input phase).
    rot: [Vec<Cx>; CHANNELS],
    peaks: Vec<u32>,
    /// Bins whose rotation is worked out from their own phase advance.
    todo: Vec<u32>,
    batch: simd::Advance,
    /// `turns[m]` is `m / n` of a turn as a unit vector.
    turns: Vec<Cx>,
    acc: [SlideBuf<Real>; CHANNELS],
    wsum: SlideBuf<Real>,
    bin_hz: f64,
    j_lock_from: usize,
    j150: usize,
    j1000: usize,
}

impl Vocoder {
    fn new(n: usize, is_low: bool, sr: f64, planner: &mut RealFftPlanner<Real>) -> Self {
        let bins = n / 2 + 1;
        let fwd = planner.plan_fft_forward(n);
        let inv = planner.plan_fft_inverse(n);
        let zero = Cx::new(0.0, 0.0);
        let spec_vec = || vec![zero; bins];
        let bin_hz = sr / n as f64;
        let bin_of = |hz: f64| ((hz / bin_hz).round() as usize).min(bins);
        Self {
            n,
            bins,
            live: if is_low { (bin_of(LOW_BAND_LIVE_HZ) + 1).min(bins) } else { bins },
            is_low,
            window: (0..n).map(|j| (0.5 - 0.5 * (2.0 * PI64 * j as f64 / n as f64).cos()) as Real).collect(),
            fwd_scratch: fwd.make_scratch_vec(),
            inv_scratch: inv.make_scratch_vec(),
            fwd,
            inv,
            time: vec![0.0; n],
            frame: vec![0.0; n],
            work: spec_vec(),
            spec: [spec_vec(), spec_vec()],
            mag: [vec![0.0; bins], vec![0.0; bins]],
            prev_in: [spec_vec(), spec_vec()],
            prev_out: [spec_vec(), spec_vec()],
            rot: [spec_vec(), spec_vec()],
            peaks: Vec::with_capacity(bins),
            todo: Vec::with_capacity(bins),
            batch: simd::Advance::new(bins),
            turns: (0..n)
                .map(|m| {
                    let (sin, cos) = (2.0 * PI64 * m as f64 / n as f64).sin_cos();
                    Cx::new(cos as Real, sin as Real)
                })
                .collect(),
            acc: [SlideBuf::new(RESERVE_FRAMES), SlideBuf::new(RESERVE_FRAMES)],
            wsum: SlideBuf::new(RESERVE_FRAMES),
            bin_hz,
            j_lock_from: bin_of(LOCK_FROM_HZ),
            j150: bin_of(150.0),
            j1000: bin_of(1000.0),
        }
    }

    fn clear(&mut self) {
        let zero = Cx::new(0.0, 0.0);
        for c in 0..CHANNELS {
            self.prev_in[c].fill(zero);
            self.prev_out[c].fill(zero);
            self.acc[c].clear();
        }
        self.wsum.clear();
    }

    /// Nearest bin to `hz`.
    fn bin_of(&self, hz: f64) -> usize {
        ((hz / self.bin_hz).round() as usize).min(self.bins)
    }

    /// Transforms the frame centred on `pos`. `fill(c, start, buf)` writes
    /// this band's input for channel `c` from absolute frame `start` into
    /// `buf` (zero outside the buffered range).
    fn analyse(&mut self, pos: i64, mut fill: impl FnMut(usize, i64, &mut [Real])) {
        let n = self.n;
        let half = n / 2;
        for c in 0..CHANNELS {
            fill(c, pos - half as i64, &mut self.frame);
            // The frame centre goes to index 0.
            let (front, back) = self.time.split_at_mut(half);
            let (x_a, x_b) = self.frame.split_at(half);
            let (w_a, w_b) = self.window.split_at(half);
            simd::multiply(back, x_a, w_a);
            simd::multiply(front, x_b, w_b);
            let _ = self.fwd.process_with_scratch(
                &mut self.time,
                &mut self.spec[c],
                &mut self.fwd_scratch,
            );
            simd::magnitudes(&mut self.mag[c][..self.live], &self.spec[c][..self.live]);
        }
    }

    /// Works out each bin's rotation for channel `c` from the phase advance
    /// since the previous frame, locking bins around each peak to it. `hop`
    /// is the synthesis hop in frames.
    fn propagate(&mut self, c: usize, hop: i64) {
        let bins = self.live;
        let last = self.bins - 1;
        let n = self.n;
        let lock_from = self.j_lock_from;

        self.peaks.clear();
        {
            let first = lock_from.max(2);
            if first + 2 < bins {
                let mag = &self.mag[c][first - 2..bins];
                for (k, w) in mag.windows(5).enumerate() {
                    if w[2] > w[1] && w[2] >= w[3] && w[2] > w[0] && w[2] >= w[4] {
                        self.peaks.push((first + k) as u32);
                    }
                }
            }
        }

        let spec = &self.spec[c];
        let prev_in = &self.prev_in[c];
        let prev_out = &self.prev_out[c];
        let rot = &mut self.rot[c];
        let ratio = hop as Real / HOP as Real;

        // A bin's output phase is its previous output phase plus its
        // measured phase advance scaled by the hop ratio. That is worked on
        // unit vectors, many bins at a time: the bins that need it are
        // gathered, then spread out again. Without peaks that is every bin;
        // with them, the bins below the lock frequency and the peaks.
        let free = if self.peaks.is_empty() { bins } else { lock_from.min(bins) };
        self.todo.clear();
        self.todo.extend((1..free).filter(|&j| j != last).map(|j| j as u32));
        self.todo.extend_from_slice(&self.peaks);
        self.batch.clear();
        for &j in &self.todo {
            let j = j as usize;
            // A whole number of frames at the bin's centre frequency is a
            // whole number of steps round the table.
            let centre = self.turns[(j * HOP as usize) % n];
            let carry = self.turns[(j * hop as usize) % n];
            self.batch.push(spec[j], prev_in[j], prev_out[j], centre, carry);
        }
        simd::advance(&mut self.batch, ratio);
        for (k, &j) in self.todo.iter().enumerate() {
            rot[j as usize] = Cx::new(self.batch.rot[0][k], self.batch.rot[1][k]);
        }

        // The lowest and highest bins are real, so their phase is 0 or pi
        // and a sign change is half a turn either way round. Plexamp keeps
        // its phases in single precision, where pi is rounded up, which
        // settles the direction: a change to negative turns backwards and
        // the change back turns forwards, so the two cancel instead of
        // adding up to a full turn.
        let unit = |z: Cx| -> Cx {
            let m = z.norm_sqr();
            if m > 0.0 {
                z / m.sqrt()
            } else {
                Cx::new(1.0, 0.0)
            }
        };
        let edge = |j: usize| -> Cx {
            const PI_SINGLE: Real = std::f32::consts::PI as Real;
            let delta = match (prev_in[j].re < 0.0, spec[j].re < 0.0) {
                (false, true) => PI_SINGLE - 2.0 * PI,
                (true, false) => 2.0 * PI - PI_SINGLE,
                _ => 0.0,
            };
            let (sin, cos) = (delta * ratio).sin_cos();
            unit(prev_out[j]) * unit(spec[j]).conj() * Cx::new(cos, sin) * self.turns[(j * hop as usize) % n]
        };
        rot[0] = edge(0);
        if free > last {
            rot[last] = edge(last);
        }
        if self.peaks.is_empty() {
            return;
        }

        // Every other bin from the lock frequency up follows its nearest
        // peak; the upper one only when it is strictly closer.
        let mut pi = 0usize;
        for j in lock_from..bins {
            while pi + 1 < self.peaks.len() {
                let below = self.peaks[pi] as i64;
                let above = self.peaks[pi + 1] as i64;
                if (above - j as i64).abs() < (j as i64 - below).abs() {
                    pi += 1;
                } else {
                    break;
                }
            }
            let q = self.peaks[pi] as usize;
            if q != j {
                rot[j] = rot[q];
            }
        }
    }

    /// Builds the output frame and overlap-adds it centred on `out_pos`.
    fn synthesise(&mut self, flags: FrameFlags, hop: i64, out_pos: i64) {
        let bins = self.bins;
        let one = Cx::new(1.0, 0.0);
        let reset_all = flags.first || flags.low_hold;
        if !reset_all {
            let lock_bin = if flags.lock_hz > 0.0 { self.bin_of(flags.lock_hz) } else { bins };
            // During a hold the upper vocoder keeps only 150 Hz to 1 kHz.
            let hold = !self.is_low && flags.any_hold;
            for c in 0..CHANNELS {
                self.propagate(c, hop);
                let rot = &mut self.rot[c][..self.live];
                let from = lock_bin.min(self.live);
                rot[from..].fill(one);
                if hold {
                    let below = self.j150.min(from);
                    rot[..below].fill(one);
                    let above = (self.j1000 + 1).min(from);
                    rot[above..from].fill(one);
                }
            }
        }

        // All channels take the same rotation per bin (the magnitude-weighted
        // mean), which keeps the phase between channels intact.
        if reset_all {
            for c in 0..CHANNELS {
                self.prev_out[c][..self.live].copy_from_slice(&self.spec[c][..self.live]);
            }
        } else {
            let live = self.live;
            let [out_l, out_r] = &mut self.prev_out;
            simd::coherence(
                [&mut out_l[..live], &mut out_r[..live]],
                [&self.spec[0][..live], &self.spec[1][..live]],
                [&self.rot[0][..live], &self.rot[1][..live]],
                [&self.mag[0][..live], &self.mag[1][..live]],
            );
        }

        let n = self.n;
        let half = n / 2;
        let start = out_pos - half as i64;
        let scale = 1.0 / n as Real;
        for c in 0..CHANNELS {
            self.work.copy_from_slice(&self.prev_out[c]);
            self.work[0].im = 0.0;
            self.work[bins - 1].im = 0.0;
            let _ = self.inv.process_with_scratch(&mut self.work, &mut self.time, &mut self.inv_scratch);
            let acc = &mut self.acc[c];
            acc.extend_to(start + n as i64);
            // Frame samples before the start of the buffer are dropped.
            let skip = (acc.base - start).clamp(0, n as i64) as usize;
            let dst = &mut acc.data[(start - acc.base).max(0) as usize..][..n - skip];
            // The frame centre is at index 0 of `time`, so its first half
            // comes from the back.
            let (back, front) = self.time.split_at(half);
            let window = &self.window[skip..];
            let cut = half.saturating_sub(skip);
            let (dst_a, dst_b) = dst.split_at_mut(cut);
            let (win_a, win_b) = window.split_at(cut);
            simd::overlap_add(dst_a, &front[half - cut..], win_a, scale);
            let from = skip.saturating_sub(half);
            simd::overlap_add(dst_b, &back[from..], win_b, scale);
            std::mem::swap(&mut self.spec[c], &mut self.prev_in[c]);
        }
        self.wsum.extend_to(start + n as i64);
        let skip = (self.wsum.base - start).clamp(0, n as i64) as usize;
        let dst = &mut self.wsum.data[(start - self.wsum.base).max(0) as usize..][..n - skip];
        simd::add_squares(dst, &self.window[skip..]);
    }

    /// This band's output for channel `c` at absolute output frame `i`.
    #[inline]
    fn output(&self, c: usize, i: i64) -> Real {
        let w = self.wsum.get(i);
        if w < 0.001 {
            0.0
        } else {
            self.acc[c].get(i) / w
        }
    }

    fn trim(&mut self, keep_from: i64) {
        for acc in &mut self.acc {
            acc.trim(keep_from, TRIM_SLACK);
        }
        self.wsum.trim(keep_from, TRIM_SLACK);
    }
}

/// Changes the tempo of interleaved stereo audio without changing its pitch.
///
/// A rate above 1 plays faster. Output frame 0 lines up with input frame 0;
/// the stretcher needs to have been given about [`latency_frames`] of input
/// beyond what it can return.
///
/// The frame sizes (4096 and 2048 samples, hop 256) are fixed in samples
/// whatever the sample rate; everything given in Hz or seconds follows the
/// sample rate.
///
/// [`latency_frames`]: TimeStretcher::latency_frames
pub struct TimeStretcher {
    sr: f64,
    rate: f64,
    /// Interleaved input as given.
    raw: SlideBuf<f32>,
    /// The band below the split, per channel.
    low_in: [SlideBuf<f64>; CHANNELS],
    split_coefs: [f64; 5],
    split: [[Lp; 4]; CHANNELS],
    total_in: i64,
    low: Vocoder,
    high: Vocoder,

    /// Index of the next analysis frame.
    frame: i64,
    out_pos: i64,
    ideal: f64,
    finished: bool,
    ended: bool,
    /// Output position matching the end of the input, once known.
    end_out: Option<i64>,
    prev_frame_out: i64,

    // Transient detectors.
    min_gap: u32,
    since_high: u32,
    since_low: u32,
    high_hold: u32,
    low_hold: u32,
    rise_bins: usize,
    sub_bins: usize,
    spectrum_sum: Vec<f64>,
    prev_sum: Vec<f64>,
    has_prev: bool,
    prev_rising: f64,
    prev_sub_energy: f64,

    // Convergence to passthrough.
    lock_hz: f64,
    identity_run: u32,
    identity_start: i64,
    passthrough: bool,
    shift: i64,
    switch_pos: i64,

    pulled: i64,
}

impl TimeStretcher {
    pub fn new(rate: u32) -> Self {
        let sr = rate.max(1) as f64;
        let mut planner = RealFftPlanner::<Real>::new();
        let low = Vocoder::new(LOW_FFT, true, sr, &mut planner);
        let high = Vocoder::new(HIGH_FFT, false, sr, &mut planner);
        let rise_bins = ((16000.0 / high.bin_hz).round() as usize).min(HIGH_FFT / 2);
        let sub_bins = ((200.0 / low.bin_hz).round() as usize).min(LOW_FFT / 2);
        let min_gap = (0.05 * sr / HOP as f64).ceil() as u32;

        // Second-order Butterworth low-pass, used four times in a row.
        let w0 = 2.0 * PI64 * SPLIT_HZ / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        let split_coefs = [
            (1.0 - cos) / 2.0 / a0,
            (1.0 - cos) / a0,
            (1.0 - cos) / 2.0 / a0,
            -2.0 * cos / a0,
            (1.0 - alpha) / a0,
        ];

        Self {
            sr,
            rate: 1.0,
            raw: SlideBuf::new(RESERVE_FRAMES * CHANNELS),
            low_in: [SlideBuf::new(RESERVE_FRAMES), SlideBuf::new(RESERVE_FRAMES)],
            split_coefs,
            split: [[Lp::default(); 4]; CHANNELS],
            total_in: 0,
            low,
            high,
            frame: 0,
            out_pos: 0,
            ideal: 0.0,
            finished: false,
            ended: false,
            end_out: None,
            prev_frame_out: 0,
            min_gap,
            since_high: min_gap,
            since_low: min_gap,
            high_hold: 0,
            low_hold: 0,
            rise_bins,
            sub_bins,
            spectrum_sum: vec![0.0; HIGH_FFT / 2 + 1],
            prev_sum: vec![0.0; HIGH_FFT / 2 + 1],
            has_prev: false,
            prev_rising: 0.0,
            prev_sub_energy: 0.0,
            lock_hz: LOCK_START_HZ,
            identity_run: 0,
            identity_start: 0,
            passthrough: false,
            shift: 0,
            switch_pos: 0,
            pulled: 0,
        }
    }

    /// Returns to the state of a new stretcher, keeping its buffers.
    pub fn reset(&mut self) {
        self.rate = 1.0;
        self.raw.clear();
        for b in &mut self.low_in {
            b.clear();
        }
        self.split = [[Lp::default(); 4]; CHANNELS];
        self.total_in = 0;
        self.low.clear();
        self.high.clear();
        self.frame = 0;
        self.out_pos = 0;
        self.ideal = 0.0;
        self.finished = false;
        self.ended = false;
        self.end_out = None;
        self.prev_frame_out = 0;
        self.since_high = self.min_gap;
        self.since_low = self.min_gap;
        self.high_hold = 0;
        self.low_hold = 0;
        self.prev_sum.fill(0.0);
        self.has_prev = false;
        self.prev_rising = 0.0;
        self.prev_sub_energy = 0.0;
        self.lock_hz = LOCK_START_HZ;
        self.identity_run = 0;
        self.identity_start = 0;
        self.passthrough = false;
        self.shift = 0;
        self.switch_pos = 0;
        self.pulled = 0;
    }

    /// Sets the rate used by [`push`](Self::push) and
    /// [`finish`](Self::finish). It is read once per analysis frame (every
    /// 256 input frames) and clamped to 0.5..2.
    pub fn set_rate(&mut self, rate: f64) {
        self.rate = rate;
    }

    /// Input frames that must be buffered ahead of the output.
    pub fn latency_frames(&self) -> usize {
        (LOOKAHEAD + SETTLED_BEHIND) as usize
    }

    /// True once the stretcher has switched to copying its input. It never
    /// goes back.
    pub fn is_passthrough(&self) -> bool {
        self.passthrough
    }

    /// Output frames ahead of the input (negative when behind) since the
    /// switch to passthrough; zero before it.
    pub fn shift_frames(&self) -> i64 {
        self.shift
    }

    /// True when the input has been finished and nothing is left to pull.
    pub fn is_drained(&self) -> bool {
        (self.ended || (self.passthrough && self.finished)) && self.available() == 0
    }

    /// Appends interleaved stereo input, stretching at the rate last set.
    pub fn push(&mut self, input: &[f32]) {
        let rate = self.rate;
        self.push_with(input, &mut |_| rate);
    }

    /// Appends input, asking `rate_at` for the rate of each analysis frame.
    /// Its argument is the output time of that frame in seconds, counted
    /// from this stretcher's first output frame.
    pub fn push_with(&mut self, input: &[f32], rate_at: &mut dyn FnMut(f64) -> f64) {
        if self.finished {
            return;
        }
        let frames = input.len() / CHANNELS;
        let input = &input[..frames * CHANNELS];
        self.raw.data.extend_from_slice(input);
        if !self.passthrough {
            let [b0, b1, b2, a1, a2] = self.split_coefs;
            for (c, band) in self.low_in.iter_mut().enumerate() {
                let stages = &mut self.split[c];
                for f in 0..frames {
                    let mut x = input[f * CHANNELS + c] as f64;
                    for s in stages.iter_mut() {
                        let y = b0 * x + b1 * s.x1 + b2 * s.x2 - a1 * s.y1 - a2 * s.y2;
                        s.x2 = s.x1;
                        s.x1 = x;
                        s.y2 = s.y1;
                        s.y1 = y;
                        x = y;
                    }
                    band.data.push(x);
                }
            }
        }
        self.total_in += frames as i64;
        self.run_frames(rate_at);
    }

    /// Marks the end of the input so that the remaining output can be
    /// pulled.
    pub fn finish(&mut self) {
        let rate = self.rate;
        self.finish_with(&mut |_| rate);
    }

    /// As [`finish`](Self::finish), with a rate function as in
    /// [`push_with`](Self::push_with).
    pub fn finish_with(&mut self, rate_at: &mut dyn FnMut(f64) -> f64) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.run_frames(rate_at);
    }

    /// Development aid: magnitude, input phase and output phase per bin of
    /// the last frame, left channel, of the lower or upper vocoder.
    #[doc(hidden)]
    pub fn debug_bins(&self, upper: bool) -> (i64, Vec<[f64; 3]>) {
        let v = if upper { &self.high } else { &self.low };
        let rows = (0..v.bins)
            .map(|j| [v.mag[0][j] as f64, v.prev_in[0][j].arg() as f64, v.prev_out[0][j].arg() as f64])
            .collect();
        (self.frame, rows)
    }

    /// Output frames that can be pulled now.
    pub fn available(&self) -> usize {
        (self.readable_until() - self.pulled).max(0) as usize
    }

    fn readable_until(&self) -> i64 {
        if self.passthrough {
            (self.shift + self.total_in).max(self.switch_pos)
        } else if self.ended {
            // Assumption: stop where the end of the input lands instead of
            // also returning the faded tail of the zero padding after it.
            let tail = self.out_pos + LOOKAHEAD;
            self.end_out.map_or(tail, |e| e.min(tail))
        } else if self.frame == 0 {
            0
        } else {
            let mut limit = self.out_pos - SETTLED_BEHIND;
            if self.identity_run > 0 {
                limit = limit.min(self.identity_start + IDENTITY_FROM);
            }
            limit
        }
    }

    /// Copies up to `out.len() / 2` frames of output and returns how many.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        let n = (out.len() / CHANNELS).min(self.available());
        for (k, frame) in out.chunks_exact_mut(CHANNELS).take(n).enumerate() {
            let i = self.pulled + k as i64;
            if self.passthrough && i >= self.switch_pos {
                let at = (i - self.shift) * CHANNELS as i64;
                for (c, s) in frame.iter_mut().enumerate() {
                    *s = self.raw.get(at + c as i64);
                }
            } else {
                for (c, s) in frame.iter_mut().enumerate() {
                    *s = (self.low.output(c, i) + self.high.output(c, i)) as f32;
                }
            }
        }
        self.pulled += n as i64;
        self.low.trim(self.pulled);
        self.high.trim(self.pulled);
        self.trim_input();
        n
    }

    fn trim_input(&mut self) {
        let pos = self.frame * HOP;
        let raw_keep = if self.passthrough {
            self.pulled.max(self.switch_pos) - self.shift
        } else {
            pos - RAW_KEEP_BEHIND
        };
        self.raw.trim(raw_keep.max(0) * CHANNELS as i64, TRIM_SLACK * CHANNELS as i64);
        let low_keep = if self.passthrough { self.total_in } else { pos - LOOKAHEAD };
        for b in &mut self.low_in {
            b.trim(low_keep.max(0), TRIM_SLACK);
        }
    }

    /// Processes every analysis frame the buffered input allows.
    fn run_frames(&mut self, rate_at: &mut dyn FnMut(f64) -> f64) {
        while !self.passthrough && !self.ended {
            let pos = self.frame * HOP;
            if self.finished {
                if pos - LOOKAHEAD > self.total_in {
                    self.ended = true;
                    if self.end_out.is_none() {
                        self.end_out = Some(0);
                    }
                    break;
                }
            } else if self.total_in < pos + LOOKAHEAD {
                break;
            }
            self.process_frame(pos, rate_at);
        }
        self.trim_input();
    }

    fn process_frame(&mut self, pos: i64, rate_at: &mut dyn FnMut(f64) -> f64) {
        let first = self.frame == 0;

        // Analysis. The upper band is the input minus the lower band, so the
        // two always add up to the input.
        {
            let low_in = &self.low_in;
            let raw = &self.raw;
            // The stretch of `buf` (which starts at frame `start`) that the
            // lower band's buffer covers, and where that begins in it.
            let covered = |c: usize, start: i64, len: usize| {
                let from = start.max(low_in[c].base);
                let to = (start + len as i64).min(low_in[c].end());
                if to <= from {
                    // Wholly outside: all zeros.
                    return (len, len, 0);
                }
                ((from - start) as usize, (to - start) as usize, (from - low_in[c].base) as usize)
            };
            self.low.analyse(pos, |c, start, buf| {
                let (a, b, at) = covered(c, start, buf.len());
                buf[..a].fill(0.0);
                buf[b..].fill(0.0);
                for (x, l) in buf[a..b].iter_mut().zip(&low_in[c].data[at..at + (b - a)]) {
                    *x = *l as Real;
                }
            });
            self.high.analyse(pos, |c, start, buf| {
                let (a, b, at) = covered(c, start, buf.len());
                buf[..a].fill(0.0);
                buf[b..].fill(0.0);
                let low = &low_in[c].data[at..at + (b - a)];
                for (k, (x, l)) in buf[a..b].iter_mut().zip(low).enumerate() {
                    let i = start + (a + k) as i64;
                    *x = (raw.get(i * CHANNELS as i64 + c as i64) as f64 - l) as Real;
                }
            });
        }

        let (high_onset, low_onset) = self.detect(first);

        // Synthesis hop.
        let mut hop = 0i64;
        let mut candidate = false;
        if first {
            self.out_pos = 0;
            self.ideal = 0.0;
        } else {
            let r = rate_at(self.out_pos as f64 / self.sr);
            let r = if r.is_nan() { 1.0 } else { r.clamp(MIN_RATE, MAX_RATE) };
            let nominal = HOP as f64 / r;
            self.ideal += nominal;
            let n = nominal.round() as i64;
            let stretch = nominal - HOP as f64;
            let (target, max) = if low_onset {
                ((self.ideal + 8.0 * stretch).round() as i64 - self.out_pos, 3 * n)
            } else if high_onset {
                ((self.ideal + 4.0 * stretch).round() as i64 - self.out_pos, 3 * n)
            } else if self.high_hold > 0 || self.low_hold > 0 {
                (HOP, 2 * n)
            } else {
                (self.ideal.round() as i64 - self.out_pos, 2 * n)
            };
            hop = target.clamp(n / 2, max);
            self.prev_frame_out = self.out_pos;
            self.out_pos += hop;
            candidate = r == 1.0 && hop == HOP;
        }

        // Where the end of the input lands in the output.
        if self.finished && self.end_out.is_none() && pos >= self.total_in {
            self.end_out = Some(if first {
                0
            } else {
                let into = (self.total_in - (pos - HOP)) as f64 / HOP as f64;
                self.prev_frame_out + (into * hop as f64).round() as i64
            });
        }

        let frame_lock_hz = if candidate {
            self.lock_hz *= 0.9;
            self.lock_hz.floor().max(1.0)
        } else {
            self.lock_hz = LOCK_START_HZ;
            0.0
        };
        let flags = FrameFlags {
            first,
            any_hold: self.high_hold > 0 || self.low_hold > 0,
            low_hold: self.low_hold > 0,
            lock_hz: frame_lock_hz,
        };

        let all_identity = candidate
            && !flags.any_hold
            && self.low.bin_of(frame_lock_hz) == 0
            && self.high.bin_of(frame_lock_hz) == 0;
        if all_identity {
            if self.identity_run == 0 {
                self.identity_start = self.out_pos;
            }
            self.identity_run += 1;
        } else {
            self.identity_run = 0;
        }

        self.low.synthesise(flags, hop, self.out_pos);
        self.high.synthesise(flags, hop, self.out_pos);

        self.high_hold = self.high_hold.saturating_sub(1);
        self.low_hold = self.low_hold.saturating_sub(1);
        self.frame += 1;

        if self.identity_run >= IDENTITY_FRAMES {
            self.passthrough = true;
            self.shift = self.out_pos - pos;
            self.switch_pos = (self.identity_start + IDENTITY_FROM).max(0);
        }
    }

    /// Runs both transient detectors on the frame just analysed and starts
    /// their holds. Returns `(high onset, low onset)`.
    ///
    /// Assumption: the first frame only primes the detectors' memory.
    fn detect(&mut self, first: bool) -> (bool, bool) {
        // Share of the active upper-band bins that rose by 3 dB or more.
        let k = self.rise_bins;
        let mut max = 0.0f64;
        for b in 1..=k {
            let s: f64 = (0..CHANNELS).map(|c| self.high.mag[c][b] as f64).sum();
            self.spectrum_sum[b] = s;
            max = max.max(s);
        }
        let thr = (0.001 * max).max(1e-6);
        let (mut active, mut rising) = (0u32, 0u32);
        for b in 1..=k {
            let s = self.spectrum_sum[b];
            if s > thr {
                active += 1;
                let p = self.prev_sum[b];
                if !self.has_prev || p <= 1e-6 || s >= 1.4125 * p {
                    rising += 1;
                }
            }
        }
        let rise = if active > 0 { rising as f64 / active as f64 } else { 0.0 };

        // Jump in the energy below 200 Hz.
        let m = self.sub_bins;
        let mut sub = 0.0f64;
        let mut total = 0.0f64;
        for c in 0..CHANNELS {
            for (b, v) in self.low.mag[c].iter().enumerate().skip(1) {
                let e = (*v as f64) * (*v as f64);
                if b <= m {
                    sub += e;
                }
                total += e;
            }
            total += 4.0 * self.high.mag[c].iter().skip(1).map(|v| (*v as f64) * (*v as f64)).sum::<f64>();
        }

        let mut high_onset = false;
        let mut low_onset = false;
        if !first {
            high_onset =
                self.since_high >= self.min_gap && rise > 0.35 && rise > 1.1 * self.prev_rising;
            low_onset = self.since_low >= self.min_gap
                && sub > 1.4 * self.prev_sub_energy
                && sub > m as f64 * 1e-12
                && sub > 1e-4 * total;
            if high_onset {
                self.high_hold = HIGH_HOLD_FRAMES;
                self.since_high = 0;
            } else {
                self.since_high = self.since_high.saturating_add(1);
            }
            if low_onset {
                self.low_hold = LOW_HOLD_FRAMES;
                self.since_low = 0;
            } else {
                self.since_low = self.since_low.saturating_add(1);
            }
        }
        std::mem::swap(&mut self.spectrum_sum, &mut self.prev_sum);
        self.has_prev = true;
        self.prev_rising = rise;
        self.prev_sub_energy = sub;
        (high_onset, low_onset)
    }
}
