//! The engine's fade settings and the one place that turns them, plus what
//! is known about two neighbouring tracks, into a plan for joining them.

use crate::analysis::time_for_loudness;
use crate::cache::TrackAnalysis;
use crate::sweeter::planner;
use crate::sweeter::policy::{mode_for_pair, TrackTag};
use crate::sweeter::{Fade, Plan};

pub use crate::sweeter::policy::{is_consecutive_albums, FadeMode};

/// The level at which the two tracks of a Sweet Fade cross, as a ramp level
/// after normalization gain. With ramp levels offset by 15, this is -31 LUFS.
pub const CROSSING_DB: f32 = -16.0;

/// The "longest fade" choices offered by the reference player, in seconds.
pub const MAX_FADE_CHOICES: [u32; 7] = [5, 8, 10, 15, 20, 25, 30];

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

/// Sweet Fades: the tracks simply overlap, by as long as the outgoing one
/// takes to die away plus as long as the incoming one takes to arrive.
fn sweet(settings: &FadeSettings, from: &JoinTrack, to: &JoinTrack) -> Plan {
    let (a, b) = (&from.analysis.profile, &to.analysis.profile);
    if a.end_ramp.is_empty() || b.start_ramp.is_empty() {
        return Plan::default();
    }
    let (ga, gb) = if settings.leveling { (from.gain_db, to.gain_db) } else { (0.0, 0.0) };
    let out_secs = time_for_loudness(&a.end_ramp, CROSSING_DB - ga);
    let in_secs = time_for_loudness(&b.start_ramp, CROSSING_DB - gb);
    let overlap = cap((out_secs + in_secs).min(settings.max_fade_secs), from.analysis, to.analysis);
    if overlap <= 0.0 {
        return Plan::default();
    }
    Plan {
        overlap,
        // The incoming track counts as playing once it has arrived.
        handover: Some(in_secs.min(settings.max_fade_secs).min(overlap)),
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
    use crate::analysis::{RampPoint, TrackProfile};
    use crate::sweeter::TrackEdges;

    fn track(secs: f32, fade_out: f32, fade_in: f32) -> TrackAnalysis {
        let ramp = |t: f32| vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t }];
        TrackAnalysis {
            profile: TrackProfile {
                rate: 48_000,
                frames_total: (secs * 48_000.0) as u64,
                start_ramp: ramp(fade_in),
                end_ramp: ramp(fade_out),
                gain_db: 0.0,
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
