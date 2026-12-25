//! Plays tracks from a Jellyfin server through the engine, at the speed
//! a sound device would take them, and says what happened.
//!
//!     rustyamp-stream SESSION.json [--server URL] [--tracks 0,1] [--for SECONDS]
//!         [--out FILE.f32] [--cache DIR] [--ceiling BITS] [--told BITS]
//!         [--seek AT:TO[,AT:TO...]]
//!
//! `SESSION.json` is what `tools/jellyfin-check/setup.py` writes: the
//! server, a token, and the tracks. `--server` overrides the address,
//! for going through something that stands in for a slow link.
//! `--seek 10:120` moves to 120 s when 10 s have been played. The audio
//! goes to `--out` as 32-bit floats, two channels, 48 kHz; a report
//! goes to standard output as JSON.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustyamp::net::jellyfin::{Jellyfin, JellyfinTrack, LADDER};
use rustyamp::net::stream::{StreamEvent, StreamOptions, StreamTrack};
use rustyamp::net::{Net, NetOptions};
use rustyamp::output::ManualOutput;
use rustyamp::player::{Player, PlayerEvent, PlayerOptions};
use rustyamp::store::Store;

const RATE: u32 = 48_000;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let session_path = args.first().ok_or("usage: rustyamp-stream SESSION.json [options]")?;
    let option = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let session: serde_json::Value = serde_json::from_slice(&std::fs::read(session_path)?)?;
    let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
    let server = Jellyfin {
        server: option("--server").or_else(|| text(&session["server"])).ok_or("no server")?,
        token: text(&session["token"]).ok_or("no token")?,
        client: "RustyAmp".into(),
        device: "check".into(),
        device_id: "rustyamp-check".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    };
    let listed = session["tracks"].as_array().ok_or("no tracks")?;
    let wanted: Vec<usize> = match option("--tracks") {
        Some(list) => list.split(',').map(str::parse).collect::<Result<_, _>>()?,
        None => vec![0],
    };
    let run_for: Option<f64> = option("--for").map(|v| v.parse()).transpose()?;
    let mut seeks: Vec<(f64, f64)> = Vec::new();
    for pair in option("--seek").unwrap_or_default().split(',').filter(|p| !p.is_empty()) {
        let (at, to) = pair.split_once(':').ok_or("--seek AT:TO")?;
        seeks.push((at.parse()?, to.parse()?));
    }

    let cache_dir = match option("--cache") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::env::temp_dir().join(format!("rustyamp-stream-{}", std::process::id())),
    };
    let cache = Arc::new(Store::new(&cache_dir).namespace("audio", 1, None));
    let net = Net::new(NetOptions {
        headers: server.headers(),
        told_bits_per_second: option("--told").map(|v| v.parse()).transpose()?,
        ..NetOptions::default()
    })?;
    net.set_ceiling(option("--ceiling").map(|v| v.parse()).transpose()?);

    let started = Instant::now();
    let events: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let mut items = Vec::new();
    for (n, &index) in wanted.iter().enumerate() {
        let t = listed.get(index).ok_or("no such track")?;
        let track = JellyfinTrack {
            id: text(&t["id"]).ok_or("a track without an id")?,
            seconds: t["seconds"].as_f64(),
            bits_per_second: t["bits_per_second"].as_u64().map(|b| b as u32),
            container: text(&t["container"]),
            revision: None,
        };
        let log = events.clone();
        let options = StreamOptions {
            listener: Some(Arc::new(move |event| {
                let at = started.elapsed().as_secs_f64();
                let said = match event {
                    StreamEvent::Playing { name, seconds, why, cached, .. } => serde_json::json!({
                        "at": at, "track": n, "playing": name, "from": seconds, "why": format!("{why:?}"), "cached": cached,
                    }),
                    StreamEvent::Waiting { seconds } => serde_json::json!({"at": at, "track": n, "waiting": seconds}),
                    StreamEvent::Kept { name, .. } => serde_json::json!({"at": at, "track": n, "kept": name}),
                };
                eprintln!("{said}");
                log.lock().unwrap().push(said);
            })),
            ..StreamOptions::default()
        };
        items.push(StreamTrack::new(&net, &cache, server.spec(&track, &LADDER), options).item(n as u64));
    }

    let (output, pull) = ManualOutput::new(RATE);
    let player = Player::new(Box::new(output.paced()), PlayerOptions::default())?;
    player.set_queue(items, 0, 0);

    let mut out = option("--out").map(std::fs::File::create).transpose()?.map(std::io::BufWriter::new);
    let block = (RATE / 100) as usize;
    let mut buf = vec![0.0f32; block * 2];
    let mut played = 0u64;
    let mut silent_blocks = 0u64;
    let mut buffering = 0u32;
    let mut ended = false;
    let mut errors = Vec::new();
    let clock = Instant::now();
    while !ended && run_for.is_none_or(|limit| played as f64 / f64::from(RATE) < limit) {
        let seconds = played as f64 / f64::from(RATE);
        if let Some(&(_, to)) = seeks.first().filter(|s| seconds >= s.0) {
            seeks.remove(0);
            player.seek((to * f64::from(RATE)) as u64);
        }
        buf.fill(0.0);
        if pull.fill(&mut buf) {
            if buf.iter().all(|s| *s == 0.0) {
                silent_blocks += 1;
            }
            if let Some(out) = out.as_mut() {
                for s in &buf {
                    out.write_all(&s.to_le_bytes())?;
                }
            }
            played += block as u64;
        }
        for event in player.events().try_iter() {
            match event {
                PlayerEvent::Buffering { waiting: true } => buffering += 1,
                PlayerEvent::QueueEnded => ended = true,
                PlayerEvent::TrackError { error, .. } => errors.push(error.message),
                _ => {}
            }
        }
        // On time, like a device.
        let due = Duration::from_secs_f64((played + block as u64) as f64 / f64::from(RATE));
        std::thread::sleep(due.saturating_sub(clock.elapsed()));
    }
    if let Some(mut out) = out {
        out.flush()?;
    }
    drop(player);
    let speed = net.meter().speed();
    let report = serde_json::json!({
        "played_seconds": played as f64 / f64::from(RATE),
        "silent_seconds": silent_blocks as f64 / 100.0,
        "buffering": buffering,
        "errors": errors,
        "events": *events.lock().unwrap(),
        "link_bits_per_second": speed.map(|s| s.bits_per_second),
        "cache": cache_dir.display().to_string(),
    });
    println!("{report}");
    if option("--cache").is_none() {
        let _ = std::fs::remove_dir_all(&cache_dir);
    }
    Ok(())
}
