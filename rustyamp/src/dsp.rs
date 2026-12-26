//! Signal processing applied after the mixer: gain, equalizer, limiter.

use crate::CHANNELS;

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn lin_to_db(lin: f32) -> f32 {
    if lin > 0.0 { 20.0 * lin.log10() } else { -120.0 }
}

/// A gain that glides to its target to avoid clicks.
pub struct SmoothGain {
    cur: f32,
    target: f32,
    step: f32,
}

impl SmoothGain {
    pub fn new(initial: f32) -> Self {
        Self { cur: initial, target: initial, step: 0.0 }
    }

    /// Moves to `target` over `ramp_frames` frames.
    pub fn set(&mut self, target: f32, ramp_frames: u32) {
        self.target = target;
        self.step = if ramp_frames == 0 {
            self.cur = target;
            0.0
        } else {
            (target - self.cur) / ramp_frames as f32
        };
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        if self.cur == self.target {
            if self.cur != 1.0 {
                for s in buf.iter_mut() {
                    *s *= self.cur;
                }
            }
            return;
        }
        for frame in buf.chunks_exact_mut(CHANNELS) {
            if self.cur != self.target {
                self.cur += self.step;
                if (self.step > 0.0 && self.cur > self.target)
                    || (self.step < 0.0 && self.cur < self.target)
                {
                    self.cur = self.target;
                }
            }
            for s in frame {
                *s *= self.cur;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BandKind {
    Peak,
    LowShelf,
    HighShelf,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    pub kind: BandKind,
    pub freq: f32,
    pub gain_db: f32,
    pub q: f32,
}

#[derive(Clone, Copy, Default)]
struct Coeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl Coeffs {
    /// Audio EQ Cookbook (RBJ) filters.
    fn new(band: Band, rate: u32) -> Self {
        let a = 10f32.powf(band.gain_db / 40.0);
        let w0 = 2.0 * std::f32::consts::PI * (band.freq / rate as f32).min(0.49);
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * band.q.max(0.05));
        let (b0, b1, b2, a0, a1, a2);
        match band.kind {
            BandKind::Peak => {
                b0 = 1.0 + alpha * a;
                b1 = -2.0 * cos;
                b2 = 1.0 - alpha * a;
                a0 = 1.0 + alpha / a;
                a1 = -2.0 * cos;
                a2 = 1.0 - alpha / a;
            }
            BandKind::LowShelf => {
                let s = 2.0 * a.sqrt() * alpha;
                b0 = a * ((a + 1.0) - (a - 1.0) * cos + s);
                b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos);
                b2 = a * ((a + 1.0) - (a - 1.0) * cos - s);
                a0 = (a + 1.0) + (a - 1.0) * cos + s;
                a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos);
                a2 = (a + 1.0) + (a - 1.0) * cos - s;
            }
            BandKind::HighShelf => {
                let s = 2.0 * a.sqrt() * alpha;
                b0 = a * ((a + 1.0) + (a - 1.0) * cos + s);
                b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos);
                b2 = a * ((a + 1.0) + (a - 1.0) * cos - s);
                a0 = (a + 1.0) - (a - 1.0) * cos + s;
                a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos);
                a2 = (a + 1.0) - (a - 1.0) * cos - s;
            }
        }
        Self { b0: b0 / a0, b1: b1 / a0, b2: b2 / a0, a1: a1 / a0, a2: a2 / a0 }
    }
}

/// One biquad section for stereo audio (transposed direct form II).
#[derive(Clone, Copy, Default)]
struct Biquad {
    c: Coeffs,
    z1: [f32; CHANNELS],
    z2: [f32; CHANNELS],
}

impl Biquad {
    #[inline]
    fn tick(&mut self, ch: usize, x: f32) -> f32 {
        let y = self.c.b0 * x + self.z1[ch];
        self.z1[ch] = self.c.b1 * x - self.c.a1 * y + self.z2[ch];
        self.z2[ch] = self.c.b2 * x - self.c.a2 * y;
        y
    }

    /// Whether what goes in comes out as it is: a band turned neither up nor
    /// down, with nothing ringing in it.
    fn is_bare(&self) -> bool {
        let c = &self.c;
        let flat = c.b0 == 1.0 && c.b1 == c.a1 && c.b2 == c.a2;
        flat && self.z1.iter().chain(&self.z2).all(|z| *z == 0.0)
    }
}

/// Bands worked on together, and the samples that makes at a time.
const ROW: usize = 4;
const LANES: usize = ROW * CHANNELS;

/// Runs `buf` through the bands `f`, one after the other. Each band is a
/// frame behind the one before it, so that all of them can be worked on at
/// once; every sample goes through the same sums as it would one band at a
/// time, and comes out the same to the last bit.
fn run_row(f: &mut [Biquad; ROW], buf: &mut [f32]) {
    let frames = buf.len() / CHANNELS;
    let through = |f: &mut [Biquad], frame: &mut [f32]| {
        for b in f {
            for (ch, s) in frame.iter_mut().enumerate() {
                *s = b.tick(ch, *s);
            }
        }
    };
    if frames < ROW {
        for frame in buf.chunks_exact_mut(CHANNELS) {
            through(f, frame);
        }
        return;
    }
    // The first frames, each through as many bands as gets them in step.
    for (i, frame) in buf.chunks_exact_mut(CHANNELS).take(ROW - 1).enumerate() {
        through(&mut f[..ROW - 1 - i], frame);
    }
    let lanes = |get: &dyn Fn(&Biquad, usize) -> f32| -> [f32; LANES] {
        std::array::from_fn(|i| get(&f[i / CHANNELS], i % CHANNELS))
    };
    let (b0, b1, b2) = (lanes(&|b, _| b.c.b0), lanes(&|b, _| b.c.b1), lanes(&|b, _| b.c.b2));
    let (a1, a2) = (lanes(&|b, _| b.c.a1), lanes(&|b, _| b.c.a2));
    let (mut z1, mut z2) = (lanes(&|b, ch| b.z1[ch]), lanes(&|b, ch| b.z2[ch]));
    // What goes into each band next: the newest frame into the first.
    let mut x: [f32; LANES] = [0.0; LANES];
    for band in 1..ROW {
        let from = (ROW - 1 - band) * CHANNELS;
        x[band * CHANNELS..][..CHANNELS].copy_from_slice(&buf[from..from + CHANNELS]);
    }
    for i in ROW - 1..frames {
        x[..CHANNELS].copy_from_slice(&buf[i * CHANNELS..][..CHANNELS]);
        let mut y = [0.0f32; LANES];
        for l in 0..LANES {
            y[l] = b0[l] * x[l] + z1[l];
        }
        for l in 0..LANES {
            z1[l] = b1[l] * x[l] - a1[l] * y[l] + z2[l];
        }
        for l in 0..LANES {
            z2[l] = b2[l] * x[l] - a2[l] * y[l];
        }
        buf[(i + 1 - ROW) * CHANNELS..][..CHANNELS].copy_from_slice(&y[LANES - CHANNELS..]);
        x[CHANNELS..].copy_from_slice(&y[..LANES - CHANNELS]);
    }
    for (l, (z1, z2)) in z1.into_iter().zip(z2).enumerate() {
        f[l / CHANNELS].z1[l % CHANNELS] = z1;
        f[l / CHANNELS].z2[l % CHANNELS] = z2;
    }
    // The last frames through the bands they have not been in, the oldest
    // first.
    for band in (1..ROW).rev() {
        let at = (frames - band) * CHANNELS;
        let frame = &mut buf[at..at + CHANNELS];
        frame.copy_from_slice(&x[band * CHANNELS..][..CHANNELS]);
    }
    for band in (1..ROW).rev() {
        let at = (frames - band) * CHANNELS;
        through(&mut f[band..], &mut buf[at..at + CHANNELS]);
    }
}

/// The ten centres of the graphic equalizer: the octaves from 31.25 Hz,
/// in whole hertz, which is how the reference player hands them to its
/// filters. Each is a peaking band with a Q of [`GRAPHIC_Q`].
pub const GRAPHIC_FREQS: [f32; 10] = [31.0, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
pub const GRAPHIC_Q: f32 = 1.41;

/// What an equalizer is set to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EqSettings {
    pub enabled: bool,
    /// Applied ahead of the bands, in dB: room for what they turn up.
    pub preamp_db: f32,
    pub bands: Vec<Band>,
}

/// Parametric equalizer: any number of bands plus a preamp.
pub struct Equalizer {
    rate: u32,
    bands: Vec<Band>,
    filters: Vec<Biquad>,
    preamp: f32,
    /// Whether it is to act. Turning it on or off glides: see `mix`.
    pub enabled: bool,
    /// How much of what comes out is the equalized audio: 0 while off,
    /// 1 while on, and on its way for a moment after a change, so that
    /// turning it on or off does not click.
    mix: f32,
}

/// The frames a change between on and off takes.
const EQ_GLIDE_FRAMES: f32 = 1024.0;

impl Equalizer {
    pub fn new(rate: u32) -> Self {
        Self { rate, bands: Vec::new(), filters: Vec::new(), preamp: 1.0, enabled: false, mix: 0.0 }
    }

    /// Replaces all bands. Filter state is kept where the band count allows,
    /// so adjusting gains while playing does not click.
    pub fn set_bands(&mut self, bands: &[Band]) {
        self.filters.resize(bands.len(), Biquad::default());
        for (f, b) in self.filters.iter_mut().zip(bands) {
            f.c = Coeffs::new(*b, self.rate);
        }
        self.bands = bands.to_vec();
    }

    /// Ten-band graphic equalizer gains in dB, one per [`GRAPHIC_FREQS`] entry.
    pub fn set_graphic(&mut self, gains_db: &[f32; 10]) {
        let bands: Vec<Band> = GRAPHIC_FREQS
            .iter()
            .zip(gains_db)
            .map(|(f, g)| Band { kind: BandKind::Peak, freq: *f, gain_db: *g, q: GRAPHIC_Q })
            .collect();
        self.set_bands(&bands);
    }

    /// Takes everything from `settings`.
    pub fn apply(&mut self, settings: &EqSettings) {
        self.set_bands(&settings.bands);
        self.set_preamp_db(settings.preamp_db);
        self.enabled = settings.enabled;
    }

    pub fn set_preamp_db(&mut self, db: f32) {
        self.preamp = db_to_lin(db);
    }

    pub fn bands(&self) -> &[Band] {
        &self.bands
    }

    /// Whether the audio passes through untouched.
    pub fn is_idle(&self) -> bool {
        !self.enabled && self.mix == 0.0
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        let goal = if self.enabled { 1.0 } else { 0.0 };
        if goal == 0.0 && self.mix == 0.0 {
            return;
        }
        let step = (goal - self.mix).signum() / EQ_GLIDE_FRAMES;
        let gliding = if self.mix == goal {
            0
        } else {
            // One more than it takes, for what the steps are rounded by.
            let left = (goal - self.mix).abs() * EQ_GLIDE_FRAMES;
            (left as usize + 2).min(buf.len() / CHANNELS)
        };
        let (gliding, on) = buf.split_at_mut(gliding * CHANNELS);
        for frame in gliding.chunks_exact_mut(CHANNELS) {
            if self.mix != goal {
                self.mix = (self.mix + step).clamp(0.0, 1.0);
            }
            for (ch, s) in frame.iter_mut().enumerate() {
                let mut x = *s * self.preamp;
                for f in self.filters.iter_mut() {
                    x = f.tick(ch, x);
                }
                *s = if self.mix == 1.0 { x } else { *s + self.mix * (x - *s) };
            }
        }
        // Off by now: the rest stays as it is.
        if self.mix == 1.0 {
            self.run(on);
        }
        // What is left ringing in a filter after the audio has gone
        // quiet gets too small to be worked with quickly: dropped.
        for f in self.filters.iter_mut() {
            for z in f.z1.iter_mut().chain(f.z2.iter_mut()) {
                if z.abs() < 1e-20 {
                    *z = 0.0;
                }
            }
        }
        if self.mix == 0.0 {
            for f in self.filters.iter_mut() {
                (f.z1, f.z2) = ([0.0; CHANNELS], [0.0; CHANNELS]);
            }
        }
    }
}

impl Equalizer {
    /// Everything in `buf` through the preamp and the bands, wholly.
    fn run(&mut self, buf: &mut [f32]) {
        for s in buf.iter_mut() {
            *s *= self.preamp;
        }
        // Bands that do nothing are left out; the others keep their order.
        let busy: Vec<usize> = (0..self.filters.len()).filter(|&i| !self.filters[i].is_bare()).collect();
        for row in busy.chunks(ROW) {
            if let [i] = *row {
                let f = &mut self.filters[i];
                for frame in buf.chunks_exact_mut(CHANNELS) {
                    for (ch, s) in frame.iter_mut().enumerate() {
                        *s = f.tick(ch, *s);
                    }
                }
                continue;
            }
            // Room that is left over is taken by bands that do nothing.
            let bare = Biquad { c: Coeffs { b0: 1.0, ..Coeffs::default() }, ..Biquad::default() };
            let mut four: [Biquad; ROW] = std::array::from_fn(|k| row.get(k).map_or(bare, |&i| self.filters[i]));
            run_row(&mut four, buf);
            for (&i, f) in row.iter().zip(four) {
                self.filters[i] = f;
            }
        }
    }
}

/// Look-ahead peak limiter. Keeps the output at or below the ceiling by
/// turning the gain down just before a peak arrives.
pub struct Limiter {
    pub enabled: bool,
    ceiling: f32,
    delay: Vec<f32>,
    widx: usize,
    lookahead: usize,
    /// In double precision: in single, the steps of the release become
    /// too small to register a little short of 1, and the gain would stop
    /// there for good instead of coming back to exactly 1.
    gain: f64,
    attack: f32,
    release: f32,
    /// Lowest gain applied since the last call to [`Limiter::take_reduction_db`].
    min_gain: f32,
    passing: bool,
    /// Whether anything is held down at all. Off, audio is only delayed
    /// by the look-ahead, so that turning limiting on and off while
    /// playing moves nothing in time.
    limiting: bool,
    /// Room for one look-ahead of samples, for the quick path.
    spare: Vec<f32>,
    /// The largest sample among those still on their way out, and for how
    /// many more frames it is.
    held: f32,
    hold: usize,
}

impl Limiter {
    pub fn new(rate: u32) -> Self {
        let lookahead = (rate as f32 * 0.005) as usize; // 5 ms
        Self {
            enabled: true,
            ceiling: db_to_lin(-0.3),
            delay: vec![0.0; lookahead.max(1) * CHANNELS],
            widx: 0,
            lookahead: lookahead.max(1),
            gain: 1.0,
            // Reach the needed gain within the look-ahead window.
            attack: 1.0 - (-1.0 / (lookahead.max(1) as f32 / 4.0)).exp(),
            release: 1.0 - (-1.0 / (rate as f32 * 0.15)).exp(),
            min_gain: 1.0,
            passing: false,
            limiting: true,
            spare: vec![0.0; lookahead.max(1) * CHANNELS],
            held: 0.0,
            hold: 0,
        }
    }

    pub fn set_ceiling_db(&mut self, db: f32) {
        self.ceiling = db_to_lin(db.min(0.0));
    }

    /// With this on, the limiter only acts on samples beyond full scale and
    /// otherwise passes audio through bit for bit (delayed by its
    /// look-ahead). For when a single track plays with nothing added to it.
    pub fn set_passing(&mut self, passing: bool) {
        self.passing = passing;
    }

    /// Whether what goes over the ceiling is held down. Off, it is left
    /// as it is, for whatever plays it to clip.
    pub fn set_limiting(&mut self, limiting: bool) {
        self.limiting = limiting;
    }

    fn ceiling_now(&self) -> f32 {
        if !self.limiting {
            f32::INFINITY
        } else if self.passing {
            1.0
        } else {
            self.ceiling
        }
    }

    /// Latency added by the limiter, in frames.
    pub fn latency(&self) -> usize {
        if self.enabled { self.lookahead } else { 0 }
    }

    /// Largest gain reduction since the last call, in dB (0 or negative).
    pub fn take_reduction_db(&mut self) -> f32 {
        let db = lin_to_db(self.min_gain);
        self.min_gain = 1.0;
        db
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        if !self.enabled {
            return;
        }
        if self.nothing_to_do(buf) {
            self.delay_only(buf);
        } else {
            self.process_each(buf);
        }
    }

    /// Whether this block needs no limiting at all: the gain is at rest
    /// and nothing in the block, or still waiting in the look-ahead, is
    /// over the ceiling. Every sample would then come out as it went in,
    /// one look-ahead later. That is almost every block of ordinary
    /// playback, and finding it out takes one pass for the largest sample.
    fn nothing_to_do(&self, buf: &[f32]) -> bool {
        let ceiling = self.ceiling_now();
        self.gain == 1.0
            && buf.len() % CHANNELS == 0
            && buf.len() >= self.delay.len()
            && crate::kernels::peak(buf) <= ceiling
            && crate::kernels::peak(&self.delay) <= ceiling
    }

    /// The look-ahead delay and nothing else, by moving whole runs.
    fn delay_only(&mut self, buf: &mut [f32]) {
        let (held, n) = (self.delay.len(), buf.len());
        // What is waiting, oldest first.
        let oldest = self.widx * CHANNELS;
        self.spare[..held - oldest].copy_from_slice(&self.delay[oldest..]);
        self.spare[held - oldest..].copy_from_slice(&self.delay[..oldest]);
        self.delay.copy_from_slice(&buf[n - held..]);
        self.widx = 0;
        buf.copy_within(..n - held, held);
        buf[..held].copy_from_slice(&self.spare);
        // Nothing waiting needs holding down.
        self.held = 0.0;
        self.hold = 0;
    }

    /// The limiter proper, a frame at a time.
    fn process_each(&mut self, buf: &mut [f32]) {
        for frame in buf.chunks_exact_mut(CHANNELS) {
            let peak = frame.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            let ceiling = self.ceiling_now();
            // The gain goes by the largest sample that has come in and not
            // yet gone out, not by the one coming in now: a peak must be
            // held down until it has left, however brief it was.
            if peak >= self.held {
                self.held = peak;
                self.hold = self.lookahead;
            } else if self.hold == 0 {
                // The largest has left. What is the largest still waiting?
                self.held = peak.max(crate::kernels::peak(&self.delay));
                self.hold = self.lookahead;
            } else {
                self.hold -= 1;
            }
            let want = if self.held > ceiling { ceiling / self.held } else { 1.0 };
            let want = f64::from(want);
            let coeff = if want < self.gain { self.attack } else { self.release };
            self.gain += (want - self.gain) * f64::from(coeff);
            if want == 1.0 && self.gain > 0.999_99 {
                // Fully released: from here on samples pass exactly as they are.
                self.gain = 1.0;
            }
            let gain = self.gain as f32;
            self.min_gain = self.min_gain.min(gain);
            for (ch, s) in frame.iter_mut().enumerate() {
                let i = self.widx * CHANNELS + ch;
                let delayed = self.delay[i];
                self.delay[i] = *s;
                // The gain follower lags by design; the hard clamp catches
                // whatever it lets through.
                *s = if self.gain == 1.0 && self.passing {
                    delayed
                } else {
                    (delayed * gain).clamp(-ceiling, ceiling)
                };
            }
            self.widx = (self.widx + 1) % self.lookahead;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_worked_on_together_give_what_they_give_one_by_one() {
        let bands: Vec<Band> = GRAPHIC_FREQS
            .iter()
            .enumerate()
            .map(|(i, &freq)| Band { kind: BandKind::Peak, freq, gain_db: i as f32 - 4.0, q: GRAPHIC_Q })
            .collect();
        let noise = |i: usize| ((i * 7919 + i / 3) % 2003) as f32 / 1001.5 - 1.0;
        for count in 0..=bands.len() {
            let mut eq = Equalizer::new(48_000);
            eq.set_bands(&bands[..count]);
            eq.set_preamp_db(-4.0);
            (eq.enabled, eq.mix) = (true, 1.0);
            let mut one_by_one: Vec<Biquad> = eq.filters.clone();
            let mut at = 0;
            // Blocks of every size, those shorter than a row included.
            for frames in (0..12).chain([64, 480, 3, 1, 1023]) {
                let mut buf: Vec<f32> = (0..frames * CHANNELS).map(|i| noise(at + i)).collect();
                let mut want = buf.clone();
                at += buf.len();
                for frame in want.chunks_exact_mut(CHANNELS) {
                    for (ch, s) in frame.iter_mut().enumerate() {
                        *s = one_by_one.iter_mut().fold(*s * eq.preamp, |x, f| f.tick(ch, x));
                    }
                }
                eq.process(&mut buf);
                assert_eq!(buf, want, "{count} bands, {frames} frames");
            }
        }
    }

    #[test]
    fn the_equalizer_glides_on_and_off_and_is_exact_when_off() {
        let input = sine(440.0, 48_000, 0.5, 0.5);
        let mut eq = Equalizer::new(48_000);
        eq.set_bands(&[Band { kind: BandKind::Peak, freq: 440.0, gain_db: -12.0, q: 1.0 }]);
        let mut audio = input.clone();
        eq.process(&mut audio);
        assert!(audio == input && eq.is_idle(), "off, nothing is touched");
        eq.enabled = true;
        let mut on = input.clone();
        eq.process(&mut on);
        let step = |a: &[f32]| a.chunks_exact(CHANNELS).map(|f| f[0]).collect::<Vec<_>>().windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        // The sine itself moves by 0.029 a frame at most.
        assert!(step(&on) < 0.035, "coming on: {}", step(&on));
        let tail = &on[on.len() - 9600..];
        let peak = tail.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((peak - 0.5 * db_to_lin(-12.0)).abs() < 0.01, "the band is cut at its centre: {peak}");
        eq.enabled = false;
        let mut off = input.clone();
        eq.process(&mut off);
        assert!(step(&off) < 0.035, "going off: {}", step(&off));
        assert!(off[off.len() - 4800..] == input[input.len() - 4800..] && eq.is_idle(), "and exact again once off");
    }

    fn sine(freq: f32, rate: u32, secs: f32, amp: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        let mut v = Vec::with_capacity(n * CHANNELS);
        for i in 0..n {
            let s = amp * (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin();
            v.push(s);
            v.push(s);
        }
        v
    }

    fn rms(buf: &[f32]) -> f32 {
        (buf.iter().map(|s| s * s).sum::<f32>() / buf.len() as f32).sqrt()
    }

    #[test]
    fn peak_band_boosts_its_frequency_only() {
        let rate = 48000;
        let mut eq = Equalizer::new(rate);
        eq.enabled = true;
        eq.set_bands(&[Band { kind: BandKind::Peak, freq: 1000.0, gain_db: 6.0, q: 1.41 }]);
        let mut at = sine(1000.0, rate, 1.0, 0.1);
        let before = rms(&at);
        eq.process(&mut at);
        let gain = lin_to_db(rms(&at[rate as usize..]) / before);
        assert!((gain - 6.0).abs() < 0.3, "{gain}");

        let mut eq = Equalizer::new(rate);
        eq.enabled = true;
        eq.set_bands(&[Band { kind: BandKind::Peak, freq: 1000.0, gain_db: 6.0, q: 1.41 }]);
        let mut far = sine(60.0, rate, 1.0, 0.1);
        let before = rms(&far);
        eq.process(&mut far);
        let gain = lin_to_db(rms(&far[rate as usize..]) / before);
        assert!(gain.abs() < 0.3, "{gain}");
    }

    #[test]
    fn limiter_holds_the_ceiling() {
        let rate = 48000;
        let mut lim = Limiter::new(rate);
        let mut buf = sine(440.0, rate, 0.5, 2.0);
        lim.process(&mut buf);
        let peak = buf.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= db_to_lin(-0.3) + 1e-6, "{peak}");
        assert!(lim.take_reduction_db() < -5.0);
    }

    #[test]
    fn limiter_leaves_quiet_audio_alone() {
        let rate = 48000;
        let mut lim = Limiter::new(rate);
        let src = sine(440.0, rate, 0.2, 0.5);
        let mut buf = src.clone();
        lim.process(&mut buf);
        let d = lim.latency() * CHANNELS;
        for i in d..buf.len() {
            assert!((buf[i] - src[i - d]).abs() < 1e-6);
        }
    }

    #[test]
    fn smooth_gain_reaches_target() {
        let mut g = SmoothGain::new(1.0);
        g.set(0.5, 100);
        let mut buf = vec![1.0f32; 400];
        g.process(&mut buf);
        assert!((buf[399] - 0.5).abs() < 1e-6);
        assert!(buf[0] > 0.99);
    }

    #[test]
    fn the_limiter_comes_back_to_exact_pass_through() {
        // One sample over full scale, then ordinary audio. Once the gain
        // has recovered, what comes out is what went in, to the last bit,
        // at every sample rate.
        for rate in [44_100u32, 48_000, 96_000, 192_000] {
            let mut limiter = Limiter::new(rate);
            limiter.set_passing(true);
            let mut audio = sine(440.0, rate, 6.0, 0.8);
            audio[2_000] = 1.9;
            let before = audio.clone();
            for block in audio.chunks_mut(1024 * CHANNELS) {
                limiter.process(block);
            }
            let delay = limiter.latency() * CHANNELS;
            let from = 4 * rate as usize * CHANNELS;
            assert!(
                audio[from + delay..].iter().zip(&before[from..]).all(|(a, b)| a.to_bits() == b.to_bits()),
                "not back to exact pass-through four seconds after a peak at {rate} Hz"
            );
        }
    }

    #[test]
    fn a_brief_peak_is_held_down_until_it_has_left() {
        // One sample a hair over full scale in otherwise loud music, the
        // kind a change of sample rate makes. The gain must not let go
        // while the peak is still inside the look-ahead; it used to, and
        // the peak came out as it went in.
        for (passing, limit) in [(true, 1.0f32), (false, db_to_lin(-0.3))] {
            for over in [1.0001f32, 1.001, 1.05, 1.7] {
                let mut limiter = Limiter::new(48_000);
                limiter.set_passing(passing);
                let mut audio = sine(997.0, 48_000, 1.0, 0.9);
                for at in [9_001usize, 9_600, 30_000, 30_002, 30_700] {
                    audio[at] = over;
                    audio[at + 7] = -over;
                }
                for block in audio.chunks_mut(1024 * CHANNELS) {
                    limiter.process(block);
                }
                let loudest = audio.iter().fold(0.0f32, |m, s| m.max(s.abs()));
                assert!(loudest <= limit, "a peak of {over} came out as {loudest} (passing {passing})");
            }
        }
    }

    #[test]
    fn while_the_gain_recovers_loud_samples_are_turned_down_not_cut_off() {
        // With nothing else playing, samples up to full scale are the
        // track's own. After a peak they come out a little quieter while
        // the gain recovers; they are not cut off flat at a lower ceiling.
        let mut limiter = Limiter::new(48_000);
        limiter.set_passing(true);
        let mut audio = sine(997.0, 48_000, 0.5, 0.995);
        audio[20_000] = 1.02;
        let before = audio.clone();
        for block in audio.chunks_mut(1024 * CHANNELS) {
            limiter.process(block);
        }
        let delay = limiter.latency() * CHANNELS;
        let mut worst = 0.0f32;
        for (out, input) in audio[delay..].iter().zip(&before).filter(|(_, i)| i.abs() > 0.5) {
            let gain = out / input;
            assert!(gain <= 1.0 && gain > 0.97, "gain {gain} on a sample of {input}");
            worst = worst.max(1.0 - gain);
        }
        assert!(worst > 0.01, "the peak was not turned down");
        // A cut-off wave would show as neighbouring samples treated very
        // differently; a gain moves slowly.
        let gains: Vec<f32> =
            audio[delay..].iter().zip(&before).step_by(2).filter(|(_, i)| i.abs() > 0.5).map(|(o, i)| o / i).collect();
        let jump = gains.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(jump < 0.01, "the gain jumped by {jump} between samples");
    }

    #[test]
    fn the_quick_path_changes_nothing() {
        // Music with a loud stretch now and then, in blocks of all sizes,
        // through the limiter as it is and through one made to take every
        // frame the long way: the same to the last bit, in both modes.
        let mut x = 12345u32;
        let mut noise = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as f32 / u32::MAX as f32 - 0.5
        };
        let frames = 600_000;
        let mut audio = Vec::with_capacity(frames * CHANNELS);
        for i in 0..frames {
            // Mostly well below the ceiling; every so often a burst over
            // it, a single spike, or a sample that is not a number.
            let loud = (i / 9_000) % 32 == 20 && (i % 9_000) < 700;
            let amp = if loud { 2.6 } else { 1.2 };
            let (mut l, mut r) = (noise() * amp, noise() * amp);
            if i % 231_337 == 5 {
                l = 1.7;
            }
            if i == 450_001 {
                r = f32::NAN;
            }
            audio.push(l);
            audio.push(r);
        }
        for passing in [false, true] {
            for rate in [44_100u32, 48_000, 96_000] {
                let (mut quick, mut slow) = (Limiter::new(rate), Limiter::new(rate));
                quick.set_passing(passing);
                slow.set_passing(passing);
                let (mut a, mut b) = (audio.clone(), audio.clone());
                let sizes = [1024usize, 1024, 1024, 37, 1024, 4096, 240, 239, 241, 1, 480, 1024, 3, 2048];
                let (mut at, mut k, mut took_quick) = (0, 0, 0);
                while at < frames {
                    let n = sizes[k % sizes.len()].min(frames - at);
                    k += 1;
                    let range = at * CHANNELS..(at + n) * CHANNELS;
                    took_quick += usize::from(quick.nothing_to_do(&a[range.clone()]));
                    quick.process(&mut a[range.clone()]);
                    slow.process_each(&mut b[range]);
                    at += n;
                }
                // A peak now takes the gain all the way down, and it is a second or
                // two before it is back; still, a fair share must be quick.
                assert!(took_quick > k / 12, "the quick path was taken {took_quick} times in {k}");
                assert!(
                    a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()),
                    "passing {passing}, {rate} Hz: first difference at sample {:?}",
                    a.iter().zip(&b).position(|(x, y)| x.to_bits() != y.to_bits())
                );
                assert_eq!(quick.take_reduction_db(), slow.take_reduction_db());
            }
        }
    }

    #[test]
    #[ignore = "a timing, not a check: run with --ignored --nocapture"]
    fn limiter_speed() {
        let quiet = sine(440.0, 48_000, 60.0, 0.5);
        for (name, long_way) in [("quick path", false), ("frame by frame", true)] {
            let mut limiter = Limiter::new(48_000);
            limiter.set_passing(true);
            let mut audio = quiet.clone();
            let begin = std::time::Instant::now();
            for block in audio.chunks_mut(1024 * CHANNELS) {
                if long_way {
                    limiter.process_each(block);
                } else {
                    limiter.process(block);
                }
            }
            let took = begin.elapsed().as_secs_f64();
            println!("limiter, {name}: 60 s in {:.2} ms = {:.0}x real time", took * 1e3, 60.0 / took);
        }
    }
}
