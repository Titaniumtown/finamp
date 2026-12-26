//! Data shared by the edge analysis, the planner and the renderer.

/// Sample rate of the mono signal the edge analysis works on.
pub const ANALYSIS_RATE: u32 = 11025;
/// Step of the level, onset and vocal curves, in seconds.
pub const CURVE_STEP_SECS: f32 = 0.05;
/// Step of the struck and kick curves, in seconds.
pub const FINE_STEP_SECS: f32 = 0.005;
/// Level curves never go below this.
pub const LEVEL_FLOOR_DB: f32 = -90.0;

/// Analysis of one end (the first or last part) of a track. Times are in
/// seconds from the start of the analysed buffer.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgeProfile {
    /// Full-band level in dB, 0.4 s window, one value per 50 ms.
    pub level: Vec<f32>,
    /// Level below 150 Hz in dB, 0.4 s window, per 50 ms.
    pub bass_level: Vec<f32>,
    /// Full-band level in dB, 0.1 s window, per 50 ms.
    pub fast_level: Vec<f32>,
    /// Onset strength (summed positive level rise over four bands), per 50 ms.
    pub onset: Vec<f32>,
    /// Low-band plus high-band flux, each normalised, per 5 ms. Range 0..2.
    pub struck: Vec<f32>,
    /// Normalised low-band flux, per 5 ms. Range 0..1.
    pub kick: Vec<f32>,
    /// Probability that a voice is present, per 50 ms. May be empty.
    pub vocal: Vec<f32>,
    /// Seconds per beat; 0 when no tempo was found.
    pub beat_period: f32,
    /// Time of one beat-grid line, in `[0, beat_period)`.
    pub beat_phase: f32,
    /// How well the tempo fits, 0..1. The grid is trusted from 0.2.
    pub beat_confidence: f32,
    /// Beat times.
    pub beats: Vec<f32>,
    /// Pitch class of the key, 0 = C .. 11 = B, or -1 when unknown.
    pub key: i32,
    pub key_minor: bool,
    pub key_confidence: f32,
}

impl Default for EdgeProfile {
    fn default() -> Self {
        Self {
            level: Vec::new(),
            bass_level: Vec::new(),
            fast_level: Vec::new(),
            onset: Vec::new(),
            struck: Vec::new(),
            kick: Vec::new(),
            vocal: Vec::new(),
            beat_period: 0.0,
            beat_phase: 0.0,
            beat_confidence: 0.0,
            beats: Vec::new(),
            key: -1,
            key_minor: false,
            key_confidence: 0.0,
        }
    }
}

impl EdgeProfile {
    pub fn has_beat(&self) -> bool {
        self.beat_period > 0.0 && self.beat_confidence >= 0.2
    }

    pub fn bpm(&self) -> f32 {
        if self.beat_period > 0.0 {
            60.0 / self.beat_period
        } else {
            0.0
        }
    }
}

/// Analysis of both ends of a track.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackEdges {
    /// Track length in seconds.
    pub duration: f32,
    /// Track time at which the tail profile starts.
    pub tail_start: f32,
    pub head: EdgeProfile,
    pub tail: EdgeProfile,
    /// Loudness of the main part of the track in dB (90th percentile of the
    /// level curve).
    pub body_db: f32,
    /// The same for the band below 150 Hz.
    pub bass_body_db: f32,
    /// Bar lines, in track time.
    pub bars: Vec<f32>,
    /// Phrase starts (every fourth bar), in track time.
    pub phrases: Vec<f32>,
    /// Section boundaries, in track time.
    pub sections: Vec<f32>,
}

impl Default for TrackEdges {
    fn default() -> Self {
        Self {
            duration: 0.0,
            tail_start: 0.0,
            head: EdgeProfile::default(),
            tail: EdgeProfile::default(),
            body_db: LEVEL_FLOOR_DB,
            bass_body_db: LEVEL_FLOOR_DB,
            bars: Vec::new(),
            phrases: Vec::new(),
            sections: Vec::new(),
        }
    }
}

impl TrackEdges {
    /// Whether there is enough here to plan a transition with.
    pub fn usable(&self) -> bool {
        self.duration > 0.0 && !self.head.level.is_empty() && !self.tail.level.is_empty()
    }
}

/// Which side of a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Outgoing,
    Incoming,
}

/// A fade on one side. Times are seconds from the moment the incoming track
/// starts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Fade {
    pub start: f32,
    /// Zero or less means no fade on this side.
    pub length: f32,
    /// Power (0..1) the fade bottoms out at.
    pub floor: f32,
    /// 0 is a plain equal-power fade; 1 to 3 are filter sweeps.
    pub style: i32,
}

/// Raises the floor of the incoming fade for a while.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Lift {
    pub start: f32,
    pub length: f32,
    pub db: f32,
}

/// A swap of one frequency band from the outgoing to the incoming track.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Swap {
    pub enabled: bool,
    pub centre: f32,
    pub length: f32,
    /// How far the band is cut on the side that does not have it, in dB.
    /// Unused for the bass swap.
    pub depth_db: f32,
}

impl Default for Swap {
    fn default() -> Self {
        Self { enabled: false, centre: 0.0, length: 0.25, depth_db: 12.0 }
    }
}

/// The kinds of transition the planner searches for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Move {
    #[default]
    None,
    Blend,
    IntroMix,
    OutroMix,
    Cut,
    Segue,
    Crossfade,
}

impl Move {
    pub fn name(self) -> &'static str {
        match self {
            Move::None => "none",
            Move::Blend => "blend",
            Move::IntroMix => "intro mix",
            Move::OutroMix => "outro mix",
            Move::Cut => "cut",
            Move::Segue => "segue",
            Move::Crossfade => "crossfade",
        }
    }
}

/// Values the planner measured about a plan, used to reject bad ones.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlanChecks {
    pub gap: f32,
    pub beat_gap: f32,
    pub beat_gap_scale: f32,
    pub off_beat: f32,
    pub vocals: f32,
    pub held_voice: f32,
}

impl PlanChecks {
    pub fn gap_fails(&self) -> bool {
        self.gap >= 0.5
    }
    pub fn beat_gap_fails(&self) -> bool {
        self.beat_gap > (4.0 * self.beat_gap_scale).max(2.0)
    }
    pub fn off_beat_fails(&self) -> bool {
        self.off_beat >= 2.0
    }
    pub fn vocals_fails(&self) -> bool {
        self.vocals >= 0.5
    }
    pub fn held_voice_fails(&self) -> bool {
        self.held_voice >= 1.0
    }
    pub fn failures(&self) -> u32 {
        [
            self.gap_fails(),
            self.beat_gap_fails(),
            self.off_beat_fails(),
            self.vocals_fails(),
            self.held_voice_fails(),
        ]
        .iter()
        .filter(|f| **f)
        .count() as u32
    }
}

/// Number of separate cost terms a plan records.
pub const COST_TERMS: usize = 20;

/// How two tracks meet. Time zero is the moment the incoming track starts;
/// the outgoing track ends `overlap` seconds later.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// Seconds both tracks play together.
    pub overlap: f32,
    /// Tempo ratio applied to the incoming track at time zero.
    pub rate: f32,
    /// Seconds after the overlap over which the incoming track returns to
    /// its own tempo (when `ramps` is false).
    pub release: f32,
    /// When true both tracks' tempos are ramped across the overlap instead.
    pub ramps: bool,
    /// Tempo ratio the outgoing track reaches at the end of its ramp.
    pub out_end_rate: f32,
    /// Length of the tempo ramp; zero means the whole overlap.
    pub ramp_length: f32,
    pub out_fade: Fade,
    pub in_fade: Fade,
    pub bass_swap: Swap,
    pub mid_swap: Swap,
    pub high_swap: Swap,
    /// Cut applied to the incoming track's mids, easing off over its fade.
    pub in_mid_dip_db: f32,
    pub lifts: Vec<Lift>,
    /// Shift applied to the overlap to land a hit on the beat.
    pub nudge: f32,
    pub costs: [f32; COST_TERMS],
    pub checks: PlanChecks,
    /// The incoming beat takes over soon after the last outgoing beat.
    pub beat_takeover: bool,
    /// Beat phase mismatch, 0..0.5, or -1 when unknown.
    pub phase: f32,
    /// Short label of what the plan amounts to, such as "blend" or "cut".
    pub kind: String,
    pub mv: Move,
    /// When set, the moment "now playing" switches to the incoming track,
    /// in place of the one derived from the fades.
    pub handover: Option<f32>,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            overlap: 0.0,
            rate: 1.0,
            release: 0.0,
            ramps: false,
            out_end_rate: 1.0,
            ramp_length: 0.0,
            out_fade: Fade::default(),
            in_fade: Fade::default(),
            bass_swap: Swap::default(),
            mid_swap: Swap::default(),
            high_swap: Swap::default(),
            in_mid_dip_db: 0.0,
            lifts: Vec::new(),
            nudge: 0.0,
            costs: [0.0; COST_TERMS],
            checks: PlanChecks::default(),
            beat_takeover: false,
            phase: -1.0,
            kind: String::new(),
            mv: Move::None,
            handover: None,
        }
    }
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

/// Rounds an overlap to the planner's 50 ms grid.
pub fn quantize_overlap(secs: f32) -> f32 {
    ((secs / 0.05).round() * 0.05).max(0.0)
}

impl Plan {
    pub fn cost(&self) -> f32 {
        self.costs.iter().sum()
    }

    /// The same plan for tracks that both play `speed` times as fast.
    /// Everything in it happens at the same places in the music, so
    /// beats that met still meet.
    pub fn at_speed(mut self, speed: f64) -> Self {
        if speed == 1.0 || !(speed.is_finite() && speed > 0.0) {
            return self;
        }
        let k = (1.0 / speed) as f32;
        for secs in [&mut self.overlap, &mut self.release, &mut self.ramp_length, &mut self.nudge] {
            *secs *= k;
        }
        for fade in [&mut self.out_fade, &mut self.in_fade] {
            fade.start *= k;
            fade.length *= k;
        }
        for swap in [&mut self.bass_swap, &mut self.mid_swap, &mut self.high_swap] {
            swap.centre *= k;
            swap.length *= k;
        }
        for lift in &mut self.lifts {
            lift.start *= k;
            lift.length *= k;
        }
        self.handover = self.handover.map(|at| at * k);
        self
    }

    fn fade(&self, side: Side) -> &Fade {
        match side {
            Side::Outgoing => &self.out_fade,
            Side::Incoming => &self.in_fade,
        }
    }

    /// Amplitude gain of one side's fade at time `t`.
    pub fn gain_at(&self, side: Side, t: f32) -> f32 {
        let f = self.fade(side);
        if f.length <= 0.0 {
            return 1.0;
        }
        let mut p = clamp01((t - f.start) / f.length);
        if side == Side::Outgoing {
            p = 1.0 - p;
        }
        let s = (p * std::f32::consts::FRAC_PI_2).sin();
        let mut floor = f.floor;
        if side == Side::Incoming && floor > 0.0 && !self.lifts.is_empty() {
            let lift = self.lift_db_at(t);
            if lift > 0.0 {
                floor *= 10f32.powf(lift / 10.0);
                if floor >= 1.0 {
                    return 1.0;
                }
            }
        }
        (floor + (1.0 - floor) * s * s).sqrt()
    }

    /// How far the incoming fade's floor is raised at `t`, in dB.
    pub fn lift_db_at(&self, t: f32) -> f32 {
        let mut best = 0.0f32;
        for l in &self.lifts {
            if t > l.start && t < l.start + l.length {
                let u = ((t - l.start) / 0.4).min(1.0).min((l.start + l.length - t) / 0.4);
                best = best.max(l.db * u * u * (3.0 - 2.0 * u));
            }
        }
        best
    }

    fn swap_angle(swap: &Swap, t: f32) -> f32 {
        let q = (t - (swap.centre - swap.length / 2.0)) / swap.length;
        if q < 0.0 {
            0.0
        } else if q > 1.0 {
            std::f32::consts::FRAC_PI_2
        } else {
            q * std::f32::consts::FRAC_PI_2
        }
    }

    fn swap_share(swap: &Swap, side: Side, t: f32) -> f32 {
        let a = Self::swap_angle(swap, t);
        match side {
            Side::Outgoing => a.cos(),
            Side::Incoming => a.sin(),
        }
    }

    /// Share (0..1) of its bass one side keeps at `t`.
    pub fn bass_gain_at(&self, side: Side, t: f32) -> f32 {
        if !self.bass_swap.enabled {
            return 1.0;
        }
        Self::swap_share(&self.bass_swap, side, t)
    }

    fn swap_db(swap: &Swap, side: Side, t: f32) -> f32 {
        let g = Self::swap_share(swap, side, t);
        let k = 10f32.powf(-swap.depth_db / 20.0);
        20.0 * ((1.0 - k) * g + k).log10()
    }

    /// Gain of the mid band for one side at `t`, in dB.
    pub fn mid_gain_db_at(&self, side: Side, t: f32) -> f32 {
        let dip_applies =
            side == Side::Incoming && self.in_mid_dip_db > 0.0 && self.in_fade.length > 0.0;
        let dip = if dip_applies {
            let p = (t - self.in_fade.start) / self.in_fade.length;
            if p < 0.0 {
                -self.in_mid_dip_db
            } else if p <= 1.0 {
                -self.in_mid_dip_db * (1.0 - p)
            } else {
                0.0
            }
        } else {
            0.0
        };
        if !self.mid_swap.enabled {
            return if dip_applies { dip.max(-30.0) } else { 0.0 };
        }
        (dip + Self::swap_db(&self.mid_swap, side, t)).max(-30.0)
    }

    /// Gain of the high band for one side at `t`, in dB.
    pub fn high_gain_db_at(&self, side: Side, t: f32) -> f32 {
        if !self.high_swap.enabled {
            return 0.0;
        }
        Self::swap_db(&self.high_swap, side, t)
    }

    pub fn ramp_length_seconds(&self) -> f32 {
        if self.ramp_length > 0.0 && self.ramp_length <= self.overlap {
            self.ramp_length
        } else {
            self.overlap
        }
    }

    fn ramp_fraction(&self, t: f32) -> f32 {
        let len = self.ramp_length_seconds();
        if len <= 0.0 {
            1.0
        } else {
            clamp01(t / len)
        }
    }

    /// Tempo ratio of the incoming track at `t`.
    pub fn incoming_rate_at(&self, t: f32) -> f32 {
        if self.ramps {
            return self.rate + (1.0 - self.rate) * self.ramp_fraction(t);
        }
        if self.rate == 1.0 || t <= self.overlap {
            self.rate
        } else if self.release <= 0.0 || t >= self.overlap + self.release {
            1.0
        } else {
            self.rate + (t - self.overlap) / self.release * (1.0 - self.rate)
        }
    }

    /// Tempo ratio of the outgoing track at `t`.
    pub fn outgoing_rate_at(&self, t: f32) -> f32 {
        if !self.ramps {
            return 1.0;
        }
        1.0 + self.ramp_fraction(t) * (self.out_end_rate - 1.0)
    }

    /// Scales a level shared between the tracks while one side's shaped fade
    /// runs.
    pub fn clash_share_at(&self, side: Side, t: f32, share: f32) -> f32 {
        let f = self.fade(side);
        if f.style == 0 || f.length <= 0.0 {
            return 1.0;
        }
        let mut p = clamp01((t - f.start) / f.length);
        if side == Side::Incoming {
            p = 1.0 - p;
        }
        1.0 - (1.0 - share) * p
    }

    /// Ends the tempo ramp at `x` seconds and shifts the plan to match.
    pub fn end_ramp_at(&mut self, x: f32) {
        let e = x.min(self.overlap);
        self.ramp_length = e;
        let delta = (self.rate - 1.0) * (self.overlap - e) / 2.0;
        self.overlap += delta;
        if self.out_fade.length > 0.0 {
            self.out_fade.start = (self.out_fade.start + delta).max(0.0);
        }
        for swap in [&mut self.bass_swap, &mut self.mid_swap, &mut self.high_swap] {
            if swap.enabled {
                swap.centre += delta;
            }
        }
    }

    /// The moment "now playing" should switch to the incoming track.
    pub fn handover_seconds(&self) -> f32 {
        if let Some(at) = self.handover {
            at
        } else if self.in_fade.length > 0.0 {
            self.in_fade.start + self.in_fade.length / 2.0
        } else {
            self.overlap / 2.0
        }
    }

    /// The overlap measured in the incoming track's own time.
    pub fn settled_overlap_seconds(&self) -> f32 {
        if self.ramps {
            self.overlap - (1.0 - self.rate) * self.ramp_length_seconds() / 2.0
        } else {
            self.overlap + (self.release / 2.0 + self.overlap) * (self.rate - 1.0)
        }
    }

    pub fn overlap_for_settled(settled: f32, rate: f32, x: f32) -> f32 {
        (settled - (rate - 1.0) * x / 2.0) / rate
    }

    /// Seconds of the outgoing track's own audio consumed during the overlap.
    pub fn outgoing_played_seconds(&self) -> f32 {
        if !self.ramps {
            return self.overlap;
        }
        let l = self.ramp_length_seconds();
        (1.0 + self.out_end_rate) * l / 2.0 + (self.overlap - l) * self.out_end_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_at_another_speed_does_the_same_at_the_same_places() {
        let mut p = Plan { overlap: 8.0, rate: 1.05, release: 4.0, handover: Some(3.0), ..Default::default() };
        p.out_fade = Fade { start: 2.0, length: 4.0, floor: 0.0, style: 1 };
        p.in_fade = Fade { start: 1.0, length: 3.0, floor: 0.1, style: 0 };
        p.bass_swap = Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 12.0 };
        for speed in [0.5f32, 1.25, 2.0] {
            let q = p.clone().at_speed(f64::from(speed));
            assert!((q.handover_seconds() * speed - p.handover_seconds()).abs() < 1e-4);
            assert!((q.settled_overlap_seconds() * speed - p.settled_overlap_seconds()).abs() < 1e-4);
            for i in 0..140 {
                let t = i as f32 * 0.1;
                assert!((q.incoming_rate_at(t / speed) - p.incoming_rate_at(t)).abs() < 1e-4);
                for side in [Side::Outgoing, Side::Incoming] {
                    assert!((q.gain_at(side, t / speed) - p.gain_at(side, t)).abs() < 1e-3);
                    assert!((q.bass_gain_at(side, t / speed) - p.bass_gain_at(side, t)).abs() < 1e-3);
                }
            }
        }
        assert_eq!(p.clone().at_speed(1.0), p);
    }

    #[test]
    fn default_plan_is_transparent() {
        let p = Plan::default();
        for t in [-1.0, 0.0, 3.0] {
            assert_eq!(p.gain_at(Side::Outgoing, t), 1.0);
            assert_eq!(p.gain_at(Side::Incoming, t), 1.0);
            assert_eq!(p.bass_gain_at(Side::Outgoing, t), 1.0);
            assert_eq!(p.mid_gain_db_at(Side::Incoming, t), 0.0);
            assert_eq!(p.high_gain_db_at(Side::Outgoing, t), 0.0);
            assert_eq!(p.incoming_rate_at(t), 1.0);
            assert_eq!(p.outgoing_rate_at(t), 1.0);
        }
    }

    #[test]
    fn fades_are_equal_power_with_a_floor() {
        let mut p = Plan { overlap: 8.0, ..Default::default() };
        p.out_fade = Fade { start: 2.0, length: 4.0, floor: 0.0, style: 0 };
        p.in_fade = Fade { start: 2.0, length: 4.0, floor: 0.0, style: 0 };
        for t in [2.0f32, 3.0, 4.0, 5.5, 6.0] {
            let (a, b) = (p.gain_at(Side::Outgoing, t), p.gain_at(Side::Incoming, t));
            assert!((a * a + b * b - 1.0).abs() < 1e-5);
        }
        p.in_fade.floor = 0.25;
        assert!((p.gain_at(Side::Incoming, 0.0) - 0.5).abs() < 1e-6);
        assert!((p.gain_at(Side::Incoming, 6.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn lift_raises_the_incoming_floor() {
        let mut p = Plan { overlap: 8.0, ..Default::default() };
        p.in_fade = Fade { start: 4.0, length: 2.0, floor: 0.1, style: 0 };
        p.lifts.push(Lift { start: 1.0, length: 2.0, db: 6.0 });
        assert_eq!(p.lift_db_at(0.5), 0.0);
        assert!((p.lift_db_at(2.0) - 6.0).abs() < 1e-6);
        let lifted = p.gain_at(Side::Incoming, 2.0);
        assert!((lifted - (0.1f32 * 10f32.powf(0.6)).sqrt()).abs() < 1e-5);
        assert!(lifted > p.gain_at(Side::Incoming, 3.5));
    }

    #[test]
    fn bass_swap_hands_over_at_its_centre() {
        let mut p = Plan::default();
        p.bass_swap = Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 0.0 };
        assert_eq!(p.bass_gain_at(Side::Outgoing, 3.0), 1.0);
        assert!(p.bass_gain_at(Side::Incoming, 3.0).abs() < 1e-6);
        let (a, b) = (p.bass_gain_at(Side::Outgoing, 4.0), p.bass_gain_at(Side::Incoming, 4.0));
        assert!((a - b).abs() < 1e-6);
        assert!(p.bass_gain_at(Side::Outgoing, 5.0).abs() < 1e-6);
    }

    #[test]
    fn mid_dip_eases_off_and_is_clamped() {
        let mut p = Plan::default();
        p.in_fade = Fade { start: 1.0, length: 2.0, floor: 0.0, style: 0 };
        p.in_mid_dip_db = 15.0;
        assert_eq!(p.mid_gain_db_at(Side::Incoming, 0.0), -15.0);
        assert!((p.mid_gain_db_at(Side::Incoming, 2.0) + 7.5).abs() < 1e-5);
        assert_eq!(p.mid_gain_db_at(Side::Incoming, 4.0), 0.0);
        assert_eq!(p.mid_gain_db_at(Side::Outgoing, 0.0), 0.0);
        p.mid_swap = Swap { enabled: true, centre: 5.0, length: 1.0, depth_db: 40.0 };
        assert_eq!(p.mid_gain_db_at(Side::Incoming, 0.0), -30.0);
    }

    #[test]
    fn rates_follow_the_plan() {
        let mut p = Plan { overlap: 10.0, rate: 1.1, release: 4.0, ..Default::default() };
        assert_eq!(p.incoming_rate_at(5.0), 1.1);
        assert!((p.incoming_rate_at(12.0) - 1.05).abs() < 1e-6);
        assert_eq!(p.incoming_rate_at(14.0), 1.0);
        assert_eq!(p.outgoing_rate_at(5.0), 1.0);
        assert!((p.settled_overlap_seconds() - 11.2).abs() < 1e-5);

        p.ramps = true;
        p.out_end_rate = 1.0 / 1.1;
        assert!((p.incoming_rate_at(5.0) - 1.05).abs() < 1e-6);
        assert_eq!(p.incoming_rate_at(10.0), 1.0);
        assert!((p.outgoing_rate_at(10.0) - 1.0 / 1.1).abs() < 1e-6);
        assert!((p.outgoing_played_seconds() - (1.0 + 1.0 / 1.1) * 5.0).abs() < 1e-4);
    }

    #[test]
    fn overlap_is_quantized_to_50_ms() {
        assert!((quantize_overlap(1.234) - 1.25).abs() < 1e-6);
        assert_eq!(quantize_overlap(-0.3), 0.0);
    }

    #[test]
    fn checks_use_their_thresholds() {
        let mut c = PlanChecks::default();
        assert_eq!(c.failures(), 0);
        c.gap = 0.5;
        c.beat_gap = 2.5;
        c.beat_gap_scale = 0.4;
        c.held_voice = 1.0;
        assert_eq!(c.failures(), 3);
        c.beat_gap_scale = 1.0;
        assert_eq!(c.failures(), 2);
    }
}
