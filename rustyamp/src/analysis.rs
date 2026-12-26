//! Loudness ramps: how a track's loudness rises at its start and falls at its
//! end. The transition planner uses them to decide how far two tracks overlap.
//!
//! A ramp is a short list of (level, time) points. For the start ramp, each
//! point says when the track first reaches a level; for the end ramp, how long
//! before the end the track was last at that level.

use crate::CHANNELS;
use ebur128::{EbuR128, Mode};

/// Momentary loudness is sampled this often.
pub const LOUDNESS_STEP_SECS: f32 = 0.1;

/// Ramp levels are momentary loudness in LUFS shifted by this much, so that a
/// level of 0 corresponds to -15 LUFS.
pub const RAMP_OFFSET_DB: f32 = 15.0;
/// Ramp levels are clamped to plus or minus this.
pub const RAMP_LIMIT_DB: f32 = 51.0;

/// Levels at which a ramp records a point.
pub const RAMP_THRESHOLDS: [f32; 15] = [
    -90.0, -60.0, -40.0, -30.0, -24.0, -21.0, -18.0, -15.0, -12.0, -9.0, -6.0, -3.0, 0.0, 3.0, 6.0,
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RampPoint {
    /// Ramp level in dB (see [`RAMP_OFFSET_DB`]).
    pub db: f32,
    /// Seconds from the start of the track (start ramp) or before its end
    /// (end ramp).
    pub t: f32,
}

pub type Ramp = Vec<RampPoint>;

/// Converts momentary loudness in LUFS to a ramp level.
pub fn ramp_level(lufs: f32) -> f32 {
    if !lufs.is_finite() {
        return -RAMP_LIMIT_DB;
    }
    (lufs + RAMP_OFFSET_DB).clamp(-RAMP_LIMIT_DB, RAMP_LIMIT_DB)
}

/// Builds the start and end ramps from momentary loudness sampled every `dt`
/// seconds over a track `duration` seconds long.
pub fn extract_ramps(loudness_lufs: &[f32], dt: f32, duration: f32) -> (Ramp, Ramp) {
    const N: usize = RAMP_THRESHOLDS.len();
    let mut first: [Option<RampPoint>; N] = [None; N];
    let mut last: [Option<RampPoint>; N] = [None; N];
    if loudness_lufs.is_empty() || duration <= 0.0 {
        return (Vec::new(), Vec::new());
    }
    for (i, lufs) in loudness_lufs.iter().enumerate() {
        let db = ramp_level(*lufs);
        let t = i as f32 * dt;
        for k in 0..N {
            if db >= RAMP_THRESHOLDS[k] {
                if first[k].is_none() {
                    first[k] = Some(RampPoint { db, t });
                }
                last[k] = Some(RampPoint { db, t: duration - t });
            }
        }
    }
    let collect = |points: &[Option<RampPoint>; N]| {
        let mut out: Ramp = Vec::new();
        for p in points.iter().flatten() {
            if out.last() != Some(p) {
                out.push(*p);
            }
        }
        out
    };
    (collect(&first), collect(&last))
}

/// The time at which a ramp reaches `db`, interpolating between points.
/// Returns 0 if the ramp never gets that loud.
pub fn time_for_loudness(ramp: &[RampPoint], db: f32) -> f32 {
    let mut prev: Option<RampPoint> = None;
    for p in ramp {
        if p.db == db {
            return p.t;
        }
        if p.db > db {
            return match prev {
                Some(q) => q.t + (db - q.db) * (p.t - q.t) / (p.db - q.db),
                None => p.t,
            };
        }
        prev = Some(*p);
    }
    0.0
}

/// Writes a ramp as `"db t;db t;..."`.
pub fn format_ramp(ramp: &[RampPoint]) -> String {
    ramp.iter().map(|p| format!("{:.4} {:.4}", p.db, p.t)).collect::<Vec<_>>().join(";")
}

/// Reads a ramp written by [`format_ramp`]. Malformed entries are skipped.
pub fn parse_ramp(text: &str) -> Ramp {
    text.split(';')
        .filter_map(|entry| {
            let mut it = entry.split_whitespace().map(|v| v.parse::<f32>());
            match (it.next(), it.next()) {
                (Some(Ok(db)), Some(Ok(t))) if db.is_finite() && t.is_finite() => {
                    Some(RampPoint { db, t })
                }
                _ => None,
            }
        })
        .collect()
}

/// Measures momentary loudness (EBU R128, 400 ms window) of interleaved stereo
/// audio, one value every [`LOUDNESS_STEP_SECS`].
pub struct LoudnessMeter {
    ebu: EbuR128,
    step_frames: usize,
    pending: usize,
    frames: u64,
    rate: u32,
    values: Vec<f32>,
}

impl LoudnessMeter {
    pub fn new(rate: u32) -> Self {
        let ebu = EbuR128::new(CHANNELS as u32, rate, Mode::M).expect("valid loudness meter setup");
        let step_frames = ((rate as f32 * LOUDNESS_STEP_SECS).round() as usize).max(1);
        Self { ebu, step_frames, pending: 0, frames: 0, rate, values: Vec::new() }
    }

    pub fn push(&mut self, mut interleaved: &[f32]) {
        while !interleaved.is_empty() {
            let frames = interleaved.len() / CHANNELS;
            let take = frames.min(self.step_frames - self.pending);
            if take == 0 {
                break;
            }
            let (now, rest) = interleaved.split_at(take * CHANNELS);
            let _ = self.ebu.add_frames_f32(now);
            self.pending += take;
            self.frames += take as u64;
            if self.pending == self.step_frames {
                self.pending = 0;
                let lufs = self.ebu.loudness_momentary().unwrap_or(f64::NEG_INFINITY);
                self.values.push(lufs as f32);
            }
            interleaved = rest;
        }
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn duration_secs(&self) -> f32 {
        self.frames as f32 / self.rate as f32
    }

    /// Momentary loudness values in LUFS gathered so far.
    pub fn values(&self) -> &[f32] {
        &self.values
    }

    pub fn ramps(&self) -> (Ramp, Ramp) {
        extract_ramps(&self.values, LOUDNESS_STEP_SECS, self.duration_secs())
    }
}

/// Measures the loudness ramps the way the reference player does: on the
/// mono 11,025 Hz analysis signal, one momentary reading every 1,102
/// samples (a tenth of a second).
pub struct RampMeter {
    ebu: EbuR128,
    pending: usize,
    samples: u64,
    values: Vec<f32>,
    /// The stretch of the track, in seconds, that was not measured.
    skipped: Option<(f32, f32)>,
}

impl RampMeter {
    pub const RATE: u32 = 11_025;
    const STEP: usize = 1102;

    pub fn new() -> Self {
        let ebu = EbuR128::new(1, Self::RATE, Mode::M).expect("valid loudness meter setup");
        Self { ebu, pending: 0, samples: 0, values: Vec::new(), skipped: None }
    }

    /// Adds mono samples at 11,025 Hz.
    pub fn push(&mut self, mut mono: &[f32]) {
        while !mono.is_empty() {
            let take = mono.len().min(Self::STEP - self.pending);
            let (now, rest) = mono.split_at(take);
            let _ = self.ebu.add_frames_f32(now);
            self.pending += take;
            self.samples += take as u64;
            if self.pending == Self::STEP {
                self.pending = 0;
                let lufs = self.ebu.loudness_momentary().unwrap_or(f64::NEG_INFINITY);
                self.values.push(lufs as f32);
            }
            mono = rest;
        }
    }

    /// Counts `samples` of the track as passed without their being
    /// measured, as silence: for a track of which only the two ends are
    /// at hand.
    pub fn skip(&mut self, samples: u64) {
        self.samples += samples;
        let values = (self.samples / Self::STEP as u64) as usize;
        if self.values.len() < values {
            self.values.resize(values, f32::NEG_INFINITY);
        }
        self.pending = (self.samples % Self::STEP as u64) as usize;
        self.ebu = EbuR128::new(1, Self::RATE, Mode::M).expect("valid loudness meter setup");
        let from = (self.samples - samples) as f32 / Self::RATE as f32;
        self.skipped = Some((from, self.samples as f32 / Self::RATE as f32));
    }

    pub fn ramps(&self) -> (Ramp, Ramp) {
        let duration = self.samples as f32 / Self::RATE as f32;
        let (mut start, mut end) = extract_ramps(&self.values, LOUDNESS_STEP_SECS, duration);
        if let Some((from, to)) = self.skipped {
            // A level first reached past what was skipped, or last
            // reached before it, was in truth reached somewhere in it,
            // or there: at its edge is the nearest that can be said.
            for point in &mut start {
                point.t = point.t.min(from);
            }
            for point in &mut end {
                point.t = point.t.min(duration - to);
            }
        }
        (start, end)
    }
}

impl Default for RampMeter {
    fn default() -> Self {
        Self::new()
    }
}

/// What the planner needs to know about one track.
#[derive(Clone, Debug, Default)]
pub struct TrackProfile {
    /// Sample rate the frame counts refer to (the engine's output rate).
    pub rate: u32,
    pub frames_total: u64,
    pub start_ramp: Ramp,
    pub end_ramp: Ramp,
    /// Normalization gain applied to the track, in dB. Zero when volume
    /// normalization is off.
    pub gain_db: f32,
    /// Loudness of the whole track (EBU R128, integrated), in LUFS.
    /// `None` when it was not measured or the track is silent.
    pub loudness_lufs: Option<f32>,
    /// The largest sample, as a fraction of full scale.
    pub peak: Option<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ramp_level_is_shifted_and_clamped() {
        assert_eq!(ramp_level(-15.0), 0.0);
        assert_eq!(ramp_level(-31.0), -16.0);
        assert_eq!(ramp_level(f32::NEG_INFINITY), -51.0);
        assert_eq!(ramp_level(-100.0), -51.0);
    }

    #[test]
    fn ramps_of_a_fade_in_and_out() {
        // Silence, a rise of 6 dB per second to -15 LUFS, 10 s steady, then a
        // fall of 3 dB per second.
        let dt = 0.1;
        let mut l: Vec<f32> = Vec::new();
        l.extend(std::iter::repeat(f32::NEG_INFINITY).take(10));
        l.extend((0..50).map(|i| -45.0 + i as f32 * 0.6));
        l.extend(std::iter::repeat(-15.0).take(100));
        l.extend((0..100).map(|i| -15.0 - i as f32 * 0.3));
        let duration = l.len() as f32 * dt;
        let (start, end) = extract_ramps(&l, dt, duration);

        // The start ramp reaches -16 (that is -31 LUFS) about 1 s of silence
        // plus 14 dB of rise at 6 dB/s later.
        let t = time_for_loudness(&start, -16.0);
        assert!((t - (1.0 + 14.0 / 6.0)).abs() < 0.2, "{t}");

        // The end ramp is last at -16 about 16 dB of fall at 3 dB/s after the
        // fade begins, which is 10 s minus that before the end.
        let t = time_for_loudness(&end, -16.0);
        assert!((t - (10.0 - 16.0 / 3.0)).abs() < 0.2, "{t}");
    }

    #[test]
    fn cold_start_and_end_have_no_ramp_time() {
        let l = vec![-12.0f32; 300];
        let (start, end) = extract_ramps(&l, 0.1, 30.0);
        assert_eq!(time_for_loudness(&start, -16.0), 0.0);
        assert!(time_for_loudness(&end, -16.0) <= 0.11);
    }

    #[test]
    fn ramp_text_round_trips() {
        let ramp = vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: -15.5, t: 2.3 }];
        assert_eq!(parse_ramp(&format_ramp(&ramp)), ramp);
        assert_eq!(parse_ramp("junk;1 2;;3"), vec![RampPoint { db: 1.0, t: 2.0 }]);
    }

    #[test]
    fn meter_reads_a_steady_tone() {
        let rate = 48000;
        let mut m = LoudnessMeter::new(rate);
        let tone: Vec<f32> = (0..rate * 2)
            .flat_map(|i| {
                let s = 0.25 * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / rate as f32).sin();
                [s, s]
            })
            .collect();
        m.push(&tone);
        assert_eq!(m.values().len(), 20);
        // A 1 kHz sine at -12 dBFS peak in both channels reads about -12 LUFS.
        let last = *m.values().last().unwrap();
        assert!((last - (-12.0)).abs() < 1.0, "{last}");
    }
}
