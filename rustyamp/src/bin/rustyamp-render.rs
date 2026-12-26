//! Renders a list of tracks with transitions to a WAV file, for checking the
//! engine without an audio device. Same engine path as `rustyamp-play`.
//!
//! Usage: rustyamp-render [--fade off|crossfade|sweet|sweeter] [--max SECS]
//!                  [--crossfade SECS] [--cache DIR | --no-cache]
//!                  [--lead SECS] [--rate HZ] -o OUT.wav TRACK TRACK [TRACK...]
//!
//! `--lead` keeps only that many seconds before each transition and after
//! the last one. `--rate` is the output sample rate (default 48000).

use std::io::{Seek, SeekFrom, Write};

use rustyamp::CHANNELS;

#[path = "shared/mod.rs"]
mod shared;

fn main() -> Result<(), shared::Error> {
    let options = shared::options(&["-o", "--rate"])?;
    let find = |name: &str| options.extra.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.clone());
    let out = find("-o").ok_or("missing -o OUT.wav")?;
    let rate: u32 = find("--rate").map_or(Ok(48000), |v| v.parse())?;
    if options.tracks.len() < 2 {
        return Err("need at least two tracks".into());
    }

    let analysed = shared::analyse(&options, rate)?;
    let mut file = std::io::BufWriter::new(std::fs::File::create(&out)?);
    // The two lengths are filled in once the amount of audio is known.
    file.write_all(b"RIFF\0\0\0\0WAVEfmt ")?;
    file.write_all(&16u32.to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;
    file.write_all(&(CHANNELS as u16).to_le_bytes())?;
    file.write_all(&rate.to_le_bytes())?;
    file.write_all(&(rate * CHANNELS as u32 * 2).to_le_bytes())?;
    file.write_all(&((CHANNELS * 2) as u16).to_le_bytes())?;
    file.write_all(&16u16.to_le_bytes())?;
    file.write_all(b"data\0\0\0\0")?;
    let mut samples: u64 = 0;
    shared::run(&options, &analysed, rate, |block| {
        for s in block {
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            file.write_all(&v.to_le_bytes())?;
        }
        samples += block.len() as u64;
        Ok(())
    })?;
    let data_len = u32::try_from(samples * 2).map_err(|_| "more audio than a WAV file holds")?;
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&(36 + data_len).to_le_bytes())?;
    file.seek(SeekFrom::Start(40))?;
    file.write_all(&data_len.to_le_bytes())?;
    file.flush()?;
    eprintln!("wrote {out}: {:.1} s", samples as f64 / (CHANNELS as f64 * rate as f64));
    Ok(())
}
