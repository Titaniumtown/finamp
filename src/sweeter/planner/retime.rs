//! Copies of a track's edge analysis with the time axis changed to what is
//! heard when the track is tempo-stretched.

use super::util::HOP;
use super::Input;
use crate::sweeter::types::{Plan, TrackEdges};

fn sane_rate(r: f32) -> bool {
    r.is_finite() && r > 0.0
}

/// Resamples a per-frame curve by mapping output frame `j` to a source
/// position; positions outside the curve read its ends.
fn resample(v: &[f32], position: impl Fn(f32) -> f32) -> Vec<f32> {
    let n = v.len();
    (0..n)
        .map(|j| {
            let p = position(j as f32);
            if !(p > 0.0) {
                v[0]
            } else if p >= n as f32 - 1.0 {
                v[n - 1]
            } else {
                let i = p as usize;
                let f = p - i as f32;
                (1.0 - f) * v[i] + f * v[i + 1]
            }
        })
        .collect()
}

/// The incoming track as heard when played at a constant rate `r` from its
/// start. Only the intro curves that follow the music in time are moved; the
/// fast level and the fine onset curves are left as they are.
pub(super) fn incoming_at_rate(src: &TrackEdges, r: f32) -> TrackEdges {
    let mut out = src.clone();
    if !sane_rate(r) {
        return out;
    }
    let head = &mut out.head;
    head.level = resample(&src.head.level, |j| j * r);
    head.bass_level = resample(&src.head.bass_level, |j| j * r);
    head.onset = resample(&src.head.onset, |j| j * r);
    head.vocal = resample(&src.head.vocal, |j| j * r);
    head.beat_period /= r;
    head.beat_phase /= r;
    for b in &mut head.beats {
        *b /= r;
    }
    for t in out.sections.iter_mut().chain(out.phrases.iter_mut()) {
        *t /= r;
    }
    out
}

/// Both tracks as heard when their tempos glide across the overlap: the
/// outgoing tail is compressed towards its end by the mean of 1 and 1/r, the
/// incoming intro plays at the mean of 1 and r.
pub(super) fn ramped_pair(input: &Input, r: f32) -> (TrackEdges, TrackEdges) {
    if !sane_rate(r) {
        return (input.outgoing.clone(), input.incoming.clone());
    }
    let s = (1.0 + 1.0 / r) * 0.5;
    let src = input.outgoing;
    let mut out = src.clone();
    let frames = (src.duration - src.tail_start) / HOP;
    let pos = |j: f32| frames - (frames - j) * s;
    out.tail.level = resample(&src.tail.level, pos);
    out.tail.bass_level = resample(&src.tail.bass_level, pos);
    out.tail.onset = resample(&src.tail.onset, pos);
    out.tail.vocal = resample(&src.tail.vocal, pos);
    let window = HOP * frames;
    out.tail.beat_period /= s;
    out.tail.beat_phase = window - (window - src.tail.beat_phase) / s;
    for b in &mut out.tail.beats {
        *b = window - (window - *b) / s;
    }
    let d = src.duration;
    for t in out.sections.iter_mut().chain(out.phrases.iter_mut()) {
        *t = d - (d - *t) / s;
    }
    (out, incoming_at_rate(input.incoming, (1.0 + r) * 0.5))
}

/// Holds whichever re-timed copies a plan calls for.
pub(super) struct Retimed {
    out: Option<TrackEdges>,
    inc: Option<TrackEdges>,
}

impl Retimed {
    /// Re-times for a plan: both sides when it ramps, the incoming side when
    /// its rate differs from 1 by more than `tolerance`, otherwise nothing.
    pub(super) fn for_plan(input: &Input, plan: &Plan, tolerance: f32) -> Self {
        if plan.ramps {
            let (o, i) = ramped_pair(input, plan.rate);
            Self { out: Some(o), inc: Some(i) }
        } else if (plan.rate - 1.0).abs() > tolerance || plan.rate.is_nan() {
            Self { out: None, inc: Some(incoming_at_rate(input.incoming, plan.rate)) }
        } else {
            Self { out: None, inc: None }
        }
    }

    pub(super) fn input<'a>(&'a self, original: &Input<'a>) -> Input<'a> {
        Input {
            outgoing: self.out.as_ref().unwrap_or(original.outgoing),
            incoming: self.inc.as_ref().unwrap_or(original.incoming),
            out_gain_db: original.out_gain_db,
            in_gain_db: original.in_gain_db,
        }
    }
}
