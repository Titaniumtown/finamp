use super::*;
use crate::sweeter::types::{EdgeProfile, Fade, Move, TrackEdges};

/// Recipe for a synthetic track.
#[derive(Clone, Copy)]
struct Recipe {
    duration: f32,
    /// 0 means no beat grid.
    bpm: f32,
    body_db: f32,
    /// Length of a linear fade to silence at the end.
    fade_out: f32,
    /// Length of a quiet, beatless lead-in.
    quiet_intro: f32,
}

impl Recipe {
    fn steady(bpm: f32) -> Self {
        Self { duration: 200.0, bpm, body_db: -10.0, fade_out: 0.0, quiet_intro: 0.0 }
    }

    fn level(&self, t: f32) -> f32 {
        let mut db = self.body_db;
        if t < self.quiet_intro {
            db -= 25.0;
        }
        let fade_start = self.duration - self.fade_out;
        if self.fade_out > 0.0 && t > fade_start {
            db -= 60.0 * (t - fade_start) / self.fade_out;
        }
        db.max(-90.0)
    }

    /// Beats are heard only where the track is near its body level.
    fn beat_audible(&self, t: f32) -> bool {
        t >= self.quiet_intro && self.level(t) > self.body_db - 12.0
    }

    fn profile(&self, start: f32, len: f32) -> EdgeProfile {
        let frames = (len / 0.05).round() as usize;
        let fine = (len / 0.005).round() as usize;
        let mut p = EdgeProfile::default();
        for i in 0..frames {
            let l = self.level(start + i as f32 * 0.05);
            p.level.push(l);
            p.bass_level.push(l - 2.0);
            p.fast_level.push(l);
            p.onset.push(0.02);
            p.vocal.push(0.0);
        }
        p.struck = vec![0.0; fine];
        p.kick = vec![0.0; fine];
        if self.bpm > 0.0 {
            let period = 60.0 / self.bpm;
            p.beat_period = period;
            p.beat_confidence = 0.9;
            let first = (start / period).ceil() as i32;
            p.beat_phase = first as f32 * period - start;
            let mut k = first;
            loop {
                let b = k as f32 * period - start;
                if b >= len {
                    break;
                }
                p.beats.push(b);
                if self.beat_audible(start + b) {
                    let frame = (b / 0.05).round() as usize;
                    if frame < frames {
                        p.onset[frame] = 1.0;
                    }
                    let at = (b / 0.005).round() as usize;
                    if at < fine {
                        p.struck[at] = 1.6;
                        p.kick[at] = 1.0;
                    }
                }
                k += 1;
            }
        }
        p
    }

    fn build(&self) -> TrackEdges {
        let window = self.duration.min(40.0);
        let tail_start = self.duration - window;
        let mut e = TrackEdges {
            duration: self.duration,
            tail_start,
            head: self.profile(0.0, window),
            tail: self.profile(tail_start, window),
            body_db: self.body_db,
            bass_body_db: self.body_db - 2.0,
            ..Default::default()
        };
        if self.bpm > 0.0 {
            let period = 60.0 / self.bpm;
            let in_window = |t: f32| t <= window || t >= tail_start;
            let mut k = 0;
            while (k as f32) * period < self.duration {
                let t = k as f32 * period;
                if in_window(t) {
                    if k % 4 == 0 {
                        e.bars.push(t);
                    }
                    if k % 16 == 0 {
                        e.phrases.push(t);
                    }
                    if k % 64 == 0 {
                        e.sections.push(t);
                    }
                }
                k += 1;
            }
        }
        e
    }
}

fn steady(bpm: f32) -> TrackEdges {
    Recipe::steady(bpm).build()
}

fn fade_out_tail() -> TrackEdges {
    Recipe { fade_out: 12.0, ..Recipe::steady(120.0) }.build()
}

fn quiet_intro() -> TrackEdges {
    Recipe { quiet_intro: 8.0, ..Recipe::steady(120.0) }.build()
}

fn no_grid() -> TrackEdges {
    Recipe::steady(0.0).build()
}

fn input<'a>(a: &'a TrackEdges, b: &'a TrackEdges) -> Input<'a> {
    Input { outgoing: a, incoming: b, out_gain_db: 0.0, in_gain_db: 0.0 }
}

fn settings() -> Settings {
    Settings::new(12.0, 1.0)
}

fn assert_sane(s: &Settings, p: &Plan) {
    assert!(cost(s, p).is_finite(), "{}", describe(p));
    assert!(p.overlap >= 0.0, "{}", describe(p));
    // Refinement may shift the overlap by up to a quarter beat.
    assert!(p.overlap <= s.max_overlap + 0.36, "{}", describe(p));
    assert!((p.rate - 1.0).abs() <= s.max_stretch + 1e-4, "{}", describe(p));
    assert_ne!(p.kind, "none");
    assert!(!p.kind.is_empty());
    for l in &p.lifts {
        assert!(l.length > 0.0 && l.db > 0.0 && l.db <= s.max_lift_db);
    }
}

#[test]
fn defaults_follow_playback_speed() {
    let s = Settings::new(8.0, 1.0);
    assert_eq!(s.max_stretch, 0.2);
    assert!(s.ramps);
    assert_eq!(s.max_overlap, 8.0);
    let s = Settings::new(8.0, 1.25);
    assert_eq!(s.max_stretch, 0.0);
    assert!(!s.ramps);
    assert_eq!(Settings::new(f32::NAN, 1.0).max_overlap, 0.0);
}

#[test]
fn usable_pairs_give_sane_plans() {
    let s = settings();
    let tracks = [steady(120.0), steady(126.0), steady(90.0), fade_out_tail(), quiet_intro(), no_grid()];
    for (i, a) in tracks.iter().enumerate() {
        for (j, b) in tracks.iter().enumerate() {
            let all = candidates(&s, &input(a, b));
            assert!(!all.is_empty());
            for c in &all {
                assert_sane(&s, c);
            }
            // The top-level entry returns the preferred candidate.
            if (i + j) % 3 == 0 {
                assert_eq!(plan(&s, &input(a, b)), all[0]);
            }
            if (i + 2 * j) % 4 == 0 {
                assert_sane(&s, &plan_unrestricted(&s, &input(a, b)));
            }
        }
    }
}

#[test]
fn matched_tempos_blend_on_the_beat() {
    let s = settings();
    let (a, b) = (steady(120.0), steady(120.0));
    let all = candidates(&s, &input(&a, &b));
    let blend = all.iter().find(|p| p.mv == Move::Blend).expect("a blend candidate");
    assert_eq!(blend.rate, 1.0);
    assert!(blend.in_fade.length > 0.0 && blend.in_fade.floor > 0.0, "{}", describe(blend));
    assert!(blend.phase >= 0.0 && blend.phase < 0.05, "{}", describe(blend));
    assert_eq!(blend.checks.off_beat, 0.0);
    // The beats of the two grids coincide across the settled overlap.
    let period = 0.5;
    let offset = (blend.overlap / period).fract();
    assert!(offset.min(1.0 - offset) < 0.1, "{}", describe(blend));
    let p = plan(&s, &input(&a, &b));
    assert_eq!(p.mv, Move::Blend, "{}", describe(&p));
}

#[test]
fn close_tempos_are_matched_by_stretching() {
    let s = settings();
    let (a, b) = (steady(120.0), steady(126.0));
    let all = candidates(&s, &input(&a, &b));
    let blend = all.iter().find(|p| p.mv == Move::Blend).expect("a blend candidate");
    // The incoming track (126 bpm) is slowed to the outgoing tempo.
    let ratio = 120.0 / 126.0;
    assert!((blend.rate - ratio).abs() < 1e-3, "{}", describe(blend));
    assert!(blend.ramps);
    assert!((blend.out_end_rate - 1.0 / ratio).abs() < 1e-3);
    assert!(blend.costs[14] > 0.0);
    assert!(blend.ramp_length_seconds() <= blend.overlap + 1e-3);
    let p = plan(&s, &input(&a, &b));
    assert!((p.rate - 1.0).abs() <= 0.2);
}

#[test]
fn four_to_three_tempos_use_a_multiple() {
    // The blend is anchored on the incoming track's second phrase, which at
    // 90 bpm needs a longer overlap than the other tests allow.
    let s = Settings::new(20.0, 1.0);
    let (a, b) = (steady(120.0), steady(90.0));
    let all = candidates(&s, &input(&a, &b));
    let blend = all.iter().find(|p| p.mv == Move::Blend).expect("a blend candidate");
    // 90 bpm against 120 bpm is matched as 3 beats against 4.
    assert!((blend.rate - (60.0 / 90.0) / (1.5 * 0.5)).abs() < 1e-3, "{}", describe(blend));
    let mut strict = Settings::new(20.0, 1.0);
    strict.allow_tempo_multiples = false;
    for c in candidates(&strict, &input(&a, &b)) {
        assert_eq!(c.rate, 1.0);
        assert_ne!(c.mv, Move::Blend);
    }
}

#[test]
fn fade_out_into_quiet_intro_overlaps_longer_than_hard_into_hard() {
    let s = settings();
    let (hard_a, hard_b) = (no_grid(), no_grid());
    let hard = plan(&s, &input(&hard_a, &hard_b));
    let (soft_a, soft_b) = (
        Recipe { fade_out: 12.0, ..Recipe::steady(0.0) }.build(),
        Recipe { quiet_intro: 8.0, ..Recipe::steady(0.0) }.build(),
    );
    let soft = plan(&s, &input(&soft_a, &soft_b));
    assert!(soft.overlap > hard.overlap + 1.0, "{} / {}", describe(&soft), describe(&hard));
    // The same holds with beat grids.
    let (a, b) = (steady(120.0), steady(120.0));
    let (c, d) = (fade_out_tail(), quiet_intro());
    let mut plain = settings();
    plain.generate_candidates = false;
    let hard = plan(&plain, &input(&a, &b));
    let soft = plan(&plain, &input(&c, &d));
    assert!(soft.overlap > hard.overlap, "{} / {}", describe(&soft), describe(&hard));
}

#[test]
fn tracks_without_a_grid_are_never_stretched() {
    let s = settings();
    let tracks = [steady(120.0), steady(126.0), fade_out_tail(), quiet_intro()];
    let free = no_grid();
    for t in &tracks {
        for (a, b) in [(t, &free), (&free, t), (&free, &free)] {
            for p in candidates(&s, &input(a, b)) {
                assert_eq!(p.rate, 1.0);
                assert!(!p.ramps);
                assert_ne!(p.mv, Move::Blend);
            }
            assert_eq!(plan_unrestricted(&s, &input(a, b)).rate, 1.0);
        }
    }
    // A grid that is not trusted does not count either.
    let mut shaky = steady(126.0);
    shaky.head.beat_confidence = 0.1;
    let a = steady(120.0);
    assert_eq!(plan(&s, &input(&a, &shaky)).rate, 1.0);
    assert_eq!(plan_unrestricted(&s, &input(&a, &shaky)).rate, 1.0);
}

#[test]
fn no_stretch_away_from_normal_speed() {
    let s = Settings::new(12.0, 1.1);
    let (a, b) = (steady(120.0), steady(126.0));
    for p in candidates(&s, &input(&a, &b)) {
        assert_eq!(p.rate, 1.0);
        assert!(!p.ramps);
        assert_eq!(p.costs[14], 0.0);
    }
    let p = plan_unrestricted(&s, &input(&a, &b));
    assert_eq!(p.rate, 1.0);
    assert!(!p.ramps);
}

#[test]
fn unusable_input_gives_none() {
    let s = settings();
    let good = steady(120.0);
    let empty = TrackEdges::default();
    let mut no_tail = steady(120.0);
    no_tail.tail.level.clear();
    let mut no_length = steady(120.0);
    no_length.duration = 0.0;
    for bad in [&empty, &no_tail, &no_length] {
        for (a, b) in [(bad, &good), (&good, bad)] {
            let p = plan(&s, &input(a, b));
            assert_eq!(p.kind, "none");
            assert_eq!(p.overlap, 0.0);
            assert_eq!(p.mv, Move::None);
            assert!(candidates(&s, &input(a, b)).is_empty());
            assert_eq!(plan_unrestricted(&s, &input(a, b)).kind, "none");
        }
    }
}

#[test]
fn degenerate_input_does_not_panic() {
    let s = settings();
    let good = steady(120.0);

    let mut sparse = TrackEdges { duration: 30.0, ..Default::default() };
    sparse.head.level = vec![-12.0; 3];
    sparse.tail.level = vec![-12.0; 3];

    let mut odd = steady(120.0);
    odd.head.beat_period = 0.0;
    odd.tail.beat_period = f32::NAN;
    odd.head.bass_level.clear();
    odd.tail.onset.clear();
    odd.head.struck.clear();
    odd.tail_start = 500.0;

    let mut poisoned = steady(120.0);
    poisoned.head.level[10] = f32::NAN;
    poisoned.body_db = f32::NAN;

    let mut tiny = steady(120.0);
    tiny.duration = 0.2;
    tiny.tail.beat_period = 1e-7;
    tiny.head.beat_period = 1e-7;

    let mut endless = steady(120.0);
    endless.duration = f32::INFINITY;

    let cases = [sparse, odd, poisoned, tiny, endless];
    for bad in &cases {
        for (a, b) in [(bad, &good), (&good, bad), (bad, bad)] {
            let mut i = input(a, b);
            i.out_gain_db = f32::NAN;
            i.in_gain_db = f32::INFINITY;
            let p = plan(&s, &i);
            assert!(!p.kind.is_empty());
            assert!(p.overlap.is_finite() && p.overlap >= 0.0);
            let _ = candidates(&s, &i);
            let _ = plan_unrestricted(&s, &i);
            let _ = describe(&p);
        }
    }
    for max in [0.0, -3.0, f32::NAN, f32::INFINITY] {
        let p = plan(&Settings::new(max, 1.0), &input(&good, &good));
        assert!(p.overlap.is_finite());
    }
}

#[test]
fn nan_gains_count_as_zero() {
    let s = settings();
    let (a, b) = (steady(120.0), quiet_intro());
    let clean = plan(&s, &input(&a, &b));
    let mut i = input(&a, &b);
    i.out_gain_db = f32::NAN;
    i.in_gain_db = f32::NAN;
    assert_eq!(plan(&s, &i), clean);
}

#[test]
fn planning_is_deterministic() {
    let s = settings();
    let tracks = [steady(126.0), fade_out_tail(), quiet_intro()];
    for a in &tracks {
        for b in &tracks {
            let all = candidates(&s, &input(a, b));
            assert_eq!(all, candidates(&s, &input(a, b)));
            assert_eq!(all[0], plan(&s, &input(a, b)));
        }
    }
    let (a, b) = (steady(120.0), steady(126.0));
    assert_eq!(plan(&s, &input(&a, &b)), plan(&s, &input(&a, &b)));
    assert_eq!(plan_unrestricted(&s, &input(&a, &b)), plan_unrestricted(&s, &input(&a, &b)));
}

#[test]
fn pruning_does_not_change_the_result() {
    // The search with its pruning bound must find the same minimum as a
    // search that evaluates every overlap in full.
    let s = settings();
    let (a, b) = (fade_out_tail(), quiet_intro());
    let i = input(&a, &b);
    let found = search::cheapest(&Views::new(&s, &i), false, f32::INFINITY, None);
    let ctx = context::build(&s, &i);
    let env = cost::Env { settings: &s, input: &i, ctx: &ctx };
    let tl = timeline::Timeline::new(&i, &ctx, (found.overlap / 0.05).round() as i32);
    let mut scratch = cost::Scratch::default();
    let again = cost::evaluate(
        &env,
        &tl,
        found.out_fade,
        found.in_fade,
        f32::INFINITY,
        -1.0,
        &mut scratch,
    );
    assert_eq!(again, found);
    // No plain fade pair at any overlap on the coarse grid beats it.
    for frame in (0..=240).step_by(4) {
        let tl = timeline::Timeline::new(&i, &ctx, frame);
        let ov = frame as f32 * 0.05;
        for out_len in [0.0, 2.0, 4.0, 8.0] {
            for in_len in [0.0, 2.0, 4.0, 8.0] {
                let out_fade = Fade { start: ov - out_len, length: out_len, floor: 0.0, style: 0 };
                let in_fade = Fade { start: 0.0, length: in_len, floor: 0.0, style: 0 };
                let p = cost::evaluate(&env, &tl, out_fade, in_fade, f32::INFINITY, -1.0, &mut scratch);
                assert!(p.cost() >= found.cost() - 1e-4, "{} < {}", describe(&p), describe(&found));
            }
        }
    }
}

#[test]
fn describe_is_one_line() {
    let s = settings();
    let (a, b) = (steady(120.0), steady(120.0));
    let text = describe(&plan(&s, &input(&a, &b)));
    assert!(!text.contains('\n'));
    for key in ["kind=", "overlap=", "settled=", "rate=", "phase=", "cost=", "out=", "in=", "bass="] {
        assert!(text.contains(key), "{text}");
    }
    assert!(describe(&Plan::default()).contains("bass=none@0.0"));
}

#[test]
fn struck_beats_keep_only_beats_with_a_hit() {
    let mut p = steady(120.0).head;
    assert_eq!(refine::struck_beats(&p).len(), p.beats.len());
    // Remove the hit on the third beat.
    let at = (p.beats[2] / 0.005).round() as usize;
    p.struck[at] = 0.0;
    let kept = refine::struck_beats(&p);
    assert_eq!(kept.len(), p.beats.len() - 1);
    assert!(!kept.contains(&p.beats[2]));
    assert!(refine::struck_beats(&EdgeProfile::default()).is_empty());
}

#[test]
fn tempo_ratio_picks_the_nearest_multiple() {
    let s = settings();
    let pairs = [(120.0, 120.0, 1.0), (120.0, 126.0, 120.0 / 126.0), (120.0, 60.0, 1.0), (120.0, 90.0, 8.0 / 9.0)];
    for (out_bpm, in_bpm, want) in pairs {
        let (a, b) = (steady(out_bpm), steady(in_bpm));
        let r = search::tempo_ratio(&s, &input(&a, &b));
        assert!((r - want).abs() < 1e-4, "{out_bpm} -> {in_bpm}: {r}");
    }
    let (a, b) = (steady(120.0), no_grid());
    assert_eq!(search::tempo_ratio(&s, &input(&a, &b)), 1.0);
}

/// Prints what the planner decides for typical pairs and how long it takes.
/// Run with `--release -- --nocapture report`.
#[test]
fn report() {
    let s = settings();
    let named = [
        ("steady120", steady(120.0)),
        ("steady126", steady(126.0)),
        ("steady90", steady(90.0)),
        ("fadeout", fade_out_tail()),
        ("quietintro", quiet_intro()),
        ("nogrid", no_grid()),
    ];
    for (an, a) in &named {
        for (bn, b) in &named {
            let i = input(a, b);
            let t = std::time::Instant::now();
            let p = plan(&s, &i);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            println!("{an:>10} -> {bn:<10} {ms:7.1} ms  [{}] {}", p.mv.name(), describe(&p));
        }
    }
    for (x, y) in [(120.0, 120.0), (120.0, 126.0)] {
        let (a, b) = (steady(x), steady(y));
        for c in candidates(&s, &input(&a, &b)) {
            println!("   candidate [{}] fails={} {}", c.mv.name(), c.checks.failures(), describe(&c));
        }
    }
}
