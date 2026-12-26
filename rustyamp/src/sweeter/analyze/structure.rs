//! Song structure on top of a beat grid: bar lines (every fourth beat),
//! phrases (every fourth bar) and section changes (phrase starts where the
//! music changes character).

use super::fft::{lround, Fft, MelBank};

const FRAME: usize = 1024;
const HOP: usize = 256;
const FEATURES: usize = 26;
const MEL_BANDS: usize = 40;

#[derive(Default, Debug, Clone, PartialEq)]
pub(crate) struct Structure {
    pub bars: Vec<f32>,
    pub phrases: Vec<f32>,
    pub sections: Vec<f32>,
}

/// Scales a series to zero mean and unit spread; a flat series becomes
/// all zeros.
fn zscore(v: &mut [f64]) {
    if v.is_empty() {
        return;
    }
    let n = v.len() as f64;
    let mean = v.iter().sum::<f64>() / n;
    let std = (v.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / n).sqrt();
    if std > 1e-12 {
        for x in v.iter_mut() {
            *x = (*x - mean) / std;
        }
    } else {
        v.fill(0.0);
    }
}

/// Finds bars, phrases and sections in `x` given its beat period and phase
/// (seconds). Times are relative to the start of `x`.
pub(crate) fn find_structure(x: &[f32], sample_rate: u32, period: f32, phase: f32) -> Structure {
    let mut out = Structure::default();
    let len = x.len();
    if !(period > 0.0) || !phase.is_finite() || sample_rate == 0 || len < FRAME {
        return out;
    }
    let fs = sample_rate as f64;
    let n_frames = (len - FRAME) / HOP + 1;
    if n_frames < 2 {
        return out;
    }
    let fps = fs / HOP as f64;
    // Frame whose 1024-sample window is centred on time t.
    let frame_of = |t: f64| lround(t * fps - 2.0);
    let clamp_frame = |f: i64| f.clamp(0, n_frames as i64) as usize;

    let duration = len as f64 / fs;
    let (period, phase) = (period as f64, phase as f64);
    if phase >= duration {
        return out;
    }
    let mut beats = Vec::new();
    let mut t = phase;
    while t < duration {
        beats.push(t);
        t += period;
        if beats.len() > 1_000_000 {
            return out;
        }
    }
    let n_beats = beats.len();
    if n_beats < 16 {
        return out;
    }

    // ---- Per-frame features -------------------------------------------
    let bins = FRAME / 2 + 1;
    let bank = MelBank::new(MEL_BANDS, FRAME, fs);
    let window: Vec<f32> = (0..FRAME)
        .map(|i| {
            (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / FRAME as f64).cos()) as f32
        })
        .collect();
    let dct: Vec<f64> = (1..=12)
        .flat_map(|c| {
            (0..MEL_BANDS).map(move |m| {
                (std::f64::consts::PI * c as f64 * (m as f64 + 0.5) / MEL_BANDS as f64).cos()
            })
        })
        .collect();
    let bin_hz = fs / FRAME as f64;
    let pitch_class: Vec<Option<usize>> = (0..bins)
        .map(|k| {
            let f = k as f64 * bin_hz;
            (k >= 1 && (55.0..=5000.0).contains(&f))
                .then(|| (lround(12.0 * (f / 440.0).log2()) + 69).rem_euclid(12) as usize)
        })
        .collect();
    let bass_bins: Vec<usize> = (1..bins)
        .filter(|&k| {
            let f = k as f64 * bin_hz;
            (30.0..120.0).contains(&f)
        })
        .collect();

    let mut feat = vec![0.0f32; n_frames * FEATURES];
    let mut chroma_frames = vec![[0.0f32; 12]; n_frames];
    let mut onset = vec![0.0f64; n_frames];
    let mut fft = Fft::new(FRAME);
    let mut db = [0.0f64; MEL_BANDS];
    let mut prev_bass = 0.0f64;
    for f in 0..n_frames {
        let frame = &x[f * HOP..f * HOP + FRAME];
        let mut sq = 0.0f64;
        for (i, v) in fft.input().iter_mut().enumerate() {
            let s = frame[i] as f64;
            sq += s * s;
            *v = s * window[i] as f64;
        }
        let power = fft.power();
        let row = &mut feat[f * FEATURES..(f + 1) * FEATURES];

        // Timbre: 12 cepstral coefficients of the log-mel spectrum.
        for (j, d) in db.iter_mut().enumerate() {
            *d = 10.0 * bank.energy(j, power).max(1e-10).log10();
        }
        for c in 0..12 {
            let coeffs = &dct[c * MEL_BANDS..(c + 1) * MEL_BANDS];
            row[c] = coeffs.iter().zip(&db).map(|(a, b)| a * b).sum::<f64>() as f32;
        }

        // Harmony: power per pitch class, scaled to a peak of 1.
        let mut chroma = [0.0f32; 12];
        for (k, pc) in pitch_class.iter().enumerate() {
            if let Some(pc) = pc {
                chroma[*pc] += power[k] as f32;
            }
        }
        let max = chroma.iter().cloned().fold(0.0f32, f32::max);
        if max > 0.0 && max.is_finite() {
            for c in chroma.iter_mut() {
                *c /= max;
            }
        } else {
            chroma = [0.0; 12];
        }
        row[12..24].copy_from_slice(&chroma);
        chroma_frames[f] = chroma;

        // Loudness.
        row[24] = (50.0 * (sq / FRAME as f64).sqrt()).ln_1p() as f32;

        // Bass onsets: rise of the 30-120 Hz magnitude.
        let mag: f64 = bass_bins.iter().map(|&k| power[k].sqrt()).sum();
        let bass = (10.0 * mag / FRAME as f64).ln_1p();
        if f > 0 {
            onset[f] = (bass - prev_bass).max(0.0);
        }
        prev_bass = bass;
        row[25] = onset[f] as f32;
    }

    // ---- Which beat of four is the downbeat ---------------------------
    let chroma_sum = |from: usize, to: usize| {
        let mut s = [0.0f64; 12];
        for c in &chroma_frames[from..to.max(from)] {
            for i in 0..12 {
                s[i] += c[i] as f64;
            }
        }
        s
    };
    let mut beat_onset = vec![0.0f64; n_beats];
    let mut beat_novelty = vec![0.0f64; n_beats];
    for (i, &t) in beats.iter().enumerate() {
        let c = frame_of(t);
        let mut m = 0.0f64;
        for j in (c - 2)..=(c + 2) {
            if j >= 0 && (j as usize) < n_frames {
                m = m.max(onset[j as usize]);
            }
        }
        beat_onset[i] = m;

        let cur = (clamp_frame(c), clamp_frame(frame_of(t + period)));
        let prev = (clamp_frame(frame_of(t - period)), clamp_frame(c));
        if prev.1 > prev.0 {
            let a = chroma_sum(cur.0, cur.1);
            let b = chroma_sum(prev.0, prev.1);
            let dot: f64 = a.iter().zip(&b).map(|(p, q)| p * q).sum();
            let na: f64 = a.iter().map(|p| p * p).sum();
            let nb: f64 = b.iter().map(|p| p * p).sum();
            if na > 0.0 && nb > 0.0 {
                beat_novelty[i] = 1.0 - dot / (na * nb).sqrt();
            }
        }
    }
    zscore(&mut beat_onset);
    zscore(&mut beat_novelty);
    let mut best_p = 0usize;
    let mut best = -1e300f64;
    for p in 0..4usize.min(n_beats) {
        let idx: Vec<usize> = (p..n_beats).step_by(4).collect();
        let score =
            idx.iter().map(|&i| beat_onset[i] + beat_novelty[i]).sum::<f64>() / idx.len() as f64;
        if score > best {
            best = score;
            best_p = p;
        }
    }
    out.bars = (best_p..n_beats).step_by(4).map(|i| beats[i] as f32).collect();
    let n_bars = out.bars.len();
    if n_bars < 8 {
        return out;
    }

    // ---- Bar features and bar-to-bar similarity -----------------------
    let mut bar_feat = vec![0.0f64; n_bars * FEATURES];
    for b in 0..n_bars {
        let start = clamp_frame(frame_of(out.bars[b] as f64));
        let end = if b + 1 < n_bars {
            clamp_frame(frame_of(out.bars[b + 1] as f64))
        } else {
            n_frames
        };
        if end > start {
            let row = &mut bar_feat[b * FEATURES..(b + 1) * FEATURES];
            for f in start..end {
                for (r, v) in row.iter_mut().zip(&feat[f * FEATURES..(f + 1) * FEATURES]) {
                    *r += *v as f64;
                }
            }
            for r in row.iter_mut() {
                *r /= (end - start) as f64;
            }
        }
    }
    let mut column = vec![0.0f64; n_bars];
    for k in 0..FEATURES {
        for b in 0..n_bars {
            column[b] = bar_feat[b * FEATURES + k];
        }
        zscore(&mut column);
        for b in 0..n_bars {
            bar_feat[b * FEATURES + k] = column[b];
        }
    }
    for row in bar_feat.chunks_exact_mut(FEATURES) {
        zscore(row);
    }
    let mut sim = vec![0.0f64; n_bars * n_bars];
    for i in 0..n_bars {
        for j in i..n_bars {
            let a = &bar_feat[i * FEATURES..(i + 1) * FEATURES];
            let b = &bar_feat[j * FEATURES..(j + 1) * FEATURES];
            let v = a.iter().zip(b).map(|(p, q)| p * q).sum::<f64>() / FEATURES as f64;
            sim[i * n_bars + j] = v;
            sim[j * n_bars + i] = v;
        }
    }

    // ---- Novelty: a checkerboard kernel slid along the diagonal -------
    let mut novelty = vec![0.0f64; n_bars];
    for i in 3..=(n_bars - 3) {
        let l = (if i == 3 { 3 } else { 4 }).min(n_bars - i);
        let taper: Vec<f64> = (0..2 * l)
            .map(|a| {
                0.5 - 0.5
                    * (2.0 * std::f64::consts::PI * (a + 1) as f64 / (2 * l + 1) as f64).cos()
            })
            .collect();
        let (mut num, mut den) = (0.0, 0.0);
        for a in 0..2 * l {
            for b in 0..2 * l {
                let w = taper[a] * taper[b];
                let same_side = (a < l) == (b < l);
                let s = sim[(i - l + a) * n_bars + (i - l + b)];
                if same_side {
                    num += w * s;
                    den += w;
                } else {
                    num -= w * s;
                }
            }
        }
        novelty[i] = if den > 0.0 { (num / den).max(0.0) } else { 0.0 };
    }
    let peak = novelty.iter().cloned().fold(0.0f64, f64::max);
    if !(peak > 0.0) {
        return out;
    }
    for v in novelty.iter_mut() {
        *v /= peak;
    }

    // ---- Phrases and sections -----------------------------------------
    let mut best_q = 0usize;
    let mut best = -1.0f64;
    for q in 0..4 {
        let sum: f64 = (q..n_bars).step_by(4).map(|b| novelty[b]).sum();
        if sum > best {
            best = sum;
            best_q = q;
        }
    }
    for b in (best_q..n_bars).step_by(4) {
        out.phrases.push(out.bars[b]);
        let lo = b.saturating_sub(2);
        let hi = (b + 2).min(n_bars - 1);
        if novelty[b] >= 0.4 && !(lo..=hi).any(|j| novelty[j] > novelty[b] + 1e-9) {
            out.sections.push(out.bars[b]);
        }
    }
    out
}

/// Sorts times and drops any that follow the previous kept one by less
/// than half a second.
pub(crate) fn merge_times(v: &mut Vec<f32>) {
    v.retain(|t| t.is_finite());
    v.sort_by(|a, b| a.total_cmp(b));
    let mut kept: Vec<f32> = Vec::with_capacity(v.len());
    for &t in v.iter() {
        match kept.last() {
            Some(&last) if t - last < 0.5 => {}
            _ => kept.push(t),
        }
    }
    *v = kept;
}
