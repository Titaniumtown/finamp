//! Feeds the decoder damaged files and checks that it never panics, hangs
//! or runs away.
//!
//! Usage: rustyamp-fuzz [--runs N] [--seed S] [--save DIR] [--replay] FILE [FILE...]
//!
//! Each run takes one of the given files, damages it at random (flipped
//! bits, overwritten length fields, cut, removed, repeated and inserted
//! stretches), then opens it, decodes it to the end, seeks around in it,
//! and reads it once more through the rate converter. A panic, a run that
//! takes far longer than the file is worth, or one that gives far more
//! audio than the file holds counts as a failure; the damaged file is
//! saved to `--save DIR` so it can be looked at with `--replay`, which
//! runs the given files as they are. The run number is printed before each
//! run when `RUSTYAMP_FUZZ_TRACE` is set, to find a run that hangs or
//! takes the whole process down.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }

    /// A place in a file, half the time near the start, where headers are.
    fn place(&mut self, len: usize) -> usize {
        if self.next() & 1 == 0 {
            self.below(len.min(1024))
        } else {
            self.below(len)
        }
    }
}

fn damage(bytes: &mut Vec<u8>, rng: &mut Rng) {
    for _ in 0..1 + rng.below(4) {
        if bytes.is_empty() {
            return;
        }
        let at = rng.place(bytes.len());
        match rng.below(9) {
            0 | 1 => {
                for _ in 0..1 + rng.below(8) {
                    let at = rng.place(bytes.len());
                    bytes[at] ^= 1 << rng.below(8);
                }
            }
            2 => bytes[at] = [0x00, 0xFF, 0x7F, 0x80][rng.below(4)],
            3 => {
                // A length or count field with a value made to cause trouble.
                let value = [0u32, 1, 0xFFFF_FFFF, 0x7FFF_FFFF, 0x8000_0000, 0xFFFF, 0x0100_0000][rng.below(7)];
                let field = if rng.next() & 1 == 0 { value.to_be_bytes() } else { value.to_le_bytes() };
                for (i, b) in field.iter().enumerate() {
                    if at + i < bytes.len() {
                        bytes[at + i] = *b;
                    }
                }
            }
            4 => bytes.truncate(at),
            5 => {
                let n = rng.below(4096).min(bytes.len() - at);
                bytes.drain(at..at + n);
            }
            6 => {
                let n = rng.below(4096).min(bytes.len() - at);
                let piece = bytes[at..at + n].to_vec();
                let to = rng.place(bytes.len());
                bytes.splice(to..to, piece);
            }
            7 => {
                let junk: Vec<u8> = (0..rng.below(512)).map(|_| rng.next() as u8).collect();
                bytes.splice(at..at, junk);
            }
            _ => {
                let n = rng.below(2048).min(bytes.len() - at);
                bytes[at..at + n].fill(0);
            }
        }
    }
}

/// Opens, decodes, seeks and converts. Returns the frames decoded on the
/// first pass, or why it stopped.
fn exercise(bytes: &Arc<[u8]>, extension: &str, cap_frames: u64, rng: &mut Rng) -> Result<u64, String> {
    let open = || TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some(extension));
    let Ok(mut track) = open() else { return Ok(0) };
    let mut frames = 0u64;
    while let Some(block) = track.next_block() {
        if block.iter().any(|s| !s.is_finite()) {
            // Not a failure by itself, but nothing downstream wants it.
            return Err("audio that is not a number".into());
        }
        frames += (block.len() / CHANNELS) as u64;
        if frames > cap_frames {
            return Err(format!("more than {cap_frames} frames"));
        }
    }
    let total = track.info().frames.unwrap_or(frames).max(1);
    for target in [rng.next() % total, total - 1, total, total + 12345, u64::MAX / 2, 0, rng.next() % total] {
        if track.seek(target).is_err() {
            continue;
        }
        let mut read = 0u64;
        for _ in 0..3 {
            match track.next_block() {
                Some(block) => read += (block.len() / CHANNELS) as u64,
                None => break,
            }
        }
        if read > cap_frames {
            return Err("a block bigger than the whole file".into());
        }
    }
    // Once more through the rate converter, with a seek in the middle.
    if let Ok(track) = open() {
        let rate = track.info().rate;
        let out_rate = if rate == 48_000 { 44_100 } else { 48_000 };
        if let Ok(mut source) = FileSource::new(track, out_rate) {
            let mut buf = vec![0.0f32; 4096 * CHANNELS];
            let mut got = 0u64;
            let mut seeked = false;
            loop {
                let n = source.read(&mut buf);
                got += n as u64;
                if n == 0 {
                    break;
                }
                if got > cap_frames * 2 {
                    return Err("more than twice the frames through the rate converter".into());
                }
                if !seeked && got > 8192 {
                    seeked = true;
                    source.seek(rng.next() % (got * 2));
                }
            }
        }
    }
    Ok(frames)
}

fn main() {
    let mut runs = 1000u64;
    let mut seed = 1u64;
    let mut save: Option<PathBuf> = None;
    let mut replay = false;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--runs" => runs = args.next().and_then(|v| v.parse().ok()).expect("--runs N"),
            "--seed" => seed = args.next().and_then(|v| v.parse().ok()).expect("--seed S"),
            "--save" => save = args.next().map(PathBuf::from),
            "--replay" => replay = true,
            _ => files.push(a.into()),
        }
    }
    if files.is_empty() {
        eprintln!("need at least one file");
        std::process::exit(2);
    }
    let trace = std::env::var_os("RUSTYAMP_FUZZ_TRACE").is_some();
    // Panics are counted here; their messages would only fill the screen.
    std::panic::set_hook(Box::new(|_| {}));

    let seeds: Vec<(String, Vec<u8>, u64, Duration)> = files
        .iter()
        .map(|path| {
            let bytes = std::fs::read(path).expect("readable file");
            let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
            // What the undamaged file is worth, to judge the damaged ones by.
            let started = Instant::now();
            let whole: Arc<[u8]> = bytes.clone().into();
            let frames = catch_unwind(AssertUnwindSafe(|| exercise(&whole, &extension, u64::MAX / 4, &mut Rng(7))))
                .ok()
                .and_then(Result::ok)
                .unwrap_or(0);
            (extension, bytes, frames, started.elapsed())
        })
        .collect();

    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let (mut panics, mut slow, mut runaway, mut opened) = (0u64, 0u64, 0u64, 0u64);
    let mut kinds: std::collections::BTreeMap<String, u64> = Default::default();
    let total_runs = if replay { seeds.len() as u64 } else { runs };
    for run in 0..total_runs {
        let (extension, original, frames, took) = &seeds[if replay { run as usize } else { rng.below(seeds.len()) }];
        let mut bytes = original.clone();
        if !replay {
            damage(&mut bytes, &mut rng);
        }
        if trace {
            eprintln!("run {run} ({extension}, {} bytes)", bytes.len());
        }
        let shared: Arc<[u8]> = bytes.into();
        // Ten seconds of audio more than the file had, and four times over.
        let cap = frames * 4 + 480_000;
        let started = Instant::now();
        let mut inner = Rng(rng.next() | 1);
        let result = catch_unwind(AssertUnwindSafe(|| exercise(&shared, extension, cap, &mut inner)));
        let elapsed = started.elapsed();
        let failure = match result {
            Err(panic) => {
                panics += 1;
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                Some(format!("panic: {}", message.chars().take(90).collect::<String>()))
            }
            Ok(Err(why)) => {
                runaway += 1;
                Some(why)
            }
            Ok(Ok(n)) => {
                opened += u64::from(n > 0);
                (elapsed > *took * 20 + Duration::from_secs(2)).then(|| {
                    slow += 1;
                    format!("slow: {:.1} s", elapsed.as_secs_f64())
                })
            }
        };
        if let Some(why) = failure {
            let n = kinds.entry(format!("{extension}: {why}")).or_default();
            *n += 1;
            if let (Some(dir), true) = (&save, *n <= 3) {
                let _ = std::fs::create_dir_all(dir);
                let _ = std::fs::write(dir.join(format!("{seed}-{run}.{extension}")), &shared[..]);
            }
        }
    }
    println!(
        "{{\"runs\":{total_runs},\"gave_audio\":{opened},\"panics\":{panics},\"slow\":{slow},\"runaway\":{runaway}}}"
    );
    for (kind, n) in &kinds {
        println!("{n:>6}  {kind}");
    }
    if panics + slow + runaway > 0 {
        std::process::exit(1);
    }
}
