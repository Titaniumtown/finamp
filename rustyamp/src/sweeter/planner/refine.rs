//! Finishing touches on a chosen plan: the incoming mid dip, a small shift
//! so drum hits line up, a mid-band swap when two voices would meet, and
//! lifts where the held-down incoming track would leave a hole.

use super::curves::curves;
use super::retime::Views;
use super::util::*;
use super::{usable, Input};
use crate::sweeter::types::{EdgeProfile, Lift, Plan, Side, FINE_STEP_SECS};

const FINE: f32 = FINE_STEP_SECS;
const HELD: f32 = 0.95;

/// The beats of a profile's grid that actually carry an onset, in seconds
/// from the start of the profile.
pub(super) fn struck_beats(p: &EdgeProfile) -> Vec<f32> {
    if p.beats.is_empty() || p.struck.is_empty() {
        return Vec::new();
    }
    let last = p.struck.len() as i64 - 1;
    let strengths: Vec<f32> = p
        .beats
        .iter()
        .map(|&b| {
            let lo = (((b - 0.04) / FINE).floor() as i64).max(0);
            let hi = (((b + 0.04) / FINE).ceil() as i64).min(last);
            let mut best = 0.0f32;
            let mut i = lo;
            while i <= hi {
                best = best.max(p.struck[i as usize]);
                i += 1;
            }
            best
        })
        .collect();
    let mut sorted = strengths.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let reference = sorted[(3 * sorted.len() / 4).min(sorted.len() - 1)] / 3.0;
    p.beats
        .iter()
        .zip(&strengths)
        .filter(|(_, &s)| s >= reference && s > 0.05)
        .map(|(&b, _)| b)
        .collect()
}

/// Reads a 5 ms curve at a time, interpolating; zero outside it.
fn fine_at(v: &[f32], secs: f32) -> f32 {
    let x = secs / FINE;
    let k = x.floor();
    if k >= 0.0 && (k as usize) + 1 < v.len() {
        let k = k as usize;
        v[k] + (v[k + 1] - v[k]) * (x - k as f32)
    } else {
        0.0
    }
}

/// Cross-correlates the two tracks' hits over the audible part of the
/// overlap, within a quarter beat either way. Returns the shift (seconds to
/// add to the overlap) of a clear peak, or 0.
fn hit_nudge(views: &Views, plan: &Plan) -> f32 {
    let input = &views.input;
    let out = input.outgoing;
    let inc = input.incoming;
    let ov = plan.overlap;
    let period = out.tail.beat_period;
    let (out_hits, in_hits) = (&out.tail.struck, &inc.head.struck);
    if !(period > 0.0) || !(ov >= 1.0) || out_hits.is_empty() || in_hits.is_empty() {
        return 0.0;
    }
    let q = 0.25 * period;
    let span = (2.0 * q + ov) / FINE;
    // Assumption: an absurdly long span (bad period or overlap) is not worth
    // correlating.
    if !span.is_finite() || span > 2_000_000.0 {
        return 0.0;
    }
    let n = span as usize;
    let time = |i: usize| i as f32 * FINE - q;

    // Track positions heard at each sample.
    let mut out_env = vec![0.0f32; n];
    let (mut prev, mut acc) = (ov, 0.0f32);
    for i in (0..n).rev() {
        let t = time(i);
        let pos = if t > ov {
            out.duration + (t - ov)
        } else {
            acc += plan.outgoing_rate_at((prev + t) * 0.5) * (prev - t);
            prev = t;
            out.duration - acc
        };
        out_env[i] = fine_at(out_hits, pos - out.tail_start);
    }
    let mut in_env = vec![0.0f32; n];
    let mut pos = 0.0f32;
    for i in 0..n {
        let t = time(i);
        in_env[i] = fine_at(in_hits, pos);
        if t >= 0.0 {
            pos += plan.incoming_rate_at(t) * FINE;
        }
    }

    // Weight by how audible both tracks are.
    let c = curves(views, plan);
    if c.out_db.is_empty() || c.in_db.is_empty() {
        return 0.0;
    }
    let max_out = c.out_db.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let max_in = c.in_db.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let frames = c.out_db.len().min(c.in_db.len()) as i32;
    let mut weight = vec![0.0f32; n];
    for (i, w) in weight.iter_mut().enumerate() {
        let t = time(i);
        let k = lround(t / HOP);
        if t >= 0.0 && t <= ov && k >= 0 && k < frames {
            let a = clamp01((c.out_db[k as usize] - (max_out - 25.0)) / 10.0);
            let b = clamp01((c.in_db[k as usize] - (max_in - 25.0)) / 10.0);
            *w = a.min(b);
        }
    }

    let lags = (q / FINE) as i64;
    let count = (2 * lags + 1) as usize;
    let mut corr = vec![0.0f64; count];
    for (slot, lag) in (-lags..=lags).enumerate() {
        let mut sum = 0.0f64;
        for i in 0..n {
            let j = i as i64 + lag;
            if weight[i] > 0.0 && j >= 0 && (j as usize) < n {
                sum += (weight[i] * out_env[i] * in_env[j as usize]) as f64;
            }
        }
        corr[slot] = sum;
    }
    let mut pk = 0usize;
    for (i, &v) in corr.iter().enumerate() {
        if v > corr[pk] {
            pk = i;
        }
    }
    let peak = corr[pk];
    let mut sorted = corr.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let median = sorted[count / 2];
    let centre = corr[lags as usize];
    let edge = (lags as f32 * 0.1) as usize;
    if pk < edge || pk + edge > count - 1 || 1.5 * median > peak || 1.2 * centre > peak {
        return 0.0;
    }
    (pk as i64 - lags) as f32 * FINE
}

/// Fallback shift from the grid beats that carry a hit: lands the first
/// incoming hit on, or one beat after, the last outgoing hit.
fn struck_nudge(input: &Input, plan: &Plan) -> f32 {
    let out = input.outgoing;
    if plan.ramps || (plan.rate - 1.0).abs() > 0.0005 {
        return 0.0;
    }
    let period = out.tail.beat_period;
    if !(period > 0.0) || !(out.tail.beat_confidence >= 0.2) {
        return 0.0;
    }
    let out_hits = struck_beats(&out.tail);
    let in_hits = struck_beats(&input.incoming.head);
    let (Some(&last_out), Some(&first_in)) = (out_hits.last(), in_hits.first()) else {
        return 0.0;
    };
    let x = plan.overlap - ((out.duration - out.tail_start) - last_out);
    if x - 0.02 >= first_in {
        return 0.0;
    }
    let d = first_in - x;
    if d > 2.0 * period {
        return 0.0;
    }
    let alt = d - period;
    let c = if alt.abs() < d.abs() { alt } else { d };
    if c.abs() > 0.35 || c.abs() < 0.02 {
        0.0
    } else {
        c
    }
}

/// Position in the outgoing tail curves (fractional frame) heard at plan
/// time `t`, at the recorded tempo.
fn tail_index(input: &Input, overlap: f32, t: f32) -> f32 {
    let out = input.outgoing;
    (out.duration - out.tail_start) / HOP - (overlap - t) / HOP
}

fn held_at(vocal: &[f32], idx: f32) -> bool {
    idx >= 0.0 && idx < vocal.len() as f32 && vocal[idx as usize] >= HELD
}

/// Reads a level curve at a fractional frame, holding the ends.
fn level_at(v: &[f32], idx: f32) -> f32 {
    if idx < 0.0 || idx.is_nan() {
        v[0]
    } else {
        v[idx.min(v.len() as f32 - 1.0) as usize]
    }
}

/// When a held incoming voice arrives while the outgoing voice is still
/// audible, hand the mid band over just before it.
fn vocal_mid_swap(views: &Views, plan: &mut Plan) {
    let input = &views.input;
    let out = input.outgoing;
    let inc = input.incoming;
    let (out_vox, in_vox) = (&out.tail.vocal, &inc.head.vocal);
    let ov = plan.overlap;
    if out_vox.is_empty() || in_vox.is_empty() || !(ov > 0.0) {
        return;
    }
    let (out_lvl, in_lvl) = (&out.tail.level, &inc.head.level);

    // Start of the first second-long stretch of held incoming voice that is
    // at least half faded in and no more than 3 dB under the outgoing track.
    let mut run = 0usize;
    let mut found = None;
    for (i, &v) in in_vox.iter().enumerate() {
        let t = i as f32 * HOP;
        if t >= ov {
            break;
        }
        let gi = plan.gain_at(Side::Incoming, t);
        if v < HELD || gi * gi < 0.5 {
            run = 0;
            continue;
        }
        let in_db = if in_lvl.is_empty() {
            FLOOR_DB
        } else {
            input.in_gain_db + level_at(in_lvl, t / HOP) + 20.0 * gi.max(1e-6).log10()
        };
        let go = plan.gain_at(Side::Outgoing, t);
        let out_db = if out_lvl.is_empty() {
            FLOOR_DB - 3.0
        } else {
            input.out_gain_db + level_at(out_lvl, tail_index(input, ov, t))
                + 20.0 * go.max(1e-6).log10()
                - 3.0
        };
        if in_db < out_db {
            run = 0;
            continue;
        }
        run += 1;
        if run >= 20 {
            found = Some((i + 1 - run) as f32 * HOP);
            break;
        }
    }
    let Some(entry) = found else { return };

    // Is an outgoing voice audible from four seconds before that?
    let mut t = (entry - 4.0).max(0.0);
    if t >= ov {
        return;
    }
    loop {
        if plan.gain_at(Side::Outgoing, t) >= 0.3 && held_at(out_vox, tail_index(input, ov, t)) {
            break;
        }
        t += HOP;
        if t >= ov {
            return;
        }
    }

    let period = out.tail.beat_period;
    let length = if period > 0.0 { period.clamp(0.25, 0.75) } else { 0.25 };
    plan.mid_swap.enabled = true;
    plan.mid_swap.length = length;
    plan.mid_swap.centre = (entry - length).max(0.0);

    // If the outgoing voice is still held at that moment, wait for the end
    // of its phrase (a 0.3 s pause within six seconds), unless its bass has
    // already dropped out.
    let before_end = (ov - entry) / HOP;
    if !held_at(out_vox, tail_index(input, ov, entry)) {
        return;
    }
    let ctx = views.recorded();
    let u = if before_end > 0.0 { before_end as usize } else { 0 };
    if ctx.out_bass_gap.get(u).is_some_and(|&g| g >= 0.5) {
        return;
    }
    let limit = (entry + 6.0).min(ov);
    let mut cur = entry;
    let mut quiet = 0.0f32;
    while cur < limit {
        if held_at(out_vox, tail_index(input, ov, cur)) {
            quiet = 0.0;
        } else {
            quiet += HOP;
            if quiet >= 0.3 {
                plan.mid_swap.centre = cur - quiet;
                break;
            }
        }
        cur += HOP;
    }
}

/// Raises the incoming floor for a while wherever the outgoing track has
/// just dropped away and the held-down incoming track would leave a hole.
fn add_lifts(views: &Views, plan: &mut Plan) {
    let settings = views.settings;
    if !(plan.in_fade.length > 0.0) || !(plan.in_fade.floor > 0.0) || !(settings.max_lift_db > 0.0)
    {
        return;
    }
    let stretched = plan.ramps || (plan.rate - 1.0).abs() > 0.0005 || plan.rate.is_nan();
    let input = if stretched { views.matched_input() } else { views.input };
    let out_lvl = &input.outgoing.tail.level;
    let in_lvl = &input.incoming.head.level;
    if out_lvl.is_empty() || in_lvl.is_empty() {
        return;
    }
    let ov = plan.overlap;
    let frames = (plan.in_fade.start + plan.in_fade.length).min(ov) / HOP;
    if !(frames > 3.0) || frames > 1_000_000.0 {
        return;
    }
    let n = frames as usize;
    if n <= 3 {
        return;
    }

    let mut out_pow = Vec::with_capacity(n);
    let mut in_pow = Vec::with_capacity(n);
    for i in 0..n {
        let t = i as f32 * HOP;
        let go = plan.gain_at(Side::Outgoing, t);
        let gi = plan.gain_at(Side::Incoming, t);
        out_pow.push(
            go * go * power(input.out_gain_db + level_at(out_lvl, tail_index(&input, ov, t))),
        );
        in_pow.push(gi * gi * power(input.in_gain_db + level_at(in_lvl, t / HOP)));
    }
    let smooth = |v: &[f32]| -> Vec<f32> {
        (0..n)
            .map(|i| {
                let lo = i.saturating_sub(5);
                let hi = (i + 5).min(n - 1);
                let mean = v[lo..=hi].iter().map(|&p| p as f64).sum::<f64>() / (hi + 1 - lo) as f64;
                db_floor(mean as f32)
            })
            .collect()
    };
    let out_s = smooth(&out_pow);
    let in_s = smooth(&in_pow);

    let cap = (-10.0 * plan.in_fade.floor.log10()).min(settings.max_lift_db);
    let mut want = vec![0.0f32; n];
    for i in 0..n {
        let peak = out_s[i.saturating_sub(80)..=i].iter().copied().fold(FLOOR_DB, f32::max);
        let mix = db_floor(power(out_s[i]) + power(in_s[i]));
        if peak - mix >= 7.0 {
            let v = (peak - 6.0) - in_s[i];
            want[i] = if v < 0.0 { 0.0 } else { cap.min(v) };
        }
    }

    plan.lifts.clear();
    let mut i = 0;
    while i < n {
        if want[i] < 2.0 {
            i += 1;
            continue;
        }
        let start = i;
        let mut last = i;
        let mut most = 0.0f32;
        let mut j = i;
        loop {
            if want[j] >= 2.0 {
                last = j;
                most = most.max(want[j]);
            }
            // Short dips below the threshold are bridged.
            if (j + 1) - last > 10 || j + 1 >= n {
                break;
            }
            j += 1;
        }
        let end = last + 1;
        if last - start > 8 {
            let begin = (start as f32 * HOP - 0.4).max(0.0);
            plan.lifts.push(Lift {
                start: begin,
                length: (end as f32 * HOP + 0.4) - begin,
                db: most,
            });
        }
        i = end;
    }
}

/// Applies every enabled refinement to a plan, in a fixed order.
pub(super) fn finish(views: &Views, plan: &mut Plan) {
    let (settings, input) = (views.settings, &views.input);
    if plan.in_fade.length > 0.0 && plan.in_fade.floor > 0.0 && plan.in_fade.style == 0 {
        plan.in_mid_dip_db = settings.mid_dip_db;
    }
    let ok = usable(input);
    if settings.hit_nudge && ok {
        let shift = hit_nudge(views, plan);
        plan.nudge = shift;
        plan.overlap += shift;
    }
    if (!settings.hit_nudge || ok) && settings.struck_nudge && ok && plan.nudge == 0.0 {
        let shift = struck_nudge(input, plan);
        plan.nudge = shift;
        plan.overlap = (plan.overlap + shift).max(0.0);
    }
    if !ok {
        return;
    }
    if settings.vocal_mid_swap {
        vocal_mid_swap(views, plan);
    }
    if settings.lifts {
        add_lifts(views, plan);
    }
}
