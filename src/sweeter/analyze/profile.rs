//! Profile of one end of a track: level curves, onset strengths, the tempo
//! envelope, and the struck/kick curves.

use super::beat::{analyze_beats, BeatResult};
use super::fft::{lround, Fft, MelBank};
use super::vocal::VocalEstimator;
use crate::sweeter::types::{EdgeProfile, LEVEL_FLOOR_DB};

pub(crate) const FS: f64 = 11025.0;
/// Hop of the onset and tempo grids: 10 ms.
const HOP: usize = 110;
/// Hop of the level curves: 50 ms.
const CURVE_HOP: usize = 551;
const FLUX_FFT: usize = 1024;
const FLUX_BANDS: usize = 64;

/// Seconds per onset frame.
pub(crate) fn frame_period() -> f64 {
    (HOP as f32 / FS as f32) as f64
}

/// Second-order filter, direct form I.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Biquad {
    fn new(freq: f64, highpass: bool) -> Self {
        let w0 = 2.0 * std::f64::consts::PI * freq / FS;
        let (sin, cos) = w0.sin_cos();
        // Butterworth response (Q = 1/sqrt(2)).
        let alpha = sin / 1.414214;
        let a0 = 1.0 + alpha;
        let (b0, b1) = if highpass {
            (0.5 * (1.0 + cos) / a0, -(1.0 + cos) / a0)
        } else {
            (0.5 * (1.0 - cos) / a0, (1.0 - cos) / a0)
        };
        Self {
            b0,
            b1,
            b2: b0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn lowpass(freq: f64) -> Self {
        Self::new(freq, false)
    }

    fn highpass(freq: f64) -> Self {
        Self::new(freq, true)
    }

    #[inline]
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Level curve from a running sum of squares: one value per 50 ms, each
/// the mean square over a centred window of `window` seconds, in dB.
fn level_curve(prefix: &[f64], window: f32) -> Vec<f32> {
    let n = prefix.len() - 1;
    let half = (FS as f32 * window * 0.5).round() as usize;
    let mut out = Vec::with_capacity(n / CURVE_HOP + 1);
    let mut pos = 0;
    while pos < n {
        let hi = n.min(pos + half);
        let lo = pos.saturating_sub(half);
        let len = (hi - lo).max(1);
        let db = 10.0 * ((prefix[hi] - prefix[lo]) / len as f64 + 1e-12).log10();
        out.push(if db > LEVEL_FLOOR_DB as f64 { db as f32 } else { LEVEL_FLOOR_DB });
        pos += CURVE_HOP;
    }
    out
}

/// Tempo envelope: summed positive change of a 64-band log-mel spectrum
/// between frames 10 ms apart.
fn flux_envelope(x: &[f32]) -> Vec<f32> {
    let ns = x.len();
    let frames = ns / HOP + 1;
    let mut env = vec![0.0f32; frames];
    if ns < FLUX_FFT {
        return env;
    }
    let bank = MelBank::new(FLUX_BANDS, FLUX_FFT, FS);
    let window: Vec<f32> = (0..FLUX_FFT)
        .map(|n| {
            (0.5 - 0.5 * (2.0 * std::f64::consts::PI * n as f64 / FLUX_FFT as f64).cos()) as f32
        })
        .collect();
    let mut fft = Fft::new(FLUX_FFT);
    let mut mel = vec![0.0f32; frames * FLUX_BANDS];
    let mut peak = -1e300f64;
    let last = ns as isize - 1;
    for t in 0..frames {
        let centre = (t * HOP) as isize - (FLUX_FFT / 2) as isize;
        for (n, v) in fft.input().iter_mut().enumerate() {
            // Mirror at both ends without repeating the edge sample.
            let mut i = centre + n as isize;
            if i < 0 {
                i = -i;
            }
            if i > last {
                i = 2 * last - i;
            }
            *v = x[i.clamp(0, last) as usize] as f64 * window[n] as f64;
        }
        let power = fft.power();
        for j in 0..FLUX_BANDS {
            let db = 10.0 * bank.energy(j, power).max(1e-10).log10();
            peak = peak.max(db);
            mel[t * FLUX_BANDS + j] = db as f32;
        }
    }
    let floor = (peak - 80.0) as f32;
    // Frames are centred, so the change is reported half a window later.
    let lag = FLUX_FFT / (2 * HOP);
    for t in 1..frames {
        if t + lag >= frames {
            break;
        }
        let cur = &mel[t * FLUX_BANDS..(t + 1) * FLUX_BANDS];
        let prev = &mel[(t - 1) * FLUX_BANDS..t * FLUX_BANDS];
        let flux: f64 = cur
            .iter()
            .zip(prev)
            .map(|(c, p)| (c.max(floor) as f64 - p.max(floor) as f64).max(0.0))
            .sum();
        env[t + lag] = (flux / FLUX_BANDS as f64) as f32;
    }
    env
}

/// Samples per 5 ms step. Formed in single precision, which makes it exactly
/// 55.125; step edges that land on a half then round up.
pub(crate) fn struck_step() -> f64 {
    (FS as f32 * 0.005f32) as f64
}

/// Energy rise per 5 ms step of the signal after a fourth-order filter,
/// scaled so the largest rise is 1.
fn struck_flux(x: &[f32], mut first: Biquad, mut second: Biquad) -> Vec<f32> {
    let n = x.len();
    let seg = struck_step();
    let count = (n as f64 / seg).trunc() as usize;
    let mut levels = Vec::with_capacity(count);
    let mut pos = 0usize;
    for i in 0..count {
        let a = (lround(i as f64 * seg) as usize).min(n);
        let b = (lround((i + 1) as f64 * seg) as usize).min(n);
        // The filters run over every sample so their state carries across
        // steps.
        while pos < a {
            second.run(first.run(x[pos] as f64));
            pos += 1;
        }
        let mut sum = 0.0;
        while pos < b {
            let y = second.run(first.run(x[pos] as f64));
            sum += y * y;
            pos += 1;
        }
        let len = b.saturating_sub(a).max(1);
        levels.push((100.0 * (sum / len as f64).sqrt()).ln_1p() as f32);
    }
    let mut flux = vec![0.0f32; count];
    for i in 1..count {
        flux[i] = (levels[i] - levels[i - 1]).max(0.0);
    }
    let norm = flux.iter().cloned().fold(1e-6f32, f32::max);
    for v in flux.iter_mut() {
        *v /= norm;
    }
    flux
}

/// Everything about one end that does not depend on the tempo hint, plus
/// what the beat analysis needs to run (and re-run).
pub(crate) struct EdgeAnalysis {
    pub profile: EdgeProfile,
    env: Vec<f32>,
    onsets: Vec<f32>,
    mid_onsets: Vec<f32>,
    first_frame: usize,
}

impl EdgeAnalysis {
    /// Analyses `x`. Tempo and beats are looked for only between sample
    /// `start` and `limit` (`None` = to the end).
    pub fn new(x: &[f32], start: usize, limit: Option<usize>, vocal: &dyn VocalEstimator) -> Self {
        let n = x.len();
        let mut profile = EdgeProfile::default();
        if n == 0 {
            return Self {
                profile,
                env: Vec::new(),
                onsets: Vec::new(),
                mid_onsets: Vec::new(),
                first_frame: 0,
            };
        }

        // Split into four bands and keep running sums of squares.
        let mut low = [Biquad::lowpass(150.0), Biquad::lowpass(150.0)];
        let mut b1 = [Biquad::highpass(150.0), Biquad::lowpass(600.0)];
        let mut b2 = [Biquad::highpass(600.0), Biquad::lowpass(2500.0)];
        let mut b3 = Biquad::highpass(2500.0);
        let mut p_full = vec![0.0f64; n + 1];
        let mut p_band: [Vec<f64>; 4] = std::array::from_fn(|_| vec![0.0f64; n + 1]);
        for (i, &s) in x.iter().enumerate() {
            let s = s as f64;
            p_full[i + 1] = p_full[i] + s * s;
            let y0 = { let v = low[0].run(s); low[1].run(v) };
            let y1 = { let v = b1[0].run(s); b1[1].run(v) };
            let y2 = { let v = b2[0].run(s); b2[1].run(v) };
            let y3 = b3.run(s);
            p_band[0][i + 1] = p_band[0][i] + y0 * y0;
            p_band[1][i + 1] = p_band[1][i] + y1 * y1;
            p_band[2][i + 1] = p_band[2][i] + y2 * y2;
            p_band[3][i + 1] = p_band[3][i] + y3 * y3;
        }

        profile.level = level_curve(&p_full, 0.4);
        profile.bass_level = level_curve(&p_band[0], 0.4);
        profile.fast_level = level_curve(&p_full, 0.1);

        // Onset strength every 10 ms: how much each band's level (20 ms
        // windows) rose, summed over the bands. Quiet parts of a band,
        // more than 50 dB under its peak, are ignored.
        let frames = if n < 2 * HOP { 0 } else { n / HOP - 1 };
        let mut onset_all = vec![0.0f32; frames];
        let mut onset_mid = vec![0.0f32; frames];
        let mut levels = vec![0.0f64; frames];
        for (k, p) in p_band.iter().enumerate() {
            let mut peak = -90.0f64;
            for i in 0..frames {
                let e = (p[(i + 2) * HOP] - p[i * HOP]) / (2 * HOP) as f64;
                levels[i] = (10.0 * (e + 1e-12).log10()).max(-90.0);
                peak = peak.max(levels[i]);
            }
            let thr = peak - 50.0;
            for i in 1..frames {
                if levels[i] >= thr {
                    let d = (levels[i] - levels[i - 1]).max(0.0) as f32;
                    onset_all[i] += d;
                    // Assumption: the "mid" onsets are the 150-600 Hz and
                    // 600-2500 Hz bands.
                    if k == 1 || k == 2 {
                        onset_mid[i] += d;
                    }
                }
            }
        }

        // Onset curve on the 50 ms grid: strongest of each five frames.
        let len = profile.level.len();
        profile.onset = vec![0.0; len];
        for (i, &v) in onset_all.iter().enumerate() {
            let idx = (i / 5).min(len - 1);
            profile.onset[idx] = profile.onset[idx].max(v);
        }

        profile.kick = struck_flux(x, Biquad::lowpass(150.0), Biquad::lowpass(150.0));
        let high = struck_flux(x, Biquad::highpass(2000.0), Biquad::highpass(2000.0));
        profile.struck = profile.kick.iter().zip(&high).map(|(a, b)| a + b).collect();

        let mut curve = vocal.estimate(x);
        if let Some(&last) = curve.last() {
            curve.resize(len, last);
        }
        for v in curve.iter_mut() {
            *v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        }
        profile.vocal = curve;

        // The part of the buffer used for tempo and beats.
        let s = frames.min(start / HOP);
        let e = match limit {
            None => frames,
            Some(l) => s.max(frames.min(l / HOP)),
        };
        let limit = limit.map_or(n, |l| l.min(n));
        let from = (s * HOP).min(limit);
        let env = flux_envelope(&x[from..limit]);

        Self {
            profile,
            env,
            onsets: onset_all[s..e].to_vec(),
            mid_onsets: onset_mid[s..e].to_vec(),
            first_frame: s,
        }
    }

    /// Runs the tempo and beat analysis and stores its result in the
    /// profile. Returns the beat period found (0 for none).
    pub fn find_beats(&mut self, hint: f32) -> f32 {
        let r = self.beats_with(hint);
        let period = r.period;
        self.store(r);
        period
    }

    /// Runs the tempo and beat analysis without storing it.
    pub fn beats_with(&self, hint: f32) -> BeatResult {
        analyze_beats(
            &self.env,
            &self.onsets,
            &self.mid_onsets,
            self.first_frame,
            frame_period(),
            hint as f64,
        )
    }

    pub fn store(&mut self, r: BeatResult) {
        self.profile.beat_period = r.period;
        self.profile.beat_phase = r.phase;
        self.profile.beat_confidence = r.confidence;
        self.profile.beats = r.beats;
    }
}
