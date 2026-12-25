//! Tempo and beat detection on an onset envelope sampled every `fp`
//! seconds: a beat grid from the autocorrelation, a dynamic-programming beat
//! tracker, and the clean-up passes that follow.

use super::fft::lround;

/// Linear interpolation of `env` at fractional frame `u`; positions at or
/// past the last frame return the last value.
fn interp(env: &[f32], u: f64) -> f64 {
    let n = env.len();
    if n == 0 || !u.is_finite() {
        return 0.0;
    }
    let u = u.max(0.0);
    let i = u.floor() as usize;
    if i >= n - 1 {
        return env[n - 1] as f64;
    }
    let f = u - i as f64;
    env[i] as f64 + f * (env[i + 1] as f64 - env[i] as f64)
}

/// Finds the beat period, phase and confidence of an envelope. Returns
/// zeros when no tempo stands out. A positive `hint` restricts the period
/// to half, once or twice the hint.
pub(crate) fn find_beat_grid(env: &[f32], fp: f64, hint: f64) -> (f32, f32, f32) {
    const NONE: (f32, f32, f32) = (0.0, 0.0, 0.0);
    let n = env.len();
    if !(fp > 0.0) {
        return NONE;
    }
    // Beat periods from 0.3 s to 1.0 s (60 to 200 bpm).
    let min_lag = lround(0.3 / fp) as usize;
    let max_lag = lround(1.0 / fp) as usize;
    if min_lag < 2 || max_lag < min_lag + 5 || n < 5 * max_lag {
        return NONE;
    }

    // Light smoothing with a 1-2-3-2-1 kernel, then remove the mean.
    const W: [f64; 5] = [1.0, 2.0, 3.0, 2.0, 1.0];
    let mut s = vec![0.0f64; n];
    for i in 0..n {
        let (mut acc, mut ws) = (0.0, 0.0);
        for (d, w) in W.iter().enumerate() {
            let j = i as isize + d as isize - 2;
            if j >= 0 && (j as usize) < n {
                acc += w * env[j as usize] as f64;
                ws += w;
            }
        }
        s[i] = acc / ws;
    }
    let mean = s.iter().sum::<f64>() / n as f64;
    for v in s.iter_mut() {
        *v -= mean;
    }
    let var = s.iter().map(|v| v * v).sum::<f64>() / n as f64;
    if !(var > 1e-9) {
        return NONE;
    }

    // Autocorrelation up to a little past four times the longest period, so
    // that double and quadruple lags can back a candidate up.
    let top = 4 * max_lag + 3;
    let mut ac = vec![0.0f64; top + 1];
    for lag in (min_lag - 1)..=top {
        let m = n - lag;
        let mut sum = 0.0;
        for i in 0..m {
            sum += s[i] * s[i + lag];
        }
        ac[lag] = sum / m as f64;
    }
    let base = ac[min_lag..=max_lag].iter().sum::<f64>() / (max_lag + 1 - min_lag) as f64;

    // Log-normal preference centred on 0.5 s per beat, one octave wide.
    let prior = |lag: usize| {
        let l = (2.0 * lag as f64 * fp).log2();
        (-0.5 * l * l).exp()
    };

    let mut pick = 0usize;
    let mut best = -1e300;
    for lag in min_lag..=max_lag {
        if hint > 0.0 {
            let t = lag as f64 * fp;
            let near = |target: f64| (t / target - 1.0).abs() <= 0.04;
            if !(near(hint / 2.0) || near(hint) || near(2.0 * hint)) {
                continue;
            }
        }
        let v = ac[lag] * prior(lag);
        if v > best {
            best = v;
            pick = lag;
        }
    }
    if pick == 0 {
        return NONE;
    }

    let max_of = |lo: usize, hi: usize| ac[lo..=hi].iter().cloned().fold(f64::MIN, f64::max);
    let support = |l: usize| 0.5 * (max_of(2 * l - 1, 2 * l + 1) + max_of(4 * l - 2, 4 * l + 2));
    let score = |l: usize| (support(l) - base) * prior(l);

    let pick_score = score(pick);
    let mut chosen = pick;
    let mut best_score = pick_score;
    if hint <= 0.0 {
        // The pick may really be a triplet-related tempo; try 4:3 and 3:4.
        for ratio in [4.0 / 3.0, 3.0 / 4.0] {
            let c0 = lround(ratio * pick as f64);
            if c0 < min_lag as i64 + 2 || c0 > max_lag as i64 - 2 {
                continue;
            }
            let c0 = c0 as usize;
            let mut c = c0;
            for j in (c0 - 2)..=(c0 + 2) {
                if ac[j] > ac[c] {
                    c = j;
                }
            }
            let sc = score(c);
            let floor = if pick_score >= 0.0 { 1.5 * pick_score } else { 0.0 };
            if (ac[c] - base) / (var - base) >= 0.2
                && support(c) - base > 0.3 * (var - base)
                && sc > floor
                && sc > best_score
            {
                chosen = c;
                best_score = sc;
            }
        }
    }

    let b = chosen;
    let mut conf = (ac[b] - base) / (var - base);
    if conf < 0.0 {
        return NONE;
    }
    if conf > 1.0 {
        conf = 1.0;
    } else {
        let thr = if hint <= 0.0 { 0.2f32 } else { 0.1f32 };
        if !((conf as f32) >= thr) {
            // Too weak to trust: no grid, but the measured confidence is
            // still reported. The planner reads it on gridless edges.
            return (0.0, 0.0, conf as f32);
        }
    }

    // Parabolic refinement of the lag.
    let den = ac[b - 1] - 2.0 * ac[b] + ac[b + 1];
    let lagf = if den.abs() > 1e-12 {
        b as f64 + 0.5 * (ac[b - 1] - ac[b + 1]) / den
    } else {
        b as f64
    };
    if !(lagf > 1.0) {
        return NONE;
    }

    // Phase: the whole-frame offset whose comb collects the most envelope.
    let mut best_o = 0usize;
    let mut best_sum = -1.0f32;
    let mut o = 0usize;
    while (o as f64) < lagf {
        let mut sum = 0.0f32;
        let mut t = o as f64;
        while t < (n - 1) as f64 {
            sum += interp(env, t) as f32;
            t += lagf;
        }
        if sum > best_sum {
            best_sum = sum;
            best_o = o;
        }
        o += 1;
    }

    ((lagf * fp) as f32, (best_o as f64 * fp) as f32, conf as f32)
}

/// Dynamic-programming beat tracker: picks frames with strong onsets that
/// are spaced close to `period`. Returns beat times in seconds.
pub(crate) fn track_beats(fp: f64, period: f64, env: &[f32]) -> Vec<f64> {
    let n = env.len();
    if !(period > 0.0) || !(fp > 0.0) || n < 3 {
        return Vec::new();
    }
    let pf = period / fp;
    if (n as f64) < (4.0 * pf).trunc() {
        return Vec::new();
    }
    let mean = env.iter().map(|v| *v as f64).sum::<f64>() / n as f64;
    let var = env.iter().map(|v| (*v as f64 - mean).powi(2)).sum::<f64>()
        / (n.saturating_sub(1)).max(1) as f64;
    let std = var.sqrt();
    if !(std > 1e-12) {
        return Vec::new();
    }

    // Local score: the envelope smoothed by a narrow Gaussian.
    let r = lround(pf).max(0) as isize;
    let g: Vec<f64> = (-r..=r)
        .map(|k| {
            let a = 32.0 * k as f64 / pf;
            (-0.5 * a * a).exp()
        })
        .collect();
    let mut ls = vec![0.0f64; n];
    for i in 0..n as isize {
        let lo = (-r).max(-i);
        let hi = r.min(n as isize - 1 - i);
        let mut acc = 0.0;
        for k in lo..=hi {
            acc += env[(i + k) as usize] as f64 / std * g[(k + r) as usize];
        }
        ls[i as usize] = acc;
    }

    // Penalty for stepping `l` frames instead of one beat.
    let lo = lround(0.5 * pf).max(1) as usize;
    let hi = (lround(2.0 * pf).max(1) as usize).max(lo);
    let cost: Vec<f64> = (lo..=hi)
        .map(|l| {
            let a = (l as f64 / pf).ln();
            100.0 * a * a
        })
        .collect();

    let gate = 0.01 * ls.iter().cloned().fold(0.0f64, f64::max);
    let mut cum = vec![0.0f64; n];
    let mut back = vec![-1i64; n];
    let mut started = false;
    for i in 0..n {
        let mut best = -1e300;
        let mut best_prev = -1i64;
        for l in lo..=hi {
            if l > i {
                break;
            }
            let v = cum[i - l] - cost[l - lo];
            if v > best {
                best = v;
                best_prev = (i - l) as i64;
            }
        }
        if started && best_prev >= 0 {
            cum[i] = best + ls[i];
            back[i] = best_prev;
        } else {
            cum[i] = ls[i];
        }
        if ls[i] > gate {
            started = true;
        }
    }

    // The last beat is the last clear local maximum of the running score.
    let maxima: Vec<usize> = (1..n - 1)
        .filter(|&i| cum[i - 1] < cum[i] && cum[i + 1] <= cum[i])
        .collect();
    if maxima.is_empty() {
        return Vec::new();
    }
    let mut values: Vec<f64> = maxima.iter().map(|&i| cum[i]).collect();
    values.sort_by(|a, b| a.total_cmp(b));
    let med = values[values.len() / 2];
    let Some(&last) = maxima.iter().rev().find(|&&i| cum[i] >= 0.5 * med) else {
        return Vec::new();
    };

    let mut frames = Vec::new();
    let mut i = last as i64;
    while i >= 0 {
        frames.push(i as usize);
        i = back[i as usize];
    }
    frames.reverse();

    // Drop weak beats from both ends.
    let rms = (frames.iter().map(|&f| ls[f] * ls[f]).sum::<f64>() / frames.len() as f64).sqrt();
    let thr = 0.5 * rms;
    let mut a = 0;
    let mut b = frames.len();
    while a < b && ls[frames[a]] < thr {
        a += 1;
    }
    while b > a && ls[frames[b - 1]] < thr {
        b -= 1;
    }
    frames[a..b].iter().map(|&f| (f as f32) as f64 * fp).collect()
}

/// Least-squares line `b = slope * k + icpt`. `None` when the beat numbers
/// do not spread enough to define a slope.
fn fit_line(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = points.len() as f64;
    let (mut sk, mut sb, mut skk, mut skb) = (0.0, 0.0, 0.0, 0.0);
    for &(k, b) in points {
        sk += k;
        sb += b;
        skk += k * k;
        skb += k * b;
    }
    let den = n * skk - sk * sk;
    if !(den.abs() >= 1e-9) {
        return None;
    }
    let slope = (n * skb - sk * sb) / den;
    Some((slope, (sb - slope * sk) / n))
}

/// Refits period and phase to the beats by regression, ignoring outliers.
/// Leaves both untouched when the fit is not trustworthy.
fn regression_fit(beats: &[f64], period: &mut f64, phase: &mut f64) {
    let p0 = *period;
    if !(p0 > 0.0) || beats.len() < 8 {
        return;
    }
    let acceptable = |slope: f64| (slope / p0 - 1.0).abs() <= 0.05;

    let pts: Vec<(f64, f64)> = beats.iter().map(|&b| (((b - *phase) / p0).round(), b)).collect();
    let Some((slope, icpt)) = fit_line(&pts) else { return };
    if !acceptable(slope) {
        return;
    }
    let pts: Vec<(f64, f64)> = beats
        .iter()
        .map(|&b| (((b - icpt) / slope).round(), b))
        .filter(|&(k, b)| (b - (slope * k + icpt)).abs() <= slope / 6.0)
        .collect();
    if pts.len() < 8 {
        return;
    }
    let Some((slope, icpt)) = fit_line(&pts) else { return };
    if !acceptable(slope) {
        return;
    }
    *period = slope;
    let mut ph = icpt % slope;
    if ph < 0.0 {
        ph += slope;
    }
    *phase = ph;
}

/// Moves a time to the strongest onset within about 40 ms, if there is one.
struct Snapper<'a> {
    onsets: &'a [f32],
    fp: f64,
}

impl Snapper<'_> {
    fn snap(&self, t: f64) -> Option<f64> {
        if !t.is_finite() {
            return None;
        }
        let r = lround(t / self.fp - 1.0);
        let len = self.onsets.len() as i64;
        let mut best: Option<i64> = None;
        for j in (r - 4).max(1)..=(r + 4).min(len - 1) {
            match best {
                Some(b) if self.onsets[j as usize] <= self.onsets[b as usize] => {}
                _ => best = Some(j),
            }
        }
        let j = best?;
        if self.onsets[j as usize] > 0.0 {
            // An onset in frame j is heard one frame later.
            Some(((j + 1) as f32) as f64 * self.fp)
        } else {
            None
        }
    }

    fn snap_or(&self, t: f64) -> f64 {
        self.snap(t).unwrap_or((t as f32) as f64)
    }
}

pub(crate) struct BeatResult {
    pub period: f32,
    pub phase: f32,
    pub confidence: f32,
    pub beats: Vec<f32>,
}

/// Full tempo and beat analysis of one sub-range.
///
/// `env` is the tempo envelope of the sub-range, `onsets` and `mid_onsets`
/// are the band onset strengths of the same range (all bands, and the two
/// middle bands only), and `first_frame` is where the sub-range starts in
/// the profiled buffer, in frames. Returned times are relative to the
/// profiled buffer.
pub(crate) fn analyze_beats(
    env: &[f32],
    onsets: &[f32],
    mid_onsets: &[f32],
    first_frame: usize,
    fp: f64,
    hint: f64,
) -> BeatResult {
    let (period, phase, confidence) = find_beat_grid(env, fp, hint);
    if !(period > 0.0) {
        return BeatResult { period, phase, confidence, beats: Vec::new() };
    }
    let mut period = period as f64;
    let mut phase = phase as f64;
    let snapper = Snapper { onsets, fp };
    let span = onsets.len() as f64 * fp;

    let mut beats: Vec<f64> = track_beats(fp, period, env);
    for b in beats.iter_mut() {
        if let Some(t) = snapper.snap(*b) {
            *b = t;
        }
    }
    regression_fit(&beats, &mut period, &mut phase);

    // If the tracked beats wander, look for a better rigid grid nearby and
    // lay the beats out on it instead.
    if env.len() > 1 {
        let irregular = beats.len() <= 7 || {
            let mut d: Vec<f32> = (2..beats.len())
                .map(|i| {
                    (((beats[i] - beats[i - 1]) - (beats[i - 1] - beats[i - 2])) as f32).abs()
                })
                .collect();
            d.sort_by(|a, b| a.total_cmp(b));
            d[d.len() / 2] as f64 >= 0.04 * period
        };
        if irregular {
            let end = (env.len() - 1) as f64 * fp;
            let grid_score = |p: f64, phi: f64| {
                let (mut sum, mut count) = (0.0, 0u32);
                let mut t = phi;
                while t < end {
                    sum += interp(env, t / fp);
                    count += 1;
                    t += p;
                }
                if count == 0 {
                    0.0
                } else {
                    sum / count as f64
                }
            };
            let base = grid_score(period, phase);
            let need = 1.05 * base;
            let mut best = base;
            let (mut best_p, mut best_phi) = (period, phase);
            let mut f = 0.98;
            for _ in 0..81 {
                let p = f * period;
                for i in 0..48 {
                    let phi = i as f64 * p / 48.0;
                    let v = grid_score(p, phi);
                    if v > best {
                        best = v;
                        best_p = p;
                        best_phi = phi;
                    }
                }
                f += 0.0005;
            }
            // With a zero baseline this is always taken, which simply lays
            // the beats out on the unchanged grid.
            if best >= need {
                period = best_p;
                phase = best_phi;
                beats.clear();
                let mut t = phase;
                while t < span {
                    beats.push(snapper.snap_or(t));
                    t += period;
                }
                regression_fit(&beats, &mut period, &mut phase);
            }
        }
    }

    // If the mid-band onsets sit between the grid lines rather than on
    // them, the grid is on the off-beats: shift it by half a beat.
    let sm = mid_onsets.len() as i64;
    if sm > 0 && period > 0.0 && phase < sm as f64 * fp {
        let peak = |t: f64| {
            let r = lround(t / fp - 1.0);
            let mut m = 0.0f32;
            for j in (r - 3).max(1)..=(r + 3).min(sm - 1) {
                m = m.max(mid_onsets[j as usize]);
            }
            m as f64
        };
        let (mut on, mut off) = (0.0, 0.0);
        let mut t = phase;
        while t < sm as f64 * fp {
            on += peak(t);
            off += peak(t + period / 2.0);
            t += period;
        }
        if off >= 1.1 * on && off > 0.0 {
            phase = (phase + period / 2.0) % period;
            for b in beats.iter_mut() {
                *b = snapper.snap_or(*b + period / 2.0);
            }
            regression_fit(&beats, &mut period, &mut phase);
        }
    }

    // Beats at either end that slipped off the grid are rebuilt from the
    // nearest beat that still sits on it.
    let n = beats.len();
    if period > 0.0 && n > 16 {
        let dev = |t: f64| {
            let mut d = (t - phase) % period;
            if d > period / 2.0 {
                d -= period;
            } else if d < -period / 2.0 {
                d += period;
            }
            d
        };
        for i in (n - 8)..n {
            if (dev(beats[i]) - dev(beats[i - 1])).abs() > period / 8.0 {
                let a = beats[i - 1];
                let da = dev(a);
                for (m, idx) in (i..n).enumerate() {
                    let e = a + (m + 1) as f64 * period;
                    beats[idx] = snapper.snap_or(e - dev(e) + da);
                }
                break;
            }
        }
        for k in (1..=8usize).rev() {
            if (dev(beats[k - 1]) - dev(beats[k])).abs() > period / 8.0 {
                let a = beats[k];
                let da = dev(a);
                for j in (0..k).rev() {
                    let e = a - (k - j) as f64 * period;
                    beats[j] = snapper.snap_or(e - dev(e) + da);
                }
                break;
            }
        }
    }

    // Shift from sub-range time to buffer time.
    let offset = first_frame as f64 * fp;
    let period32 = period as f32;
    let phase32 = if period32 > 0.0 { ((phase + offset) as f32) % period32 } else { 0.0 };
    BeatResult {
        period: period32,
        phase: phase32,
        confidence,
        beats: beats.iter().map(|b| (b + offset) as f32).collect(),
    }
}
