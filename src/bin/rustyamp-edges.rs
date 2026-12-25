//! Prints the edge analysis of audio files: tempo, key, loudness, structure.
//!
//! Usage: rustyamp-edges TRACK [TRACK...]

use std::path::PathBuf;
use std::time::Instant;

use rustyamp::decode::analyze_full;
use rustyamp::sweeter::EdgeProfile;

const NOTES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];

fn key_name(p: &EdgeProfile) -> String {
    if p.key < 0 {
        return "?".into();
    }
    format!("{}{}", NOTES[p.key as usize % 12], if p.key_minor { "m" } else { "" })
}

fn vocal_share(p: &EdgeProfile) -> f32 {
    if p.vocal.is_empty() {
        return 0.0;
    }
    p.vocal.iter().filter(|v| **v >= 0.5).count() as f32 / p.vocal.len() as f32
}

fn main() {
    for arg in std::env::args().skip(1) {
        let path = PathBuf::from(&arg);
        let started = Instant::now();
        match analyze_full(&path, 44100) {
            Ok((_, e)) => {
                println!("{}", path.file_name().unwrap_or_default().to_string_lossy());
                println!(
                    "  {:.1}s  body {:.1} dB  bass {:.1} dB  analysed in {:.2}s",
                    e.duration,
                    e.body_db,
                    e.bass_body_db,
                    started.elapsed().as_secs_f32()
                );
                for (name, p) in [("head", &e.head), ("tail", &e.tail)] {
                    println!(
                        "  {name}: {:.1} bpm (confidence {:.2}, {} beats)  key {} ({:.2})  vocals {:.0}%",
                        p.bpm(),
                        p.beat_confidence,
                        p.beats.len(),
                        key_name(p),
                        p.key_confidence,
                        vocal_share(p) * 100.0
                    );
                }
                println!(
                    "  structure: {} bars, {} phrases, {} sections",
                    e.bars.len(),
                    e.phrases.len(),
                    e.sections.len()
                );
            }
            Err(err) => eprintln!("{}: {err}", path.display()),
        }
    }
}
