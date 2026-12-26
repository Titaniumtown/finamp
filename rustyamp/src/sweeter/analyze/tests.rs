use super::*;
use std::f32::consts::TAU;

const FS: f32 = 11025.0;

/// Small deterministic noise source, -1..1.
struct Noise(u32);
impl Noise {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
        (self.0 >> 8) as f32 / 8388608.0 - 1.0
    }
}

/// A drum-like hit (low thump plus a short noise burst) every `60/bpm`
/// seconds, the first at `first` seconds.
fn click_track(seconds: f32, bpm: f32, first: f32) -> Vec<f32> {
    let n = (seconds * FS) as usize;
    let mut out = vec![0.0f32; n];
    let mut noise = Noise(7);
    let period = 60.0 / bpm;
    let mut t = first;
    while t < seconds {
        let start = (t * FS).round() as usize;
        for i in 0..(0.12 * FS) as usize {
            if start + i >= n {
                break;
            }
            let s = i as f32 / FS;
            let thump = (TAU * 70.0 * s).sin() * (-s * 30.0).exp() * 0.6;
            let snap = noise.next() * (-s * 200.0).exp() * 0.4;
            out[start + i] += thump + snap;
        }
        t += period;
    }
    out
}

fn tones(seconds: f32, freqs: &[f32], amp: f32) -> Vec<f32> {
    (0..(seconds * FS) as usize)
        .map(|i| freqs.iter().map(|f| amp * (TAU * f * i as f32 / FS).sin()).sum())
        .collect()
}

fn midi(note: f32) -> f32 {
    440.0 * 2f32.powf((note - 69.0) / 12.0)
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn check_tempo(bpm: f32) {
    let first = 0.25;
    let x = click_track(40.0, bpm, first);
    let edges = analyze_edges(&x, &x, x.len() as u64);
    let want = 60.0 / bpm;
    for p in [&edges.head, &edges.tail] {
        assert!(
            (p.beat_period / want - 1.0).abs() < 0.01,
            "period {} for {} bpm",
            p.beat_period,
            bpm
        );
        assert!(p.beat_confidence >= 0.2);
        assert!(p.has_beat());
        assert!(p.beat_phase >= 0.0 && p.beat_phase < p.beat_period);
        assert!(p.beats.len() >= 30, "only {} beats", p.beats.len());
        for &b in &p.beats {
            let off = ((b - first) / want).fract().abs();
            let off = off.min(1.0 - off) * want;
            assert!(off < 0.03, "beat at {b} is {off} s from a click");
        }
        for w in p.beats.windows(2) {
            assert!(w[1] > w[0]);
        }
        // Every beat is a hit here.
        let struck = struck_beats(p);
        assert!(struck.len() * 10 >= p.beats.len() * 9, "{} of {}", struck.len(), p.beats.len());
        assert!(p.kick.iter().cloned().fold(0.0f32, f32::max) > 0.99);
        assert!(p.struck.iter().all(|v| (0.0..=2.0).contains(v)));
    }
    // Head beats are in the first 30 s, tail beats in the last 30 s.
    assert!(edges.head.beats.iter().all(|&b| b < 30.1));
    assert!(edges.tail.beats.iter().all(|&b| b > 9.9));
    assert!(!edges.bars.is_empty());
    for w in edges.bars.windows(2) {
        assert!(w[1] - w[0] >= 0.5);
    }
}

#[test]
fn click_track_120_bpm() {
    check_tempo(120.0);
}

#[test]
fn click_track_90_bpm() {
    check_tempo(90.0);
}

#[test]
fn steady_tone_levels() {
    let x = tones(40.0, &[1000.0], 0.5);
    let edges = analyze_edges(&x, &x, x.len() as u64);
    let want = 10.0 * (0.125f32).log10();
    let p = &edges.head;
    assert_eq!(p.level.len(), 801);
    assert_eq!(p.bass_level.len(), 801);
    assert_eq!(p.fast_level.len(), 801);
    assert_eq!(p.onset.len(), 801);
    assert_eq!(p.struck.len(), 8000);
    assert_eq!(p.kick.len(), 8000);
    assert_eq!(p.vocal.len(), 801);
    for i in 10..790 {
        assert!((p.level[i] - want).abs() < 0.05, "level {}", p.level[i]);
        assert!((p.fast_level[i] - want).abs() < 0.1);
        assert!(p.bass_level[i] < -50.0, "bass {}", p.bass_level[i]);
    }
    assert!((edges.body_db - want).abs() < 0.05);
    assert!(edges.bass_body_db < -50.0);
    assert_eq!(p.beat_period, 0.0);
    assert!(p.beats.is_empty());
    assert!(struck_beats(p).is_empty());
    assert!((edges.duration - 40.0).abs() < 1e-3);
    assert_eq!(edges.tail_start, 0.0);
    assert!(edges.usable());

    let bass = tones(10.0, &[60.0], 0.5);
    let edges = analyze_edges(&bass, &bass, bass.len() as u64);
    // The 150 Hz low-pass takes about 0.2 dB off a 60 Hz tone.
    assert!((edges.head.bass_level[100] - want).abs() < 0.5);
}

#[test]
fn chords_give_their_key() {
    let c_major = tones(20.0, &[midi(48.0), midi(60.0), midi(64.0), midi(67.0)], 0.2);
    assert_eq!(key::find_key(&c_major, 11025).0, 0);
    assert!(!key::find_key(&c_major, 11025).1);
    assert!(key::find_key(&c_major, 11025).2 > 0.0);

    let a_minor = tones(20.0, &[midi(45.0), midi(57.0), midi(60.0), midi(64.0)], 0.2);
    let (pc, minor, _) = key::find_key(&a_minor, 11025);
    assert_eq!((pc, minor), (9, true));

    // Slightly flat tuning is compensated.
    let flat: Vec<f32> = [50.0, 62.0, 66.0, 69.0].iter().map(|n| midi(n - 0.3)).collect();
    let (pc, minor, _) = key::find_key(&tones(20.0, &flat, 0.2), 11025);
    assert_eq!((pc, minor), (2, false));

    let edges = analyze_edges(&c_major, &a_minor, (60.0 * FS) as u64);
    assert_eq!((edges.head.key, edges.head.key_minor), (0, false));
    assert_eq!((edges.tail.key, edges.tail.key_minor), (9, true));

    assert_eq!(key::find_key(&c_major[..8000], 11025), (-1, false, 0.0));
    assert_eq!(key::find_key(&vec![0.0; 30000], 11025), (-1, false, 0.0));
}

#[test]
fn degenerate_inputs_do_not_panic() {
    assert_eq!(analyze_edges(&[], &[], 0), TrackEdges::default());
    assert_eq!(analyze_edges(&[0.1; 100], &[], 100), TrackEdges::default());
    assert!(struck_beats(&EdgeProfile::default()).is_empty());

    for len in [1usize, 2, 109, 110, 219, 220, 221, 551, 1023, 1024, 1025, 5000, 17919, 17920] {
        let x = tones(len as f32 / FS + 0.01, &[440.0], 0.3);
        let x = &x[..len];
        let e = analyze_edges(x, x, len as u64);
        assert!(!e.head.level.is_empty());
        assert_eq!(e.head.level.len(), len.div_ceil(551));
        assert_eq!(e.head.beat_period, 0.0);
        assert!(e.head.beats.is_empty());
        assert!(e.bars.is_empty());
    }

    let silence = vec![0.0f32; 441000];
    let e = analyze_edges(&silence, &silence, 441000);
    assert!(e.head.level.iter().all(|&v| v == -90.0));
    assert_eq!(e.body_db, -90.0);
    assert_eq!(e.head.beat_period, 0.0);
    assert_eq!(e.head.key, -1);
    assert!(e.head.beats.is_empty() && e.bars.is_empty() && e.sections.is_empty());
    // Only the built-in estimator promises exact zeros; the development
    // reference network, when the environment selects it, does not.
    if super::default_vocal_estimator_id() == 0 {
        assert!(e.head.vocal.iter().all(|&v| v == 0.0));
    }
    assert!(e.head.struck.iter().all(|&v| v == 0.0));

    // Non-finite and absurd samples.
    let mut bad = click_track(20.0, 120.0, 0.1);
    for (i, v) in bad.iter_mut().enumerate() {
        match i % 977 {
            0 => *v = f32::NAN,
            1 => *v = f32::INFINITY,
            2 => *v = f32::NEG_INFINITY,
            3 => *v = f32::MAX,
            _ => {}
        }
    }
    let e = analyze_edges(&bad, &bad, bad.len() as u64);
    let finite = |p: &EdgeProfile| {
        [&p.level, &p.bass_level, &p.fast_level, &p.onset, &p.struck, &p.kick, &p.vocal, &p.beats]
            .iter()
            .all(|c| c.iter().all(|v| v.is_finite()))
            && p.beat_period.is_finite()
            && p.beat_phase.is_finite()
            && p.key_confidence.is_finite()
    };
    assert!(finite(&e.head) && finite(&e.tail));
    let all_nan = vec![f32::NAN; 30000];
    let e = analyze_edges(&all_nan, &all_nan, 30000);
    assert!(finite(&e.head));

    let mut c = EdgeCollector::new();
    c.push(&[]);
    assert_eq!(c.finish(), TrackEdges::default());
    let mut d = Downsampler::new(0);
    let mut out = Vec::new();
    d.push(&[0.5; 100], &mut out);
    d.flush(&mut out);
    assert!(out.is_empty());
}

#[test]
fn structure_follows_the_beat_grid() {
    // Two contrasting 16 s halves over a steady 120 bpm pulse.
    let mut x = click_track(60.0, 120.0, 0.0);
    let a = tones(60.0, &[midi(57.0), midi(64.0)], 0.15);
    let b = tones(60.0, &[midi(53.0), midi(60.0), midi(77.0)], 0.3);
    for (i, v) in x.iter_mut().enumerate() {
        let t = i as f32 / FS;
        *v += if ((t / 16.0) as usize) % 2 == 0 { a[i] } else { b[i] };
    }
    let s = structure::find_structure(&x, 11025, 0.5, 0.0);
    assert!(s.bars.len() >= 28, "{} bars", s.bars.len());
    for w in s.bars.windows(2) {
        assert!((w[1] - w[0] - 2.0).abs() < 1e-3);
    }
    assert!(!s.phrases.is_empty());
    for w in s.phrases.windows(2) {
        assert!((w[1] - w[0] - 8.0).abs() < 1e-3);
    }
    assert!(s.phrases.iter().all(|p| s.bars.contains(p)));
    assert!(s.sections.iter().all(|p| s.phrases.contains(p)));
    // The changes at 16 s, 32 s and 48 s are found, to within a bar.
    for change in [16.0f32, 32.0, 48.0] {
        assert!(
            s.sections.iter().any(|t| (t - change).abs() <= 2.0),
            "no section near {change}: {:?}",
            s.sections
        );
    }

    assert_eq!(structure::find_structure(&x, 11025, 0.0, 0.0), Default::default());
    assert_eq!(structure::find_structure(&x[..500], 11025, 0.5, 0.0), Default::default());
    assert_eq!(structure::find_structure(&x, 11025, 0.5, 100.0), Default::default());

    let mut v = vec![3.0, 1.0, 1.2, 1.6, 3.4, 9.0];
    structure::merge_times(&mut v);
    assert_eq!(v, vec![1.0, 1.6, 3.0, 9.0]);
}

#[test]
fn collector_keeps_both_ends() {
    // 150 s ramp so every sample identifies its position.
    let total = 150 * 11025usize;
    let mut c = EdgeCollector::new();
    let mut pushed = 0usize;
    let mut chunk = 1usize;
    while pushed < total {
        let n = chunk.min(total - pushed);
        let block: Vec<f32> = (pushed..pushed + n).map(|i| i as f32).collect();
        c.push(&block);
        pushed += n;
        chunk = chunk * 3 + 1;
    }
    assert_eq!(c.total_samples(), total as u64);
    let (head, tail) = c.parts();
    assert_eq!(head.len(), 661500);
    assert_eq!(tail.len(), 661500);
    assert!(head.iter().enumerate().all(|(i, &v)| v == i as f32));
    assert!(tail.iter().enumerate().all(|(i, &v)| v == (total - 661500 + i) as f32));

    // Short track: head and tail are the whole thing.
    let mut c = EdgeCollector::new();
    let x = click_track(20.0, 120.0, 0.2);
    for block in x.chunks(4096) {
        c.push(block);
    }
    let (head, tail) = c.parts();
    assert_eq!(head, &x[..]);
    assert_eq!(tail, x);
    let e = c.finish();
    assert_eq!(e, analyze_edges(&x, &x, x.len() as u64));
    assert_eq!(e.tail_start, 0.0);
    assert!((e.duration - 20.0).abs() < 1e-3);

    // Long track: the tail profile starts 40 s before the end.
    let mut c = EdgeCollector::new();
    let x = click_track(100.0, 120.0, 0.2);
    for block in x.chunks(10000) {
        c.push(block);
    }
    let e = c.finish();
    assert!((e.duration - 100.0).abs() < 1e-3);
    assert!((e.tail_start - 60.0).abs() < 1e-3);
    assert_eq!(e.tail.level.len(), 801);
    assert!((e.head.beat_period - 0.5).abs() < 0.005);
    assert!((e.tail.beat_period - 0.5).abs() < 0.005);
    assert!(e.bars.last().copied().unwrap_or(0.0) > 90.0);
}

fn downsample(rate: u32, freq: f32, seconds: f32) -> Vec<f32> {
    let n = (seconds * rate as f32) as usize;
    let mut stereo = Vec::with_capacity(2 * n);
    for i in 0..n {
        let v = 0.5 * (TAU * freq * i as f32 / rate as f32).sin();
        stereo.push(v);
        stereo.push(v);
    }
    let mut d = Downsampler::new(rate);
    let mut out = Vec::new();
    // Odd block sizes split stereo frames across calls.
    for block in stereo.chunks(4097) {
        d.push(block, &mut out);
    }
    d.flush(&mut out);
    out
}

#[test]
fn the_downsampler_shortcut_changes_nothing() {
    // Where the rate is a whole multiple of 11025 Hz the weights are
    // reused. The output must be what working them out each time gives,
    // to the last bit, however the input is cut into blocks.
    let mut x = 99u32;
    let mut noise = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x as f32 / u32::MAX as f32 - 0.5
    };
    for rate in [11025u32, 22050, 44100, 88200, 176400] {
        let stereo: Vec<f32> = (0..rate as usize * 3).map(|_| noise()).collect();
        let (mut quick, mut slow) = (Downsampler::new(rate), Downsampler::new(rate).the_long_way());
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for (i, block) in stereo.chunks(4097).enumerate() {
            // Blocks of every size, down to a single sample.
            let cut = (i * 131) % block.len();
            for part in [&block[..cut], &block[cut..]] {
                quick.push(part, &mut a);
                slow.push(part, &mut b);
            }
        }
        quick.flush(&mut a);
        slow.flush(&mut b);
        assert_eq!(a.len(), b.len(), "{rate} Hz");
        assert!(a.len() > 16_000, "{} samples at {rate} Hz", a.len());
        assert!(a.iter().zip(&b).all(|(p, q)| p.to_bits() == q.to_bits()), "{rate} Hz differs");
    }
}

#[test]
fn downsampler_passes_1k_and_rejects_7k() {
    let want = 0.5 / 2f32.sqrt();
    for rate in [44100u32, 48000, 96000, 22050, 11025, 8000] {
        let out = downsample(rate, 1000.0, 2.0);
        let expect_len = 2.0 * FS;
        assert!((out.len() as f32 - expect_len).abs() <= 2.0, "{} at {rate}", out.len());
        let mid = &out[2000..20000];
        assert!((rms(mid) / want - 1.0).abs() < 0.01, "rms {} at {rate}", rms(mid));
        // No delay: the output is the same sine sampled at 11025 Hz.
        for (i, v) in mid.iter().enumerate().step_by(97) {
            let ideal = 0.5 * (TAU * 1000.0 * (i + 2000) as f32 / FS).sin();
            assert!((v - ideal).abs() < 0.01, "{v} vs {ideal} at {rate}");
        }
    }
    for rate in [44100u32, 48000, 96000] {
        let out = downsample(rate, 7000.0, 2.0);
        let level = 20.0 * (rms(&out[2000..20000]) / want).log10();
        assert!(level < -50.0, "7 kHz only {level} dB down at {rate}");
    }
    // Left and right are averaged.
    let mut d = Downsampler::new(11025);
    let mut out = Vec::new();
    let stereo: Vec<f32> = (0..22050).map(|i| if i % 2 == 0 { 1.0 } else { 0.0 }).collect();
    d.push(&stereo, &mut out);
    d.flush(&mut out);
    assert!((out[5000] - 0.5).abs() < 0.01);
}

/// A sung-like tone: harmonics of a pitch with vibrato.
fn voice(seconds: f32, f0: f32, vibrato_cents: f32) -> Vec<f32> {
    let mut phase = 0.0f32;
    (0..(seconds * FS) as usize)
        .map(|i| {
            let t = i as f32 / FS;
            let f = f0 * 2f32.powf(vibrato_cents / 1200.0 * (TAU * 5.5 * t).sin());
            phase += TAU * f / FS;
            (1..=12).map(|h| (phase * h as f32).sin() * 0.3 / h as f32).sum()
        })
        .collect()
}

fn mean(x: &[f32]) -> f32 {
    x.iter().sum::<f32>() / x.len().max(1) as f32
}

#[test]
fn vocal_heuristic_is_cautious() {
    let est = HeuristicVocalEstimator;
    let sung = est.estimate(&voice(10.0, 220.0, 60.0));
    assert_eq!(sung.len(), 200);
    assert!(sung.iter().all(|v| (0.0..=1.0).contains(v)));
    assert!(mean(&sung[40..160]) > 0.5, "voice reads {}", mean(&sung[40..160]));

    let held = est.estimate(&voice(10.0, 220.0, 0.0));
    assert!(mean(&held) < 0.1, "held tone reads {}", mean(&held));
    let sine = est.estimate(&tones(10.0, &[440.0], 0.5));
    assert!(mean(&sine) < 0.1);
    let drums = est.estimate(&click_track(10.0, 120.0, 0.1));
    assert!(mean(&drums) < 0.1, "drums read {}", mean(&drums));
    let mut noise = Noise(3);
    let hiss: Vec<f32> = (0..110250).map(|_| 0.3 * noise.next()).collect();
    let hiss = est.estimate(&hiss);
    assert!(mean(&hiss) < 0.1, "noise reads {}", mean(&hiss));
    assert!(est.estimate(&vec![0.0; 110250]).iter().all(|&v| v == 0.0));
    assert!(est.estimate(&vec![0.1; 17919]).is_empty());
    assert_eq!(est.estimate(&vec![0.1; 17920]).len(), 33);

    // A custom estimator is used and fitted to the level curve.
    struct Fixed;
    impl VocalEstimator for Fixed {
        fn estimate(&self, _: &[f32]) -> Vec<f32> {
            vec![0.25, 0.75]
        }
    }
    let x = tones(5.0, &[440.0], 0.3);
    let e = analyze_edges_with(&x, &x, x.len() as u64, &Fixed);
    assert_eq!(e.head.vocal.len(), e.head.level.len());
    assert_eq!(e.head.vocal[0], 0.25);
    assert!(e.head.vocal[1..].iter().all(|&v| v == 0.75));
}

#[test]
fn tempo_hint_limits_the_choice() {
    let x = click_track(30.0, 120.0, 0.25);
    let an = profile::EdgeAnalysis::new(&x, 0, Some(x.len()), &HeuristicVocalEstimator);
    assert!((an.beats_with(0.0).period - 0.5).abs() < 0.005);
    assert!((an.beats_with(1.0).period - 0.5).abs() < 0.005);
    // Nothing near 0.2, 0.4 or 0.8 s per beat in this signal.
    assert_eq!(an.beats_with(0.4).period, 0.0);
}

#[test]
fn timing() {
    // A busy 60 s signal at each end: drums, chords and a moving lead.
    let mut x = click_track(60.0, 124.0, 0.1);
    let pad = tones(60.0, &[midi(45.0), midi(57.0), midi(60.0), midi(64.0)], 0.08);
    let lead = voice(60.0, 330.0, 50.0);
    for (i, v) in x.iter_mut().enumerate() {
        *v += pad[i] + 0.3 * lead[i];
    }
    let start = std::time::Instant::now();
    let e = analyze_edges(&x, &x, 3 * x.len() as u64);
    let took = start.elapsed();
    println!(
        "analyze_edges on 2 x 60 s took {:.1} ms (tempo {:.1}/{:.1} bpm, {} bars)",
        took.as_secs_f64() * 1000.0,
        e.head.bpm(),
        e.tail.bpm(),
        e.bars.len()
    );
    assert!(e.usable());
    assert!((e.head.bpm() - 124.0).abs() < 1.5);
}

#[test]
fn struck_steps_round_half_up() {
    let seg = profile::struck_step();
    assert_eq!(seg, 55.125);
    // 4 x 55.125 = 220.5, which must round to 221.
    assert_eq!((4.0 * seg).round() as usize, 221);
}

#[test]
fn weak_beat_keeps_its_confidence() {
    // Noise with a faint pulse every 0.5 s, at rising strengths. Somewhere
    // between "nothing" and "clear" the grid is rejected but the measured
    // confidence must still be reported.
    let fp = profile::frame_period();
    let n = (30.0 / fp) as usize;
    let every = (0.5 / fp).round() as usize;
    let mut seen_weak = false;
    for step in 0..60 {
        let mut rng = Noise(7);
        let env: Vec<f32> = (0..n)
            .map(|i| rng.next().abs() + if i % every == 0 { step as f32 * 0.05 } else { 0.0 })
            .collect();
        let (period, phase, conf) = beat::find_beat_grid(&env, fp, 0.0);
        if period == 0.0 {
            assert_eq!(phase, 0.0);
            assert!((0.0..0.2).contains(&conf));
            seen_weak |= conf > 0.0;
        } else {
            assert!(conf >= 0.2);
        }
    }
    assert!(seen_weak);
}
