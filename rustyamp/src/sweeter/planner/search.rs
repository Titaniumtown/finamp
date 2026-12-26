//! Searches overlap lengths and fade pairs for the cheapest plan, with or
//! without the restrictions of one move.

use super::context::{self, tempo_multiples, Context};
use super::cost::{self, evaluate, term, Env, Scratch};
use super::curves::{beats_heard_together, crossover_ramp};
use super::retime::{incoming_at_rate, ramped_pair};
use super::timeline::Timeline;
use super::util::*;
use super::{usable, Input, Settings};
use crate::sweeter::types::{Fade, Move, Plan};

/// Restricts the search to what one move allows.
#[derive(Clone, Debug)]
pub(super) struct Scope {
    pub mv: Move,
    /// Shortest overlap in seconds; zero or less means no limit.
    pub min: f32,
    /// Longest overlap in seconds; above a million means no limit.
    pub max: f32,
    /// Allow no fade on either side.
    pub pair_plain: bool,
    /// Allow pairs with an incoming fade.
    pub pair_in: bool,
    /// Allow pairs with an outgoing fade.
    pub pair_out: bool,
    /// Allow the incoming track to enter under a raised floor.
    pub entry: bool,
    /// Allow adding an outgoing fade to such an entry.
    pub entry_out: bool,
    /// The incoming track starts loud: outgoing fades are only anchored at
    /// its arrival and only short ones are tried.
    pub in_starts_loud: bool,
    /// With an entry, try only the later outgoing fade start.
    pub late_out_only: bool,
    /// Entry start times to try instead of the default ladder.
    pub entry_starts: Vec<f32>,
    /// Exact fade pairs (outgoing, incoming) to try instead of everything.
    pub pairs: Vec<(Fade, Fade)>,
    /// Style written into every incoming fade.
    pub in_style: i32,
}

impl Scope {
    pub(super) fn new(mv: Move, min: f32, max: f32) -> Self {
        Self {
            mv,
            min,
            max,
            pair_plain: false,
            pair_in: false,
            pair_out: false,
            entry: false,
            entry_out: false,
            in_starts_loud: false,
            late_out_only: false,
            entry_starts: Vec::new(),
            pairs: Vec::new(),
            in_style: 0,
        }
    }
}

pub(super) fn none_plan() -> Plan {
    Plan { kind: "none".to_string(), ..Default::default() }
}

fn unusable_plan(kind: &str) -> Plan {
    let mut p = Plan { kind: kind.to_string(), ..Default::default() };
    p.costs[term::MASKING] = f32::INFINITY;
    p
}

/// Ratio by which the incoming track would be sped up to match the outgoing
/// tempo, allowing for half/double (and optionally 2:3) relationships.
pub(super) fn tempo_ratio(settings: &Settings, input: &Input) -> f32 {
    let p_out = input.outgoing.tail.beat_period;
    let p_in = input.incoming.head.beat_period;
    if !(p_out > 0.0) || !(p_in > 0.0) {
        return 1.0;
    }
    let pick = |multiples: &[f32], mut best: f32, mut dist: f32| {
        for &m in multiples {
            let r = p_in / (m * p_out);
            if (r - 1.0).abs() < dist {
                dist = (r - 1.0).abs();
                best = r;
            }
        }
        (best, dist)
    };
    let (mut r, dist) = pick(tempo_multiples(false), 1.0, f32::INFINITY);
    if settings.allow_tempo_multiples && dist > settings.max_stretch {
        r = pick(tempo_multiples(true), 1.0, f32::INFINITY).0;
    }
    if r.is_finite() && r > 0.0 {
        r
    } else {
        1.0
    }
}

/// Whether beat-length fades apply: the outgoing tail has a trusted grid.
fn beat_fades(settings: &Settings, input: &Input) -> bool {
    let tail = &input.outgoing.tail;
    settings.beat_length_fades && tail.beat_period > 0.0 && tail.beat_confidence >= 0.2
}

/// Lead time of an entry fade before its anchor, also its length.
pub(super) fn entry_length(settings: &Settings, input: &Input) -> f32 {
    if beat_fades(settings, input) {
        (4.0 * input.outgoing.tail.beat_period).clamp(1.5, 4.0)
    } else {
        3.0
    }
}

struct Search<'a> {
    env: Env<'a>,
    scope: Option<&'a Scope>,
    /// Fade lengths to try.
    lengths: Vec<f32>,
    entry_length: f32,
    /// Incoming fades of the plain-pair phase; the first is "no fade".
    ins: Vec<Fade>,
    /// When the incoming track becomes loud.
    arrival: f32,
}

fn fade(start: f32, length: f32) -> Fade {
    Fade { start, length, floor: 0.0, style: 0 }
}

impl Search<'_> {
    /// Cheapest plan at one overlap length that beats `bound`; otherwise a
    /// plan with infinite cost.
    fn best_at(&self, frame: i32, bound: f32, scratch: &mut Scratch) -> Plan {
        let s = self.env.settings;
        let ov = frame as f32 * HOP;
        let tl = Timeline::new(self.env.input, self.env.ctx, frame);
        let mut best = unusable_plan("");
        let mut threshold = bound + 0.002;
        let scope = self.scope;

        let run = |out: Fade,
                       mut inc: Fade,
                       core_bound: f32,
                       best: &mut Plan,
                       threshold: &mut f32,
                       scratch: &mut Scratch| {
            if let Some(sc) = scope {
                if inc.length > 0.0 {
                    inc.style = sc.in_style;
                }
            }
            let p = evaluate(&self.env, &tl, out, inc, *threshold, core_bound, scratch);
            let c = cost::total(s, &p);
            let costs = p.costs;
            if c < *threshold - 1e-6 {
                *threshold = c;
                *best = p;
            }
            costs
        };

        // Plain fade pairs.
        if let Some(sc) = scope.filter(|sc| !sc.pairs.is_empty()) {
            for &(out, inc) in &sc.pairs {
                run(out, inc, -1.0, &mut best, &mut threshold, scratch);
            }
        } else {
            let loud_start = scope.is_some_and(|sc| sc.in_starts_loud);
            let mut outs = vec![Fade::default()];
            if s.allow_fades {
                for &len in &self.lengths {
                    if !loud_start {
                        outs.push(fade(ov - len, len));
                    }
                    if (!loud_start || len <= 3.0) && self.arrival < ov {
                        outs.push(fade(self.arrival, len));
                    }
                }
            }
            for &out in &outs {
                for &inc in &self.ins {
                    let allowed = match scope {
                        None => true,
                        Some(sc) => match (out.length > 0.0, inc.length > 0.0) {
                            (false, false) => sc.pair_plain,
                            (false, true) => sc.pair_in,
                            (true, false) => sc.pair_out,
                            (true, true) => sc.pair_in && sc.pair_out,
                        },
                    };
                    if allowed {
                        run(out, inc, -1.0, &mut best, &mut threshold, scratch);
                    }
                }
            }
        }

        // Entries: the incoming track comes in under a raised floor and
        // fades up later, optionally with an outgoing fade added.
        let entries = s.allow_fades
            && match scope {
                None => true,
                Some(sc) => sc.entry && sc.pairs.is_empty(),
            };
        if entries {
            let len = self.entry_length;
            let mut starts: Vec<f32> = Vec::new();
            match scope.filter(|sc| !sc.entry_starts.is_empty()) {
                Some(sc) => {
                    starts.extend(sc.entry_starts.iter().filter(|&&x| x >= 0.0 && x <= ov));
                }
                None => {
                    let mut x = ov - len;
                    while x > 0.001 {
                        starts.push(x);
                        x -= 1.5;
                    }
                    if len <= ov + 0.001 {
                        starts.push(0.0);
                    }
                }
            }
            let clash_limit = 0.5 * s.w_ride_lost;
            let add_out = scope.map_or(true, |sc| sc.entry_out);
            let late_only = scope.is_some_and(|sc| sc.late_out_only);
            for &start in &starts {
                for floor_db in [-8.0f32, -14.0] {
                    let inc = Fade { start, length: len, floor: power(floor_db), style: 0 };
                    let costs = run(
                        Fade::default(),
                        inc,
                        clash_limit,
                        &mut best,
                        &mut threshold,
                        scratch,
                    );
                    let clash = costs[term::TOO_LOUD]
                        + costs[term::FAST_DROP]
                        + costs[term::FAST_RISE]
                        + costs[term::MASKING]
                        + costs[term::BASS_CLASH];
                    if !add_out || !(clash > clash_limit) || !(self.arrival < ov) {
                        continue;
                    }
                    let early = self.arrival.max(start);
                    let late = self.arrival.max(start + len);
                    for &l in &self.lengths {
                        if !late_only {
                            run(fade(early, l), inc, -1.0, &mut best, &mut threshold, scratch);
                        }
                        if late > early || late_only {
                            run(fade(late, l), inc, -1.0, &mut best, &mut threshold, scratch);
                        }
                    }
                }
            }
        }
        best
    }
}

/// Inserts `c` into the ascending list of the lowest `keep` costs seen.
fn note_cost(lowest: &mut Vec<f32>, c: f32, keep: usize) {
    let at = lowest.partition_point(|&x| x <= c);
    lowest.insert(at, c);
    lowest.truncate(keep);
}

/// Finds the cheapest plan for the tracks exactly as given (no stretching
/// decided here), optionally within a scope. Only plans cheaper than `limit`
/// count. Frames are evaluated in a fixed order with one shared pruning
/// bound, so the result is reproducible.
pub(super) fn plan_as_recorded(
    settings: &Settings,
    input: &Input,
    limit: f32,
    scope: Option<&Scope>,
) -> Plan {
    if !usable(input) {
        return none_plan();
    }
    let out = input.outgoing;
    let inc = input.incoming;
    let shorter = out.duration.min(inc.duration);
    let intro_len = HOP * inc.head.level.len() as f32;
    let outro_len = HOP * out.tail.level.len() as f32;
    let max_ov = settings.max_overlap.min(0.5 * shorter).min(intro_len.min(outro_len) - 4.0);
    let mut max_frames = if max_ov > 0.0 { (max_ov / HOP).floor() as i32 } else { 0 };
    let mut min_frames = 0i32;
    if let Some(sc) = scope {
        if sc.min > 0.0 {
            min_frames = (sc.min / HOP - 0.001).ceil() as i32;
        }
        if sc.max <= 1e6 {
            max_frames = max_frames.min((sc.max / HOP + 0.001).floor() as i32);
        }
    }
    if max_frames < min_frames {
        return unusable_plan("none");
    }

    let ctx: Context = context::build(settings, input);
    let arrival = if ctx.in_drop_index >= 0 {
        ctx.in_drop_index as f32 * HOP
    } else {
        ctx.in_pow
            .iter()
            .position(|&p| p >= 0.25 * ctx.in_loud_pow)
            .map_or(0.0, |j| j as f32 * HOP)
    };
    let mut lengths = vec![1.5, 3.0, 6.0];
    if beat_fades(settings, input) {
        let p = out.tail.beat_period;
        let by_beat: Vec<f32> = [2.0, 4.0, 8.0, 16.0]
            .iter()
            .map(|k| k * p)
            .filter(|l| (1.0..=8.0).contains(l))
            .collect();
        if by_beat.len() >= 2 {
            lengths = by_beat;
        }
    }
    let mut ins = vec![Fade::default()];
    if settings.allow_fades {
        ins.extend(lengths.iter().map(|&l| fade(0.0, l)));
    }
    let search = Search {
        env: Env { settings, input, ctx: &ctx },
        scope,
        entry_length: entry_length(settings, input),
        lengths,
        ins,
        arrival,
    };
    let mut scratch = Scratch::default();

    // Coarse pass on a 0.2 s grid. The third-lowest cost so far prunes the
    // rest.
    let mut coarse: Vec<(f32, i32)> = Vec::new();
    let mut lowest: Vec<f32> = Vec::new();
    let mut frame = min_frames;
    while frame <= max_frames {
        let bound = if lowest.len() >= 3 { lowest[2] } else { f32::INFINITY };
        let c = cost::total(settings, &search.best_at(frame, bound, &mut scratch));
        note_cost(&mut lowest, c, 3);
        coarse.push((c, frame));
        frame += 4;
    }
    coarse.sort_by(|a, b| a.0.total_cmp(&b.0));

    // Fine pass around the three best coarse frames.
    let mut fine: Vec<i32> = Vec::new();
    for &(_, centre) in coarse.iter().take(3) {
        for f in (centre - 3)..=(centre + 3) {
            if f >= min_frames && f <= max_frames {
                fine.push(f);
            }
        }
    }
    fine.sort_unstable();
    fine.dedup();

    let mut best = unusable_plan("");
    let mut threshold = limit + 0.002;
    let mut bound = limit;
    for &f in &fine {
        let p = search.best_at(f, bound, &mut scratch);
        let c = cost::total(settings, &p);
        bound = bound.min(c);
        if c < threshold - 1e-6 {
            threshold = c;
            best = p;
        }
    }
    best
}

fn stretch_penalty(settings: &Settings, r: f32) -> f32 {
    let scale = if settings.ramps { 50.0 } else { 100.0 };
    scale * (r - 1.0).abs() * settings.stretch_penalty
}

/// Plans the stretched alternative: the tracks are re-timed for rate `r`,
/// searched, and the result marked with the rate and its penalty.
fn plan_stretched(
    settings: &Settings,
    input: &Input,
    r: f32,
    limit: f32,
    scope: Option<&Scope>,
    ramp_end_needs_plan: bool,
) -> Plan {
    let penalty = stretch_penalty(settings, r);
    if settings.ramps {
        let (o, i) = ramped_pair(input, r);
        let retimed = Input { outgoing: &o, incoming: &i, ..*input };
        let mut p = plan_as_recorded(settings, &retimed, limit, scope);
        p.ramps = true;
        p.rate = r;
        p.out_end_rate = 1.0 / r;
        p.costs[term::STRETCH] = penalty;
        if !ramp_end_needs_plan || p.kind != "none" {
            let end = crossover_ramp(settings, input, &p);
            p.end_ramp_at(end);
        }
        p
    } else {
        let i = incoming_at_rate(input.incoming, r);
        let retimed = Input { incoming: &i, ..*input };
        let mut p = plan_as_recorded(settings, &retimed, limit, scope);
        p.rate = r;
        p.release = input.outgoing.tail.beat_period * settings.release_beats;
        p.costs[term::STRETCH] = penalty;
        p
    }
}

/// Plans one move, stretching the tempo when the move allows it and the
/// tempos differ.
pub(super) fn plan_scoped(
    settings: &Settings,
    input: &Input,
    scope: &Scope,
    allow_stretch: bool,
) -> Plan {
    let r = tempo_ratio(settings, input);
    let mut p = if !allow_stretch || (r - 1.0).abs() <= 0.005 || settings.max_stretch <= 0.0 {
        plan_as_recorded(settings, input, f32::INFINITY, Some(scope))
    } else {
        plan_stretched(settings, input, r, f32::INFINITY, Some(scope), true)
    };
    p.mv = scope.mv;
    p
}

/// The unrestricted search: the best plan as recorded, or the stretched one
/// when it is cheaper and the two beats are actually heard together.
pub(super) fn choose(settings: &Settings, input: &Input) -> Plan {
    let base = plan_as_recorded(settings, input, f32::INFINITY, None);
    if !usable(input) || settings.max_stretch <= 0.0 {
        return base;
    }
    let r = tempo_ratio(settings, input);
    let d = (r - 1.0).abs();
    if !(d > 0.005 && d <= settings.max_stretch) {
        return base;
    }
    if input.outgoing.tail.beat_confidence.min(input.incoming.head.beat_confidence) < 0.2 {
        return base;
    }
    let base_cost = cost::total(settings, &base);
    let limit = base_cost - stretch_penalty(settings, r);
    let alt = plan_stretched(settings, input, r, limit, None, false);
    if cost::total(settings, &alt) < base_cost
        && beats_heard_together(settings, input, &alt) >= 0.15
    {
        alt
    } else {
        base
    }
}
