//! Vocal presence curve. The estimator is pluggable; the default is a
//! signal-processing heuristic that looks for a sustained, harmonic,
//! pitch-moving source in the voice band.

use super::fft::Fft;

/// Estimates where a singing or speaking voice is present.
pub trait VocalEstimator {
    /// Takes mono audio at 11025 Hz and returns the probability of a voice
    /// for every 50 ms, `ceil(seconds * 20)` values. May return an empty
    /// curve when the input is too short to judge.
    fn estimate(&self, mono_11025: &[f32]) -> Vec<f32>;
}

/// Default estimator.
///
/// A frame counts towards "voice" when all of these hold:
/// - a harmonic comb between 110 and 700 Hz explains strong peaks in the
///   150-4200 Hz spectrum (at least three harmonics stand out);
/// - a fair share of the energy is in the 200-4000 Hz band and the frame
///   is not far below the loudest part of the buffer;
/// - the band energy is not jumping up (not a drum hit);
/// - over the surrounding 0.4 s the pitch moves smoothly but does move
///   (vibrato, glides, natural drift), unlike keyboards and held synths.
///
/// It is deliberately cautious: dense mixes, voices sung dead straight and
/// voices buried under loud instruments read low. Instruments played with
/// vibrato can read as a voice.
#[derive(Clone, Copy, Debug, Default)]
pub struct HeuristicVocalEstimator;

const FS: f64 = 11025.0;
const FRAME: usize = 1024;
const HOP: usize = 256;
/// Shortest input judged (about 1.6 s).
const MIN_LEN: usize = 17920;
/// Pitch candidates are 10 cents apart from 110 Hz to about 700 Hz.
const CANDIDATES: usize = 321;
const MAX_HARMONICS: usize = 10;

fn smoothstep(lo: f64, hi: f64, x: f64) -> f64 {
    let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn at(w: &[f64], pos: f64) -> f64 {
    let i = pos as usize;
    if i + 1 >= w.len() {
        return 0.0;
    }
    let f = pos - i as f64;
    w[i] + f * (w[i + 1] - w[i])
}

impl VocalEstimator for HeuristicVocalEstimator {
    fn estimate(&self, x: &[f32]) -> Vec<f32> {
        let len = x.len();
        if len < MIN_LEN {
            return Vec::new();
        }
        let out_len = ((len as f64 / FS) / (0.05f32 as f64)).ceil() as usize;
        let n_frames = (len - FRAME) / HOP + 1;
        let bins = FRAME / 2 + 1;
        let bin_hz = FS / FRAME as f64;
        let bin_of = |hz: f64| (hz / bin_hz).round() as usize;
        let (band_lo, band_hi) = (bin_of(200.0), bin_of(4000.0));
        let (peak_lo, peak_hi) = (bin_of(150.0), bin_of(4200.0));
        let window: Vec<f64> = (0..FRAME)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / FRAME as f64).cos())
            .collect();

        // Harmonic positions (in bins) of every pitch candidate, with
        // weights that fade towards the higher harmonics.
        let combs: Vec<Vec<(f64, f64)>> = (0..CANDIDATES)
            .map(|c| {
                let f0 = 110.0 * 2f64.powf(c as f64 / 120.0);
                (1..=MAX_HARMONICS)
                    .take_while(|&h| h as f64 * f0 <= 4000.0)
                    .map(|h| (h as f64 * f0 / bin_hz, 0.85f64.powi(h as i32 - 1)))
                    .collect()
            })
            .collect();

        let mut fft = Fft::new(FRAME);
        let mut mag = vec![0.0f64; bins];
        let mut prefix = vec![0.0f64; bins + 1];
        let mut peaks = vec![0.0f64; bins];
        let mut sal = vec![0.0f64; CANDIDATES];
        let mut harm = vec![0.0f64; n_frames];
        let mut pitch = vec![0.0f64; n_frames]; // cents above 110 Hz
        let mut band_share = vec![0.0f64; n_frames];
        let mut band_energy = vec![0.0f64; n_frames];

        for t in 0..n_frames {
            let frame = &x[t * HOP..t * HOP + FRAME];
            for (i, v) in fft.input().iter_mut().enumerate() {
                *v = frame[i] as f64 * window[i];
            }
            let power = fft.power();
            let total: f64 = power[1..].iter().sum();
            let band: f64 = power[band_lo..=band_hi].iter().sum();
            band_energy[t] = band;
            band_share[t] = if total > 0.0 { band / total } else { 0.0 };
            if !(band > 1e-12) {
                continue;
            }

            // How far each bin stands above its neighbourhood (about
            // +-300 Hz); only clear spectral peaks survive.
            let mut top = 0.0f64;
            for k in 0..bins {
                mag[k] = power[k].sqrt();
                prefix[k + 1] = prefix[k] + mag[k];
                top = top.max(mag[k]);
            }
            let eps = 1e-3 * top + 1e-12;
            peaks.fill(0.0);
            for k in peak_lo..=peak_hi.min(bins - 1) {
                let a = k.saturating_sub(28);
                let b = (k + 29).min(bins);
                let local = (prefix[b] - prefix[a]) / (b - a) as f64;
                peaks[k] = (mag[k] / (local + eps) - 1.0).clamp(0.0, 12.0);
            }

            // Comb salience: peaks on the harmonics, minus peaks halfway
            // between them (which would mean the true pitch is lower).
            let mut best = 0usize;
            for (c, comb) in combs.iter().enumerate() {
                let (mut sum, mut norm, mut strong) = (0.0, 0.0, 0);
                for &(pos, w) in comb {
                    let on = at(&peaks, pos);
                    let off = at(&peaks, pos + 0.5 * comb[0].0);
                    if on > 1.0 {
                        strong += 1;
                    }
                    sum += w * (on - off);
                    norm += w;
                }
                sal[c] = if strong >= 3 { (sum / norm).max(0.0) } else { 0.0 };
                if sal[c] > sal[best] {
                    best = c;
                }
            }
            harm[t] = smoothstep(1.5, 4.0, sal[best]);
            let mut pos = best as f64;
            if best > 0 && best + 1 < CANDIDATES {
                let den = sal[best - 1] - 2.0 * sal[best] + sal[best + 1];
                if den.abs() > 1e-12 {
                    pos += (0.5 * (sal[best - 1] - sal[best + 1]) / den).clamp(-0.5, 0.5);
                }
            }
            pitch[t] = 10.0 * pos;
        }

        // Per-frame score from the instantaneous cues.
        let loudest = band_energy.iter().cloned().fold(0.0f64, f64::max);
        let mut frame_score = vec![0.0f64; n_frames];
        if loudest > 1e-12 {
            for t in 0..n_frames {
                let rel_db = 10.0 * (band_energy[t] / loudest + 1e-12).log10();
                let level = smoothstep(-45.0, -30.0, rel_db);
                let rise_db = if t > 0 {
                    10.0 * ((band_energy[t] + 1e-12) / (band_energy[t - 1] + 1e-12)).log10()
                } else {
                    0.0
                };
                let steady = 1.0 - smoothstep(3.0, 9.0, rise_db);
                let share = smoothstep(0.05, 0.2, band_share[t]);
                frame_score[t] = harm[t] * level * steady * share;
            }
        }

        // Cues that need context: sustained, pitch continuous, pitch moving.
        let half = 8usize;
        let mut raw = vec![0.0f64; n_frames];
        let mut steps: Vec<f64> = Vec::with_capacity(2 * half);
        for t in 0..n_frames {
            let a = t.saturating_sub(half);
            let b = (t + half + 1).min(n_frames);
            let sustain = frame_score[a..b].iter().sum::<f64>() / (2 * half + 1) as f64;
            if sustain <= 0.0 {
                continue;
            }
            steps.clear();
            let mut pairs = 0usize;
            for i in (a + 1)..b {
                if frame_score[i] > 0.1 && frame_score[i - 1] > 0.1 {
                    pairs += 1;
                    let d = (pitch[i] - pitch[i - 1]).abs();
                    if d < 100.0 {
                        steps.push(d);
                    }
                }
            }
            if pairs < 8 || steps.is_empty() {
                continue;
            }
            let continuity = steps.len() as f64 / pairs as f64;
            steps.sort_by(|p, q| p.total_cmp(q));
            let typical_step = steps[steps.len() / 2];
            raw[t] = sustain
                * smoothstep(0.6, 0.9, continuity)
                * smoothstep(3.0, 10.0, typical_step);
        }

        // Smooth over about half a second.
        let smooth_half = 10usize;
        let mut acc = vec![0.0f64; n_frames + 1];
        for t in 0..n_frames {
            acc[t + 1] = acc[t] + raw[t];
        }
        let smooth: Vec<f64> = (0..n_frames)
            .map(|t| {
                let a = t.saturating_sub(smooth_half);
                let b = (t + smooth_half + 1).min(n_frames);
                (acc[b] - acc[a]) / (b - a) as f64
            })
            .collect();

        // Resample from frame centres to the 50 ms grid.
        (0..out_len)
            .map(|i| {
                let u = (i as f64 * 0.05 * FS - (FRAME / 2) as f64) / HOP as f64;
                let u = u.clamp(0.0, (n_frames - 1) as f64);
                let lo = u.floor() as usize;
                let hi = (lo + 1).min(n_frames - 1);
                let v = smooth[lo] + (u - lo as f64) * (smooth[hi] - smooth[lo]);
                v.clamp(0.0, 1.0) as f32
            })
            .collect()
    }
}
