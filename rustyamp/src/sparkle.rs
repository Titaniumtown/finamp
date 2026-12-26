//! An enhancer with five knobs: brightness, a little room, width, low end
//! and loudness, with a limiter at the end so that nothing clips.
//!
//! The knobs, their ranges and what each does to the sample follow the
//! enhancer of the reference player, "Sonic Sparkle", so that the same
//! settings sound the same here. In order:
//!
//! * **Shimmer** takes what lies above 1.7 kHz, bends it through a sine
//!   and adds it back: overtones that were not in the recording.
//! * **Room** is a small plate reverb (after Dattorro's design), heard
//!   from a setting of 13 up.
//! * **Stage** delays the difference between the channels by a few
//!   milliseconds, by another amount for each, and adds it: wider, with
//!   the middle left alone.
//! * **Depth** is a bell of up to 15 dB at 90 Hz.
//! * **Energy** is gain, which backs off as the music gets louder.
//!
//! Then a limiter, always there while the enhancer is on, holds each
//! channel below -0.3 dB. It looks 0.75 ms ahead, which makes the whole
//! that much late: see [`Sparkle::latency`].
//!
//! Switching on and off fades over 50 ms, and a knob that is moved glides
//! to its new place in the same time.

use crate::CHANNELS;

/// The most frames worked on in one go.
const BLOCK: usize = 256;
/// The highest a knob goes.
const TOP: u8 = 127;
/// How long a switch or a knob takes to get to its new place.
const FADE_SECONDS: f32 = 0.05;
/// The level nothing leaves the limiter above, about -0.3 dB.
const CEILING: f64 = 0.966051;
/// Anything smaller is as good as silence, and is made so: numbers near
/// the smallest a float holds are very slow to reckon with.
const NOTHING: f64 = 1e-100;
/// All the times in the room are stretched by this much.
const ROOM_SIZE: f64 = 1.003937;

/// The knobs, each from 0 (does nothing) to 127.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SparkleSettings {
    pub on: bool,
    pub shimmer: u8,
    /// Does nothing up to 12.
    pub room: u8,
    pub stage: u8,
    pub depth: u8,
    pub energy: u8,
}

impl Default for SparkleSettings {
    /// Off, with the knobs where the reference player has them at first.
    fn default() -> Self {
        Self { on: false, shimmer: 51, room: 17, stage: 26, depth: 68, energy: 0 }
    }
}

/// The enhancer, for interleaved stereo.
pub struct Sparkle {
    settings: SparkleSettings,
    chain: Chain,
    /// The last frames that came in, as many as the limiter looks ahead:
    /// the untouched audio, as late as the enhanced.
    past: Vec<[f32; CHANNELS]>,
    at: usize,
    /// How far a fade goes in a frame.
    step: f32,
    /// How much of the enhanced audio is heard, 0 to 1.
    mix: f32,
    /// How much of the untouched audio is the late one, 0 to 1. Goes to 1
    /// as the enhancer comes on, and back once it has faded out.
    late: f32,
    /// The last samples that were sound: they stand in for broken ones.
    held: [f64; CHANNELS],
    left: Box<[f64; BLOCK]>,
    right: Box<[f64; BLOCK]>,
}

impl Sparkle {
    pub fn new(rate: u32) -> Self {
        let rate = rate.max(1);
        let chain = Chain::new(rate as f64);
        Self {
            settings: SparkleSettings::default(),
            past: vec![[0.0; CHANNELS]; chain.limiters[0].ahead],
            chain,
            at: 0,
            step: 1.0 / (rate as f32 * FADE_SECONDS),
            mix: 0.0,
            late: 0.0,
            held: [0.0; CHANNELS],
            left: Box::new([0.0; BLOCK]),
            right: Box::new([0.0; BLOCK]),
        }
    }

    /// Takes new settings. They are faded or glided to, never jumped to.
    pub fn apply(&mut self, settings: SparkleSettings) {
        if settings == self.settings {
            return;
        }
        let was_running = self.is_running();
        self.settings = settings;
        let knobs = Knobs::new(settings, self.chain.rate);
        if was_running {
            self.chain.glide_to(knobs);
        } else if settings.on {
            // At the start of a track there is nothing to fade in.
            let after_silence = self.past.iter().flatten().all(|s| *s == 0.0);
            self.chain.start(knobs, after_silence);
            self.catch_up();
        }
    }

    /// Off and faded out. [`process`](Self::process) then leaves the audio
    /// as it is, to the bit; it still wants to see it, to know what came
    /// before when it is switched on.
    pub fn is_idle(&self) -> bool {
        !self.is_running() && self.late == 0.0
    }

    /// How many frames late the audio now comes out: 0.75 ms' worth, or
    /// none when idle.
    pub fn latency(&self) -> usize {
        if self.is_idle() { 0 } else { self.past.len() }
    }

    /// Enhances interleaved stereo in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        for block in buf.chunks_mut(BLOCK * CHANNELS) {
            if self.is_idle() {
                self.remember(block);
            } else {
                self.process_block(block);
            }
        }
    }

    /// Whether the enhanced audio is being made.
    fn is_running(&self) -> bool {
        self.settings.on || self.mix > 0.0
    }

    fn remember(&mut self, block: &[f32]) {
        let keep = self.past.len() * CHANNELS;
        for frame in block[block.len().saturating_sub(keep)..].chunks_exact(CHANNELS) {
            self.past[self.at] = [frame[0], frame[1]];
            self.at = (self.at + 1) % self.past.len().max(1);
        }
    }

    /// Runs what was just played through the fresh chain, so that it
    /// starts in the middle of the music and not with a gap.
    fn catch_up(&mut self) {
        let frames = self.past.len();
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(BLOCK);
            for i in 0..n {
                let frame = self.past[(self.at + done + i) % frames];
                self.take_in(i, frame);
            }
            self.chain.process(&mut self.left[..n], &mut self.right[..n]);
            done += n;
        }
    }

    /// Puts a frame up for the chain, and gives it back as it took it.
    /// What is no number, or far too large to be audio, would stay in the
    /// filters for good: the last good sample goes in its place.
    fn take_in(&mut self, i: usize, frame: [f32; CHANNELS]) -> [f32; CHANNELS] {
        for (held, s) in self.held.iter_mut().zip(frame) {
            if (-100.0..=100.0).contains(&s) {
                *held = s as f64;
            }
        }
        self.left[i] = self.held[0];
        self.right[i] = self.held[1];
        self.held.map(|s| s as f32)
    }

    fn process_block(&mut self, block: &mut [f32]) {
        let frames = block.len() / CHANNELS;
        if self.is_running() {
            for (i, frame) in block.chunks_exact_mut(CHANNELS).enumerate() {
                let taken = self.take_in(i, [frame[0], frame[1]]);
                frame.copy_from_slice(&taken);
            }
            self.chain.process(&mut self.left[..frames], &mut self.right[..frames]);
        }
        for (i, frame) in block.chunks_exact_mut(CHANNELS).enumerate() {
            let now = [frame[0], frame[1]];
            // At rates so low that the limiter looks no frame ahead,
            // late and now are the same.
            let late = match self.past.get_mut(self.at) {
                Some(slot) => std::mem::replace(slot, now),
                None => now,
            };
            self.at += 1;
            if self.at >= self.past.len() {
                self.at = 0;
            }
            let running = self.is_running();
            if self.settings.on {
                self.mix = (self.mix + self.step).min(1.0);
            } else {
                self.mix = (self.mix - self.step).max(0.0);
            }
            if running {
                self.late = (self.late + self.step).min(1.0);
            } else {
                self.late = (self.late - self.step).max(0.0);
                if self.late == 0.0 {
                    // Idle from here on: this frame is as it came.
                    continue;
                }
            }
            let wet = [self.left[i] as f32, self.right[i] as f32];
            for ch in 0..CHANNELS {
                let dry = (now[ch] - late[ch]) * (1.0 - self.late) + late[ch];
                frame[ch] = if running { dry + (wet[ch] - dry) * self.mix } else { dry };
            }
        }
    }
}

/// What the knobs come to in numbers.
#[derive(Clone, Copy)]
struct Knobs {
    values: [f64; KNOB_VALUES],
    room_on: bool,
    depth_on: bool,
}

const KNOB_VALUES: usize = 12;
/// How hard the brightness is driven.
const DRIVE: usize = 0;
/// How much of the late difference the stage adds.
const WIDTH: usize = 1;
const GAIN: usize = 2;
const DRY: usize = 3;
const WET: usize = 4;
/// What is left of the sound each time round the room.
const DECAY: usize = 5;
/// How strongly the inner allpasses of the room smear.
const SMEAR: usize = 6;
/// The bell: b0, b1, b2, a1, a2.
const BELL: usize = 7;

impl Knobs {
    fn new(settings: SparkleSettings, rate: f64) -> Self {
        let turned = |knob: u8, full: f64| knob.min(TOP) as f64 * full / TOP as f64;
        let mut values = [0.0; KNOB_VALUES];
        values[DRIVE] = turned(settings.shimmer, 3.39292);
        values[WIDTH] = 5.0 * turned(settings.stage, 0.7);
        values[GAIN] = 10f64.powf(energy_db(settings.energy) / 20.0);

        let room = settings.room.min(TOP) as f64;
        let room_on = settings.room > 12;
        (values[DRY], values[WET]) = match settings.room {
            0..=12 => (1.0, 0.0),
            13..=40 => ((40.0 - room) * 0.103 / 28.0 + 0.897, (room - 12.0) * 0.273 / 28.0),
            _ => (0.897, 0.273),
        };
        values[DECAY] = match settings.room {
            0..=126 => (10f64.powf(room / TOP as f64) * 0.095).powf(ROOM_SIZE),
            _ => 0.95f64.powf(ROOM_SIZE),
        };
        values[SMEAR] = (0.15 + values[DECAY]).clamp(0.25, 0.5);

        values[BELL..].copy_from_slice(&bell(turned(settings.depth, 15.0), rate));
        Self { values, room_on, depth_on: settings.depth > 0 }
    }
}

/// The gain of the energy knob: a table with a kink in the reference,
/// and nothing more to be had from 71 up.
fn energy_db(knob: u8) -> f64 {
    if knob > 70 {
        return 11.6;
    }
    let place = knob as u32 * 18 / 10 * 7 / 10;
    if place < 60 { place as f64 * 0.1 } else { (place - 60) as f64 * 0.2 + 6.0 }
}

/// A bell of `db` at 90 Hz, 36 Hz wide (Orfanidis' form): b0, b1, b2, a1
/// and a2. For 0 dB it lets everything through as it is.
fn bell(db: f64, rate: f64) -> [f64; 5] {
    use std::f64::consts::PI;
    let gain = 10f64.powf(db / 20.0);
    // The gain at which the width is measured: 3 dB under the top, or
    // halfway for a low bell.
    let edge = if db.abs() >= 6.0 { gain / std::f64::consts::SQRT_2 } else { gain.sqrt() };
    let edge = edge * edge;
    let slope = if gain == 1.0 { 1.0 } else { ((edge - 1.0) / (gain * gain - edge)).sqrt() };
    let beta = slope * (2.0 * PI * 36.0 / rate * 0.5).tan();
    let whole = 1.0 + beta;
    let turn = -2.0 * (2.0 * PI * 90.0 / rate).cos() / whole;
    [(1.0 + gain * beta) / whole, turn, (1.0 - gain * beta) / whole, turn, (1.0 - beta) / whole]
}

/// The five stages and the limiter.
struct Chain {
    rate: f64,
    /// Where the knobs are now, where they go, and how many frames that
    /// still takes.
    now: [f64; KNOB_VALUES],
    target: Knobs,
    step: [f64; KNOB_VALUES],
    frames_left: u32,
    glide: u32,
    treble: [Biquad; CHANNELS],
    treble_shape: [f64; 5],
    room_running: bool,
    room: Room,
    stage: Stage,
    bell: [Biquad; CHANNELS],
    loudness: f64,
    loudness_keep: f64,
    limiters: [Limiter; CHANNELS],
}

impl Chain {
    fn new(rate: f64) -> Self {
        let target = Knobs::new(SparkleSettings::default(), rate);
        let glide = (rate * FADE_SECONDS as f64).ceil() as u32;
        Self {
            rate,
            now: target.values,
            target,
            step: [0.0; KNOB_VALUES],
            frames_left: 0,
            glide,
            treble: Default::default(),
            treble_shape: high_pass(1745.5, rate),
            room_running: false,
            room: Room::new(rate, 1.0 / glide as f64),
            stage: Stage::new(rate, 1.0 / glide as f64),
            bell: Default::default(),
            loudness: 0.0,
            loudness_keep: one_pole(0.1, rate),
            limiters: [Limiter::new(rate), Limiter::new(rate)],
        }
    }

    /// Begins anew, with the knobs in place at once.
    fn start(&mut self, knobs: Knobs, after_silence: bool) {
        self.now = knobs.values;
        self.target = knobs;
        self.frames_left = 0;
        self.treble = Default::default();
        self.room_running = knobs.room_on;
        self.room.clear(after_silence);
        self.stage.clear(after_silence);
        self.bell = Default::default();
        self.loudness = 0.0;
        self.limiters.iter_mut().for_each(Limiter::clear);
    }

    fn glide_to(&mut self, mut knobs: Knobs) {
        if !knobs.room_on {
            // The room fades out as it was.
            knobs.values[DECAY] = self.target.values[DECAY];
            knobs.values[SMEAR] = self.target.values[SMEAR];
        } else if !self.room_running {
            self.room.clear(false);
            self.room_running = true;
            self.now[DECAY] = knobs.values[DECAY];
            self.now[SMEAR] = knobs.values[SMEAR];
        }
        self.target = knobs;
        self.frames_left = self.glide;
        for ((step, now), to) in self.step.iter_mut().zip(self.now).zip(knobs.values) {
            *step = (to - now) / self.glide as f64;
        }
    }

    fn move_knobs(&mut self) {
        self.frames_left -= 1;
        if self.frames_left > 0 {
            for (now, step) in self.now.iter_mut().zip(self.step) {
                *now += step;
            }
        } else {
            self.now = self.target.values;
            self.room_running = self.target.room_on;
        }
    }

    fn process(&mut self, left: &mut [f64], right: &mut [f64]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            if self.frames_left > 0 {
                self.move_knobs();
            }
            let knobs = &self.now;

            let bright = [
                self.treble[0].tick(&self.treble_shape, *l) * knobs[DRIVE],
                self.treble[1].tick(&self.treble_shape, *r) * knobs[DRIVE],
            ];
            if knobs[DRIVE] != 0.0 {
                *l += bright[0].sin() * 0.56693;
                *r += bright[1].sin() * 0.56693;
            }

            if self.room_running {
                let wet = self.room.tick(*l + *r, knobs[DECAY], knobs[SMEAR]);
                *l = wet[0] * knobs[WET] + *l * knobs[DRY];
                *r = wet[1] * knobs[WET] + *r * knobs[DRY];
            }

            self.stage.tick(l, r, knobs[WIDTH]);

            // Turned down to nothing, the bells are let ring out.
            if self.target.depth_on || self.frames_left > 0 || self.bell.iter().any(Biquad::rings) {
                let shape = knobs[BELL..].try_into().unwrap_or(&[0.0; 5]);
                *l = self.bell[0].tick(shape, *l);
                *r = self.bell[1].tick(shape, *r);
            } else {
                self.bell[0].pass(*l);
                self.bell[1].pass(*r);
            }

            // Only the left channel is listened to, as in the reference.
            self.loudness = self.loudness * self.loudness_keep + *l * *l * (1.0 - self.loudness_keep);
            let gain = knobs[GAIN];
            let gain = if gain * gain * self.loudness > 0.1024 {
                (0.32 / self.loudness.sqrt()).max(1.06)
            } else {
                gain
            };
            *l = *l * gain * CEILING;
            *r *= gain * CEILING;
        }
        self.loudness = hush(self.loudness);
        for filter in self.treble.iter_mut().chain(&mut self.bell) {
            filter.hush();
        }
        self.stage.filter.hush();
        let [first, second] = &mut self.limiters;
        first.process(left);
        second.process(right);
    }
}

fn hush(x: f64) -> f64 {
    if x.abs() < NOTHING { 0.0 } else { x }
}

/// How much a one-pole low pass with its corner at `hz` keeps of what it
/// had, frame by frame.
fn one_pole(hz: f64, rate: f64) -> f64 {
    let s = (std::f64::consts::TAU * hz / rate * 0.5).sin();
    let s = (s + s) * s;
    1.0 + s - ((2.0 + s) * s).sqrt()
}

/// A second-order Butterworth high pass at `hz`: b0, b1, b2, a1 and a2.
/// The corner is not corrected for what the bilinear transform does to it.
fn high_pass(hz: f64, rate: f64) -> [f64; 5] {
    let corner = std::f64::consts::TAU * hz;
    let k = rate + rate;
    let kk = k * k;
    let ww = corner * corner;
    let mid = k * (corner * std::f64::consts::SQRT_2);
    let whole = kk + mid + ww;
    [kk / whole, -2.0 * kk / whole, kk / whole, 2.0 * (ww - kk) / whole, (kk - mid + ww) / whole]
}

/// What a second-order filter remembers: the last two samples in and out.
/// That it is these keeps it calm while its shape is changed.
#[derive(Clone, Copy, Default)]
struct Biquad {
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    #[inline]
    fn tick(&mut self, [b0, b1, b2, a1, a2]: &[f64; 5], x: f64) -> f64 {
        let y = b0 * x + b1 * self.x[0] + b2 * self.x[1] - a2 * self.y[1] - a1 * self.y[0];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }

    /// As if the filter let everything through.
    #[inline]
    fn pass(&mut self, x: f64) {
        self.x = [x, self.x[0]];
        self.y = self.x;
    }

    /// Whether what comes out still differs from what goes in.
    #[inline]
    fn rings(&self) -> bool {
        (self.y[0] - self.x[0]).abs() + (self.y[1] - self.x[1]).abs() > 1e-7
    }

    fn hush(&mut self) {
        self.x = self.x.map(hush);
        self.y = self.y.map(hush);
    }
}

/// Frames in `seconds`, rounded down, one at least.
fn frames_in(seconds: f64, rate: f64) -> usize {
    ((rate * seconds).floor() as usize).max(1)
}

/// A delay line. Where to write and how much has been written is kept by
/// whoever owns it, for all its lines together: forgetting everything is
/// then a matter of setting one count to zero.
struct Line {
    /// A power of two long.
    buf: Box<[f64]>,
    delay: usize,
}

impl Line {
    fn new(delay: usize) -> Self {
        Self { buf: vec![0.0; (delay + 2).next_power_of_two()].into_boxed_slice(), delay }
    }

    /// The sample written `back` frames before the one at `at`.
    #[inline]
    fn back(&self, clock: &Clock, back: usize) -> f64 {
        if back > clock.written {
            return 0.0;
        }
        self.buf[clock.at.wrapping_sub(back) & (self.buf.len() - 1)]
    }

    #[inline]
    fn write(&mut self, clock: &Clock, x: f64) {
        let mask = self.buf.len() - 1;
        self.buf[clock.at & mask] = hush(x);
    }

    /// As a Schroeder allpass.
    #[inline]
    fn allpass(&mut self, clock: &Clock, g: f64, x: f64) -> f64 {
        let old = self.back(clock, self.delay);
        let v = x - g * old;
        self.write(clock, v);
        g * v + old
    }
}

/// What the lines of a stage share: where they are, and how far they let
/// in what comes. Music that is already playing is faded in, or its
/// sudden beginning would be heard as a click at the end of every delay.
struct Clock {
    at: usize,
    /// Frames written since the lines were last cleared.
    written: usize,
    open: f64,
    step: f64,
}

impl Clock {
    fn new(step: f64) -> Self {
        Self { at: 0, written: 0, open: 1.0, step }
    }

    fn clear(&mut self, open: bool) {
        self.written = 0;
        self.open = if open { 1.0 } else { 0.0 };
    }

    #[inline]
    fn tick(&mut self) {
        self.at = self.at.wrapping_add(1);
        self.written = self.written.saturating_add(1);
        self.open = (self.open + self.step).min(1.0);
    }
}

/// One of the two halves of the room, each fed with the other's end.
struct Tank {
    /// Allpass, delay, (dulling, decay,) allpass, delay.
    smear_in: Line,
    first: Line,
    smear: Line,
    second: Line,
    dull: f64,
}

impl Tank {
    fn new(seconds: [f64; 4], rate: f64) -> Self {
        let line = |s| Line::new(frames_in(s, rate * ROOM_SIZE));
        Self {
            smear_in: line(seconds[0]),
            first: line(seconds[1]),
            smear: line(seconds[2]),
            second: line(seconds[3]),
            dull: 0.0,
        }
    }

    #[inline]
    fn tick(&mut self, clock: &Clock, x: f64, dulling: f64, decay: f64, smear: f64) {
        let x = self.smear_in.allpass(clock, -0.7, x);
        let late = self.first.back(clock, self.first.delay);
        self.first.write(clock, x);
        self.dull = self.dull * dulling + late * (1.0 - dulling);
        let x = self.smear.allpass(clock, smear, self.dull * decay);
        self.second.write(clock, x);
    }
}

/// A plate reverb after Jon Dattorro ("Effect Design, part 1", 1997): the
/// sound is smeared by four allpasses, goes round a figure of eight made
/// of two tanks, and is listened to at seven places for each ear.
struct Room {
    clock: Clock,
    /// The sum of the channels, one frame late.
    before: f64,
    /// What the low pass at the door keeps, and has.
    door_keep: f64,
    door: f64,
    diffusers: [Line; 4],
    dulling: f64,
    tanks: [Tank; 2],
    left_taps: [usize; 7],
    right_taps: [usize; 7],
}

impl Room {
    fn new(rate: f64, fade_step: f64) -> Self {
        let tap = |s| frames_in(s, rate * ROOM_SIZE);
        Self {
            clock: Clock::new(fade_step),
            before: 0.0,
            door_keep: one_pole(8161.0, rate),
            door: 0.0,
            diffusers: [0.00477, 0.003595, 0.01273, 0.00931].map(|s| Line::new(frames_in(s, rate))),
            dulling: one_pole(6757.5, rate),
            tanks: [
                Tank::new([0.0226, 0.1496, 0.0605, 0.125], rate),
                Tank::new([0.0305, 0.1417, 0.0892, 0.1063], rate),
            ],
            left_taps: [0.0101, 0.0999, 0.0643, 0.0671, 0.0669, 0.00628, 0.0358].map(tap),
            right_taps: [0.0101, 0.1219, 0.04126, 0.0898, 0.0709, 0.01125, 0.004065].map(tap),
        }
    }

    fn clear(&mut self, after_silence: bool) {
        self.clock.clear(after_silence);
        self.before = 0.0;
        self.door = 0.0;
        self.tanks.iter_mut().for_each(|t| t.dull = 0.0);
    }

    /// Takes the sum of the channels, gives what each ear hears.
    #[inline]
    fn tick(&mut self, sum: f64, decay: f64, smear: f64) -> [f64; CHANNELS] {
        let clock = &self.clock;
        let x = std::mem::replace(&mut self.before, sum * clock.open);
        self.door = hush(self.door * self.door_keep + x * (1.0 - self.door_keep));
        let mut x = self.door;
        for (line, g) in self.diffusers.iter_mut().zip([0.75, 0.75, 0.625, 0.625]) {
            x = line.allpass(clock, g, x);
        }
        let [one, two] = &mut self.tanks;
        let into_one = two.second.back(clock, two.second.delay + 1) * decay + x;
        let into_two = one.second.back(clock, one.second.delay) * decay + x;
        one.tick(clock, into_one, self.dulling, decay, smear);
        two.tick(clock, into_two, self.dulling, decay, smear);
        let left = listen(clock, two, one, &self.left_taps);
        let right = listen(clock, one, two, &self.right_taps);
        self.clock.tick();
        [left, right]
    }
}

#[inline]
fn listen(clock: &Clock, near: &Tank, far: &Tank, taps: &[usize; 7]) -> f64 {
    (near.first.back(clock, taps[1]) + near.first.back(clock, taps[0])
        - near.smear.back(clock, taps[2])
        + near.second.back(clock, taps[3])
        - far.first.back(clock, taps[4])
        - far.smear.back(clock, taps[5])
        - far.second.back(clock, taps[6]))
        * 0.3
}

/// Width: what the channels do not share, without its lowest notes, once
/// more a few milliseconds later.
struct Stage {
    filter: Biquad,
    shape: [f64; 5],
    clock: Clock,
    line: Line,
    /// How late in the right channel; the left's is the line's own.
    right_delay: usize,
}

impl Stage {
    fn new(rate: f64, fade_step: f64) -> Self {
        let shortest = (rate * 0.0005).floor() + 1.0;
        let longest = (rate * 0.025).floor();
        let left = (((longest - shortest) * 23.0 / 127.0 + shortest).round() as usize).max(1);
        Self {
            filter: Biquad::default(),
            shape: high_pass(100.0, rate),
            clock: Clock::new(fade_step),
            line: Line::new(left),
            right_delay: frames_in(0.793651, left as f64),
        }
    }

    fn clear(&mut self, after_silence: bool) {
        self.filter = Biquad::default();
        self.clock.clear(after_silence);
    }

    #[inline]
    fn tick(&mut self, l: &mut f64, r: &mut f64, width: f64) {
        let side = (*l - *r) * 0.5;
        let kept = self.filter.tick(&self.shape, side);
        self.line.write(&self.clock, kept * self.clock.open);
        if width != 0.0 {
            let mid = (*r + *l) * 0.5;
            *l = self.line.back(&self.clock, self.line.delay) * width + side + mid;
            *r = mid - side - self.line.back(&self.clock, self.right_delay) * width;
        }
        self.clock.tick();
    }
}

/// Holds one channel below [`CEILING`]. It looks ahead for peaks and draws
/// a straight line up to the steepest one coming, so that the gain is down
/// by the time the peak is there; after it, the line sinks back slowly.
struct Limiter {
    /// How many frames it looks ahead.
    ahead: usize,
    /// How much of the envelope is left a frame later.
    release: f64,
    /// 1 over the frames left to a peak, counting the one that is there.
    share: Box<[f64]>,
    /// The samples not given out yet, and their sizes.
    audio: Box<[f64]>,
    size: Box<[f64]>,
    /// The largest size from each frame to `ahead` frames on.
    largest: Box<[f64]>,
    envelope: f64,
    /// Whether a line is being followed, to what height, and how many
    /// frames off its end is.
    climbing: bool,
    peak: f64,
    peak_in: usize,
}

impl Limiter {
    fn new(rate: f64) -> Self {
        let ahead = (rate * 0.00075).floor() as usize;
        let zeros = || vec![0.0; ahead + BLOCK].into_boxed_slice();
        Self {
            ahead,
            release: (-1.0 / (rate * 0.010183)).exp(),
            share: (0..=ahead).map(|i| 1.0 / (i + 1) as f64).collect(),
            audio: zeros(),
            size: zeros(),
            largest: zeros(),
            envelope: 0.0,
            climbing: false,
            peak: 0.0,
            peak_in: ahead,
        }
    }

    fn clear(&mut self) {
        self.audio.fill(0.0);
        self.size.fill(0.0);
        self.envelope = 0.0;
        self.climbing = false;
        self.peak = 0.0;
        self.peak_in = self.ahead;
    }

    /// Takes a block of up to [`BLOCK`] samples and gives out as many,
    /// `ahead` frames late.
    fn process(&mut self, block: &mut [f64]) {
        let (n, ahead) = (block.len(), self.ahead);
        self.audio[ahead..ahead + n].copy_from_slice(block);
        for (size, x) in self.size[ahead..ahead + n].iter_mut().zip(&*block) {
            *size = x.abs();
        }
        self.find_largest(n);

        for (i, out) in block.iter_mut().enumerate() {
            let coming = &self.size[i..=i + ahead];
            let (oldest, newest) = (coming[0], coming[ahead]);
            let largest = self.largest[i];
            let envelope = self.envelope;

            let mut climb = (self.peak - envelope) * self.share[self.peak_in];
            let to_newest = (newest - envelope) * self.share[ahead];
            if !self.climbing || climb < to_newest {
                // Without a line to follow, the newest is the one to try.
                climb = to_newest;
                self.peak = newest;
                self.peak_in = ahead;
            }
            if !self.climbing && largest > envelope {
                // There is a peak ahead and no line to it: look through
                // all that is coming for the steepest.
                climb = f64::NEG_INFINITY;
                for (k, (size, share)) in coming.iter().zip(&*self.share).enumerate() {
                    let this = (size - envelope) * share;
                    if this > climb {
                        climb = this;
                        self.peak_in = k;
                    }
                }
                self.peak = coming[self.peak_in];
            }
            self.climbing = climb > 0.0 && self.peak_in > 0;

            if climb > 0.0 {
                self.envelope = (envelope + climb).max(oldest);
                self.peak_in = if self.climbing { self.peak_in - 1 } else { ahead };
            } else {
                let sinking = if newest.max(largest) < envelope { envelope * self.release } else { envelope };
                self.envelope = sinking.max(oldest);
                self.peak_in = ahead;
            }

            let gain = if self.envelope > CEILING { CEILING / self.envelope } else { 1.0 };
            *out = (gain * self.audio[i]).clamp(-CEILING, CEILING);
        }
        self.envelope = hush(self.envelope);

        self.audio.copy_within(n..n + ahead, 0);
        self.size.copy_within(n..n + ahead, 0);
    }

    /// Fills in `largest` for the first `n` frames: from windows of one
    /// frame, each time joining two into one up to twice as wide.
    fn find_largest(&mut self, n: usize) {
        if self.ahead == 0 {
            self.largest[..n].fill(0.0);
            return;
        }
        let mut len = n + self.ahead - 1;
        self.largest[..len].copy_from_slice(&self.size[..len]);
        let mut width = 1;
        while width < self.ahead {
            let on = width.min(self.ahead - width);
            len -= on;
            for i in 0..len {
                // Going up, the one further on has not been changed yet.
                let (a, b) = (self.largest[i], self.largest[i + on]);
                self.largest[i] = if a > b { a } else { b };
            }
            width += on;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn on() -> SparkleSettings {
        SparkleSettings { on: true, ..Default::default() }
    }

    fn flat() -> SparkleSettings {
        SparkleSettings { on: true, shimmer: 0, room: 0, stage: 0, depth: 0, energy: 0 }
    }

    fn tone(rate: u32, hz: f64, level: f64, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let t = std::f64::consts::TAU * hz * i as f64 / rate as f64;
                [(t.sin() * level) as f32, ((t * 1.01).sin() * level) as f32]
            })
            .collect()
    }

    /// Noise that is the same each time.
    fn noise(level: f32, frames: usize) -> Vec<f32> {
        let mut seed = 1u32;
        (0..frames * CHANNELS)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32 * level
            })
            .collect()
    }

    fn run(settings: SparkleSettings, rate: u32, audio: &[f32], frames: usize) -> Vec<f32> {
        let mut sparkle = Sparkle::new(rate);
        sparkle.apply(settings);
        let mut out = audio.to_vec();
        out.chunks_mut(frames * CHANNELS).for_each(|b| sparkle.process(b));
        out
    }

    /// The largest jump from one sample of a channel to the next.
    fn largest_step(audio: &[f32]) -> f32 {
        audio.windows(3).map(|w| (w[2] - w[0]).abs()).fold(0.0, f32::max)
    }

    #[test]
    fn off_it_leaves_the_audio_alone_to_the_bit() {
        let audio = noise(1.5, 10_000);
        let mut sparkle = Sparkle::new(RATE);
        assert!(sparkle.is_idle());
        assert_eq!(sparkle.latency(), 0);
        let mut out = audio.clone();
        sparkle.process(&mut out);
        assert!(out == audio);

        // And again once it has been on and has faded out.
        sparkle.apply(on());
        assert!(!sparkle.is_idle());
        assert_eq!(sparkle.latency(), 36);
        sparkle.process(&mut out);
        assert!(out != audio);
        sparkle.apply(SparkleSettings { on: false, ..on() });
        assert!(!sparkle.is_idle());
        out.copy_from_slice(&audio);
        sparkle.process(&mut out);
        assert!(sparkle.is_idle());
        let faded = 2 * (RATE as usize / 20) + 2;
        assert!(out[faded * CHANNELS..] == audio[faded * CHANNELS..]);
        out.copy_from_slice(&audio);
        sparkle.process(&mut out);
        assert!(out == audio);
    }

    #[test]
    fn with_every_knob_at_nothing_it_is_only_late_and_a_little_quieter() {
        let audio = tone(RATE, 440.0, 0.3, 20_000);
        let out = run(flat(), RATE, &audio, 480);
        for i in 3000 * CHANNELS..out.len() {
            let expected = audio[i - 36 * CHANNELS] * CEILING as f32;
            assert!((out[i] - expected).abs() < 1e-6, "{i}: {} {expected}", out[i]);
        }
    }

    #[test]
    fn the_size_of_the_blocks_makes_no_difference() {
        let audio = noise(0.8, 30_000);
        let on = SparkleSettings { room: 90, energy: 60, ..on() };
        let played = |frames: usize| {
            let mut sparkle = Sparkle::new(RATE);
            sparkle.apply(on);
            let mut out = audio.clone();
            let (first, second) = out.split_at_mut(20_000 * CHANNELS);
            first.chunks_mut(frames * CHANNELS).for_each(|b| sparkle.process(b));
            sparkle.apply(SparkleSettings { on: false, ..on });
            second.chunks_mut(frames * CHANNELS).for_each(|b| sparkle.process(b));
            assert!(sparkle.is_idle());
            out
        };
        let whole = played(30_000);
        for frames in [1, 7, 255, 256, 257, 1024] {
            assert!(played(frames) == whole, "{frames}");
        }
    }

    #[test]
    fn it_never_goes_over_the_ceiling_or_breaks_at_any_rate() {
        let top = SparkleSettings { on: true, shimmer: 127, room: 127, stage: 127, depth: 127, energy: 127 };
        for rate in [8_000, 11_025, 44_100, 48_000, 96_000, 192_000, 384_000, 768_000] {
            let mut audio = noise(4.0, rate as usize / 2);
            audio[2000] = f32::NAN;
            audio[2101] = f32::INFINITY;
            audio[2202] = -1e30;
            // In the fade some of the audio as it came is still heard.
            let mut sparkle = Sparkle::new(rate);
            sparkle.apply(top);
            let mut fade = vec![0.0; rate as usize / 5];
            sparkle.process(&mut fade);
            sparkle.process(&mut audio);
            let most = audio.iter().fold(0.0f32, |m, s| {
                assert!(s.is_finite(), "at {rate}");
                m.max(s.abs())
            });
            // The two are joined in single precision: hence the hair.
            assert!(most <= CEILING as f32 + 1e-5 && most > 0.9, "{most} at {rate}");
        }
        for rate in [0, 1, 100, 1_000, 1_400] {
            run(top, rate, &noise(1.0, 2000), 100);
        }
    }

    #[test]
    fn a_switch_or_a_turned_knob_does_not_click() {
        let quiet = SparkleSettings { on: true, shimmer: 0, room: 0, stage: 0, depth: 0, energy: 0 };
        let loud = SparkleSettings { on: true, shimmer: 127, room: 127, stage: 127, depth: 127, energy: 40 };
        // The steepest the tone gets with everything turned up, and quiet
        // enough for the limiter to stay out of it.
        let bound = 1.2 * largest_step(&run(loud, RATE, &tone(RATE, 100.0, 0.01, 200_000), 480));
        let plans: [&[SparkleSettings]; 4] = [
            &[on(), SparkleSettings::default(), on(), SparkleSettings::default()],
            &[quiet, loud, quiet, loud],
            &[loud, SparkleSettings { room: 0, ..loud }, SparkleSettings { room: 60, ..loud }, loud],
            &[loud, SparkleSettings { on: false, ..quiet }, loud, SparkleSettings { on: false, ..loud }],
        ];
        for plan in plans {
            for wait in [3_000, 40_000] {
                // The tone goes on all the while.
                let audio = tone(RATE, 100.0, 0.01, wait * (plan.len() + 1));
                let mut sparkle = Sparkle::new(RATE);
                let mut out = audio.clone();
                let mut parts = out.chunks_mut(wait * CHANNELS);
                sparkle.process(parts.next().unwrap());
                for (part, settings) in parts.zip(plan) {
                    sparkle.apply(*settings);
                    sparkle.process(part);
                }
                assert!(largest_step(&out) < bound, "{} over {bound}", largest_step(&out));
            }
        }
        // Coming on in the middle of the music, nothing jumps at all.
        let audio = tone(RATE, 100.0, 0.2, 4_800);
        let mut sparkle = Sparkle::new(RATE);
        let mut out = audio.clone();
        let (first, second) = out.split_at_mut(2_521 * CHANNELS);
        sparkle.process(first);
        sparkle.apply(quiet);
        sparkle.process(second);
        assert!(largest_step(&out) < 1.1 * largest_step(&audio));
    }

    #[test]
    fn a_knob_ends_where_it_would_have_been_set_from_the_start() {
        let audio = noise(0.3, RATE as usize * 8);
        let mut sparkle = Sparkle::new(RATE);
        sparkle.apply(SparkleSettings { on: true, shimmer: 5, room: 0, stage: 90, depth: 0, energy: 0 });
        let mut out = audio.clone();
        let (first, second) = out.split_at_mut(RATE as usize);
        sparkle.process(first);
        sparkle.apply(on());
        sparkle.process(second);
        let from_the_start = run(on(), RATE, &audio, 1000);
        let tail = RATE as usize * 6 * CHANNELS;
        for (a, b) in out[tail..].iter().zip(&from_the_start[tail..]) {
            assert!((a - b).abs() < 1e-5, "{a} {b}");
        }
    }

    #[test]
    fn each_knob_does_what_its_name_says() {
        let level = |audio: &[f32]| {
            let tail = &audio[audio.len() / 2..];
            (tail.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / tail.len() as f64).sqrt()
        };
        let gain = |settings: SparkleSettings, hz: f64| {
            let audio = tone(RATE, hz, 0.02, RATE as usize);
            20.0 * (level(&run(settings, RATE, &audio, 480)) / level(&audio) / CEILING).log10()
        };
        assert!(gain(SparkleSettings { shimmer: 127, ..flat() }, 100.0).abs() < 0.1);
        assert!(gain(SparkleSettings { shimmer: 127, ..flat() }, 8_000.0) > 6.0);
        let deep = gain(SparkleSettings { depth: 127, ..flat() }, 90.0);
        assert!((deep - 15.0).abs() < 0.1, "{deep}");
        assert!(gain(SparkleSettings { depth: 127, ..flat() }, 2_000.0).abs() < 0.1);
        for (knob, db) in [(0, 0.0), (20, 2.5), (50, 6.6), (71, 11.6), (127, 11.6)] {
            assert!((energy_db(knob) - db).abs() < 1e-9, "{knob}: {}", energy_db(knob));
            let got = gain(SparkleSettings { energy: knob, ..flat() }, 1_000.0);
            assert!((got - db).abs() < 0.05, "{knob}: {got}");
        }

        // A click: with a room it rings on, with a stage only where the
        // channels differ.
        let mut click = vec![0.0; RATE as usize * CHANNELS];
        click[9_600] = 0.5;
        click[9_601] = 0.5;
        let after = |settings| level(&run(settings, RATE, &click, 480)[..20_000]);
        assert!(after(SparkleSettings { room: 127, ..flat() }) > 1e-4);
        assert!(after(SparkleSettings { room: 12, ..flat() }) == 0.0);
        let wide = SparkleSettings { stage: 127, ..flat() };
        assert_eq!(run(wide, RATE, &click, 480), run(flat(), RATE, &click, 480));
        click[9_601] = 0.0;
        assert!(run(wide, RATE, &click, 480) != run(flat(), RATE, &click, 480));
    }

    #[test]
    fn silence_after_music_comes_to_rest() {
        let mut sparkle = Sparkle::new(8_000);
        sparkle.apply(SparkleSettings { room: 60, ..on() });
        let mut audio = noise(0.5, 8_000);
        sparkle.process(&mut audio);
        for _ in 0..120 {
            audio.fill(0.0);
            sparkle.process(&mut audio);
        }
        assert!(audio.iter().all(|s| *s == 0.0));
        let slow = |x: f64| x != 0.0 && x.abs() < f64::MIN_POSITIVE;
        for tank in &sparkle.chain.tanks_for_test() {
            assert!(!tank.iter().any(|x| slow(*x)));
        }
        for filter in sparkle.chain.treble.iter().chain(&sparkle.chain.bell) {
            assert!(!filter.y.iter().any(|x| slow(*x)));
        }
    }

    impl Chain {
        fn tanks_for_test(&self) -> [Vec<f64>; 2] {
            [0, 1].map(|i| {
                let t = &self.room.tanks[i];
                [&t.smear_in, &t.first, &t.smear, &t.second].iter().flat_map(|l| l.buf.iter().copied()).collect()
            })
        }
    }
}
