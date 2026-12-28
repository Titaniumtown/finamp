//! The engine's fade settings and the one place that turns them, plus what
//! is known about two neighbouring tracks, into a plan for joining them.

use crate::analysis::time_for_loudness;
use crate::cache::TrackAnalysis;
use crate::sweeter::planner;
use crate::sweeter::policy::{mode_for_pair, TrackTag};
use crate::sweeter::types::CURVE_STEP_SECS;
use crate::sweeter::{Fade, Plan};

pub use crate::sweeter::policy::{is_consecutive_albums, FadeMode};

/// The level at which the two tracks of a Sweet Fade cross, as a ramp level
/// after normalization gain. With ramp levels offset by 15, this is -31 LUFS.
pub const CROSSING_DB: f32 = -16.0;

/// The level, as played, from which a track can be heard on its own.
const AUDIBLE_DB: f32 = -45.0;
/// How much louder one track has to be for the other to be lost under it.
const DROWNS_DB: f32 = 12.0;
/// How much of either track a Sweet Fade may lose that way, in seconds.
const MOST_DROWNED_SECS: f32 = 1.0;

/// User-facing fade settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FadeSettings {
    pub mode: FadeMode,
    /// Longest overlap a Sweet or Sweeter transition may use, in seconds.
    pub max_fade_secs: f32,
    /// Length of the plain crossfade, in seconds.
    pub crossfade_secs: f32,
    /// Whether volume leveling is on. With it on, tracks are judged at the
    /// level they are actually played at.
    pub leveling: bool,
}

impl Default for FadeSettings {
    fn default() -> Self {
        Self { mode: FadeMode::Off, max_fade_secs: 15.0, crossfade_secs: 5.0, leveling: false }
    }
}

impl FadeSettings {
    /// The same settings with out-of-range values pulled into range.
    pub fn sanitized(mut self) -> Self {
        let fix = |v: f32, default: f32| if v.is_finite() { v.clamp(0.0, 60.0) } else { default };
        self.max_fade_secs = fix(self.max_fade_secs, 15.0);
        self.crossfade_secs = fix(self.crossfade_secs, 5.0);
        self
    }
}

/// One side of a join.
#[derive(Clone, Copy)]
pub struct JoinTrack<'a> {
    pub analysis: &'a TrackAnalysis,
    pub tag: &'a TrackTag,
    /// The track's leveling gain in dB; ignored unless leveling is on.
    pub gain_db: f32,
}

/// No overlap may eat more than half of either track.
fn cap(overlap: f32, from: &TrackAnalysis, to: &TrackAnalysis) -> f32 {
    let secs = |a: &TrackAnalysis| a.profile.frames_total as f32 / a.profile.rate.max(1) as f32;
    overlap.min(secs(from) / 2.0).min(secs(to) / 2.0).max(0.0)
}

fn crossfade(settings: &FadeSettings, from: &TrackAnalysis, to: &TrackAnalysis) -> Plan {
    let overlap = cap(settings.crossfade_secs, from, to);
    if overlap <= 0.0 {
        return Plan::default();
    }
    let fade = Fade { start: 0.0, length: overlap, floor: 0.0, style: 0 };
    Plan { overlap, out_fade: fade, in_fade: fade, kind: "crossfade".into(), ..Default::default() }
}

/// How long nothing can be heard of a track at one of its ends, given its
/// level curve from there inwards. One that is not heard anywhere on the
/// curve may be a very quiet track, and counts as 0.
fn silence<'a>(mut inwards: impl Iterator<Item = &'a f32>, gain: f32) -> f32 {
    inwards.position(|level| level + gain > AUDIBLE_DB).map_or(0.0, |steps| steps as f32 * CURVE_STEP_SECS)
}

/// The longest overlap up to `wanted` that keeps both tracks audible.
///
/// To the ramps, a last line sung softly is the rest of a fade, and a quiet
/// intro is a track that has yet to arrive. The level curves tell them
/// apart: a fade is soon too quiet to hear, whatever plays over it.
fn undrowned(wanted: f32, from: &JoinTrack, to: &JoinTrack, gains: (f32, f32)) -> f32 {
    let (ending, opening) = (&from.analysis.edges.tail.level, &to.analysis.edges.head.level);
    let most = (MOST_DROWNED_SECS / CURVE_STEP_SECS).round() as usize;
    let fits = |&steps: &usize| {
        let (mut ending_lost, mut opening_lost) = (0, 0);
        for (a, b) in ending[ending.len() - steps..].iter().zip(opening) {
            let (a, b) = (a + gains.0, b + gains.1);
            ending_lost += usize::from(a > AUDIBLE_DB && b - a > DROWNS_DB);
            opening_lost += usize::from(b > AUDIBLE_DB && a - b > DROWNS_DB);
        }
        ending_lost <= most && opening_lost <= most
    };
    let steps = ((wanted / CURVE_STEP_SECS) as usize).min(ending.len()).min(opening.len());
    let fitting = (0..=steps).rev().find(fits).unwrap_or(0);
    if fitting < steps {
        fitting as f32 * CURVE_STEP_SECS
    } else {
        wanted
    }
}

/// Sweet Fades: the tracks simply overlap, by as long as the outgoing one
/// takes to die away plus as long as the incoming one takes to arrive, but
/// not where that would drown what can still be heard of one of them, nor
/// by so little that they are apart.
fn sweet(settings: &FadeSettings, from: &JoinTrack, to: &JoinTrack) -> Plan {
    let (a, b) = (&from.analysis.profile, &to.analysis.profile);
    if a.end_ramp.is_empty() || b.start_ramp.is_empty() {
        return Plan::default();
    }
    let (ga, gb) = if settings.leveling { (from.gain_db, to.gain_db) } else { (0.0, 0.0) };
    let out_secs = time_for_loudness(&a.end_ramp, CROSSING_DB - ga);
    let in_secs = time_for_loudness(&b.start_ramp, CROSSING_DB - gb);
    let silent_end = silence(from.analysis.edges.tail.level.iter().rev(), ga);
    let silent = silent_end + silence(to.analysis.edges.head.level.iter(), gb);
    // The ramps have few points in a silence, and it can outlast the
    // longest fade.
    let secs = (out_secs + in_secs).min(settings.max_fade_secs).max(silent);
    let overlap = undrowned(cap(secs, from.analysis, to.analysis), from, to, (ga, gb));
    if overlap <= 0.0 {
        return Plan::default();
    }
    Plan {
        overlap,
        // The incoming track counts as playing once it has arrived, or is
        // all that can be heard.
        handover: Some(in_secs.min(overlap - silent_end).max(0.0)),
        kind: "sweet".into(),
        ..Default::default()
    }
}

fn sweeter(settings: &FadeSettings, from: &JoinTrack, to: &JoinTrack) -> Plan {
    let (ga, gb) = if settings.leveling { (from.gain_db, to.gain_db) } else { (0.0, 0.0) };
    let input = planner::Input {
        outgoing: &from.analysis.edges,
        incoming: &to.analysis.edges,
        out_gain_db: ga,
        in_gain_db: gb,
    };
    let plan = planner::plan(&planner::Settings::new(settings.max_fade_secs, 1.0), &input);
    if plan.kind.is_empty() || plan.kind == "none" {
        // Nothing could be planned (a track too short to analyse, say):
        // fall back to the simpler method.
        return sweet(settings, from, to);
    }
    plan
}

/// The plan for getting from one track to the next.
///
/// `queue_is_albums` is [`is_consecutive_albums`] for the queue as it
/// stands. An all-default plan means the tracks are joined gaplessly.
pub fn plan_join(settings: &FadeSettings, queue_is_albums: bool, from: &JoinTrack, to: &JoinTrack) -> Plan {
    let settings = settings.sanitized();
    match mode_for_pair(settings.mode, queue_is_albums, from.tag, to.tag) {
        FadeMode::Off => Plan::default(),
        FadeMode::Crossfade => crossfade(&settings, from.analysis, to.analysis),
        FadeMode::Sweet => sweet(&settings, from, to),
        FadeMode::Sweeter => sweeter(&settings, from, to),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{extract_ramps, RampPoint, TrackProfile, LOUDNESS_STEP_SECS};
    use crate::sweeter::{EdgeProfile, TrackEdges};

    fn track(secs: f32, fade_out: f32, fade_in: f32) -> TrackAnalysis {
        let ramp = |t: f32| vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t }];
        TrackAnalysis {
            profile: TrackProfile {
                rate: 48_000,
                frames_total: (secs * 48_000.0) as u64,
                start_ramp: ramp(fade_in),
                end_ramp: ramp(fade_out),
                ..Default::default()
            },
            edges: TrackEdges::default(),
        }
    }

    fn join<'a>(a: &'a TrackAnalysis, tag: &'a TrackTag) -> JoinTrack<'a> {
        JoinTrack { analysis: a, tag, gain_db: 0.0 }
    }

    #[test]
    fn off_and_album_queues_are_gapless() {
        let (a, b, tag) = (track(200.0, 6.0, 2.0), track(200.0, 1.0, 1.0), TrackTag::default());
        let mut s = FadeSettings::default();
        assert_eq!(plan_join(&s, false, &join(&a, &tag), &join(&b, &tag)), Plan::default());
        s.mode = FadeMode::Sweet;
        assert_eq!(plan_join(&s, true, &join(&a, &tag), &join(&b, &tag)), Plan::default());
        let chapter = TrackTag { long_form: true, ..Default::default() };
        assert_eq!(plan_join(&s, false, &join(&a, &chapter), &join(&b, &tag)), Plan::default());
    }

    #[test]
    fn sweet_overlap_follows_the_ramps_and_the_limit() {
        let (a, b, tag) = (track(200.0, 10.0, 4.0), track(200.0, 1.0, 1.0), TrackTag::default());
        let mut s = FadeSettings { mode: FadeMode::Sweet, max_fade_secs: 30.0, ..Default::default() };
        let p = plan_join(&s, false, &join(&a, &tag), &join(&b, &tag));
        // Each ramp passes -16 at 35/51 of its length.
        let expect = 10.0 * 35.0 / 51.0 + 1.0 * 35.0 / 51.0;
        assert!((p.overlap - expect).abs() < 1e-3, "{}", p.overlap);
        assert!(p.out_fade.length == 0.0 && p.in_fade.length == 0.0, "no gain curve is applied");
        assert!((p.handover_seconds() - 35.0 / 51.0).abs() < 1e-3);
        s.max_fade_secs = 5.0;
        assert_eq!(plan_join(&s, false, &join(&a, &tag), &join(&b, &tag)).overlap, 5.0);
    }

    /// A track of 200 s that plays at -12 dB but for its first and its last
    /// 40 s: their level is `start` of the seconds since it began, and
    /// `end` of the seconds until it is over.
    fn shaped(start: fn(f32) -> f32, end: fn(f32) -> f32) -> TrackAnalysis {
        const SECS: f32 = 200.0;
        let level = |t: f32| match t {
            t if t < 40.0 => start(t),
            t if t > SECS - 40.0 => end(SECS - t),
            _ => -12.0,
        };
        let every = |step: f32, from: f32, to: f32| -> Vec<f32> {
            (0..((to - from) / step).round() as usize).map(|i| level(from + i as f32 * step)).collect()
        };
        let (start_ramp, end_ramp) = extract_ramps(&every(LOUDNESS_STEP_SECS, 0.0, SECS), LOUDNESS_STEP_SECS, SECS);
        let edge = |from: f32| EdgeProfile { level: every(CURVE_STEP_SECS, from, from + 40.0), ..Default::default() };
        TrackAnalysis {
            profile: TrackProfile {
                rate: 48_000,
                frames_total: (SECS * 48_000.0) as u64,
                start_ramp,
                end_ramp,
                ..Default::default()
            },
            edges: TrackEdges {
                duration: SECS,
                tail_start: SECS - 40.0,
                head: edge(0.0),
                tail: edge(SECS - 40.0),
                body_db: -12.0,
                ..Default::default()
            },
        }
    }

    fn sweet_overlap(from: &TrackAnalysis, to: &TrackAnalysis) -> f32 {
        let (s, tag) = (FadeSettings { mode: FadeMode::Sweet, ..Default::default() }, TrackTag::default());
        plan_join(&s, false, &join(from, &tag), &join(to, &tag)).overlap
    }

    /// Loud, a drop to the crossing, and then 12 s far below it.
    fn soft(secs: f32) -> f32 {
        match secs {
            s if s < 12.0 => -38.0,
            s if s < 13.0 => -31.0,
            _ => -12.0,
        }
    }

    #[test]
    fn a_quiet_ending_is_heard() {
        // A last line, sung softly: to the ramps alone it is the rest of a
        // fade, and the next track would come in on top of it.
        let (last_line, loud) = (shaped(|_| -12.0, soft), shaped(|_| -12.0, |_| -12.0));
        assert!(time_for_loudness(&last_line.profile.end_ramp, CROSSING_DB) > 11.0);
        let overlap = sweet_overlap(&last_line, &loud);
        assert!((overlap - 1.0).abs() < 0.1, "{overlap}");
    }

    #[test]
    fn a_quiet_opening_is_heard() {
        let (soft_intro, loud) = (shaped(soft, |_| -12.0), shaped(|_| -12.0, |_| -12.0));
        assert!(time_for_loudness(&soft_intro.profile.start_ramp, CROSSING_DB) > 11.0);
        let overlap = sweet_overlap(&loud, &soft_intro);
        assert!((overlap - 1.0).abs() < 0.1, "{overlap}");
    }

    #[test]
    fn two_quiet_parts_may_overlap() {
        let (soft_end, soft_intro) = (shaped(|_| -12.0, soft), shaped(soft, |_| -12.0));
        // 12 s of each fit onto one another, and a second more.
        let overlap = sweet_overlap(&soft_end, &soft_intro);
        assert!(overlap > 12.0 && overlap < 14.1, "{overlap}");
    }

    #[test]
    fn a_fade_is_still_overlapped() {
        // The way records fade: ever faster, so that little is left to hear
        // once the crossing is passed.
        let fading = shaped(|_| -12.0, |left| if left < 8.0 { -12.0 - (8.0 - left).powi(2) } else { -12.0 });
        let by_ramps = time_for_loudness(&fading.profile.end_ramp, CROSSING_DB);
        let overlap = sweet_overlap(&fading, &shaped(|_| -12.0, |_| -12.0));
        assert!(overlap > by_ramps - 0.6 && overlap <= by_ramps, "{overlap}, {by_ramps}");
    }

    #[test]
    fn what_is_drowned_is_judged_as_it_is_played() {
        // Turned down by 4 dB, the ending is no more than 12 dB below the
        // next track; turned down by 8 dB it is.
        let soft_end = shaped(|_| -12.0, |left| if left < 13.0 { soft(left) + 8.0 } else { -12.0 });
        let (next, tag) = (shaped(|_| -22.0, |_| -22.0), TrackTag::default());
        let s = FadeSettings { mode: FadeMode::Sweet, leveling: true, ..Default::default() };
        let with = |gain_db: f32| {
            plan_join(&s, false, &JoinTrack { analysis: &soft_end, tag: &tag, gain_db }, &join(&next, &tag)).overlap
        };
        assert!((with(-8.0) - 1.0).abs() < 0.1, "{}", with(-8.0));
        assert!(with(-3.9) > 4.0, "{}", with(-3.9));
    }

    #[test]
    fn no_silence_is_left_between_two_tracks() {
        let loud = shaped(|_| -12.0, |_| -12.0);
        let silent = |secs: f32| if secs < 10.0 { -90.0 } else { -12.0 };
        let (silent_end, silent_start) = (shaped(|_| -12.0, silent), shaped(silent, |_| -12.0));
        // The ramps have nothing between the two levels, and would have the
        // tracks meet somewhere in the middle of the silence.
        for (from, to, silence) in [(&silent_end, &loud, 10.0), (&loud, &silent_start, 10.0), (&silent_end, &silent_start, 20.0)] {
            let overlap = sweet_overlap(from, to);
            assert!((overlap - silence).abs() < 0.1, "{overlap}, not {silence}");
        }
    }

    #[test]
    fn a_silence_makes_no_more_of_two_tracks_sound_together() {
        // A fade of 12 s and then 20 s of nothing, before a soft intro.
        let faded = |left: f32| match left {
            left if left < 20.0 => -90.0,
            left if left < 32.0 => -12.0 - 2.5 * (32.0 - left),
            _ => -12.0,
        };
        let overlap = sweet_overlap(&shaped(|_| -12.0, faded), &shaped(soft, |_| -12.0));
        assert!((overlap - 20.0).abs() < 0.1, "{overlap}");
    }

    #[test]
    fn the_next_track_is_shown_once_nothing_is_heard_of_the_last() {
        // It takes 12 s to arrive, most of them in the other's silence.
        let silent_end = shaped(|_| -12.0, |left| if left < 10.0 { -90.0 } else { -12.0 });
        let (s, tag) = (FadeSettings { mode: FadeMode::Sweet, ..Default::default() }, TrackTag::default());
        let p = plan_join(&s, false, &join(&silent_end, &tag), &join(&shaped(soft, |_| -12.0), &tag));
        assert!((p.overlap - 11.0).abs() < 0.1, "{}", p.overlap);
        assert!((p.handover_seconds() - 1.0).abs() < 0.1, "{}", p.handover_seconds());
    }

    #[test]
    fn a_track_that_stays_very_quiet_is_not_skipped() {
        let mut hushed = shaped(|_| -50.0, |_| -50.0);
        hushed.edges.tail.level.fill(-50.0);
        let overlap = sweet_overlap(&hushed, &shaped(|_| -12.0, |_| -12.0));
        assert!(overlap <= FadeSettings::default().max_fade_secs, "{overlap}");
    }

    #[test]
    fn leveling_moves_the_crossing() {
        let (a, b, tag) = (track(200.0, 10.0, 4.0), track(200.0, 1.0, 1.0), TrackTag::default());
        let s = FadeSettings { mode: FadeMode::Sweet, max_fade_secs: 30.0, leveling: true, ..Default::default() };
        let quiet = JoinTrack { analysis: &a, tag: &tag, gain_db: -6.0 };
        let plain = plan_join(&s, false, &join(&a, &tag), &join(&b, &tag));
        let turned_down = plan_join(&s, false, &quiet, &join(&b, &tag));
        // A track turned down drops below the crossing level earlier in
        // its fade-out, so the next one may come in sooner.
        assert!(turned_down.overlap > plain.overlap);
    }

    #[test]
    fn crossfade_is_capped_by_short_tracks() {
        let (a, b, tag) = (track(200.0, 1.0, 1.0), track(6.0, 1.0, 1.0), TrackTag::default());
        let s = FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 8.0, ..Default::default() };
        let p = plan_join(&s, false, &join(&a, &tag), &join(&b, &tag));
        assert_eq!(p.overlap, 3.0);
        assert_eq!(p.in_fade.length, 3.0);
    }

    #[test]
    fn sweeter_falls_back_when_nothing_can_be_planned() {
        // Empty edges cannot be planned; the ramps still can.
        let (a, b, tag) = (track(200.0, 10.0, 4.0), track(200.0, 1.0, 1.0), TrackTag::default());
        let s = FadeSettings { mode: FadeMode::Sweeter, ..Default::default() };
        let p = plan_join(&s, false, &join(&a, &tag), &join(&b, &tag));
        assert_eq!(p.kind, "sweet");
        assert!(p.overlap > 0.0);
    }

    #[test]
    fn bad_settings_are_pulled_into_range() {
        let s = FadeSettings { max_fade_secs: f32::NAN, crossfade_secs: -3.0, ..Default::default() }.sanitized();
        assert_eq!((s.max_fade_secs, s.crossfade_secs), (15.0, 0.0));
    }
}
