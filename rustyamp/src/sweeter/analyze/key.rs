//! Musical key from a tuned chroma histogram matched against major and
//! minor key profiles.

use super::fft::Fft;

const MAJOR: [f32; 12] = [5.0, 2.0, 3.5, 2.0, 4.5, 4.0, 2.0, 4.5, 2.0, 3.5, 1.5, 4.0];
const MINOR: [f32; 12] = [5.0, 2.0, 3.5, 4.5, 2.0, 4.0, 2.0, 4.5, 3.5, 2.0, 1.5, 4.0];

/// Correlation of two 12-vectors, 0 when either is flat.
fn correlation(x: &[f32; 12], y: &[f32; 12]) -> f32 {
    let mx = x.iter().sum::<f32>() / 12.0;
    let my = y.iter().sum::<f32>() / 12.0;
    let (mut sxy, mut sxx, mut syy) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..12 {
        let (a, b) = (x[i] - mx, y[i] - my);
        sxy += a * b;
        sxx += a * a;
        syy += b * b;
    }
    if sxx <= 0.0 || syy <= 0.0 {
        return 0.0;
    }
    let r = sxy / (sxx * syy).sqrt();
    if r.is_finite() {
        r
    } else {
        0.0
    }
}

/// Estimates the key of a mono signal at `sample_rate`. Returns the pitch
/// class (0 = C, -1 = unknown), whether it is minor, and how far the best
/// match is ahead of the runner-up.
pub(crate) fn find_key(x: &[f32], sample_rate: u32) -> (i32, bool, f32) {
    const UNKNOWN: (i32, bool, f32) = (-1, false, 0.0);
    if sample_rate == 0 {
        return UNKNOWN;
    }
    let fs = sample_rate as f32;
    let target = (0.6 * fs) as usize;
    let mut n = 2usize;
    while n < target {
        n *= 2;
    }
    if x.len() < n {
        return UNKNOWN;
    }
    let hop = n / 2;
    let bin_hz = fs / n as f32;
    let low = (65.0 / bin_hz).ceil() as usize;
    let high = ((2100.0 / bin_hz) as usize).min(n / 2);
    if low == 0 || low > high {
        return UNKNOWN;
    }

    let window: Vec<f32> = (0..n)
        .map(|i| 0.5 - 0.5 * (6.283185f32 * i as f32 / (n - 1) as f32).cos())
        .collect();
    let band = high - low + 1;
    let mut fft = Fft::new(n);
    let mut mags: Vec<f32> = Vec::new();
    let mut sum_mag = vec![0.0f32; band];
    let mut s = 0;
    while s + n <= x.len() {
        for (i, v) in fft.input().iter_mut().enumerate() {
            *v = (x[s + i] * window[i]) as f64;
        }
        let power = fft.power();
        for b in 0..band {
            let m = power[low + b].sqrt() as f32;
            mags.push(m);
            sum_mag[b] += m;
        }
        s += hop;
    }

    // Fractional MIDI pitch of each bin.
    let pitch: Vec<f32> = (0..band)
        .map(|b| 12.0 * ((low + b) as f32 * bin_hz / 440.0).log2() + 69.0)
        .collect();

    // Tuning: the offset (within half a semitone) that puts the most
    // energy on semitone centres.
    let mut tuning = 0.0f32;
    let mut best = -1e30f32;
    for i in -10..=10 {
        let o = i as f32 * 0.05;
        let score: f32 = (0..band)
            .map(|b| {
                let p = pitch[b] + o;
                sum_mag[b] * (std::f32::consts::TAU * (p - p.floor())).cos()
            })
            .sum();
        if score > best {
            best = score;
            tuning = o;
        }
    }

    // Each bin feeds the pitch class it is within 0.4 semitones of.
    let weights: Vec<Option<(usize, f32)>> = pitch
        .iter()
        .map(|&p0| {
            let p = p0 + tuning;
            let r = p.round();
            let d = (p - r).abs();
            (d <= 0.4).then(|| ((r as i64).rem_euclid(12) as usize, 1.0 - d / 0.4))
        })
        .collect();

    let mut total = [0.0f32; 12];
    for frame in mags.chunks_exact(band) {
        let mut chroma = [0.0f32; 12];
        for (m, w) in frame.iter().zip(&weights) {
            if let Some((pc, w)) = w {
                chroma[*pc] += w * m;
            }
        }
        let max = chroma.iter().cloned().fold(0.0f32, f32::max);
        if max > 1e-6 {
            for i in 0..12 {
                total[i] += chroma[i] / max;
            }
        }
    }

    let mut best = -2.0f32;
    let mut second = -2.0f32;
    let mut found = (0i32, false);
    for (minor, table) in [(false, &MAJOR), (true, &MINOR)] {
        for k in 0..12 {
            let rotated: [f32; 12] = std::array::from_fn(|i| total[(k + i) % 12]);
            let r = correlation(&rotated, table);
            if r > best {
                second = best;
                best = r;
                found = (k as i32, minor);
            } else {
                second = second.max(r);
            }
        }
    }
    if best <= 0.0 {
        UNKNOWN
    } else {
        (found.0, found.1, best - second)
    }
}
