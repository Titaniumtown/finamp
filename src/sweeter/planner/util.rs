//! Small numeric helpers shared by the planner.

/// Step of every per-frame curve, in seconds.
pub(super) const HOP: f32 = 0.05;
/// Added to powers before taking a logarithm.
pub(super) const EPS: f32 = 1e-12;
/// Lowest level the planner works with.
pub(super) const FLOOR_DB: f32 = -90.0;

pub(super) fn clamp01(x: f32) -> f32 {
    if x < 0.0 {
        0.0
    } else if x > 1.0 {
        1.0
    } else {
        x
    }
}

/// Power to dB, unguarded.
pub(super) fn db(x: f32) -> f32 {
    10.0 * x.log10()
}

/// Power to dB with a small offset and a floor at -90.
pub(super) fn db_floor(x: f32) -> f32 {
    db(x + EPS).max(FLOOR_DB)
}

pub(super) fn power(db: f32) -> f32 {
    10f32.powf(db / 10.0)
}

/// Rounds half away from zero. Out-of-range values saturate, NaN gives 0.
pub(super) fn lround(x: f32) -> i32 {
    x.round() as i32
}

/// Linear interpolation at a fractional index. An empty slice reads as -90.
pub(super) fn interp(v: &[f32], x: f32) -> f32 {
    if v.is_empty() {
        return FLOOR_DB;
    }
    if !(x > 0.0) {
        return v[0];
    }
    let last = v.len() - 1;
    if x >= last as f32 {
        return v[last];
    }
    let k = x as usize;
    let f = x - k as f32;
    (1.0 - f) * v[k] + f * v[k + 1]
}

/// Reads an outgoing curve at `o` frames before the end of the track. Index
/// zero and anything after the end read as 0.
pub(super) fn out_at(v: &[f32], o: i32) -> f32 {
    if o >= 1 && !v.is_empty() {
        v[(o as usize).min(v.len() - 1)]
    } else {
        0.0
    }
}

/// Reads an incoming curve at frame `f`. Frames before the start read as 0.
pub(super) fn in_at(v: &[f32], f: i32) -> f32 {
    if f >= 0 && !v.is_empty() {
        v[(f as usize).min(v.len() - 1)]
    } else {
        0.0
    }
}

/// Moves `b` forward in steps of `period` until it is no longer below `limit`.
pub(super) fn advance_to(mut b: f32, limit: f32, period: f32) -> f32 {
    if !(period > 0.0) || !b.is_finite() || !limit.is_finite() {
        return b;
    }
    if b < limit {
        // Jump most of the way at once so a tiny period cannot stall us.
        let steps = ((limit - b) / period).floor() - 1.0;
        if steps > 0.0 {
            b += steps * period;
        }
        let mut guard = 0;
        while b < limit && guard < 8 {
            b += period;
            guard += 1;
        }
    }
    b
}

/// Start index of the first run of at least `len` values at or above `thr`.
pub(super) fn first_run(v: &[f32], thr: f32, len: usize) -> Option<usize> {
    let mut run = 0usize;
    for (i, &x) in v.iter().enumerate() {
        if x >= thr {
            run += 1;
            if run >= len {
                return Some(i + 1 - run);
            }
        } else {
            run = 0;
        }
    }
    None
}

/// End index (exclusive) of the last run of at least `len` values at or
/// above `thr`.
pub(super) fn last_run_end(v: &[f32], thr: f32, len: usize) -> Option<usize> {
    let mut run = 0usize;
    let mut found = None;
    for (i, &x) in v.iter().enumerate() {
        if x >= thr {
            run += 1;
            if run >= len {
                found = Some(i + 1);
            }
        } else {
            run = 0;
        }
    }
    found
}
