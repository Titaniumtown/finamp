//! Per-side shaping of a planned transition: mid cut, high shelf, bass
//! split, filter sweep and fade gain, applied in that order.

use std::f64::consts::{FRAC_PI_2, PI, SQRT_2};

use crate::sweeter::types::{Fade, Plan, Side};
use crate::CHANNELS;

/// Centre of the mid band, in Hz.
const MID_HZ: f64 = 1000.0;
/// Q of the mid band's peaking filter.
const MID_Q: f64 = 0.4;
/// Corner of the high shelf, in Hz.
const HIGH_HZ: f64 = 4000.0;
/// Corner of the bass split, in Hz.
const BASS_HZ: f64 = 150.0;
/// A band's filtered signal is only used once it is cut by more than this.
const EQ_USE_BELOW_DB: f32 = -0.01;
/// The mid and high coefficients are recomputed once per this many frames.
const EQ_UPDATE_FRAMES: u32 = 32;
/// The shaper works from this long before to this long after the plan's
/// fades and bass swap.
const WINDOW_MARGIN_SECS: f64 = 2.0;
/// Q of a sweep filter stage without resonance.
const SWEEP_Q: f64 = 0.7071068;

/// Normalised biquad coefficients (a0 = 1).
#[derive(Clone, Copy, Debug)]
struct Coefs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Coefs {
    const UNITY: Coefs = Coefs { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0 };

    /// Peaking filter at the mid band's centre.
    fn mid(db: f64, sr: f64) -> Self {
        let w0 = 2.0 * PI * MID_HZ / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * MID_Q);
        let a = 10f64.powf(db / 40.0);
        let a0 = 1.0 + alpha / a;
        Coefs {
            b0: (1.0 + alpha * a) / a0,
            b1: -2.0 * cos / a0,
            b2: (1.0 - alpha * a) / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha / a) / a0,
        }
    }

    /// High shelf with slope 1.
    fn high(db: f64, sr: f64) -> Self {
        let w0 = 2.0 * PI * HIGH_HZ / sr;
        let (sin, cos) = w0.sin_cos();
        let a = 10f64.powf(db / 40.0);
        let alpha = sin / 2.0 * SQRT_2;
        let beta = 2.0 * a.sqrt() * alpha;
        let a0 = (a + 1.0) - (a - 1.0) * cos + beta;
        Coefs {
            b0: a * ((a + 1.0) + (a - 1.0) * cos + beta) / a0,
            b1: -2.0 * a * ((a - 1.0) + (a + 1.0) * cos) / a0,
            b2: a * ((a + 1.0) + (a - 1.0) * cos - beta) / a0,
            a1: 2.0 * ((a - 1.0) - (a + 1.0) * cos) / a0,
            a2: ((a + 1.0) - (a - 1.0) * cos - beta) / a0,
        }
    }

    /// Second-order Butterworth high-pass.
    fn highpass(hz: f64, sr: f64) -> Self {
        let w0 = 2.0 * PI * hz / sr;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / SQRT_2;
        let a0 = 1.0 + alpha;
        Coefs {
            b0: (1.0 + cos) / 2.0 / a0,
            b1: -(1.0 + cos) / a0,
            b2: (1.0 + cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
        }
    }
}

/// Direct form I biquad state.
#[derive(Clone, Copy, Default)]
struct Biquad {
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Biquad {
    #[inline]
    fn run(&mut self, c: &Coefs, x: f64) -> f64 {
        let y = c.b0 * x + c.b1 * self.x1 + c.b2 * self.x2 - c.a1 * self.y1 - c.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// One two-pole stage of the sweep filter (trapezoidal state-variable form).
#[derive(Clone, Copy, Default)]
struct SvfStage {
    s1: f64,
    s2: f64,
}

impl SvfStage {
    #[inline]
    fn run(&mut self, x: f64, g: f64, k: f64, highpass: bool) -> f64 {
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        let v3 = x - self.s2;
        let v1 = a1 * self.s1 + a2 * v3;
        let v2 = self.s2 + a2 * self.s1 + a3 * v3;
        self.s1 = 2.0 * v1 - self.s1;
        self.s2 = 2.0 * v2 - self.s2;
        if highpass {
            x - k * v1 - v2
        } else {
            v2
        }
    }
}

/// What a sweep style asks for at one moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sweep {
    pub gain: f64,
    /// Zero means the filter is bypassed.
    pub cutoff_hz: f64,
    pub highpass: bool,
    pub q: f64,
}

impl Sweep {
    const OFF: Sweep = Sweep { gain: 1.0, cutoff_hz: 0.0, highpass: true, q: SWEEP_Q };
}

fn clamp01(x: f64) -> f64 {
    x.clamp(0.0, 1.0)
}

/// Full level for the first 60 % of a fade, then a cosine down to zero.
fn tail_cos(p: f64) -> f64 {
    let v = (p - 0.6) / 0.4;
    if v < 0.0 {
        1.0
    } else if v <= 1.0 {
        (FRAC_PI_2 * v).cos()
    } else {
        0.0
    }
}

/// A sine rise over the first 30 % of a fade.
fn head_sin(p: f64) -> f64 {
    let v = p / 0.3;
    if v < 0.0 {
        0.0
    } else if v <= 1.0 {
        (FRAC_PI_2 * v).sin()
    } else {
        1.0
    }
}

/// Gain, cutoff, mode and resonance of a sweep-style fade (styles other
/// than 0) at plan time `t`.
pub(crate) fn sweep_at(fade: &Fade, style: i32, side: Side, t: f64) -> Sweep {
    if fade.length <= 0.0 {
        return Sweep::OFF;
    }
    // Where in the fade, worked out in single precision as the reference
    // does: at a fade that starts exactly on a frame, that decides which
    // frame is the first inside it.
    let p = ((t as f32 - fade.start) / fade.length) as f64;
    let e = clamp01(p);
    let resonant = style == 2 || style == 3;
    let q = if resonant && p > 0.0 && p < 1.0 { SWEEP_Q + 1.3 * (PI * p).sin() } else { SWEEP_Q };
    match side {
        Side::Outgoing => {
            if p <= 0.0 {
                return Sweep::OFF;
            }
            let floor = (fade.floor.max(0.0) as f64).sqrt();
            let gain = floor.max(tail_cos(p));
            if style == 3 {
                Sweep { gain, cutoff_hz: 20000.0 * 0.01f64.powf(e), highpass: false, q }
            } else {
                Sweep { gain, cutoff_hz: 20.0 * 150f64.powf(e), highpass: true, q }
            }
        }
        Side::Incoming => {
            if p >= 1.0 {
                return Sweep::OFF;
            }
            if fade.floor <= 0.0 {
                let gain = head_sin(p);
                if style == 2 {
                    Sweep { gain, cutoff_hz: 1000.0 * 0.02f64.powf(e), highpass: true, q }
                } else {
                    Sweep { gain, cutoff_hz: 250.0 * 80f64.powf(e), highpass: false, q }
                }
            } else {
                let f = (fade.floor.max(0.5) as f64).sqrt();
                let gain = f + (1.0 - f) * (FRAC_PI_2 * e).sin();
                if style == 3 {
                    Sweep { gain, cutoff_hz: 300.0 * 66.66667f64.powf(e), highpass: false, q }
                } else {
                    Sweep { gain, cutoff_hz: 400.0 * 0.05f64.powf(e), highpass: true, q }
                }
            }
        }
    }
}

/// Shapes one side of a planned transition.
///
/// Time is in seconds from the moment the incoming track starts (plan time);
/// it may be negative. Audio is interleaved stereo.
///
/// Outside the active window (2 s either side of the plan's overlap, fades
/// and bass swap) samples are left untouched. Inside it, whenever the plan
/// asks for unity fade gain, full bass share, less than 0.01 dB of mid/high
/// cut and no sweep, the output is bit-identical to the input.
pub struct Shaper {
    sr: f64,
    side: Side,
    plan: Plan,
    fade: Fade,
    style: i32,
    mid_on: bool,
    high_on: bool,
    bass_on: bool,
    window: (f64, f64),
    mid_c: Coefs,
    high_c: Coefs,
    mid_db: f32,
    high_db: f32,
    eq_count: u32,
    mid: [Biquad; CHANNELS],
    high: [Biquad; CHANNELS],
    bass_c: Coefs,
    bass: [[Biquad; 2]; CHANNELS],
    sweep: [[SvfStage; 2]; CHANNELS],
    /// Plan time at which the next block is expected to start.
    next_t: Option<f64>,
}

impl Shaper {
    pub fn new(rate: u32, side: Side, plan: Plan) -> Self {
        let sr = rate.max(1) as f64;
        let fade = match side {
            Side::Outgoing => plan.out_fade,
            Side::Incoming => plan.in_fade,
        };
        let window = active_window(&plan, &fade);
        Self {
            sr,
            side,
            fade,
            style: fade.style,
            mid_on: plan.in_mid_dip_db > 0.0 || plan.mid_swap.enabled,
            high_on: plan.high_swap.enabled,
            bass_on: plan.bass_swap.enabled,
            window,
            mid_c: Coefs::UNITY,
            high_c: Coefs::UNITY,
            mid_db: 0.0,
            high_db: 0.0,
            eq_count: 0,
            mid: [Biquad::default(); CHANNELS],
            high: [Biquad::default(); CHANNELS],
            bass_c: Coefs::highpass(BASS_HZ, sr),
            bass: [[Biquad::default(); 2]; CHANNELS],
            sweep: [[SvfStage::default(); 2]; CHANNELS],
            next_t: None,
            plan,
        }
    }

    pub fn side(&self) -> Side {
        self.side
    }

    /// The plan-time span `(from, to)` in which the shaper does anything.
    pub fn active_window(&self) -> (f64, f64) {
        self.window
    }

    /// Clears all filter memory. Call after a seek; `process` also does it
    /// by itself when a block does not start where the last one ended.
    pub fn reset(&mut self) {
        self.eq_count = 0;
        self.mid = [Biquad::default(); CHANNELS];
        self.high = [Biquad::default(); CHANNELS];
        self.bass = [[Biquad::default(); 2]; CHANNELS];
        self.sweep = [[SvfStage::default(); 2]; CHANNELS];
        self.next_t = None;
    }

    /// Fade gain of a style-0 side. Exactly 1 on the side of the fade where
    /// the track is at full level, so that passthrough stays bit-exact.
    fn plain_gain(&self, t: f32) -> f64 {
        if self.fade.length <= 0.0 {
            return 1.0;
        }
        let p = (t - self.fade.start) / self.fade.length;
        match self.side {
            Side::Outgoing if p <= 0.0 => 1.0,
            Side::Incoming if p >= 1.0 => 1.0,
            _ => self.plan.gain_at(self.side, t) as f64,
        }
    }

    /// Shapes `buf` in place. `t_start_secs` is the plan time of its first
    /// frame. A trailing half frame is left untouched.
    pub fn process(&mut self, t_start_secs: f64, buf: &mut [f32]) {
        let frames = buf.len() / CHANNELS;
        if let Some(expected) = self.next_t {
            if (t_start_secs - expected).abs() > 1.5 / self.sr {
                self.reset();
            }
        }
        self.next_t = Some(t_start_secs + frames as f64 / self.sr);
        let (lo, hi) = self.window;
        if frames == 0 || t_start_secs >= hi || t_start_secs + frames as f64 / self.sr <= lo {
            return;
        }

        for (i, frame) in buf.chunks_exact_mut(CHANNELS).enumerate() {
            let t = t_start_secs + i as f64 / self.sr;
            // Frames outside the window are skipped without advancing any
            // filter, the same as when a whole block lies outside it.
            if t < lo || t >= hi {
                continue;
            }
            let tf = t as f32;

            if self.mid_on || self.high_on {
                if self.eq_count % EQ_UPDATE_FRAMES == 0 {
                    if self.mid_on {
                        self.mid_db = self.plan.mid_gain_db_at(self.side, tf);
                        self.mid_c = Coefs::mid(self.mid_db as f64, self.sr);
                    }
                    if self.high_on {
                        self.high_db = self.plan.high_gain_db_at(self.side, tf);
                        self.high_c = Coefs::high(self.high_db as f64, self.sr);
                    }
                }
                self.eq_count = self.eq_count.wrapping_add(1);
            }

            let sw = if self.style == 0 {
                Sweep { gain: self.plain_gain(tf), ..Sweep::OFF }
            } else {
                sweep_at(&self.fade, self.style, self.side, t)
            };
            let share = if self.bass_on { self.plan.bass_gain_at(self.side, tf) as f64 } else { 1.0 };
            let sweeping = sw.cutoff_hz > 0.0;
            let (g, k) = if sweeping {
                let fc = sw.cutoff_hz.clamp(10.0, 0.45 * self.sr);
                ((PI * fc / self.sr).tan(), 1.0 / sw.q.max(0.5))
            } else {
                (0.0, SQRT_2)
            };

            for (c, s) in frame.iter_mut().enumerate() {
                let mut x = *s as f64;
                if self.mid_on {
                    let y = self.mid[c].run(&self.mid_c, x);
                    if self.mid_db < EQ_USE_BELOW_DB {
                        x = y;
                    }
                }
                if self.high_on {
                    let y = self.high[c].run(&self.high_c, x);
                    if self.high_db < EQ_USE_BELOW_DB {
                        x = y;
                    }
                }
                if self.bass_on {
                    let h = self.bass[c][0].run(&self.bass_c, x);
                    let h = self.bass[c][1].run(&self.bass_c, h);
                    if share != 1.0 {
                        x = x * share + (1.0 - share) * h;
                    }
                }
                if sweeping {
                    x = self.sweep[c][0].run(x, g, k, sw.highpass);
                    x = self.sweep[c][1].run(x, g, SQRT_2, sw.highpass);
                }
                *s = (x * sw.gain) as f32;
            }
        }
    }
}

/// The plan-time span in which one side needs shaping.
fn active_window(plan: &Plan, fade: &Fade) -> (f64, f64) {
    let mut lo = 0.0f64;
    let mut hi = plan.overlap as f64;
    if fade.length > 0.0 {
        lo = lo.min(fade.start as f64);
        hi = hi.max(fade.start as f64 + fade.length as f64);
    }
    if plan.bass_swap.enabled {
        // A full swap length either side of the centre.
        let (c, l) = (plan.bass_swap.centre as f64, plan.bass_swap.length as f64);
        lo = lo.min(c - l);
        hi = hi.max(c + l);
    }
    (lo - WINDOW_MARGIN_SECS, hi + WINDOW_MARGIN_SECS)
}
