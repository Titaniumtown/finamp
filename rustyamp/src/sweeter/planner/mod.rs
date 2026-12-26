//! The transition planner: given the edge analysis of two tracks, picks how
//! they should meet — how long they overlap, how each side fades, whether
//! the incoming track is tempo-matched, and where bass and mids hand over.
//!
//! How the analysis fields are used: the level curve drives everything about
//! loudness; `bass_level` drives the bass swap and "bass has arrived" tests;
//! `fast_level` is the second opinion for silence detection; `onset` becomes
//! the 0..1 rhythm-presence curve; `struck` is the fine hit envelope used to
//! line hits up. Of the structure lists, `sections` is what the handover
//! point is aligned to and the first choice for where a blend ends, and
//! `phrases` anchors blends and cuts and is matched phrase to phrase.

mod candidates;
mod context;
mod cost;
mod curves;
mod refine;
mod retime;
mod search;
mod timeline;
mod util;

use retime::Views;

#[cfg(test)]
mod tests;

use crate::sweeter::types::{Plan, TrackEdges};

/// Everything that tunes the planner.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Weight of the mix dropping below its target level.
    pub w_level_hole: f32,
    /// Weight of momentary dips inside the level-hole term; 0 turns it off.
    pub w_momentary_dip: f32,
    /// dB below the quieter track's loudness at which the mix counts as
    /// silent.
    pub silence_margin_db: f32,
    /// dB below the quieter track's loudness the mix should hold while the
    /// outgoing track is ducked.
    pub quiet_margin_db: f32,
    /// Weight of dead air and of losing the outgoing track before an
    /// incoming drop, inside the level-hole term.
    pub w_dead_air: f32,
    /// Weight of the mix exceeding the louder track's level.
    pub w_too_loud: f32,
    /// Weight of the mix level falling too fast.
    pub w_fast_drop: f32,
    /// Weight of the mix level rising too fast.
    pub w_fast_rise: f32,
    /// Fastest level change that is free, in dB per second.
    pub max_slope_db_per_sec: f32,
    /// Weight of both tracks being loud at once.
    pub w_masking: f32,
    /// Weight of the outgoing track lingering after the handover.
    pub w_lingers: f32,
    /// Weight of both basses playing at once.
    pub w_bass_clash: f32,
    /// Weight of two voices on top of each other.
    pub w_vocal_clash: f32,
    /// Weight of material hidden under the fades.
    pub w_content_lost: f32,
    /// Weight of expendable material hidden under the fades.
    pub w_expendable_lost: f32,
    /// Weight of outgoing material lost when the incoming track rides under
    /// it; half of it is also the clash level at which an extra outgoing
    /// fade is tried.
    pub w_ride_lost: f32,
    /// Fixed cost of each fade.
    pub fade_fixed_cost: f32,
    /// Weight of the incoming anchor beat missing the outgoing grid.
    pub w_downbeat_phase: f32,
    /// Weight of a handover too abrupt for beat-matched tracks.
    pub w_abrupt_handover: f32,
    /// Outgoing beats a handover must span to be free of that cost.
    pub handover_beats: f32,
    /// Weight of both beats being audible while not locked together.
    pub w_beat_clash: f32,
    /// Clash rate when the tempos cannot be synchronised.
    pub unsynced_clash_rate: f32,
    /// Weight of beats of the two tracks not coinciding; 0 turns it off.
    pub w_beat_misalign: f32,
    /// Share of a beat clash that remains at the quiet end of a shaped fade.
    pub clash_share: f32,
    /// Retry candidates with a shaped incoming fade when the beats cannot
    /// be locked.
    pub shaped_fade_retry: bool,
    /// Extra cost of a shaped incoming fade.
    pub shaped_fade_cost: f32,
    /// Weight of the handover missing a section boundary; 0 turns it off.
    pub w_section_align: f32,
    /// Weight of the first incoming phrase missing the outgoing phrases;
    /// 0 turns it off.
    pub w_landmark_align: f32,
    /// Largest tempo change allowed, as |rate - 1|; 0 turns stretching off.
    pub max_stretch: f32,
    /// Cost per percent of tempo change (halved when both tracks ramp).
    pub stretch_penalty: f32,
    /// Beats over which the incoming track returns to its own tempo after
    /// the overlap, when only it is stretched.
    pub release_beats: f32,
    /// Ramp both tracks' tempos across the overlap instead of stretching
    /// only the incoming one.
    pub ramps: bool,
    /// Add 2 to the cost for every failed check.
    pub penalize_failed_checks: bool,
    /// Allow 2:3 and 3:2 tempo relationships.
    pub allow_tempo_multiples: bool,
    /// Mid cut applied to an incoming track that enters under a floor, dB.
    pub mid_dip_db: f32,
    /// Weight of stretches where neither track carries a beat.
    pub w_beat_hole: f32,
    /// Cost per second of overlap.
    pub w_overlap_length: f32,
    /// Longest overlap, in seconds.
    pub max_overlap: f32,
    /// Use fades of 2, 4, 8 and 16 beats when the outgoing track has a grid.
    pub beat_length_fades: bool,
    /// Line up hits from the struck beats when correlation finds nothing.
    pub struck_nudge: bool,
    /// Line up hits by cross-correlation.
    pub hit_nudge: bool,
    /// Allow fades at all.
    pub allow_fades: bool,
    /// Allow the automatic bass swap.
    pub allow_bass_swap: bool,
    /// Add lifts to plans whose incoming track enters under a floor.
    pub lifts: bool,
    /// Largest lift, dB.
    pub max_lift_db: f32,
    /// Swap the mids when two voices would meet.
    pub vocal_mid_swap: bool,
    /// Detect where the outgoing bass has dropped out.
    pub bass_gap_curve: bool,
    /// Treat the stretch before a late incoming vocal as intro, and anchor
    /// blends on that vocal.
    pub pre_vocal_anchor: bool,
    /// Plan move by move; when off only the unrestricted search runs.
    pub generate_candidates: bool,
    /// How much worse than the best a higher-priority move may be and
    /// still win.
    pub candidate_tolerance: f32,
}

impl Settings {
    /// The standard settings for a maximum overlap and playback speed.
    /// Tempo matching is only available at normal speed.
    pub fn new(max_overlap_secs: f32, playback_speed: f32) -> Self {
        let normal_speed = playback_speed == 1.0;
        Self {
            w_level_hole: 1.0,
            w_momentary_dip: 0.0,
            silence_margin_db: 20.0,
            quiet_margin_db: 6.0,
            w_dead_air: 1.0,
            w_too_loud: 1.0,
            w_fast_drop: 2.0,
            w_fast_rise: 0.4,
            max_slope_db_per_sec: 40.0,
            w_masking: 1.0,
            w_lingers: 1.0,
            w_bass_clash: 0.6,
            w_vocal_clash: 2.0,
            w_content_lost: 1.2,
            w_expendable_lost: 0.3,
            w_ride_lost: 0.5,
            fade_fixed_cost: 0.02,
            w_downbeat_phase: 3.0,
            w_abrupt_handover: 2.0,
            handover_beats: 8.0,
            w_beat_clash: 1.0,
            unsynced_clash_rate: 2.5,
            w_beat_misalign: 0.3,
            clash_share: 0.35,
            shaped_fade_retry: false,
            shaped_fade_cost: 0.4,
            w_section_align: 2.0,
            w_landmark_align: 1.0,
            max_stretch: if normal_speed { 0.2 } else { 0.0 },
            stretch_penalty: 0.01,
            release_beats: 16.0,
            ramps: normal_speed,
            penalize_failed_checks: false,
            allow_tempo_multiples: true,
            mid_dip_db: 15.0,
            w_beat_hole: 1.5,
            w_overlap_length: 0.01,
            // A maximum that is not a number means no overlap at all.
            max_overlap: if max_overlap_secs.is_finite() { max_overlap_secs.max(0.0) } else { 0.0 },
            beat_length_fades: true,
            struck_nudge: true,
            hit_nudge: true,
            allow_fades: true,
            allow_bass_swap: true,
            lifts: true,
            max_lift_db: 12.0,
            vocal_mid_swap: true,
            bass_gap_curve: true,
            pre_vocal_anchor: true,
            generate_candidates: true,
            candidate_tolerance: 5.0,
        }
    }
}

/// The two tracks to join and the gain each is played at.
#[derive(Clone, Copy, Debug)]
pub struct Input<'a> {
    pub outgoing: &'a TrackEdges,
    pub incoming: &'a TrackEdges,
    /// Loudness-normalisation gain of each track in dB; 0 when unused.
    pub out_gain_db: f32,
    pub in_gain_db: f32,
}

/// Whether both tracks have enough analysis to plan with.
pub fn usable(input: &Input) -> bool {
    input.outgoing.usable() && input.incoming.usable()
}

/// Gains that are not numbers count as zero.
fn with_clean_gains<'a>(input: &Input<'a>) -> Input<'a> {
    let clean = |g: f32| if g.is_finite() { g } else { 0.0 };
    Input { out_gain_db: clean(input.out_gain_db), in_gain_db: clean(input.in_gain_db), ..*input }
}

/// A plan whose search found nothing (possible only with broken analysis
/// data) is reported as "none" rather than passed on with an infinite cost.
/// This is an assumption; such plans were described only as "no plan".
fn or_none(settings: &Settings, plan: Plan) -> Plan {
    if plan.kind.is_empty() || !cost::total(settings, &plan).is_finite() {
        search::none_plan()
    } else {
        plan
    }
}

/// Plans the transition between two tracks. Unusable input gives a plan of
/// kind "none" with no overlap.
pub fn plan(settings: &Settings, input: &Input) -> Plan {
    let input = with_clean_gains(input);
    if settings.generate_candidates && usable(&input) {
        if let Some(first) = candidates::preferred(&Views::new(settings, &input)) {
            return first;
        }
    }
    plan_unrestricted(settings, &input)
}

/// Every move that could be planned for the pair, refined, with the
/// preferred one first and the rest in priority order. Each plan's `mv`
/// says which move produced it.
pub fn candidates(settings: &Settings, input: &Input) -> Vec<Plan> {
    candidates::candidates(settings, &with_clean_gains(input))
}

/// Plans without splitting the search into moves: the cheapest overlap and
/// fades overall, tempo-matched only when that is cheaper.
pub fn plan_unrestricted(settings: &Settings, input: &Input) -> Plan {
    let input = with_clean_gains(input);
    let views = Views::new(settings, &input);
    let mut p = or_none(settings, search::choose(&views));
    refine::finish(&views, &mut p);
    p
}

/// Total cost of a plan under these settings.
pub fn cost(settings: &Settings, plan: &Plan) -> f32 {
    cost::total(settings, plan)
}

/// One-line summary of a plan for logs.
pub fn describe(plan: &Plan) -> String {
    format!(
        "kind={} overlap={:.2} settled={:.2} rate={:.3} phase={:.2} cost={:.2} out={:.1}+{:.1} in={:.1}+{:.1}/{:.2} bass={}@{:.1}",
        plan.kind,
        plan.overlap,
        plan.settled_overlap_seconds(),
        plan.rate,
        plan.phase,
        plan.cost(),
        plan.out_fade.start,
        plan.out_fade.length,
        plan.in_fade.start,
        plan.in_fade.length,
        plan.in_fade.floor,
        if plan.bass_swap.enabled { "swap" } else { "none" },
        plan.bass_swap.centre,
    )
}
