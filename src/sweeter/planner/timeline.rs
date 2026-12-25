//! The frame axis of one overlap length: frame 0 is the moment the incoming
//! track starts, frame `n` the end of the outgoing track.

use super::context::Context;
use super::util::*;
use super::Input;

/// Most beats listed for one side; guards against a tiny beat period.
const MAX_BEATS: usize = 4096;

struct Grids {
    big: f32,
    big_anchor: f32,
    small: f32,
    small_anchor: f32,
    multiple: f32,
}

pub(super) struct Timeline {
    /// Overlap in frames.
    pub n: i32,
    pub first: i32,
    pub last: i32,
    /// Outgoing beat times that fall inside the overlap.
    pub out_beats: Vec<f32>,
    /// Incoming beat times that fall inside the overlap.
    pub in_beats: Vec<f32>,
    /// Distance of the incoming anchor beat from the outgoing grid, 0..0.5
    /// beats, or -1 when unknown.
    pub phase: f32,
    /// The incoming beat nearest the point where the intro becomes audible.
    pub anchor_beat: f32,
    grids: Option<Grids>,
}

fn frac_distance(x: f32) -> f32 {
    let f = x - x.floor();
    f.min(1.0 - f)
}

impl Timeline {
    pub(super) fn new(input: &Input, ctx: &Context, n: i32) -> Self {
        let out = input.outgoing;
        let inc = input.incoming;
        let p_out = out.tail.beat_period;
        let p_in = inc.head.beat_period;
        let ovl = n as f32 * HOP;
        // Outgoing grid anchor in overlap time.
        let out_anchor = (out.tail.beat_phase + out.tail_start) - (out.duration - ovl);
        let in_anchor = inc.head.beat_phase;

        let grids = if ctx.rhythm_bass > 0.0 && p_out > 0.0 && p_in > 0.0 {
            let (big, big_anchor, small, small_anchor) = if p_out < p_in {
                (p_in, in_anchor, p_out, out_anchor)
            } else {
                (p_out, out_anchor, p_in, in_anchor)
            };
            let q = big / small;
            let multiple = if (q - q.round()).abs() < 0.05 {
                1.0
            } else if (2.0 * q - (2.0 * q).round()).abs() < 0.1 {
                2.0
            } else if (3.0 * q - (3.0 * q).round()).abs() < 0.15 {
                3.0
            } else {
                1.0
            };
            Some(Grids { big, big_anchor, small, small_anchor, multiple })
        } else {
            None
        };

        let mut out_beats = Vec::new();
        if p_out > 0.0 {
            let window = out.duration - out.tail_start;
            let shift = out.tail_start - (out.duration - ovl);
            let mut b = out.tail.beat_phase;
            let mut count = 0;
            while b < window && count < MAX_BEATS {
                let x = shift + b;
                if x >= 0.0 && x < ovl {
                    out_beats.push(x);
                }
                b += p_out;
                count += 1;
            }
        }
        let mut in_beats = Vec::new();
        if p_in > 0.0 {
            let intro_len = inc.head.level.len() as f32 * HOP;
            let mut b = inc.head.beat_phase;
            let mut count = 0;
            while b < intro_len && count < MAX_BEATS {
                if b >= 0.0 && b < ovl {
                    in_beats.push(b);
                }
                b += p_in;
                count += 1;
            }
        }

        let mut phase = -1.0;
        let mut anchor_beat = 0.0;
        if p_in > 0.0 {
            let audible = inc.body_db - 15.0;
            let t0 = inc
                .head
                .level
                .iter()
                .position(|&a| a >= audible)
                .map_or(0.0, |j| j as f32 * HOP);
            anchor_beat = advance_to(in_anchor, t0 - 0.5 * p_in, p_in);
            if p_out > 0.0 && anchor_beat >= 0.0 {
                phase = frac_distance((anchor_beat - out_anchor) / p_out);
            }
        }

        Self {
            n,
            first: (n - ctx.out_last_hit).min(-60),
            last: (n + 60).max(ctx.in_first_hit),
            out_beats,
            in_beats,
            phase,
            anchor_beat,
            grids,
        }
    }

    /// How far apart the two beat grids are at frame `f`, 0..0.5 beats.
    pub(super) fn phase_error(&self, f: i32) -> f32 {
        let Some(g) = &self.grids else { return 0.0 };
        if f < 0 || f >= self.n {
            return 0.0;
        }
        let t = f as f32 * HOP;
        let beat = ((t - g.big_anchor) / g.big).round() * g.big + g.big_anchor;
        frac_distance((beat - g.small_anchor) * g.multiple / g.small)
    }
}
