//! Plans the transition between consecutive tracks and prints the result.
//!
//! Usage: rustyamp-plan [--max SECS] TRACK TRACK [TRACK...]

use std::path::PathBuf;
use std::time::Instant;

use rustyamp::decode::analyze_full;
use rustyamp::sweeter::planner::{describe, plan, Input, Settings};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut max_secs = 12.0f32;
    let mut tracks: Vec<PathBuf> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--max" => max_secs = args.next().ok_or("--max needs a value")?.parse()?,
            _ => tracks.push(a.into()),
        }
    }
    let mut edges = Vec::new();
    for t in &tracks {
        let (_, e) = analyze_full(t, 44100)?;
        eprintln!(
            "{}: head {:.1} bpm ({:.2}), tail {:.1} bpm ({:.2}), body {:.1} dB",
            t.file_name().unwrap_or_default().to_string_lossy(),
            e.head.bpm(),
            e.head.beat_confidence,
            e.tail.bpm(),
            e.tail.beat_confidence,
            e.body_db
        );
        edges.push(e);
    }
    let settings = Settings::new(max_secs, 1.0);
    for i in 1..edges.len() {
        let input =
            Input { outgoing: &edges[i - 1], incoming: &edges[i], out_gain_db: 0.0, in_gain_db: 0.0 };
        let started = Instant::now();
        let p = plan(&settings, &input);
        println!(
            "{} -> {}: move={} {}  ({:.0} ms)",
            i - 1,
            i,
            p.mv.name(),
            describe(&p),
            started.elapsed().as_secs_f32() * 1000.0
        );
    }
    Ok(())
}
