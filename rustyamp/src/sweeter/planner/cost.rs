//! Scores one way of meeting two tracks: an overlap length plus a fade on
//! each side. Walks the transition frame by frame and fills in the cost
//! terms, the checks, the bass swap and the label of the plan.

use super::context::Context;
use super::timeline::{out_db, Timeline};
use super::util::*;
use super::{Input, Settings};
use crate::sweeter::types::{Fade, Plan, Side};

/// Index of each cost term in `Plan::costs`.
pub(super) mod term {
    pub const LEVEL_HOLE: usize = 0;
    pub const TOO_LOUD: usize = 1;
    pub const FAST_DROP: usize = 2;
    pub const FAST_RISE: usize = 3;
    pub const MASKING: usize = 4;
    pub const VOCAL_CLASH: usize = 5;
    pub const BASS_CLASH: usize = 6;
    pub const BEAT_HOLE: usize = 7;
    pub const CONTENT_LOST: usize = 8;
    pub const EXPENDABLE_LOST: usize = 9;
    pub const RIDE_LOST: usize = 10;
    pub const DOWNBEAT_PHASE: usize = 11;
    pub const ABRUPT_HANDOVER: usize = 12;
    pub const BEAT_CLASH: usize = 13;
    pub const STRETCH: usize = 14;
    pub const OVERLAP_LENGTH: usize = 15;
    pub const BEAT_MISALIGN: usize = 16;
    pub const SECTION_ALIGN: usize = 17;
    pub const LANDMARK_ALIGN: usize = 18;
    pub const LINGERS: usize = 19;
}

/// Everything an evaluation reads besides the overlap and the fades.
pub(super) struct Env<'a> {
    pub settings: &'a Settings,
    pub input: &'a Input<'a>,
    pub ctx: &'a Context,
}

/// Buffers reused between evaluations.
#[derive(Default)]
pub(super) struct Scratch {
    mix_pow: Vec<f32>,
    mix_db: Vec<f32>,
    /// Running sum of `mix_pow`.
    prefix: Vec<f64>,
    quiet_in: Vec<bool>,
    bass_out: Vec<f32>,
    bass_in: Vec<f32>,
}

/// Total cost of a plan under these settings.
pub(super) fn total(settings: &Settings, plan: &Plan) -> f32 {
    let mut c = plan.cost();
    if settings.penalize_failed_checks {
        c += 2.0 * plan.checks.failures() as f32;
    }
    c
}

/// Index of the entry of `list` nearest to `x`, stopping at the first local
/// minimum.
fn nearest(list: &[f32], x: f32) -> f32 {
    let mut j = 0;
    while j + 1 < list.len() && (list[j + 1] - x).abs() <= (list[j] - x).abs() {
        j += 1;
    }
    list[j]
}

/// How audible a level is against its track's reference: 0 at 25 dB below,
/// 1 from 10 dB below.
fn audibility(pow: f32, reference: f32) -> f32 {
    let lv = db(pow + EPS);
    let rf = db(reference + EPS);
    if lv <= FLOOR_DB && rf <= FLOOR_DB {
        1.0
    } else {
        clamp01((25.0 + lv.max(FLOOR_DB) - rf.max(FLOOR_DB)) / 15.0)
    }
}

/// How much one outgoing beat and one incoming beat clash when they do not
/// land together.
fn beat_pair(env: &Env, plan: &Plan, n: i32, t_out: f32, t_in: f32) -> f32 {
    let w = clamp01(((t_in - t_out).abs() - 0.035) / 0.065);
    if w <= 0.0 {
        return 0.0;
    }
    let ctx = env.ctx;
    let share = env.settings.clash_share;
    let o = n - lround(t_out / HOP);
    let calm = out_at(&ctx.out_calm, o);
    let i = lround(t_in / HOP);
    let g = plan.gain_at(Side::Incoming, t_in);
    let heard_in = audibility(g * g * in_at(&ctx.in_pow, i), ctx.in_loud_pow)
        * plan.clash_share_at(Side::Incoming, t_in, share);
    let g = plan.gain_at(Side::Outgoing, t_out);
    let heard_out = audibility(g * g * out_at(&ctx.out_pow, o), ctx.out_loud_pow)
        * plan.clash_share_at(Side::Outgoing, t_out, share);
    heard_in.min(heard_out) * w * (1.0 - calm)
}

/// Sum of beat-pair clashes across the overlap.
fn beat_misalignment(env: &Env, tl: &Timeline, plan: &Plan, out_per: f32, in_per: f32) -> f32 {
    let (outs, ins) = (&tl.out_beats, &tl.in_beats);
    if outs.is_empty() || ins.is_empty() {
        return 0.0;
    }
    let n = tl.n;
    let r = out_per.max(in_per) / out_per.min(in_per).max(1e-6);
    let mut sum = 0.0f32;
    if (r - r.round()).abs() < 0.05 {
        for &o in outs {
            sum += beat_pair(env, plan, n, o, nearest(ins, o));
        }
        return sum;
    }
    let stride = if (2.0 * r - (2.0 * r).round()).abs() < 0.1 {
        2
    } else if (3.0 * r - (3.0 * r).round()).abs() < 0.15 {
        3
    } else if (4.0 * r - (4.0 * r).round()).abs() < 0.2 {
        4
    } else {
        1
    };
    let out_is_slow = out_per > in_per;
    let (slow, fast) = if out_is_slow { (outs, ins) } else { (ins, outs) };
    let mut start = 0;
    let mut best = f32::INFINITY;
    let candidates = stride.min(slow.len());
    if candidates >= 2 {
        for (idx, &s) in slow.iter().enumerate().take(candidates) {
            let d = (nearest(fast, s) - s).abs();
            if d < best {
                best = d;
                start = idx;
            }
        }
    }
    let mut idx = start;
    while idx < slow.len() {
        let s = slow[idx];
        let f = nearest(fast, s);
        sum += if out_is_slow {
            beat_pair(env, plan, n, s, f)
        } else {
            beat_pair(env, plan, n, f, s)
        };
        idx += stride;
    }
    sum
}

/// Label for a plan with no fade on either side.
fn unfaded_kind(ctx: &Context, overlap: f32) -> &'static str {
    if overlap < 0.5 {
        return "segue";
    }
    let at = |v: &[f32]| if v.is_empty() { 0.0 } else { v[6.min(v.len() - 1)] };
    let out_loud = at(&ctx.out_pow) > 0.25 * ctx.out_loud_pow;
    let in_loud = at(&ctx.in_pow) > 0.25 * ctx.in_loud_pow;
    match (out_loud, in_loud) {
        (true, true) => "cut",
        (true, false) => "pre-roll",
        (false, true) => "drop",
        (false, false) => "natural",
    }
}

/// Evaluates one overlap and fade pair. When the running cost can no longer
/// beat `cost_bound` (and the level-related part exceeds `core_bound`) the
/// evaluation stops early and returns a plan with infinite cost and an empty
/// label.
pub(super) fn evaluate(
    env: &Env,
    tl: &Timeline,
    out_fade: Fade,
    in_fade: Fade,
    cost_bound: f32,
    core_bound: f32,
    scratch: &mut Scratch,
) -> Plan {
    let s = env.settings;
    let ctx = env.ctx;
    let out = env.input.outgoing;
    let inc = env.input.incoming;
    let n = tl.n;
    let overlap = n as f32 * HOP;
    let out_per = out.tail.beat_period;
    let in_per = inc.head.beat_period;
    let both_beat = out_per > 0.0 && in_per > 0.0;
    let rhythm_bass = ctx.rhythm_bass;
    let sync = ctx.sync;
    let rhythmic = rhythm_bass >= 0.5 && ctx.matched >= 0.5;
    let (out_len, in_len, in_floor) = (out_fade.length, in_fade.length, in_fade.floor);
    let ride = in_floor > 0.0 && out_len > 0.0;
    let fades = (out_len > 0.0) as i32 as f32 + (in_len > 0.0) as i32 as f32;
    let (ref_out, ref_in) = (ctx.out_loud_pow, ctx.in_loud_pow);
    let floor_db = ctx.silence_db;

    let mut plan = Plan { overlap, out_fade, in_fade, ..Default::default() };
    plan.checks.beat_gap_scale = if out_per > 0.0 { out_per } else { 0.0 };

    scratch.mix_pow.clear();
    scratch.mix_db.clear();
    scratch.quiet_in.clear();
    scratch.bass_out.clear();
    scratch.bass_in.clear();

    // Running sums, unweighted.
    let mut hole_sum = 0.0f32;
    let mut level_hole = 0.0f32;
    let mut too_loud = 0.0f32;
    let mut fast_drop = 0.0f32;
    let mut fast_rise = 0.0f32;
    let mut masking = 0.0f32;
    let mut vocal_clash = 0.0f32;
    let mut content_lost = 0.0f32;
    let mut expendable_lost = 0.0f32;
    let mut ride_lost = 0.0f32;
    let mut beat_clash = 0.0f32;
    let mut lingers = 0.0f32;

    let mut hole_run = 0.0f32;
    let mut gap_run = 0.0f32;
    let mut prev_mix_db: Option<f32> = None;
    let mut prev_in_db: Option<f32> = None;
    let mut t10: Option<f32> = None;
    let mut t90: Option<f32> = None;
    let mut t_half: Option<f32> = None;
    let mut last_out_beat = -1e9f32;
    let mut first_in_beat = 1e9f32;

    let outgoing = tl.faded(ctx, &plan, Side::Outgoing);
    let incoming = tl.faded(ctx, &plan, Side::Incoming);
    for (at, f) in (tl.first..=tl.last).enumerate() {
        let t = f as f32 * HOP;
        let o = n - f;
        let (g_out2, g_in2) = (outgoing.gain2[at], incoming.gain2[at]);
        let (p_out, p_in) = (outgoing.pow[at], incoming.pow[at]);
        let (db_out, db_in) = (outgoing.db[at], incoming.db[at]);
        // Is either track carrying an audible beat here?
        let (a_out, a_in) = (outgoing.beat[at], incoming.beat[at]);
        let beat = a_out.max(a_in);
        hole_sum += (0.6 - beat).max(0.0) * HOP / 0.6;
        if rhythmic {
            hole_run = if beat < 0.3 { hole_run + HOP } else { 0.0 };
            plan.checks.beat_gap = plan.checks.beat_gap.max(hole_run);
            if f <= n && a_out >= 0.3 {
                last_out_beat = t;
            }
            if f >= 0 && first_in_beat > 1e8 && a_in >= 0.3 {
                first_in_beat = t;
            }
        }
        if f < -60 || f > n + 60 {
            continue;
        }

        let out_p = out_at(&ctx.out_pow, o);
        let in_p = in_at(&ctx.in_pow, f);

        // Give up when this evaluation can no longer win.
        if cost_bound <= f32::MAX && (f & 7) == 0 {
            let core = s.w_masking * masking
                + s.w_too_loud * too_loud
                + s.w_fast_drop * fast_drop
                + s.w_fast_rise * fast_rise;
            let mut partial = hole_sum * s.w_beat_hole * rhythm_bass
                + s.w_level_hole * level_hole
                + core
                + s.w_lingers * lingers
                + s.w_vocal_clash * vocal_clash
                + s.w_content_lost * content_lost
                + fades * s.fade_fixed_cost
                + s.w_expendable_lost * expendable_lost
                + s.w_beat_clash * rhythm_bass * beat_clash
                + s.w_overlap_length * overlap;
            if ride {
                partial += (0.5 + ride_lost) * s.w_ride_lost;
            }
            if partial > cost_bound + 0.002 && core > core_bound {
                plan.costs[term::MASKING] = f32::INFINITY;
                return plan;
            }
        }

        let in_overlap = f >= 0 && f < n;
        let calm = out_at(&ctx.out_calm, o);
        let bass_gap = out_at(&ctx.out_bass_gap, o);

        // Both beats audible at once.
        let mut locked = 0.0f32;
        if rhythm_bass > 0.0 && both_beat && in_overlap {
            let x = (1.0 - calm) * a_out;
            let y = x.min(plan.clash_share_at(Side::Incoming, t, s.clash_share) * a_in);
            let w = ((y - 0.05) * 4.0).min(1.0);
            if w > 0.0 {
                let ph = tl.phase_error(f);
                beat_clash +=
                    w * HOP * ((1.0 - sync) * s.unsynced_clash_rate + 2.0 * sync * ph);
                if w >= 0.5 && (sync < 0.5 || ph > 0.15) {
                    plan.checks.off_beat += HOP;
                }
                locked = w * sync * (1.0 - ph / 0.15).max(0.0);
            }
        }

        // Where the handover happens.
        let sum = p_out + p_in;
        let share = p_in / sum.max(1e-12);
        if t10.is_none() && share >= 0.1 {
            t10 = Some(t);
        }
        if t10.is_some() && t90.is_none() && share >= 0.9 {
            t90 = Some(t);
        }
        if t_half.is_none() && share >= 0.5 {
            t_half = Some(t);
        }
        let mix_db = if sum == p_out {
            db_out
        } else if sum == p_in {
            db_in
        } else {
            db_floor(sum)
        };
        scratch.mix_pow.push(sum);
        scratch.mix_db.push(mix_db);
        scratch.quiet_in.push(in_overlap && g_out2 < 0.9 && in_p < 0.25 * ref_in);

        // Silence.
        let alt = out_at(&ctx.out_fast_pow, o) * g_out2 + in_at(&ctx.in_fast_pow, f) * g_in2;
        // How far it is above silence makes no difference.
        let alt_db = if alt > ctx.heard_pow { f32::INFINITY } else { db_floor(alt) };
        gap_run = if mix_db.min(alt_db) < floor_db { gap_run + HOP } else { 0.0 };
        plan.checks.gap = plan.checks.gap.max(gap_run);

        // Level holes.
        let duck = 1.0 - g_out2;
        if f >= 0 && f < ctx.in_drop_index && p_out < 0.063 * ref_out {
            level_hole += HOP * ctx.in_bassiness * s.w_dead_air;
        } else if f < n
            && (n - f) <= ctx.out_tail_quiet_frames
            && f < ctx.in_lead_quiet_frames
            && out_p + in_p < 0.063 * ref_out.min(ref_in)
        {
            level_hole += HOP * s.w_dead_air;
        }
        let target = if f < n { floor_db + (ctx.quiet_db - floor_db) * duck } else { floor_db };
        level_hole += (target - mix_db).max(0.0) * HOP / 10.0;
        if in_overlap && ((n - f) <= ctx.out_tail_quiet_frames || g_out2 < 0.5) {
            let e = (floor_db - alt_db) - (floor_db - mix_db).max(0.0);
            level_hole += e.max(0.0) * 0.3 / 10.0;
        }

        too_loud += (mix_db - ctx.ceiling_db).max(0.0) * HOP / 3.0;

        // Level moving too fast, unless the incoming track itself moves so.
        let fl = ctx.slope_floor_db;
        let cur = fl.max(mix_db);
        let cur_in = fl.max(db_in);
        let lim = s.max_slope_db_per_sec;
        if let Some(prev) = prev_mix_db {
            let slope = (cur - prev) / HOP;
            let slope_in = match prev_in_db {
                Some(p) if p > fl => (cur_in - p) / HOP,
                _ => 0.0,
            };
            fast_drop += HOP
                * ((-slope - lim).max(0.0) / lim - (-slope_in - lim).max(0.0) / lim).max(0.0);
            fast_rise +=
                HOP * ((slope - lim).max(0.0) / lim - (slope_in - lim).max(0.0) / lim).max(0.0);
        }

        // Both tracks loud at once.
        let ro = (p_out / ref_out).min(1.0);
        let ri = (p_in / ref_in).min(1.0);
        masking += (1.0 - 0.6 * locked) * HOP * ro.min(ri) * (1.0 - calm);
        let both_heard = p_out > 0.0 && p_in > 0.0;
        if bass_gap > 0.0 && both_heard {
            masking += bass_gap * HOP * clamp01((db_out - db_in + 15.0) / 10.0) * a_in;
        }

        // Outgoing track hanging on after the handover.
        if t_half.is_some() && f < n && both_heard {
            let q = clamp01((db_out - db_in + 15.0) / 10.0);
            let h = duck.max(out_at(&ctx.out_falling, o));
            lingers += (1.0 - h) * HOP * q * (1.0 - calm) * (1.0 - bass_gap) * (1.0 - locked);
        }

        // Voices on top of each other.
        let v_in = in_at(&ctx.in_vocal, f);
        let v_out = out_at(&ctx.out_vocal, o);
        let intro = in_at(&ctx.in_introness, f);
        let clash = ((1.0 - 0.7 * intro) * ri * v_in).min(ro * v_out * (1.0 - 0.7 * bass_gap));
        vocal_clash += HOP * clash;
        if clash >= 0.3 {
            plan.checks.vocals += HOP;
        }

        // A solid incoming voice held down or muted.
        if f >= 0
            && (in_floor > 0.0 || incoming.gain[at] <= 0.0)
            && g_in2 < 0.25
            && v_in >= 0.95
            && (intro < 0.5 || in_at(&ctx.in_bass_entered, f) >= 0.5)
        {
            plan.checks.held_voice += HOP;
        }

        // Material lost under the fades.
        let worth = out_at(&ctx.out_presence, o) * (1.0 - calm);
        let long = if n < 1 || out_len <= 0.0 {
            0.0
        } else {
            clamp01((out_len / overlap - 0.6) / 0.3)
        };
        let mut cover = 0.0;
        let mut ducked = duck;
        if out_p > 0.0 && p_in > 0.0 {
            let c = clamp01((db_in - out_db(ctx, o)) / 10.0);
            cover = (1.0 - (1.0 - long) * calm) * c;
            ducked = duck * (1.0 - cover);
        }
        let lost = (cover * worth + ducked) * worth * HOP * (1.0 - bass_gap);
        if ride {
            ride_lost += lost;
        } else {
            content_lost += lost;
        }
        expendable_lost += HOP * duck * (out_p / ref_out).min(1.0) * bass_gap;
        let hidden = (1.0 - g_in2) * HOP;
        let hidden_intro = hidden * intro * (in_p / ref_in).min(1.0);
        let hidden_body = hidden * (1.0 - intro) * (4.0 * in_p / ref_in).min(1.0);
        if in_floor <= 0.0 {
            content_lost += hidden_intro + hidden_body;
        } else {
            let cheap = sync * ctx.in_bassiness;
            expendable_lost += hidden_intro + hidden_body * cheap;
            content_lost += hidden_body * (1.0 - cheap);
        }

        if in_overlap {
            scratch.bass_out.push(if ctx.out_bass_ref <= 0.0 {
                0.0
            } else {
                (1.0 - calm)
                    * (out_at(&ctx.out_bass_pow, o) * g_out2 / ctx.out_bass_ref).min(1.0)
            });
            scratch.bass_in.push(if ctx.in_bass_ref <= 0.0 {
                0.0
            } else {
                (in_at(&ctx.in_bass_pow, f) * g_in2 / ctx.in_bass_ref).min(1.0)
            });
        }

        if f >= 0 {
            prev_in_db = Some(cur_in);
        }
        prev_mix_db = Some(cur);
    }

    // Momentary dips: a frame far below both of its one-second neighbourhoods.
    let mix = &scratch.mix_pow;
    if mix.len() > 60 {
        let thr = ctx.out_loud_db.min(ctx.in_loud_db) - 8.0;
        let prefix = &mut scratch.prefix;
        prefix.clear();
        let mut acc = 0.0f64;
        prefix.push(acc);
        for &p in mix {
            acc += p as f64;
            prefix.push(acc);
        }
        let mut dip_run = 0.0f32;
        for i in 0..=mix.len() - 61 {
            let before = ((prefix[i + 20] - prefix[i]) / 20.0) as f32;
            let counts = s.w_momentary_dip > 0.0 && scratch.quiet_in[i + 30];
            // Nowhere near 12 dB (a factor of 15.8) below what came before.
            if !counts && 15.0 * (mix[i + 30] + EPS) > before + EPS {
                dip_run = 0.0;
                continue;
            }
            let after = db_floor(((prefix[i + 61] - prefix[i + 41]) / 20.0) as f32);
            let reference = db_floor(before).min(after);
            let mid = scratch.mix_db[i + 30];
            dip_run = if reference >= thr && mid < reference - 12.0 { dip_run + HOP } else { 0.0 };
            plan.checks.gap = plan.checks.gap.max(dip_run);
            if counts && reference >= thr {
                level_hole += HOP * s.w_momentary_dip * ((reference - mid) - 3.0).max(0.0) / 6.0;
            }
        }
    }

    if rhythmic && sync < 0.5 && last_out_beat > -1e8 && first_in_beat < 1e8 {
        plan.beat_takeover =
            first_in_beat - last_out_beat < (4.0 * plan.checks.beat_gap_scale).max(2.0);
    }

    // Bass: either both basses overlap, or the bass is swapped at the point
    // that loses the least.
    let frames = scratch.bass_out.len();
    if frames > 0 {
        let w_in = if in_floor > 0.0 { 0.25 } else { 1.0 };
        let mut total_out = 0.0f32;
        let mut common = 0.0f32;
        for i in 0..frames {
            total_out += HOP * scratch.bass_out[i];
            common += HOP * scratch.bass_out[i].min(scratch.bass_in[i]);
        }
        let mut best = total_out;
        let mut best_k = 0usize;
        let (mut sum_out, mut sum_in) = (0.0f32, 0.0f32);
        for k in 1..=frames {
            sum_out += HOP * scratch.bass_out[k - 1];
            sum_in += HOP * scratch.bass_in[k - 1];
            let c = (total_out - sum_out) + w_in * sum_in;
            if c < best {
                best = c;
                best_k = k;
            }
        }
        if !s.allow_bass_swap || common <= 0.5 * best + 0.05 {
            plan.costs[term::BASS_CLASH] = s.w_bass_clash * common;
        } else {
            plan.bass_swap.enabled = true;
            plan.bass_swap.centre = best_k as f32 * HOP;
            plan.costs[term::BASS_CLASH] = s.w_bass_clash * best * 0.5;
        }
    }

    plan.costs[term::LEVEL_HOLE] = s.w_level_hole * level_hole;
    plan.costs[term::TOO_LOUD] = s.w_too_loud * too_loud;
    plan.costs[term::FAST_DROP] = s.w_fast_drop * fast_drop;
    plan.costs[term::FAST_RISE] = s.w_fast_rise * fast_rise;
    plan.costs[term::MASKING] = s.w_masking * masking;
    plan.costs[term::VOCAL_CLASH] = s.w_vocal_clash * vocal_clash;
    plan.costs[term::BEAT_HOLE] = s.w_beat_hole * rhythm_bass * hole_sum;
    plan.costs[term::CONTENT_LOST] = s.w_content_lost * content_lost
        + s.fade_fixed_cost * fades
        + if in_len > 0.0 && in_fade.style != 0 { s.shaped_fade_cost } else { 0.0 };
    plan.costs[term::EXPENDABLE_LOST] = s.w_expendable_lost * expendable_lost;
    plan.costs[term::RIDE_LOST] = if ride { s.w_ride_lost * (0.5 + ride_lost) } else { 0.0 };
    plan.costs[term::BEAT_CLASH] = rhythm_bass * s.w_beat_clash * beat_clash;
    plan.costs[term::OVERLAP_LENGTH] = s.w_overlap_length * overlap;
    plan.costs[term::LINGERS] = s.w_lingers * lingers;

    // A handover too abrupt for beat-matched material.
    if ctx.matched > 0.0 {
        if let Some(a) = t10 {
            let b = t90.unwrap_or((n + 60) as f32 * HOP);
            let span = out_per * s.handover_beats;
            // Assumption: with no usable span the term is left at zero.
            if span > 0.0 {
                let v = (1.0 - (b - a) / span).max(0.0);
                plan.costs[term::ABRUPT_HANDOVER] = ctx.matched * s.w_abrupt_handover * v;
            }
        }
    }

    if s.w_beat_misalign > 0.0 && both_beat {
        plan.costs[term::BEAT_MISALIGN] =
            s.w_beat_misalign * beat_misalignment(env, tl, &plan, out_per, in_per);
    }

    // Structure: the handover should sit on a section boundary, and the
    // first incoming phrase should land on an outgoing phrase.
    if (s.w_section_align > 0.0 || s.w_landmark_align > 0.0) && out_per > 0.0 {
        let to_overlap = |track_time: f32| overlap - (out.duration - track_time);
        if s.w_section_align > 0.0 {
            if let Some(th) = t_half {
                let dist = |marks: &[f32], map: &dyn Fn(f32) -> f32| {
                    let nearest =
                        marks.iter().map(|&m| (map(m) - th).abs()).fold(f32::INFINITY, f32::min);
                    (0.25 * nearest / out_per).min(1.0)
                };
                let term_out = dist(&out.sections, &to_overlap);
                let term_in = dist(&inc.sections, &|m| m);
                plan.costs[term::SECTION_ALIGN] =
                    match (out.sections.is_empty(), inc.sections.is_empty()) {
                        (false, false) => s.w_section_align * (term_out + term_in) / 2.0,
                        (false, true) => s.w_section_align * term_out,
                        (true, false) => s.w_section_align * term_in,
                        (true, true) => 0.0,
                    };
            }
        }
        if s.w_landmark_align > 0.0 && !out.phrases.is_empty() {
            if let Some(&first) = inc.phrases.iter().find(|&&p| p >= 0.0) {
                if first <= overlap {
                    let d = out
                        .phrases
                        .iter()
                        .map(|&u| (to_overlap(u) - first).abs())
                        .fold(f32::INFINITY, f32::min);
                    plan.costs[term::LANDMARK_ALIGN] =
                        s.w_landmark_align * (0.5 * d / out_per).min(1.0);
                }
            }
        }
    }

    // Phase of the incoming anchor beat, weighted by how audible the
    // outgoing beat is in the second before it.
    plan.phase = tl.phase;
    if plan.phase >= 0.0 {
        let hi = lround(tl.anchor_beat / HOP);
        let mut heard = 0.0f32;
        for f in (hi - 20)..=hi {
            let o = n - f;
            if o <= 0 {
                continue;
            }
            let g = plan.gain_at(Side::Outgoing, f as f32 * HOP);
            let p = out_at(&ctx.out_pow, o) * g * g;
            let a = out_at(&ctx.out_rhythm, o);
            if a > 0.0 && p > 0.0 {
                heard = heard.max(a * clamp01((db(p / ref_out) + 20.0) / 20.0));
            }
        }
        let w = clamp01((heard - 0.05) * 4.0);
        let conf = out.tail.beat_confidence.min(inc.head.beat_confidence);
        plan.costs[term::DOWNBEAT_PHASE] = 2.0 * plan.phase * s.w_downbeat_phase * conf * w;
    }

    plan.kind = if in_len > 0.0 {
        match (in_floor > 0.0, out_len > 0.0) {
            (true, true) => "ride-cut",
            (true, false) => "ride",
            (false, true) => "blend",
            (false, false) => "fade-in",
        }
    } else if out_len > 0.0 {
        "fade-out"
    } else {
        unfaded_kind(ctx, overlap)
    }
    .to_string();
    plan
}
