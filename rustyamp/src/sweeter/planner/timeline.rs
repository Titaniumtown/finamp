//! The frame axis of one overlap length: frame 0 is the moment the incoming
//! track starts, frame `n` the end of the outgoing track.

use std::cell::RefCell;
use std::rc::Rc;

use super::context::Context;
use super::util::*;
use super::Input;
use crate::sweeter::types::{Fade, Plan, Side};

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
    faded: RefCell<Vec<(Side, Fade, Rc<Faded>)>>,
}

/// One track under one fade, from frame `first` to frame `last`: a fade is
/// tried with many of the other side.
pub(super) struct Faded {
    /// The fade's gain, and its square.
    pub gain: Vec<f32>,
    pub gain2: Vec<f32>,
    /// Power and level after it.
    pub pow: Vec<f32>,
    pub db: Vec<f32>,
    /// How audible the track's beat is.
    pub beat: Vec<f32>,
}

/// Level of the outgoing track `o` frames before its end, unfaded.
pub(super) fn out_db(ctx: &Context, o: i32) -> f32 {
    if o >= 1 { out_at(&ctx.out_db, o) } else { FLOOR_DB }
}

/// Level of the incoming track at frame `f`, unfaded.
fn in_db(ctx: &Context, f: i32) -> f32 {
    if f >= 0 { in_at(&ctx.in_db, f) } else { FLOOR_DB }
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
            faded: RefCell::default(),
        }
    }

    /// One side under its fade in `plan`, which has no lifts yet.
    pub(super) fn faded(&self, ctx: &Context, plan: &Plan, side: Side) -> Rc<Faded> {
        let fade = if side == Side::Outgoing { plan.out_fade } else { plan.in_fade };
        let known = |(s, f, _): &&(Side, Fade, Rc<Faded>)| *s == side && *f == fade;
        if let Some((_, _, faded)) = self.faded.borrow().iter().find(known) {
            return faded.clone();
        }
        let frames = (self.last - self.first + 1).max(0) as usize;
        let list = || Vec::with_capacity(frames);
        let mut c = Faded { gain: list(), gain2: list(), pow: list(), db: list(), beat: list() };
        for f in self.first..=self.last {
            let (pow, level, rhythm, loud) = if side == Side::Outgoing {
                let o = self.n - f;
                (out_at(&ctx.out_pow, o), out_db(ctx, o), out_at(&ctx.out_rhythm, o), ctx.out_loud_db)
            } else {
                (in_at(&ctx.in_pow, f), in_db(ctx, f), in_at(&ctx.in_rhythm, f), ctx.in_loud_db)
            };
            let g = plan.gain_at(side, f as f32 * HOP);
            let g2 = g * g;
            let p = g2 * pow;
            let db = if g2 == 1.0 {
                level
            } else if p == 0.0 {
                FLOOR_DB
            } else {
                db_floor(p)
            };
            let heard = !(rhythm <= 0.0 || p <= 0.0);
            c.gain.push(g);
            c.gain2.push(g2);
            c.pow.push(p);
            c.db.push(db);
            c.beat.push(if heard { rhythm * clamp01((db - loud + 20.0) / 20.0) } else { 0.0 });
        }
        let faded = Rc::new(c);
        self.faded.borrow_mut().push((side, fade, faded.clone()));
        faded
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
