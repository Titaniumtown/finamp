use super::*;
use crate::sweeter::types::{Fade, Plan, Side, Swap};

const SR: u32 = 44100;

fn tone(hz: f64, frames: usize, amp: f32) -> Vec<f32> {
    let mut v = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let s = amp * (2.0 * std::f64::consts::PI * hz * i as f64 / SR as f64).sin() as f32;
        v.push(s);
        v.push(s);
    }
    v
}

fn noise(frames: usize, seed: u32) -> Vec<f32> {
    let mut x = seed.max(1);
    (0..frames * 2)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32 - 0.5) * 0.8
        })
        .collect()
}

fn rms(buf: &[f32]) -> f64 {
    (buf.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / buf.len().max(1) as f64).sqrt()
}

fn db(ratio: f64) -> f64 {
    20.0 * ratio.max(1e-12).log10()
}

/// Runs `input` through a shaper starting at plan time `t0`, in blocks.
fn shape(plan: &Plan, side: Side, t0: f64, input: &[f32], block: usize) -> Vec<f32> {
    let mut sh = Shaper::new(SR, side, plan.clone());
    let mut out = input.to_vec();
    let mut done = 0usize;
    for chunk in out.chunks_mut(block * 2) {
        sh.process(t0 + done as f64 / SR as f64, chunk);
        done += chunk.len() / 2;
    }
    out
}

/// Level in dB of the shaped signal relative to the input over
/// `[from, to)` seconds of the buffer.
fn level_change(input: &[f32], out: &[f32], from: f64, to: f64) -> f64 {
    let a = (from * SR as f64) as usize * 2;
    let b = ((to * SR as f64) as usize * 2).min(input.len());
    db(rms(&out[a..b]) / rms(&input[a..b]))
}

fn fade_plan(style: i32, in_floor: f32) -> Plan {
    Plan {
        overlap: 8.0,
        out_fade: Fade { start: 2.0, length: 4.0, floor: 0.0, style },
        in_fade: Fade { start: 2.0, length: 4.0, floor: in_floor, style },
        ..Default::default()
    }
}

#[test]
fn plain_fade_matches_the_plan_and_sums_to_unit_power() {
    let plan = fade_plan(0, 0.0);
    let frames = 8 * SR as usize;
    let ones = vec![1.0f32; frames * 2];
    let a = shape(&plan, Side::Outgoing, 0.0, &ones, 333);
    let b = shape(&plan, Side::Incoming, 0.0, &ones, 1024);
    for i in 0..frames {
        let t = (i as f64 / SR as f64) as f32;
        assert!((a[i * 2] - plan.gain_at(Side::Outgoing, t)).abs() < 1e-4, "out at {i}");
        assert!((b[i * 2 + 1] - plan.gain_at(Side::Incoming, t)).abs() < 1e-4, "in at {i}");
        let power = a[i * 2] * a[i * 2] + b[i * 2] * b[i * 2];
        assert!((power - 1.0).abs() < 1e-4, "power {power} at {i}");
    }
}

fn busy_plan() -> Plan {
    Plan {
        overlap: 8.0,
        out_fade: Fade { start: 2.0, length: 4.0, floor: 0.0, style: 1 },
        in_fade: Fade { start: 1.0, length: 4.0, floor: 0.0, style: 2 },
        bass_swap: Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 0.0 },
        mid_swap: Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 12.0 },
        high_swap: Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 9.0 },
        in_mid_dip_db: 6.0,
        ..Default::default()
    }
}

#[test]
fn transparent_outside_the_active_window() {
    let plan = busy_plan();
    let input = noise(3 * SR as usize, 7);
    // The window runs from -2 s to 10 s.
    let before = shape(&plan, Side::Outgoing, -5.5, &input, 500);
    assert!(before.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
    let after = shape(&plan, Side::Incoming, 10.0, &input, 777);
    assert!(after.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
    // A block that straddles the window edge is untouched up to the edge.
    let straddle = shape(&plan, Side::Outgoing, -3.0, &input, 4096);
    let edge = SR as usize * 2;
    assert!(straddle[..edge - 2].iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
}

#[test]
fn transparent_inside_the_window_while_nothing_is_asked() {
    // Outgoing before its fade and the swaps; incoming after them.
    let mut plan = busy_plan();
    plan.out_fade.style = 0;
    plan.in_fade.style = 0;
    plan.out_fade.floor = 0.1;
    plan.in_fade.floor = 0.1;
    let input = noise(SR as usize, 11);
    let out = shape(&plan, Side::Outgoing, -1.5, &input, 512);
    assert!(out.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
    let inc = shape(&plan, Side::Incoming, 6.5, &input, 512);
    assert!(inc.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
    // The sweep styles are also exact on those sides of their fades.
    let plan = busy_plan();
    let out = shape(&plan, Side::Outgoing, -1.5, &input, 512);
    assert!(out.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
    let inc = shape(&plan, Side::Incoming, 6.5, &input, 512);
    assert!(inc.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
}

#[test]
fn bass_split_keeps_or_removes_the_bass() {
    let plan = Plan {
        overlap: 8.0,
        bass_swap: Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 0.0 },
        ..Default::default()
    };
    let frames = 2 * SR as usize;
    let bass = tone(60.0, frames, 0.5);
    let mid = tone(1000.0, frames, 0.5);
    // Full share: untouched.
    let kept = shape(&plan, Side::Outgoing, 0.5, &bass, 256);
    assert!(kept.iter().zip(&bass).all(|(a, b)| a.to_bits() == b.to_bits()));
    let kept = shape(&plan, Side::Incoming, 5.0, &bass, 256);
    assert!(kept.iter().zip(&bass).all(|(a, b)| a.to_bits() == b.to_bits()));
    // No share: the bass goes, the rest stays.
    for (side, t0) in [(Side::Outgoing, 5.0), (Side::Incoming, 0.5)] {
        let cut = shape(&plan, side, t0, &bass, 256);
        let d = level_change(&bass, &cut, 0.5, 2.0);
        assert!(d < -30.0, "60 Hz changed by {d} dB");
        let through = shape(&plan, side, t0, &mid, 256);
        let d = level_change(&mid, &through, 0.5, 2.0);
        assert!(d.abs() < 1.0, "1 kHz changed by {d} dB");
    }
}

#[test]
fn mid_and_high_cuts_reach_their_depth() {
    let frames = 2 * SR as usize;
    let mid = tone(1000.0, frames, 0.5);
    let high = tone(10000.0, frames, 0.5);
    let low = tone(200.0, frames, 0.5);

    let plan = Plan {
        overlap: 8.0,
        mid_swap: Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 12.0 },
        ..Default::default()
    };
    let d = level_change(&mid, &shape(&plan, Side::Outgoing, 5.0, &mid, 256), 0.5, 2.0);
    assert!((d + 12.0).abs() < 1.0, "mid swap gave {d} dB");
    let d = level_change(&mid, &shape(&plan, Side::Incoming, 0.5, &mid, 256), 0.5, 2.0);
    assert!((d + 12.0).abs() < 1.0, "mid swap gave {d} dB");
    let d = level_change(&mid, &shape(&plan, Side::Incoming, 5.0, &mid, 256), 0.5, 2.0);
    assert!(d.abs() < 0.01, "mid swap left {d} dB behind");

    let plan = Plan {
        overlap: 8.0,
        high_swap: Swap { enabled: true, centre: 4.0, length: 1.0, depth_db: 9.0 },
        ..Default::default()
    };
    let d = level_change(&high, &shape(&plan, Side::Outgoing, 5.0, &high, 256), 0.5, 2.0);
    assert!((d + 9.0).abs() < 1.0, "high swap gave {d} dB");
    let d = level_change(&low, &shape(&plan, Side::Outgoing, 5.0, &low, 256), 0.5, 2.0);
    assert!(d.abs() < 1.0, "high swap moved 200 Hz by {d} dB");

    // The incoming-only mid cut eases off over the incoming fade.
    let plan = Plan {
        overlap: 8.0,
        in_fade: Fade { start: 3.0, length: 4.0, floor: 1.0, style: 0 },
        in_mid_dip_db: 10.0,
        ..Default::default()
    };
    let d = level_change(&mid, &shape(&plan, Side::Incoming, 0.0, &mid, 256), 0.5, 2.0);
    assert!((d + 10.0).abs() < 1.0, "mid cut gave {d} dB");
    let d = level_change(&mid, &shape(&plan, Side::Outgoing, 0.0, &mid, 256), 0.5, 2.0);
    assert_eq!(d, 0.0);
}

/// Level in dB of a tone through one side's fade, per quarter second from
/// plan time 0 to 8.
fn sweep_levels(style: i32, in_floor: f32, side: Side, hz: f64) -> Vec<f64> {
    let plan = fade_plan(style, in_floor);
    let input = tone(hz, 8 * SR as usize, 0.5);
    let out = shape(&plan, side, 0.0, &input, 1000);
    (0..32).map(|i| level_change(&input, &out, i as f64 * 0.25, (i + 1) as f64 * 0.25)).collect()
}

fn falls(levels: &[f64], slack_db: f64) -> bool {
    levels.windows(2).all(|w| w[1] <= w[0] + slack_db)
}

fn rises(levels: &[f64], slack_db: f64) -> bool {
    levels.windows(2).all(|w| w[1] >= w[0] - slack_db)
}

#[test]
fn sweeps_move_the_expected_band() {
    // Style 1 out: a high-pass climbs from 20 Hz to 3 kHz, so the lows go
    // first while the highs hold until the gain tail.
    let lows = sweep_levels(1, 0.0, Side::Outgoing, 100.0);
    assert!(falls(&lows, 0.05), "{lows:?}");
    assert!(lows[4] > -0.5 && lows[18] < -40.0, "{lows:?}");
    let highs = sweep_levels(1, 0.0, Side::Outgoing, 8000.0);
    assert!(falls(&highs, 0.05), "{highs:?}");
    assert!(highs[16] > -1.0 && highs[28] < -60.0, "{highs:?}");

    // Style 1 in (no floor): a low-pass opens from 250 Hz to 20 kHz.
    let highs = sweep_levels(1, 0.0, Side::Incoming, 8000.0);
    assert!(rises(&highs, 0.05), "{highs:?}");
    assert!(highs[10] < -40.0 && highs[28] == 0.0, "{highs:?}");
    let lows = sweep_levels(1, 0.0, Side::Incoming, 100.0);
    assert!(rises(&lows, 0.05), "{lows:?}");
    assert!(lows[14] > -1.0, "{lows:?}");

    // Style 1 in with a floor: a high-pass opens downward from 400 Hz, and
    // the level never drops below about -3 dB above it.
    let lows = sweep_levels(1, 0.3, Side::Incoming, 60.0);
    // (The first quarter second holds the filter's start-up from rest.)
    assert!(rises(&lows[1..], 0.05), "{lows:?}");
    assert!(lows[2] < -40.0 && lows[28] == 0.0, "{lows:?}");
    let highs = sweep_levels(1, 0.3, Side::Incoming, 8000.0);
    assert!(rises(&highs, 0.05) && (highs[2] + 3.01).abs() < 0.2, "{highs:?}");

    // Style 2: resonant high-pass on both sides. The resonance may lift a
    // tone by a few dB as the cutoff passes it, so allow that.
    let lows = sweep_levels(2, 0.0, Side::Outgoing, 100.0);
    assert!(falls(&lows, 7.0) && lows[4] > -0.5 && lows[18] < -40.0, "{lows:?}");
    let lows = sweep_levels(2, 0.0, Side::Incoming, 60.0);
    assert!(rises(&lows, 7.0) && lows[9] < -40.0 && lows[28] == 0.0, "{lows:?}");

    // Style 3: resonant low-pass closing on the way out, opening on the
    // way in.
    let highs = sweep_levels(3, 0.0, Side::Outgoing, 8000.0);
    assert!(falls(&highs, 7.0) && highs[4] > -0.5 && highs[16] < -40.0, "{highs:?}");
    let highs = sweep_levels(3, 0.0, Side::Incoming, 8000.0);
    assert!(rises(&highs, 7.0) && highs[10] < -40.0 && highs[28] == 0.0, "{highs:?}");
    let highs = sweep_levels(3, 0.3, Side::Incoming, 8000.0);
    assert!(rises(&highs[1..], 7.0) && highs[9] < -30.0 && highs[28] == 0.0, "{highs:?}");
}

#[test]
fn shaper_takes_any_block_length() {
    let plan = busy_plan();
    let mut sh = Shaper::new(SR, Side::Outgoing, plan);
    sh.process(1.0, &mut []);
    sh.process(1.0, &mut [0.5]);
    let mut odd = [0.5f32; 7];
    sh.process(3.0, &mut odd);
    assert_eq!(odd[6], 0.5);
    sh.reset();
}

/// Pushes everything, finishes and pulls everything.
fn stretch_all(input: &[f32], rate: f64) -> Vec<f32> {
    let mut st = TimeStretcher::new(SR);
    st.set_rate(rate);
    st.push(input);
    st.finish();
    let mut out = vec![0.0f32; st.available() * 2];
    let n = st.pull(&mut out);
    assert_eq!(n * 2, out.len());
    assert!(st.is_drained());
    out
}

#[test]
fn stretcher_at_unit_rate_passes_the_input_through() {
    let frames = 3 * SR as usize;
    let mut input = noise(frames, 3);
    for (a, b) in input.iter_mut().zip(tone(220.0, frames, 0.3)) {
        *a = *a * 0.3 + b;
    }
    let mut st = TimeStretcher::new(SR);
    st.push(&input);
    assert!(st.is_passthrough());
    assert_eq!(st.shift_frames(), 0);
    st.finish();
    let mut out = vec![0.0f32; frames * 2 + 64];
    let n = st.pull(&mut out);
    assert_eq!(n, frames);
    // Until the switch the vocoder rebuilds the input to rounding error;
    // after it the samples are the input's own.
    let worst = out[..n * 2].iter().zip(&input).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(worst < 1e-5, "worst error {worst}");
    let from = SR as usize; // well past the switch, which comes within 0.6 s
    assert!(out[from..n * 2].iter().zip(&input[from..]).all(|(a, b)| a.to_bits() == b.to_bits()));
}

/// Frequency of a tone from its upward zero crossings.
fn zero_crossing_hz(mono: &[f32]) -> f64 {
    let mut first = None;
    let mut last = 0.0;
    let mut count = 0usize;
    for i in 1..mono.len() {
        if mono[i - 1] < 0.0 && mono[i] >= 0.0 {
            let at = (i - 1) as f64 + (-mono[i - 1] / (mono[i] - mono[i - 1])) as f64;
            if first.is_none() {
                first = Some(at);
            } else {
                count += 1;
            }
            last = at;
        }
    }
    count as f64 / (last - first.unwrap_or(0.0)) * SR as f64
}

#[test]
fn stretcher_keeps_pitch_and_changes_length() {
    let frames = 10 * SR as usize;
    let input = tone(440.0, frames, 0.5);
    for rate in [0.9, 1.15] {
        let out = stretch_all(&input, rate);
        let got = out.len() / 2;
        let want = frames as f64 / rate;
        assert!((got as f64 / want - 1.0).abs() < 0.01, "rate {rate}: {got} frames, want {want}");
        let left: Vec<f32> = out.chunks_exact(2).map(|f| f[0]).collect();
        let body = &left[got / 10..got * 9 / 10];
        let hz = zero_crossing_hz(body);
        assert!((hz / 440.0 - 1.0).abs() < 0.005, "rate {rate}: {hz} Hz");
        let level = rms(body) / (0.5 / 2f64.sqrt());
        assert!((level - 1.0).abs() < 0.1, "rate {rate}: level {level}");
        println!("rate {rate}: {got} frames (ideal {want:.0}), {hz:.3} Hz, level {level:.4}");
    }
}

#[test]
fn stretcher_keeps_clicks_sharp_and_evenly_spaced() {
    let spacing = SR as usize / 2;
    let frames = 8 * SR as usize;
    let mut input = vec![0.0f32; frames * 2];
    // Short bursts with some body so both bands see them.
    for k in 1..15 {
        for j in 0..48 {
            let s = 0.8 * (1.0 - j as f32 / 48.0) * if j % 8 < 4 { 1.0 } else { -1.0 };
            input[(k * spacing + j) * 2] = s;
            input[(k * spacing + j) * 2 + 1] = s;
        }
    }
    let crest = |mono: &[f32], centre: usize| {
        let a = centre.saturating_sub(1024);
        let b = (centre + 1024).min(mono.len());
        let peak = mono[a..b].iter().fold(0.0f32, |m, s| m.max(s.abs())) as f64;
        peak / rms(&mono[a..b])
    };
    let in_left: Vec<f32> = input.chunks_exact(2).map(|f| f[0]).collect();
    let in_crest = crest(&in_left, 3 * spacing + 24);
    for rate in [0.9, 1.15] {
        let out = stretch_all(&input, rate);
        let left: Vec<f32> = out.chunks_exact(2).map(|f| f[0]).collect();
        let step = spacing as f64 / rate;
        let mut peaks = Vec::new();
        for k in 1..15 {
            let centre = (k as f64 * step) as usize;
            let a = centre.saturating_sub(step as usize / 2);
            let b = (centre + step as usize / 2).min(left.len());
            let (at, peak) = left[a..b]
                .iter()
                .enumerate()
                .fold((0usize, 0.0f32), |m, (i, s)| if s.abs() > m.1 { (i, s.abs()) } else { m });
            assert!(peak > 0.4, "rate {rate}: click {k} peaks at {peak}");
            peaks.push(a + at);
        }
        let mut worst = 0.0f64;
        for w in peaks.windows(2) {
            worst = worst.max(((w[1] - w[0]) as f64 - step).abs());
        }
        let mean = (peaks[13] - peaks[0]) as f64 / 13.0;
        let out_crest = crest(&left, peaks[2]);
        println!(
            "rate {rate}: mean spacing {mean:.1} (ideal {step:.1}), worst off by {worst:.1}, crest {out_crest:.1} (input {in_crest:.1})"
        );
        assert!((mean / step - 1.0).abs() < 0.002, "rate {rate}: mean spacing {mean}");
        assert!(worst < 0.01 * step, "rate {rate}: spacing off by {worst} frames");
        assert!(out_crest > 0.6 * in_crest, "rate {rate}: crest {out_crest} from {in_crest}");
    }
}

#[test]
fn stretcher_output_does_not_depend_on_block_sizes() {
    let frames = 2 * SR as usize;
    let mut input = noise(frames, 5);
    for (a, b) in input.iter_mut().zip(tone(330.0, frames, 0.4)) {
        *a = *a * 0.2 + b;
    }
    let whole = stretch_all(&input, 1.1);

    let mut st = TimeStretcher::new(SR);
    st.set_rate(1.1);
    let sizes = [1usize, 7, 255, 1000, 4097, 64, 513, 3];
    let mut out = Vec::new();
    let mut buf = vec![0.0f32; 2 * 1500];
    let (mut at, mut i) = (0usize, 0usize);
    while at < frames {
        let n = sizes[i % sizes.len()].min(frames - at);
        st.push(&input[at * 2..(at + n) * 2]);
        at += n;
        let want = sizes[(i * 3 + 1) % sizes.len()].min(1500);
        let got = st.pull(&mut buf[..want * 2]);
        out.extend_from_slice(&buf[..got * 2]);
        i += 1;
    }
    st.finish();
    loop {
        let got = st.pull(&mut buf[..2 * 777]);
        if got == 0 {
            break;
        }
        out.extend_from_slice(&buf[..got * 2]);
    }
    assert_eq!(out.len(), whole.len());
    assert!(out.iter().zip(&whole).all(|(a, b)| a.to_bits() == b.to_bits()));
}

#[test]
fn stretcher_takes_any_block_length() {
    let mut st = TimeStretcher::new(48000);
    st.set_rate(5.0);
    st.push(&[]);
    st.push(&[0.1]);
    st.push(&[0.1, 0.2, 0.3]);
    let mut out = [0.0f32; 5];
    assert_eq!(st.pull(&mut out), 0);
    assert_eq!(st.pull(&mut []), 0);
    st.finish();
    st.finish();
    st.push(&[0.5; 64]);
    let mut big = vec![0.0f32; 8192];
    let n = st.pull(&mut big);
    assert!(n <= 1);
    assert!(st.is_drained());
    st.reset();
    assert_eq!(st.available(), 0);
    assert_eq!(st.latency_frames(), 4032);
}

struct VecSource {
    data: Vec<f32>,
    at: usize,
}

impl PcmSource for VecSource {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let n = (out.len() / 2).min((self.data.len() - self.at) / 2);
        out[..n * 2].copy_from_slice(&self.data[self.at..self.at + n * 2]);
        self.at += n * 2;
        n
    }
}

fn read_all(src: &mut dyn PcmSource, block: usize) -> Vec<f32> {
    let mut out = Vec::new();
    let mut buf = vec![0.0f32; block * 2];
    loop {
        let got = src.read(&mut buf);
        out.extend_from_slice(&buf[..got * 2]);
        if got < block {
            return out;
        }
    }
}

#[test]
fn stretched_source_bypass_is_bit_exact() {
    let input = noise(2 * SR as usize + 123, 9);
    for block in [1usize, 255, 256, 1000, 8192] {
        let mut src = StretchedSource::new(
            Box::new(VecSource { data: input.clone(), at: 0 }),
            SR,
            Box::new(|_| 1.0),
        );
        let out = read_all(&mut src, block);
        assert!(src.is_bypassed());
        assert_eq!(out.len(), input.len());
        assert!(out.iter().zip(&input).all(|(a, b)| a.to_bits() == b.to_bits()));
    }
}

#[test]
fn stretched_source_stretches_then_returns_to_bypass() {
    let frames = 6 * SR as usize;
    let mut input = noise(frames, 21);
    for (a, b) in input.iter_mut().zip(tone(440.0, frames, 0.4)) {
        *a = *a * 0.1 + b;
    }
    // 1.0 for half a second, 1.1 until 1.5 s, back to 1.0 by 2 s.
    let rate = |t: f64| {
        if t < 0.5 {
            1.0
        } else if t < 1.5 {
            1.1
        } else if t < 2.0 {
            1.1 - 0.1 * (t - 1.5) / 0.5
        } else {
            1.0
        }
    };
    let run = |block: usize| {
        let mut src = StretchedSource::new(
            Box::new(VecSource { data: input.clone(), at: 0 }),
            SR,
            Box::new(rate),
        );
        let out = read_all(&mut src, block);
        (out, src.is_bypassed(), src.shift_seconds())
    };
    let (a, bypassed, shift) = run(4096);
    assert!(bypassed);
    // About 0.1 s + 0.025 s of source was saved.
    assert!((shift + 0.125).abs() < 0.01, "shift {shift}");
    let saved = (-shift * SR as f64).round() as usize;
    assert_eq!(a.len() / 2, frames - saved);
    // Before the stretch and after it settles, the samples are the input's.
    let head = SR as usize / 2 * 2;
    assert!(a[..head].iter().zip(&input).all(|(x, y)| x.to_bits() == y.to_bits()));
    let tail_from = 3 * SR as usize;
    assert!(a[tail_from * 2..]
        .iter()
        .zip(&input[(tail_from + saved) * 2..])
        .all(|(x, y)| x.to_bits() == y.to_bits()));
    // No block size changes a single sample.
    for block in [100usize, 777, 30000] {
        let (b, _, _) = run(block);
        assert_eq!(a.len(), b.len(), "block {block}");
        assert!(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()), "block {block}");
    }
}

#[test]
fn planned_transition_places_the_incoming_start() {
    let total = 200 * SR as u64;
    let plan = Plan { overlap: 10.0, ..Default::default() };
    let tr = PlannedTransition::new(plan, SR, total);
    assert_eq!(tr.incoming_start_frame(), total - 10 * SR as u64);
    assert_eq!(tr.overlap_frames(), 10 * SR as u64);
    assert_eq!(tr.handover_frames(), 5 * SR as u64);
    assert!(!tr.outgoing_is_stretched() && !tr.incoming_is_stretched());
    assert_eq!(tr.outgoing_time(tr.incoming_start_frame()), 0.0);
    assert_eq!(tr.outgoing_time(total), 10.0);
    assert_eq!(tr.incoming_time(SR as u64), 1.0);
    let mut out_rate = tr.outgoing_rate_fn();
    assert_eq!(out_rate(195.0), 1.0);
    assert_eq!(tr.incoming_shift_seconds(), 0.0);

    // A tempo ramp makes the outgoing track use up its audio at another pace.
    let plan = Plan { overlap: 10.0, rate: 1.1, ramps: true, out_end_rate: 1.0 / 1.1, ..Default::default() };
    let played = plan.outgoing_played_seconds() as f64;
    let tr = PlannedTransition::new(plan, SR, total);
    assert!(tr.outgoing_is_stretched() && tr.incoming_is_stretched());
    assert_eq!(tr.incoming_start_frame(), total - (played * SR as f64).round() as u64);
    let start = tr.incoming_start_frame() as f64 / SR as f64;
    let mut out_rate = tr.outgoing_rate_fn();
    assert_eq!(out_rate(start - 1.5), 1.0);
    assert_eq!(out_rate(start - 0.5), 0.999999);
    assert!((out_rate(start + 5.0) - (1.0 + (1.0 / 1.1 - 1.0) / 2.0)).abs() < 1e-5);
    let mut in_rate = tr.incoming_rate_fn();
    assert!((in_rate(0.0) - 1.1).abs() < 1e-6);
    assert_eq!(in_rate(10.0), 1.0);
    assert!((tr.incoming_shift_seconds() + 0.5).abs() < 1e-4);
    let _ = (tr.outgoing_shaper(), tr.incoming_shaper(), tr.plan(), tr.outgoing_seconds());
}

#[test]
fn ramped_outgoing_track_ends_with_the_overlap() {
    // The outgoing track slows to 0.8 over a 4 s overlap; it must run out
    // 4 s after the incoming start.
    let total = 12 * SR as usize;
    let plan = Plan { overlap: 4.0, rate: 1.0, ramps: true, out_end_rate: 0.8, ..Default::default() };
    let tr = PlannedTransition::new(plan, SR, total as u64);
    // The track fades to silence before it ends: an end that still carries
    // signal counts as a transient, and the stretch held off around a
    // transient moves the last few milliseconds around.
    let mut data = tone(440.0, total, 0.5);
    let fade = SR as usize;
    for i in 0..fade + fade / 2 {
        let g = (i.saturating_sub(fade / 2)) as f32 / fade as f32;
        data[(total - 1 - i) * 2] *= g;
        data[(total - 1 - i) * 2 + 1] *= g;
    }
    let mut src = StretchedSource::new(
        Box::new(VecSource { data, at: 0 }),
        SR,
        tr.outgoing_rate_fn(),
    );
    let out = read_all(&mut src, 2048);
    let want = tr.incoming_start_frame() + tr.overlap_frames();
    let got = (out.len() / 2) as i64;
    assert!((got - want as i64).abs() < 64, "ended at {got}, want {want}");
}

/// Prints how fast the stretcher runs. Run with
/// `cargo test --release sweeter::render -- --ignored --nocapture`.
#[test]
#[ignore]
fn stretcher_speed() {
    let secs = 60usize;
    let frames = secs * SR as usize;
    let mut input = noise(frames, 17);
    for (a, b) in input.iter_mut().zip(tone(440.0, frames, 0.4)) {
        *a = *a * 0.5 + b;
    }
    for rate in [0.9, 1.1] {
        let mut st = TimeStretcher::new(SR);
        st.set_rate(rate);
        let mut buf = vec![0.0f32; 4096 * 2];
        let begin = std::time::Instant::now();
        let mut out_frames = 0usize;
        for chunk in input.chunks(4096 * 2) {
            st.push(chunk);
            loop {
                let got = st.pull(&mut buf);
                out_frames += got;
                if got == 0 {
                    break;
                }
            }
        }
        let took = begin.elapsed().as_secs_f64();
        println!(
            "rate {rate}: {secs} s of input in {took:.3} s = {:.1}x real time ({out_frames} frames out)",
            secs as f64 / took
        );
    }
    let plan = busy_plan();
    let mut sh = Shaper::new(SR, Side::Outgoing, plan);
    let mut ten = input[..10 * SR as usize * 2].to_vec();
    let begin = std::time::Instant::now();
    for (i, chunk) in ten.chunks_mut(1024 * 2).enumerate() {
        sh.process(-1.0 + i as f64 * 1024.0 / SR as f64, chunk);
    }
    let took = begin.elapsed().as_secs_f64();
    println!("stretcher kernels: {}", super::stretcher_instruction_set());
    println!("shaper: 10 s in {took:.4} s = {:.0}x real time", 10.0 / took);
}

#[test]
fn stretcher_switches_in_on_the_exact_frame() {
    // The rate leaves 1.0 at a frame that is not on a 256-frame check; the
    // stretcher has to start on that very frame, as Plexamp's does.
    let input = noise(SR as usize, 4);
    for first in [1000u64, 1024, 1279] {
        for block in [1usize, 100, 256, 4096] {
            let mut src = StretchedSource::new(
                Box::new(VecSource { data: input.clone(), at: 0 }),
                SR,
                Box::new(move |secs| if ((secs * SR as f64).round() as u64) < first { 1.0 } else { 0.9 }),
            );
            let mut buf = vec![0.0f32; block * 2];
            let mut got = 0u64;
            while got + block as u64 <= first {
                got += src.read(&mut buf) as u64;
            }
            let rest = (first - got) as usize;
            if rest > 0 {
                src.read(&mut buf[..rest * 2]);
            }
            assert!(src.is_bypassed(), "early at {first}, block {block}");
            src.read(&mut buf[..2]);
            assert!(!src.is_bypassed(), "late at {first}, block {block}");
        }
    }
}

#[test]
fn a_slow_swing_through_zero_is_stretched_as_plexamp_stretches_it() {
    // A 3 Hz swing lives in the lowest bin, whose value is real: every half
    // period it changes sign, which is half a turn of phase with nothing to
    // say which way round. Plexamp keeps its phases in single precision,
    // where pi is rounded up, and that settles it: a change to negative
    // turns backwards, the change back forwards.
    //
    // The levels below are what Plexamp's own stretcher gives for this
    // swing, second by second (it does not keep the level steady, and
    // neither do we). They were taken with the comparison tools in
    // research/parity, where ours matched them to the third decimal; here
    // they hold the rule in place without needing Plexamp's library.
    let frames = 12 * SR as usize;
    let swing = tone(3.0, frames, 0.4);
    let cases: [(f64, [f64; 10]); 2] = [
        (0.9, [0.862, 0.325, 0.643, 0.942, 0.415, 0.521, 0.960, 0.520, 0.438, 0.924]),
        (1.1, [0.833, 0.322, 0.711, 0.884, 0.417, 0.606, 0.911, 0.508, 0.479, 0.923]),
    ];
    for (rate, plexamp) in cases {
        let out = stretch_all(&swing, rate);
        let second = SR as usize * 2;
        let full = 0.4 / std::f64::consts::SQRT_2;
        for (i, want) in plexamp.iter().enumerate() {
            let level = rms(&out[i * second..(i + 1) * second]) / full;
            assert!(
                (level - want).abs() < 0.01,
                "at tempo {rate}, second {i}: level {level:.3}, Plexamp's stretcher gives {want:.3}"
            );
        }
    }
}

#[test]
fn a_sweep_fade_starts_on_the_frame_single_precision_says() {
    // Plexamp works out where in the fade a frame is in single precision.
    // A frame a hair past the fade's start is, in single precision, still
    // at the start, and so not yet swept.
    let fade = Fade { start: 1.0, length: 6.0, floor: 0.0, style: 3 };
    let at = |t: f64| super::shaper::sweep_at(&fade, 3, Side::Outgoing, t).cutoff_hz;
    assert_eq!(at(1.0), 0.0);
    assert_eq!(at(1.0 + 1e-9), 0.0, "still the start in single precision");
    assert!(at(1.0 + 1.0 / SR as f64) > 0.0, "one frame in, the sweep is on");
    assert_eq!(at(0.5), 0.0);
    // The incoming side stops being swept at the end of its fade.
    let fade = Fade { start: 0.0, length: 4.0, floor: 0.0, style: 2 };
    let at = |t: f64| super::shaper::sweep_at(&fade, 2, Side::Incoming, t).cutoff_hz;
    assert!(at(3.9999) > 0.0);
    assert_eq!(at(4.0), 0.0);
}
