//! Decides which moves are worth trying for a pair of tracks, plans each
//! one, and orders the results.

use super::context::{bass_arrival, Context};
use super::cost;
use super::refine::{finish, struck_beats};
use super::retime::Views;
use super::search::{entry_length, plan_scoped, tempo_ratio, Scope};
use super::util::*;
use super::{usable, Input, Settings};
use crate::sweeter::types::{Fade, Move, Plan};

/// A voice counts as held from this presence.
const HELD: f32 = 0.95;

/// Facts about the pair that the moves are built from.
struct Facts {
    d_out: f32,
    d_in: f32,
    /// Outgoing beat period, or half a second without a grid.
    period: f32,
    out_beat: bool,
    in_beat: bool,
    /// When the incoming track's rhythm (and bass) has arrived.
    arrival: f32,
    /// How long before its end the outgoing beat stops; -1 when it never
    /// shows.
    beat_tail: f32,
    /// Length of the outgoing track's quiet tail.
    quiet_tail: f32,
    /// Longest overlap that keeps the two voices apart.
    vocal_limit: f32,
    lead: f32,
}

fn facts(settings: &Settings, input: &Input, ctx: &Context) -> Facts {
    let out = input.outgoing;
    let inc = input.incoming;
    let period = if out.tail.beat_period > 0.0 { out.tail.beat_period } else { 0.5 };
    let in_beat = inc.head.beat_period > 0.0 && inc.head.beat_confidence >= 0.2;
    let out_beat = out.tail.beat_period > 0.0 && out.tail.beat_confidence >= 0.2;

    let mut arrival = if ctx.in_drop_index >= 0 {
        ctx.in_drop_index as f32 * HOP
    } else {
        ctx.in_rhythm.iter().position(|&x| x >= 0.4).map_or(0.0, |j| j as f32 * HOP)
    };
    if in_beat {
        arrival = arrival.max(bass_arrival(&inc.head));
    }
    let beat_tail =
        ctx.out_rhythm.iter().position(|&x| x >= 0.4).map_or(-1.0, |j| j as f32 * HOP);
    let quiet_thr = 0.25 * ctx.out_loud_pow;
    let quiet_tail =
        HOP * ctx.out_pow.iter().position(|&p| p >= quiet_thr).unwrap_or(ctx.out_pow.len()) as f32;

    let v_out = last_run_end(&out.tail.vocal, HELD, 6).map(|e| e as f32 * HOP + out.tail_start);
    let v_in = first_run(&inc.head.vocal, HELD, 6).map(|i| i as f32 * HOP);
    let vocal_limit = match (v_out, v_in) {
        (Some(o), Some(i)) => ((out.duration - o) + i - 0.3).max(0.0),
        _ => 1e9,
    };

    Facts {
        d_out: out.duration,
        d_in: inc.duration,
        period,
        out_beat,
        in_beat,
        arrival,
        beat_tail,
        quiet_tail,
        vocal_limit,
        lead: entry_length(settings, input),
    }
}

fn entry_starts(anchor: f32, lead: f32) -> Vec<f32> {
    [-0.75, 0.0, 0.75].iter().map(|d| (anchor - lead + d).max(0.0)).collect()
}

/// Whether there is a vocal-free pocket of 0.3 s within a second of `t` in
/// the outgoing tail.
fn vocal_pocket(input: &Input, t: f32) -> bool {
    let out = input.outgoing;
    let vocal = &out.tail.vocal;
    let mut run = 0;
    let mut u = t - 1.0;
    while u <= t + 1.0 {
        let idx = lround((u - out.tail_start) / HOP);
        let held = idx >= 0 && (idx as usize) < vocal.len() && vocal[idx as usize] >= HELD;
        if held {
            run = 0;
        } else {
            run += 1;
            if run >= 6 {
                return true;
            }
        }
        u += HOP;
    }
    false
}

/// A beat-matched blend: the incoming track rides under the outgoing one and
/// takes over at a phrase.
fn blend_scope(settings: &Settings, input: &Input, ctx: &Context, f: &Facts, r_eff: f32) -> Scope {
    let out = input.outgoing;
    let inc = input.incoming;
    let p = f.period;

    let vocal_in = first_run(&inc.head.vocal, HELD, 40).map(|i| i as f32 * HOP);
    let pre_vocal = match vocal_in {
        Some(v) => settings.pre_vocal_anchor && v >= 4.0 && ctx.in_bassiness >= 0.5,
        None => false,
    };
    let mut x = match vocal_in {
        Some(v) if pre_vocal => v,
        _ => {
            let x = (8.0 * p).max(f.arrival);
            inc.phrases.iter().copied().find(|&b| b >= x - 0.05).unwrap_or(x)
        }
    };
    x /= r_eff;

    let beat_end = if f.beat_tail > 0.0 { f.d_out - f.beat_tail } else { f.d_out };
    let vocal_end = out
        .tail
        .vocal
        .iter()
        .rposition(|&v| v >= HELD)
        .map_or(-1.0, |i| (i + 1) as f32 * HOP + out.tail_start);
    let pick = |marks: &[f32]| {
        let mut found = None;
        for &t in marks {
            let d = (f.d_out - t) / r_eff;
            if d >= 2.0 * p
                && d <= 32.0 * p
                && t <= beat_end + 0.05
                && d + x <= settings.max_overlap
                && (vocal_end < 0.0 || vocal_end <= t || vocal_pocket(input, t))
            {
                found = Some(t);
            }
        }
        found
    };
    let mut boundary = pick(&out.sections).or_else(|| pick(&out.phrases));
    if boundary.is_none() && vocal_end > 0.0 {
        let m = 2.0 * p * r_eff;
        if f.d_out - vocal_end < m {
            boundary = Some(f.d_out - m);
        }
    }
    let (min, max) = match boundary {
        Some(b) => {
            let c = (f.d_out - b) / r_eff + x;
            (c - p, c + p)
        }
        None => (2.0 * p + x, 32.0 * p + x),
    };
    let mut sc = Scope::new(Move::Blend, min, max);
    sc.entry = true;
    sc.entry_out = true;
    sc.late_out_only = true;
    sc.entry_starts = entry_starts(x, f.lead);
    sc
}

fn intro_mix_at_arrival(f: &Facts, anchor: f32, to_intro: bool) -> Scope {
    let (min, max) = if to_intro {
        (anchor + f.beat_tail, anchor + f.beat_tail + 8.0 * f.period)
    } else {
        (anchor + (f.quiet_tail - 2.0).max(0.0), anchor + f.quiet_tail + 6.0)
    };
    let mut sc = Scope::new(Move::IntroMix, min, max);
    sc.entry = true;
    sc.entry_out = true;
    sc.entry_starts = entry_starts(anchor, f.lead);
    sc
}

/// Intro mix over an outgoing tail that has lost its beat. Returns the scope
/// and whether it may be stretched.
fn intro_mix_over_tail(f: &Facts, r: f32, stretched: bool) -> (Scope, bool) {
    let (min, stretch) = if !f.in_beat || f.arrival <= 0.0 {
        (0.5 * f.beat_tail, false)
    } else {
        let a = if stretched { f.arrival / r } else { f.arrival };
        ((a + f.beat_tail - f.period).max(0.5 * f.beat_tail), stretched)
    };
    let max = (min + 8.0 * f.period).max(f.beat_tail + 4.0);
    let mut sc = Scope::new(Move::IntroMix, min, max);
    sc.entry = true;
    sc.entry_out = true;
    (sc, stretch)
}

/// Whether the incoming track starts close to its body loudness. The cases
/// with a level at the floor are an assumption about what was intended.
fn incoming_starts_loud(ctx: &Context) -> bool {
    let n = ctx.in_pow.len().min(20);
    if n == 0 {
        return true;
    }
    let start_db = db(ctx.in_pow[..n].iter().sum::<f32>() / n as f32 + EPS);
    let body_db = db(ctx.in_loud_pow + EPS);
    match (start_db > FLOOR_DB, body_db > FLOOR_DB) {
        (true, true) => body_db - 10.0 < start_db,
        (false, true) => body_db - 10.0 < FLOOR_DB,
        _ => true,
    }
}

/// The outgoing track fades away on its own and the incoming one starts
/// over its quiet tail.
fn outro_mix_scope(input: &Input, ctx: &Context, f: &Facts) -> Scope {
    let out = input.outgoing;
    let q = f.quiet_tail;
    let loud = incoming_starts_loud(ctx);
    let window = out.duration - out.tail_start;
    let late_hit = struck_beats(&out.tail).iter().any(|&s| window - s < q - 1.0);
    // Assumption: "the last frames of the outgoing voice" are read from the
    // end-aligned curve, which is what the rest of the planner uses.
    let frames = (lround(q / HOP).max(0) as usize).min(ctx.out_vocal.len());
    let late_voice = first_run(&ctx.out_vocal[..frames], HELD, 20).is_some();
    let clean = !late_hit && !late_voice;
    let lo = if clean { (q - 1.0).max(0.6 * q) } else { 0.6 * q };
    let hi = (q + 2.0).min(f.vocal_limit).min(0.5 * f.d_in.min(f.d_out));
    let mut sc = Scope::new(Move::OutroMix, lo.min(hi - 0.5), hi);
    sc.pair_plain = !loud;
    sc.pair_out = true;
    sc.entry_out = true;
    sc.in_starts_loud = loud;
    sc
}

/// A cut on the phrase where the outgoing beat ends.
fn cut_scope(input: &Input, f: &Facts) -> Scope {
    let out = input.outgoing;
    let limit = f.d_out - f.beat_tail + 0.05;
    let mut b = out.phrases.iter().copied().filter(|&t| t <= limit).last().unwrap_or(-1.0);
    if b < out.tail_start {
        b = f.d_out - f.beat_tail;
    }
    let arrival = if f.arrival <= 0.2 { 0.0 } else { f.arrival };
    let c = (f.d_out - b) + arrival;
    let mut sc = Scope::new(Move::Cut, c - 0.1, c + 0.1);
    sc.pair_plain = true;
    sc.pair_in = true;
    sc.pair_out = true;
    sc.entry = true;
    sc.entry_out = true;
    let out_fade = Fade { start: (arrival - 0.15).max(0.0), length: 0.15, floor: 0.0, style: 0 };
    let in_fade = if arrival <= 0.2 {
        Fade::default()
    } else {
        Fade { start: arrival - 0.15, length: 0.15, floor: 0.0, style: 0 }
    };
    sc.pairs.push((out_fade, in_fade));
    sc
}

fn segue_scope() -> Scope {
    let mut sc = Scope::new(Move::Segue, 0.0, 1.0);
    sc.pair_plain = true;
    sc.pair_out = true;
    sc.entry_out = true;
    sc
}

fn crossfade_scope(f: &Facts) -> Scope {
    let (h, lo) = if f.out_beat { (2.0 * f.period, 4.0 * f.period) } else { (1.5, 3.0) };
    let m = (f.quiet_tail + h).min(f.vocal_limit).max(lo);
    let mut sc = Scope::new(Move::Crossfade, lo, m + 2.0);
    sc.pair_in = true;
    sc.pair_out = true;
    sc.entry_out = true;
    sc
}

/// The moves to try, in priority order, each with whether it may stretch.
fn scopes(settings: &Settings, input: &Input, ctx: &Context) -> Vec<(Scope, bool)> {
    let f = facts(settings, input, ctx);
    let both_beat = f.in_beat && f.out_beat;
    let conf = input.outgoing.tail.beat_confidence.min(input.incoming.head.beat_confidence);
    let r = tempo_ratio(settings, input);
    let mut list: Vec<(Scope, bool)> = Vec::new();
    let to_intro;

    if both_beat && conf >= 0.2 && (r - 1.0).abs() <= settings.max_stretch {
        let r_eff = if (r - 1.0).abs() <= 0.005 {
            1.0
        } else if settings.ramps {
            (1.0 + r) / 2.0
        } else {
            r
        };
        list.push((blend_scope(settings, input, ctx, &f, r_eff), true));
        to_intro = f.beat_tail >= 4.0;
        if f.arrival >= 2.0 {
            list.push((intro_mix_at_arrival(&f, f.arrival / r_eff, to_intro), true));
        } else if f.beat_tail >= 4.0 {
            list.push(intro_mix_over_tail(&f, r, true));
        }
    } else {
        // Only an outgoing beat grid promotes the intro mix, but the mix
        // over the tail is tried whenever the rhythm stops early enough,
        // grid or not.
        to_intro = f.out_beat && f.beat_tail >= 4.0;
        if f.arrival >= 2.0 {
            list.push((intro_mix_at_arrival(&f, f.arrival, to_intro), false));
        } else if f.beat_tail >= 4.0 {
            list.push(intro_mix_over_tail(&f, 1.0, false));
        }
    }

    if f.quiet_tail >= 3.0 {
        list.push((outro_mix_scope(input, ctx, &f), false));
    }
    if f.out_beat && f.beat_tail >= 2.0 {
        list.push((cut_scope(input, &f), false));
    }
    list.push((segue_scope(), false));
    list.push((crossfade_scope(&f), false));

    if to_intro {
        if let Some(at) = list.iter().position(|(sc, _)| sc.mv == Move::IntroMix) {
            let item = list.remove(at);
            list.insert(0, item);
        }
    }
    list
}

/// Plans every applicable move, refines each plan, and puts the preferred
/// one first. The rest stay in priority order.
pub(super) fn candidates(settings: &Settings, input: &Input) -> Vec<Plan> {
    let views = Views::new(settings, input);
    let mut plans = unfinished(&views);
    plans.iter_mut().for_each(|p| finish(&views, p));
    plans
}

/// The preferred one of [`candidates`], without refining the others.
pub(super) fn preferred(views: &Views) -> Option<Plan> {
    let mut first = unfinished(views).into_iter().next()?;
    finish(views, &mut first);
    Some(first)
}

/// The candidates before they are refined, which changes neither what they
/// cost nor which checks they pass.
fn unfinished(views: &Views) -> Vec<Plan> {
    let (settings, input) = (views.settings, &views.input);
    if !usable(input) {
        return Vec::new();
    }
    let ctx = views.recorded();
    let both_beat = {
        let (t, h) = (&input.outgoing.tail, &input.incoming.head);
        t.beat_period > 0.0
            && t.beat_confidence >= 0.2
            && h.beat_period > 0.0
            && h.beat_confidence >= 0.2
    };
    let mut plans: Vec<Plan> = Vec::new();
    for (scope, allow_stretch) in scopes(settings, input, ctx) {
        let mut p = plan_scoped(views, &scope, allow_stretch);
        if p.kind == "none" || p.kind.is_empty() || !cost::total(settings, &p).is_finite() {
            continue;
        }
        // Optional second try with a shaped incoming fade.
        if both_beat
            && settings.shaped_fade_retry
            && ctx.sync < 0.5
            && !p.ramps
            && (p.rate - 1.0).abs() < 0.005
            && (scope.pair_in || scope.entry)
            && scope.pairs.is_empty()
        {
            let mut shaped = scope.clone();
            shaped.in_style = 3;
            let alt = plan_scoped(views, &shaped, allow_stretch);
            if alt.kind != "none"
                && alt.in_fade.length > 0.0
                && alt.checks.failures() <= p.checks.failures()
                && cost::total(settings, &alt) < cost::total(settings, &p)
            {
                p = alt;
            }
        }
        plans.push(p);
    }

    // The first plan in priority order within tolerance of the best wins;
    // plans that pass every check are preferred when there are any.
    let any_clean = plans.iter().any(|p| p.checks.failures() == 0);
    let eligible = |p: &Plan| !any_clean || p.checks.failures() == 0;
    let best = plans
        .iter()
        .filter(|p| eligible(p))
        .map(|p| cost::total(settings, p))
        .fold(f32::INFINITY, f32::min);
    let chosen = plans
        .iter()
        .position(|p| eligible(p) && cost::total(settings, p) <= best + settings.candidate_tolerance);
    if let Some(at) = chosen {
        let p = plans.remove(at);
        plans.insert(0, p);
    }
    plans
}
