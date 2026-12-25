//! Dumps the engine's edge analysis and transition plans as JSON, in the
//! same layout as the reference harness, so the two can be compared.
//!
//! Usage: rustyamp-oracle prep TRACK OUT.f32      write mono 11025 Hz float audio
//!        rustyamp-oracle edges MONO.f32
//!        rustyamp-oracle plan A.f32 B.f32 MAX_OVERLAP

use std::io::Write;
use std::path::Path;

use rustyamp::decode::FileSource;
use rustyamp::source::PcmSource;
use rustyamp::sweeter::analyze::{Downsampler, EdgeCollector};
use rustyamp::sweeter::planner::{plan, Input, Settings};
use rustyamp::sweeter::{EdgeProfile, Fade, Move, Swap, TrackEdges};
use rustyamp::CHANNELS;

fn load(path: &str) -> Vec<f32> {
    let bytes = std::fs::read(path).unwrap_or_default();
    bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
}

fn floats(v: &serde_json::Value) -> Vec<f32> {
    v.as_array().map(|a| a.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect()).unwrap_or_default()
}

fn profile_from(v: &serde_json::Value) -> EdgeProfile {
    let f = |k: &str| v[k].as_f64().unwrap_or(0.0) as f32;
    EdgeProfile {
        level: floats(&v["level"]),
        bass_level: floats(&v["bass"]),
        fast_level: floats(&v["fast"]),
        onset: floats(&v["onset"]),
        struck: floats(&v["struck"]),
        kick: floats(&v["kick"]),
        vocal: floats(&v["vocal"]),
        beat_period: f("period"),
        beat_phase: f("phase"),
        beat_confidence: f("conf"),
        beats: floats(&v["beats"]),
        key: v["key"].as_i64().unwrap_or(-1) as i32,
        key_minor: v["minor"].as_i64().unwrap_or(0) != 0,
        key_confidence: f("keyconf"),
    }
}

/// Reads edges written by the reference harness.
fn edges_from(path: &str) -> TrackEdges {
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap_or_default()).unwrap_or_default();
    let f = |k: &str| v[k].as_f64().unwrap_or(0.0) as f32;
    TrackEdges {
        duration: f("duration"),
        tail_start: f("tail_start"),
        head: profile_from(&v["head"]),
        tail: profile_from(&v["tail"]),
        body_db: f("body"),
        bass_body_db: f("bass_body"),
        sections: floats(&v["v1"]),
        phrases: floats(&v["v2"]),
        bars: floats(&v["v3"]),
    }
}

fn analyze(x: &[f32]) -> TrackEdges {
    let mut c = EdgeCollector::new();
    c.push(x);
    c.finish()
}

fn arr(name: &str, v: &[f32], last: bool) -> String {
    let body: Vec<String> = v.iter().map(|x| format!("{x}")).collect();
    format!("\"{name}\":[{}]{}", body.join(","), if last { "" } else { "," })
}

fn profile(name: &str, p: &EdgeProfile) -> String {
    format!(
        "\"{name}\":{{\"period\":{},\"phase\":{},\"conf\":{},\"key\":{},\"minor\":{},\"keyconf\":{},{}{}{}{}{}{}{}{}}},",
        p.beat_period,
        p.beat_phase,
        p.beat_confidence,
        p.key,
        p.key_minor as i32,
        p.key_confidence,
        arr("beats", &p.beats, false),
        arr("level", &p.level, false),
        arr("bass", &p.bass_level, false),
        arr("fast", &p.fast_level, false),
        arr("onset", &p.onset, false),
        arr("struck", &p.struck, false),
        arr("kick", &p.kick, false),
        arr("vocal", &p.vocal, true),
    )
}

fn edges_json(e: &TrackEdges) -> String {
    format!(
        "{{\"duration\":{},\"tail_start\":{},\"body\":{},\"bass_body\":{},{}{}{}{}{}}}",
        e.duration,
        e.tail_start,
        e.body_db,
        e.bass_body_db,
        profile("head", &e.head),
        profile("tail", &e.tail),
        arr("sections", &e.sections, false),
        arr("phrases", &e.phrases, false),
        arr("bars", &e.bars, true),
    )
}

fn fade(name: &str, f: &Fade) -> String {
    format!(
        "\"{name}\":{{\"start\":{},\"length\":{},\"floor\":{},\"style\":{}}},",
        f.start, f.length, f.floor, f.style
    )
}

fn swap3(s: &Swap) -> String {
    format!("[{},{},{}]", s.enabled as i32, s.centre, s.length)
}

fn swap4(s: &Swap) -> String {
    format!("[{},{},{},{}]", s.enabled as i32, s.centre, s.length, s.depth_db)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("prep") if args.len() == 3 => {
            let mut src = FileSource::open(Path::new(&args[1]), 44100)?;
            let mut down = Downsampler::new(44100);
            let mut mono = Vec::new();
            let mut buf = vec![0.0f32; 8192 * CHANNELS];
            loop {
                let got = src.read(&mut buf);
                down.push(&buf[..got * CHANNELS], &mut mono);
                if got < buf.len() / CHANNELS {
                    break;
                }
            }
            down.flush(&mut mono);
            let mut f = std::io::BufWriter::new(std::fs::File::create(&args[2])?);
            for s in &mono {
                f.write_all(&s.to_le_bytes())?;
            }
            f.flush()?;
        }
        Some("vocal-steps") if args.len() == 4 => {
            // MODEL.fvn MONO.f32 OUT.f32: the network's raw step outputs.
            let net = rustyamp::sweeter::analyze::VocalNet::from_bytes(&std::fs::read(&args[1])?)
                .ok_or("not a network file")?;
            let started = std::time::Instant::now();
            let x = load(&args[2]);
            let p = net.step_probabilities(&x);
            eprintln!(
                "{:.1}s of audio in {:.0} ms",
                x.len() as f32 / 11025.0,
                started.elapsed().as_secs_f32() * 1000.0
            );
            let mut f = std::io::BufWriter::new(std::fs::File::create(&args[3])?);
            for v in &p {
                f.write_all(&v.to_le_bytes())?;
            }
            f.flush()?;
        }
        Some("cands") if args.len() == 4 => {
            // Every candidate our planner builds, in its order.
            let (a, b) = (edges_from(&args[1]), edges_from(&args[2]));
            let settings = Settings::new(args[3].parse()?, 1.0);
            let input = Input { outgoing: &a, incoming: &b, out_gain_db: 0.0, in_gain_db: 0.0 };
            for p in rustyamp::sweeter::planner::candidates(&settings, &input) {
                println!("{:?} {} costs={:?} checks={:?}", p.mv, rustyamp::sweeter::planner::describe(&p), p.costs, p.checks);
            }
        }
        Some(mode @ ("curves" | "shape" | "stretch")) if args.len() >= 4 => {
            use rustyamp::sweeter::render::{Shaper, TimeStretcher};
            use rustyamp::sweeter::Side;
            let (a, b) = (analyze(&load(&args[1])), analyze(&load(&args[2])));
            let settings = Settings::new(args[3].parse()?, 1.0);
            let mut p = plan(&settings, &Input { outgoing: &a, incoming: &b, out_gain_db: 0.0, in_gain_db: 0.0 });
            // PLAN_FORCE="name=value,...": overrides fields of the plan, to
            // drive the renderer through cases the planner seldom picks.
            if let Ok(force) = std::env::var("PLAN_FORCE") {
                for item in force.split(',').filter(|i| !i.is_empty()) {
                    let (k, v) = item.split_once('=').ok_or("PLAN_FORCE: name=value")?;
                    let v: f32 = v.parse()?;
                    match k {
                        "overlap" => p.overlap = v,
                        "out_start" => p.out_fade.start = v,
                        "out_length" => p.out_fade.length = v,
                        "out_floor" => p.out_fade.floor = v,
                        "out_mode" => p.out_fade.style = v as i32,
                        "in_start" => p.in_fade.start = v,
                        "in_length" => p.in_fade.length = v,
                        "in_floor" => p.in_fade.floor = v,
                        "in_mode" => p.in_fade.style = v as i32,
                        "bass" => p.bass_swap.enabled = v != 0.0,
                        "bass_centre" => p.bass_swap.centre = v,
                        "bass_length" => p.bass_swap.length = v,
                        "mid" => p.mid_swap.enabled = v != 0.0,
                        "mid_centre" => p.mid_swap.centre = v,
                        "mid_length" => p.mid_swap.length = v,
                        "mid_depth" => p.mid_swap.depth_db = v,
                        "high" => p.high_swap.enabled = v != 0.0,
                        "high_centre" => p.high_swap.centre = v,
                        "high_length" => p.high_swap.length = v,
                        "high_depth" => p.high_swap.depth_db = v,
                        "mid_dip" => p.in_mid_dip_db = v,
                        other => return Err(format!("PLAN_FORCE: unknown field {other}").into()),
                    }
                }
            }
            // SHAPE_STYLE: the style handed to the shaper itself, which is
            // used when the plan's fade has none.
            if let Some(style) = std::env::var("SHAPE_STYLE").ok().and_then(|v| v.parse::<i32>().ok()) {
                for fade in [&mut p.out_fade, &mut p.in_fade] {
                    if fade.style == 0 {
                        fade.style = style;
                    }
                }
            }
            let side = |v: &str| if v == "0" { Side::Outgoing } else { Side::Incoming };
            let save = |path: &str, data: &[f32]| -> std::io::Result<()> {
                let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
                std::fs::write(path, bytes)
            };
            match mode {
                "curves" => {
                    let n = ((p.overlap + p.release + 8.0f32) * 100.0f32) as i32;
                    for i in 0..n {
                        let t = -2.0f32 + i as f32 * 0.01f32;
                        println!(
                            "{:.2} {} {} {} {} {} {} {} {} {} {} {}",
                            t,
                            p.gain_at(Side::Outgoing, t),
                            p.gain_at(Side::Incoming, t),
                            p.bass_gain_at(Side::Outgoing, t),
                            p.bass_gain_at(Side::Incoming, t),
                            p.mid_gain_db_at(Side::Outgoing, t),
                            p.mid_gain_db_at(Side::Incoming, t),
                            p.high_gain_db_at(Side::Outgoing, t),
                            p.high_gain_db_at(Side::Incoming, t),
                            p.lift_db_at(t),
                            p.incoming_rate_at(t),
                            p.outgoing_rate_at(t)
                        );
                    }
                }
                "shape" if args.len() == 9 => {
                    let rate: u32 = args[5].parse()?;
                    let t0: f64 = args[6].parse()?;
                    let mut x = load(&args[7]);
                    let mut sh = Shaper::new(rate, side(&args[4]), p);
                    for (k, block) in x.chunks_mut(1024 * CHANNELS).enumerate() {
                        sh.process(t0 + (k * 1024) as f64 / rate as f64, block);
                    }
                    save(&args[8], &x)?;
                }
                "stretch" if args.len() == 9 => {
                    let incoming = &args[4] != "0";
                    let rate: u32 = args[5].parse()?;
                    let x = load(&args[6]);
                    let frames: usize = args[8].parse()?;
                    let fixed: Option<f64> = std::env::var("STRETCH_CONST").ok().and_then(|v| v.parse().ok());
                    let log = std::env::var_os("STRETCH_LOG").is_some();
                    let ramp: Option<(f64, f64, f64)> = std::env::var("STRETCH_RAMP").ok().and_then(|v| {
                        let p: Vec<f64> = v.split(',').filter_map(|x| x.parse().ok()).collect();
                        (p.len() == 3).then(|| (p[0], p[1], p[2]))
                    });
                    let mut f = |t: f64| {
                        if log {
                            eprintln!("rate_at {t:.9}");
                        }
                        if let Some((r0, r1, len)) = ramp {
                            return r0 + (r1 - r0) * (t / len).clamp(0.0, 1.0);
                        }
                        if let Some(r) = fixed {
                            return r;
                        }
                        (if incoming { p.incoming_rate_at(t as f32) } else { p.outgoing_rate_at(t as f32) }) as f64
                    };
                    let mut st = TimeStretcher::new(rate);
                    st.push_with(&x, &mut f);
                    st.finish_with(&mut f);
                    let mut y = vec![0.0f32; frames * CHANNELS];
                    st.pull(&mut y);
                    save(&args[7], &y)?;
                }
                _ => return Err("bad arguments".into()),
            }
        }
        Some("pcm") if args.len() == 6 => {
            // pcm TRACK RATE START_SECS SECS OUT.f32 : a stereo excerpt.
            let rate: u32 = args[2].parse()?;
            let mut src = FileSource::open(Path::new(&args[1]), rate)?;
            src.skip((args[3].parse::<f64>()? * rate as f64) as u64);
            let mut buf = vec![0.0f32; (args[4].parse::<f64>()? * rate as f64) as usize * CHANNELS];
            let got = src.read(&mut buf);
            buf.truncate(got * CHANNELS);
            let bytes: Vec<u8> = buf.iter().flat_map(|v| v.to_le_bytes()).collect();
            std::fs::write(&args[5], bytes)?;
        }
        Some("stdump") if args.len() == 4 => {
            use rustyamp::sweeter::render::TimeStretcher;
            let x = load(&args[1]);
            let rate: u32 = args[3].parse()?;
            let ramp: Vec<f64> = std::env::var("STRETCH_RAMP")
                .unwrap_or_else(|_| "1,1,1".into())
                .split(',')
                .filter_map(|v| v.parse().ok())
                .collect();
            let mut f = |t: f64| ramp[0] + (ramp[1] - ramp[0]) * (t / ramp[2]).clamp(0.0, 1.0);
            let upper = std::env::var("VOC").map(|v| v != "low").unwrap_or(true);
            let mut st = TimeStretcher::new(rate);
            let mut out = Vec::new();
            let mut frame_at = -1i64;
            for block in x.chunks_exact(256 * CHANNELS) {
                st.push_with(block, &mut f);
                let (now, rows) = st.debug_bins(upper);
                if now == frame_at {
                    continue;
                }
                frame_at = now;
                for r in rows {
                    for v in r {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                }
            }
            std::fs::write(&args[2], out)?;
        }
        Some("mix") if args.len() == 9 => {
            // mix A.audio B.audio A.mono B.mono MAX RATE LEAD_SECS OUT_PREFIX :
            // one transition through the queue mixer, from LEAD_SECS before
            // the incoming track starts to 6 s after the overlap. Also writes
            // both tracks decoded in full, for building a reference mix.
            use rustyamp::sweeter::queue::QueueMixer;
            struct Mem {
                data: std::sync::Arc<Vec<f32>>,
                pos: usize,
            }
            impl PcmSource for Mem {
                fn read(&mut self, out: &mut [f32]) -> usize {
                    let n = (out.len() / CHANNELS).min(self.data.len() / CHANNELS - self.pos);
                    out[..n * CHANNELS]
                        .copy_from_slice(&self.data[self.pos * CHANNELS..(self.pos + n) * CHANNELS]);
                    self.pos += n;
                    n
                }
                fn seek(&mut self, frame: u64) -> bool {
                    self.pos = (frame as usize).min(self.data.len() / CHANNELS);
                    true
                }
                fn skip(&mut self, frames: u64) {
                    self.pos = (self.pos + frames as usize).min(self.data.len() / CHANNELS);
                }
            }
            let rate: u32 = args[6].parse()?;
            let lead_secs: f64 = args[7].parse()?;
            let decode = |path: &str| -> Result<std::sync::Arc<Vec<f32>>, Box<dyn std::error::Error>> {
                let mut src = FileSource::open(Path::new(path), rate)?;
                let mut all = Vec::new();
                let mut buf = vec![0.0f32; 65536 * CHANNELS];
                loop {
                    let n = src.read(&mut buf);
                    all.extend_from_slice(&buf[..n * CHANNELS]);
                    if n < 65536 {
                        break;
                    }
                }
                Ok(std::sync::Arc::new(all))
            };
            let (mut pa, mut pb) = (decode(&args[1])?, decode(&args[2])?);
            // MIX_ONLY=out|in silences the other track, to hear one side's
            // processing alone.
            match std::env::var("MIX_ONLY").as_deref() {
                Ok("out") => pb = std::sync::Arc::new(vec![0.0; pb.len()]),
                Ok("in") => pa = std::sync::Arc::new(vec![0.0; pa.len()]),
                _ => {}
            }
            let (a, b) = (analyze(&load(&args[3])), analyze(&load(&args[4])));
            let settings = Settings::new(args[5].parse()?, 1.0);
            let p = plan(&settings, &Input { outgoing: &a, incoming: &b, out_gain_db: 0.0, in_gain_db: 0.0 });
            let tail = p.overlap as f64 + p.release as f64 + 6.0;
            let (ta, tb) = ((pa.len() / CHANNELS) as u64, (pb.len() / CHANNELS) as u64);
            let mut mixer = QueueMixer::new(rate);
            mixer.play_now(0, Box::new(Mem { data: pa.clone(), pos: 0 }), ta);
            mixer.set_next(1, Box::new(Mem { data: pb.clone(), pos: 0 }), tb, p);
            let start = mixer.next_starts_at().ok_or("no transition")?;
            let lead = ((lead_secs * rate as f64) as u64).min(start);
            mixer.skip_current_to(start - lead);
            let frames = lead as usize + (tail * rate as f64) as usize;
            let mut out = vec![0.0f32; frames * CHANNELS];
            let (mut worst, mut spent) = (0.0f64, 0.0f64);
            for block in out.chunks_mut(1024 * CHANNELS) {
                let begin = std::time::Instant::now();
                mixer.render(block);
                let took = begin.elapsed().as_secs_f64();
                worst = worst.max(took);
                spent += took;
            }
            // How long rendering took against how long the audio lasts.
            let block_secs = 1024.0 / rate as f64;
            eprintln!(
                "render: worst block {:.2} ms of {:.1} ms ({:.0}% of real time), average {:.1}%",
                worst * 1e3,
                block_secs * 1e3,
                100.0 * worst / block_secs,
                100.0 * spent / (frames as f64 / rate as f64)
            );
            let save = |path: String, data: &[f32]| -> std::io::Result<()> {
                let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
                std::fs::write(path, bytes)
            };
            save(format!("{}.mix.f32", args[8]), &out)?;
            save(format!("{}.a.f32", args[8]), &pa)?;
            save(format!("{}.b.f32", args[8]), &pb)?;
            println!("{{\"start\":{start},\"lead\":{lead},\"total_a\":{ta},\"total_b\":{tb},\"frames\":{frames}}}");
        }
        Some("ramps") if args.len() == 2 => {
            let mut m = rustyamp::analysis::RampMeter::new();
            m.push(&load(&args[1]));
            let (a, b) = m.ramps();
            println!("{}\n{}", rustyamp::analysis::format_ramp(&a), rustyamp::analysis::format_ramp(&b));
        }
        Some("bench-vocal") if args.len() == 2 => {
            // Times the default vocal estimator on 40 s of audio.
            use rustyamp::sweeter::analyze::default_vocal_estimator;
            let x = load(&args[1]);
            let x = &x[..x.len().min(441_000)];
            let t0 = std::time::Instant::now();
            let est = default_vocal_estimator();
            let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let mut best = f64::MAX;
            let mut sum = 0.0f32;
            for _ in 0..5 {
                let t = std::time::Instant::now();
                let v = est.estimate(x);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
                sum = v.iter().sum();
            }
            println!("setup {load_ms:.1} ms, 40 s of audio in {best:.1} ms (checksum {sum:.4})");
        }
        Some("edges") if args.len() == 2 => println!("{}", edges_json(&analyze(&load(&args[1])))),
        Some(mode @ ("plan" | "plan-ref")) if args.len() == 4 => {
            let (mut a, mut b) = if mode == "plan" {
                (analyze(&load(&args[1])), analyze(&load(&args[2])))
            } else {
                (edges_from(&args[1]), edges_from(&args[2]))
            };
            if std::env::var_os("RUSTYAMP_STORED").is_some() {
                // Plan from what the cache would hand back.
                for e in [&mut a, &mut b] {
                    let packed = rustyamp::cache::encode(
                        &rustyamp::cache::TrackAnalysis { profile: Default::default(), edges: e.clone() },
                        0,
                    );
                    let mut fixed = packed.clone();
                    fixed[5..9].copy_from_slice(&1u32.to_le_bytes());
                    *e = rustyamp::cache::decode(&fixed, 0).ok_or("stored form did not decode")?.edges;
                }
            }
            let settings = Settings::new(args[3].parse()?, 1.0);
            let p = plan(&settings, &Input { outgoing: &a, incoming: &b, out_gain_db: 0.0, in_gain_db: 0.0 });
            let costs: Vec<String> = p.costs.iter().map(|c| format!("{c}")).collect();
            let lifts: Vec<String> =
                p.lifts.iter().map(|l| format!("[{},{},{}]", l.start, l.length, l.db)).collect();
            let mv = match p.mv {
                Move::None => 0,
                Move::Blend => 1,
                Move::IntroMix => 2,
                Move::OutroMix => 3,
                Move::Cut => 4,
                Move::Segue => 5,
                Move::Crossfade => 6,
            };
            println!(
                "{{\"overlap\":{},\"rate\":{},\"release\":{},\"ramps\":{},\"out_end_rate\":{},\"ramp_length\":{},{}{}\"bass_swap\":{},\"mid_swap\":{},\"high_swap\":{},\"mid_dip\":{},\"nudge\":{},\"lifts\":[{}],\"costs\":[{}],\"cost\":{},\"checks\":[{},{},{},{},{},{}],\"phase\":{},\"kind\":\"{}\",\"move\":{}}}",
                p.overlap,
                p.rate,
                p.release,
                p.ramps as i32,
                p.out_end_rate,
                p.ramp_length,
                fade("out_fade", &p.out_fade),
                fade("in_fade", &p.in_fade),
                swap3(&p.bass_swap),
                swap4(&p.mid_swap),
                swap4(&p.high_swap),
                p.in_mid_dip_db,
                p.nudge,
                lifts.join(","),
                costs.join(","),
                p.cost(),
                p.checks.gap,
                p.checks.beat_gap,
                p.checks.beat_gap_scale,
                p.checks.off_beat,
                p.checks.vocals,
                p.checks.held_voice,
                p.phase,
                p.kind,
                mv
            );
        }
        _ => return Err("usage: rustyamp-oracle prep TRACK OUT.f32 | edges MONO.f32 | plan A.f32 B.f32 MAX".into()),
    }
    Ok(())
}
