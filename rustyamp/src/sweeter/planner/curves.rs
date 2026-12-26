//! Audible levels of both tracks across the overlap once a plan's fades are
//! applied, and two measurements taken from them.

use super::retime::Views;
use super::usable;
use super::util::*;
use crate::sweeter::types::{Plan, Side};

/// One value per frame, from the start of the overlap.
#[derive(Default)]
pub(super) struct Curves {
    pub out_db: Vec<f32>,
    pub in_db: Vec<f32>,
    /// How audible each track's beat is, 0..1.
    pub out_beat: Vec<f32>,
    pub in_beat: Vec<f32>,
}

fn beat_audibility(rhythm: f32, pow: f32, reference: f32) -> f32 {
    if rhythm <= 0.0 || pow <= 0.0 {
        0.0
    } else {
        rhythm * clamp01((db(pow / reference) + 20.0) / 20.0)
    }
}

pub(super) fn curves(views: &Views, plan: &Plan) -> Curves {
    let mut c = Curves::default();
    if !usable(&views.input) {
        return c;
    }
    let (_, ctx) = views.heard_in(plan);
    let n = lround(plan.overlap / HOP);
    for i in 0..=n {
        let t = i as f32 * HOP;
        let o = n - i;
        let p_out = out_at(&ctx.out_pow, o) * plan.gain_at(Side::Outgoing, t).powi(2);
        let p_in = in_at(&ctx.in_pow, i) * plan.gain_at(Side::Incoming, t).powi(2);
        c.out_db.push(db_floor(p_out));
        c.in_db.push(db_floor(p_in));
        c.out_beat.push(beat_audibility(out_at(&ctx.out_rhythm, o), p_out, ctx.out_loud_pow));
        c.in_beat.push(beat_audibility(in_at(&ctx.in_rhythm, i), p_in, ctx.in_loud_pow));
    }
    c
}

/// The time at which the incoming track has overtaken the outgoing one for
/// good, kept within [min(4, overlap), overlap].
pub(super) fn crossover_ramp(views: &Views, plan: &Plan) -> f32 {
    let c = curves(views, plan);
    let overlap = plan.overlap;
    let n = c.out_db.len().min(c.in_db.len()).min((lround(overlap / HOP) + 1).max(0) as usize);
    let mut x = 0.0f32;
    for j in 0..n {
        if c.out_db[j] > c.in_db[j] {
            x = (j + 1) as f32 * HOP;
        }
    }
    let m = if 4.0 > overlap { overlap } else { 4.0 };
    if m > x {
        m
    } else {
        overlap.min(x)
    }
}

/// Seconds during which both tracks' beats are audible together.
pub(super) fn beats_heard_together(views: &Views, plan: &Plan) -> f32 {
    let c = curves(views, plan);
    c.out_beat.iter().zip(&c.in_beat).map(|(&u, &v)| u.min(v) * HOP).sum()
}
