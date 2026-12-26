//! Copies of a track's edge analysis with the time axis changed to what is
//! heard when the track is tempo-stretched.

use std::cell::OnceCell;

use super::context::{self, Context};
use super::search::tempo_ratio;
use super::util::HOP;
use super::{Input, Settings};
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
fn incoming_at_rate(src: &TrackEdges, r: f32) -> TrackEdges {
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
fn ramped_pair(input: &Input, r: f32) -> (TrackEdges, TrackEdges) {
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

/// A pair as it was recorded and, if the tempos are matched, as it is heard
/// then, with what every evaluation reads from each. Both are worked out
/// when first asked for and shared by all the moves planned for the pair.
pub(super) struct Views<'a> {
    pub settings: &'a Settings,
    pub input: Input<'a>,
    recorded: OnceCell<Context>,
    retimed: OnceCell<(Option<TrackEdges>, TrackEdges)>,
    matched: OnceCell<Context>,
}

impl<'a> Views<'a> {
    pub(super) fn new(settings: &'a Settings, input: &Input<'a>) -> Self {
        let (recorded, retimed, matched) = Default::default();
        Self { settings, input: *input, recorded, retimed, matched }
    }

    /// The tracks as they were recorded.
    pub(super) fn recorded(&self) -> &Context {
        self.recorded.get_or_init(|| context::build(self.settings, &self.input))
    }

    /// The tracks with their tempos matched, at [`tempo_ratio`]: both of
    /// them where the tempo glides, only the incoming one otherwise.
    pub(super) fn matched_input(&self) -> Input<'_> {
        let (out, inc) = self.retimed.get_or_init(|| {
            let r = tempo_ratio(self.settings, &self.input);
            if self.settings.ramps {
                let (out, inc) = ramped_pair(&self.input, r);
                (Some(out), inc)
            } else {
                (None, incoming_at_rate(self.input.incoming, r))
            }
        });
        Input { outgoing: out.as_ref().unwrap_or(self.input.outgoing), incoming: inc, ..self.input }
    }

    pub(super) fn matched(&self) -> &Context {
        self.matched.get_or_init(|| context::build(self.settings, &self.matched_input()))
    }

    /// The tracks as they are heard in `plan`.
    pub(super) fn heard_in(&self, plan: &Plan) -> (Input<'_>, &Context) {
        if plan.ramps || plan.rate != 1.0 {
            (self.matched_input(), self.matched())
        } else {
            (self.input, self.recorded())
        }
    }
}
