//! Decodes a file to raw interleaved stereo (32-bit float, little-endian)
//! and reports what it found, for checking the decoder against others.
//!
//!   rustyamp-decode FILE [--out RAW] [--rate HZ] [--seek FRAME] [--frames N] [--loudness]
//!
//! Without `--rate` the track is decoded at its own rate. `--seek` starts
//! at that frame; `--frames` stops after that many. `--loudness` also
//! measures what was decoded: loudness in LUFS and the largest sample.

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use rustyamp::decode::{opus_library, FileSource, TrackDecoder};
use rustyamp::leveling::LoudnessMeter;
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;

/// A file that says none of it is there yet, as one still being
/// downloaded would: the decoder then opens it the way it opens those,
/// without waiting for its far end.
struct Arriving {
    file: rustyamp::decode::FileBytes,
    /// After this many reads everything counts as arrived, as when the
    /// download finishes while the track plays.
    whole_after: u64,
    reads: u64,
}

impl rustyamp::decode::ByteSource for Arriving {
    fn len(&self) -> Option<u64> {
        self.file.len()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reads += 1;
        self.file.read_at(offset, buf)
    }

    fn ready(&self, offset: u64) -> u64 {
        if self.reads >= self.whole_after {
            return self.file.len().map_or(0, |len| len.saturating_sub(offset));
        }
        0
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut file = None;
    let (mut out, mut rate, mut seek, mut limit) = (None, None, None, u64::MAX);
    let mut measure = false;
    let mut arriving = false;
    let mut whole_after = u64::MAX;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--out" => out = Some(value()?.clone()),
            "--rate" => rate = Some(value()?.parse::<u32>()?),
            "--seek" => seek = Some(value()?.parse::<u64>()?),
            "--frames" => limit = value()?.parse::<u64>()?,
            "--loudness" => measure = true,
            "--as-arriving" => arriving = true,
            "--whole-after" => whole_after = value()?.parse()?,
            _ => file = Some(a.clone()),
        }
    }
    let file = file.ok_or("usage: rustyamp-decode FILE [--out RAW] [--rate HZ] [--seek FRAME] [--frames N]")?;
    let mut sink: Option<std::io::BufWriter<std::fs::File>> = match &out {
        Some(p) => Some(std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(p)?)),
        None => None,
    };
    let started = Instant::now();
    let mut track = if arriving {
        let bytes = rustyamp::decode::FileBytes::open(Path::new(&file))?;
        let source = Arriving { file: bytes, whole_after, reads: 0 };
        TrackDecoder::open(Box::new(source), Path::new(&file).extension().and_then(|e| e.to_str()))?
    } else {
        TrackDecoder::open_file(Path::new(&file))?
    };
    let info = track.info().clone();
    let mut frames = 0u64;
    let mut meter = measure.then(|| LoudnessMeter::new(rate.unwrap_or(info.rate)));
    let mut write = |block: &[f32], frames: &mut u64| -> std::io::Result<()> {
        let take = (block.len() / CHANNELS).min((limit - *frames) as usize);
        if let Some(meter) = meter.as_mut() {
            meter.push(&block[..take * CHANNELS]);
        }
        if let Some(w) = sink.as_mut() {
            // Safety: f32 has no padding and any byte pattern is valid to write.
            let bytes = unsafe { std::slice::from_raw_parts(block.as_ptr() as *const u8, take * CHANNELS * 4) };
            w.write_all(bytes)?;
        }
        *frames += take as u64;
        Ok(())
    };
    let (out_rate, declared) = match rate {
        None => {
            if let Some(frame) = seek {
                track.seek(frame)?;
            }
            while frames < limit {
                let Some(block) = track.next_block() else { break };
                write(block, &mut frames)?;
            }
            let trouble = track.trouble();
            if trouble.gaps > 0 {
                eprintln!("trouble: {} damaged stretches decoded as silence", trouble.gaps);
            }
            if let Some(why) = trouble.cut_short {
                eprintln!("trouble: {why} ({:?})", why.kind);
            }
            if arriving && info.frames.is_none() {
                eprintln!("length learned while playing: {:?}", track.info().frames);
            }
            (info.rate, info.frames)
        }
        Some(rate) => {
            let mut source = FileSource::new(track, rate)?;
            let declared = source.frames();
            if let Some(frame) = seek {
                if !source.seek(frame) {
                    return Err("cannot seek".into());
                }
            }
            let mut buf = vec![0.0f32; 16384 * CHANNELS];
            while frames < limit {
                let got = source.read(&mut buf);
                write(&buf[..got * CHANNELS], &mut frames)?;
                if got < buf.len() / CHANNELS {
                    break;
                }
            }
            (rate, declared)
        }
    };
    let seconds = started.elapsed().as_secs_f64();
    let (loudness, peak) = meter.as_ref().map_or((None, None), LoudnessMeter::finish);
    let text = |v: &Option<String>| serde_json::json!(v);
    println!(
        "{}",
        serde_json::json!({
            "codec": info.codec,
            "source_rate": info.rate,
            "rate": out_rate,
            "channels": info.channels,
            "declared_frames": declared,
            "frames": frames,
            "seconds": seconds,
            "header_gain_db": info.header_gain_db,
            "loudness_lufs": loudness,
            "peak": peak,
            "opus_library": opus_library(),
            "tags": {
                "title": text(&info.tags.title),
                "artist": text(&info.tags.artist),
                "album": text(&info.tags.album),
                "album_artist": text(&info.tags.album_artist),
                "track": info.tags.track,
                "disc": info.tags.disc,
                "track_gain_db": info.tags.track_gain_db,
                "album_gain_db": info.tags.album_gain_db,
                "track_peak": info.tags.track_peak,
                "album_peak": info.tags.album_peak,
            },
        })
    );
    Ok(())
}
