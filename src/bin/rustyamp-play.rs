//! Plays a list of tracks through the default audio device with transitions.
//!
//! Usage: rustyamp-play [--fade off|crossfade|sweet|sweeter] [--max SECS]
//!                [--crossfade SECS] [--cache DIR | --no-cache] [--tail SECS] [--start SECS]
//!                TRACK TRACK [TRACK...]
//!
//! `--max` is the longest Sweet or Sweeter fade. `--tail` starts each track
//! that many seconds before its transition, and stops that many seconds
//! into the last track, to audition transitions. Analyses are kept in the
//! cache directory (default: the user cache directory).

use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use rustyamp::CHANNELS;

#[path = "shared/mod.rs"]
mod shared;

fn main() -> Result<(), shared::Error> {
    let options = shared::options(&[])?;

    let device = cpal::default_host().default_output_device().ok_or("no audio output device")?;
    let supported = device.default_output_config()?;
    if supported.sample_format() != SampleFormat::F32 {
        return Err(format!("output format {:?} not supported yet", supported.sample_format()).into());
    }
    let rate = supported.sample_rate();
    let out_channels = supported.channels() as usize;
    let config: StreamConfig = supported.config();
    eprintln!("output: {rate} Hz, {out_channels} channels");

    // About half a second of audio between the mixer and the device.
    let (mut tx, mut rx) = rtrb::RingBuffer::<f32>::new(rate as usize * CHANNELS / 2);
    let stream = device.build_output_stream(
        config,
        move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
            for frame in out.chunks_mut(out_channels) {
                let l = rx.pop().unwrap_or(0.0);
                let r = rx.pop().unwrap_or(0.0);
                for (i, s) in frame.iter_mut().enumerate() {
                    *s = match i {
                        0 => l,
                        1 => r,
                        _ => 0.0,
                    };
                }
                if out_channels == 1 {
                    frame[0] = 0.5 * (l + r);
                }
            }
        },
        |e| eprintln!("audio error: {e}"),
        None,
    )?;
    stream.play()?;

    let analysed = shared::analyse(&options, rate)?;
    shared::run(&options, &analysed, rate, |block| {
        let mut rest = block;
        while !rest.is_empty() {
            let n = tx.slots().min(rest.len());
            if n == 0 {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            for s in &rest[..n] {
                let _ = tx.push(*s);
            }
            rest = &rest[n..];
        }
        Ok(())
    })?;
    std::thread::sleep(Duration::from_millis(700));
    Ok(())
}
