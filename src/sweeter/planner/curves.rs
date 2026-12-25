//! Audible levels of both tracks across the overlap once a plan's fades are
//! applied, and two measurements taken from them.

use super::context;
use super::retime::Retimed;
use super::util::*;
use super::{usable, Input, Settings};
use crate::sweeter::types::{Plan, Side};

/// One value per frame; element 0 is at time `t0`.
#[derive(Default)]
pub(super) struct Curves {
    pub t0: f32,
    pub out_db: Vec<f32>,
    pub in_db: Vec<f32>,
    pub mix_db: Vec<f32>,
    pub out_bass_db: Vec<f32>,
    pub in_bass_db: Vec<f32>,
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

pub(super) fn curves(settings: &Settings, input: &Input, plan: &Plan, pad: f32) -> Curves {
    let mut c = Curves::default();
    if !usable(input) {
        return c;
    }
    let retimed = Retimed::for_plan(input, plan, 0.0);
    let input = retimed.input(input);
    let ctx = context::build(settings, &input);
    let n = lround(plan.overlap / HOP);
    let k = (pad / HOP) as i32;
    c.t0 = HOP * (-k) as f32;
    for i in -k..=(n + k) {
        let t = i as f32 * HOP;
        let g_out = plan.gain_at(Side::Outgoing, t).powi(2);
        let g_in = plan.gain_at(Side::Incoming, t).powi(2);
        let b_out = plan.bass_gain_at(Side::Outgoing, t).powi(2);
        let b_in = plan.bass_gain_at(Side::Incoming, t).powi(2);
        let o = n - i;
        let p_out = out_at(&ctx.out_pow, o) * g_out;
        let p_in = in_at(&ctx.in_pow, i) * g_in;
        c.out_db.push(db_floor(p_out));
        c.in_db.push(db_floor(p_in));
        c.mix_db.push(db_floor(p_out + p_in));
        c.out_bass_db.push(db_floor(out_at(&ctx.out_bass_pow, o) * g_out * b_out));
        c.in_bass_db.push(db_floor(in_at(&ctx.in_bass_pow, i) * g_in * b_in));
        c.out_beat.push(beat_audibility(out_at(&ctx.out_rhythm, o), p_out, ctx.out_loud_pow));
        c.in_beat.push(beat_audibility(in_at(&ctx.in_rhythm, i), p_in, ctx.in_loud_pow));
    }
    c
}

/// The time at which the incoming track has overtaken the outgoing one for
/// good, kept within [min(4, overlap), overlap].
pub(super) fn crossover_ramp(settings: &Settings, input: &Input, plan: &Plan) -> f32 {
    let c = curves(settings, input, plan, 0.0);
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
pub(super) fn beats_heard_together(settings: &Settings, input: &Input, plan: &Plan) -> f32 {
    let c = curves(settings, input, plan, 0.0);
    c.out_beat.iter().zip(&c.in_beat).map(|(&u, &v)| u.min(v) * HOP).sum()
}
