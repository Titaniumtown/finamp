//! Plays a list of tracks with transitions.
//!
//! Usage: rustyamp-play [--fade off|crossfade|sweet|sweeter] [--max SECS]
//!                [--crossfade SECS] [--cache DIR | --no-cache] [--tail SECS] [--start SECS]
//!                [--output device|null] [--no-analysis] [--for SECS] [--report SECS]
//!                [--leveling off|track|album] [--target LUFS]
//!                TRACK [TRACK...]
//!
//! `--max` is the longest Sweet or Sweeter fade. `--tail` skips each track
//! to that many seconds before its transition, and stops that many seconds
//! into the last track, to audition transitions. Analyses are kept in the
//! cache directory (default: the user cache directory).
//!
//! `--leveling` turns volume leveling on: by the files' ReplayGain or R128
//! tags where they have them, by the engine's own measurement otherwise.
//! `--target` is the loudness to aim for (default -18 LUFS).
//!
//! `--output null` plays to nowhere at the pace of a real device, at
//! 48000 Hz or at the rate given as `null:HZ`.
//! `--report SECS` prints, every that many seconds and at the end, what
//! playback cost as a line of JSON: processor seconds per hour of playback
//! and wakeups per second, per thread. `--for SECS` stops after that long.
//! `--no-analysis` skips analysis, so tracks join without fades. `--paused`
//! pauses after two seconds and stays paused.

use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::output::{NullOutput, Output};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::sweeter::planner::describe;

#[path = "shared/meter.rs"]
mod meter;
#[path = "shared/mod.rs"]
mod shared;

fn report(label: &str, usage: &meter::Usage, player: &Player, since: &mut rustyamp::player::PlayerStats) {
    // The engine's own threads; the stand-in device and this tool's main
    // thread are listed but not counted.
    let ours = |name: &str| matches!(name, "rustyamp-engine" | "rustyamp-decode" | "rustyamp-device");
    let (cpu, wakeups) = usage.total(ours);
    let now = player.stats();
    let threads: Vec<String> = usage
        .threads
        .iter()
        .map(|(name, (cpu, wakes))| format!("\"{name}\":{{\"cpu_s_per_hour\":{cpu:.3},\"wakeups_per_s\":{wakes:.2}}}"))
        .collect();
    println!(
        "{{\"report\":\"{label}\",\"seconds\":{:.1},\"cpu_s_per_hour\":{cpu:.3},\"wakeups_per_s\":{wakeups:.2},\
         \"engine_wakes_per_s\":{:.2},\"decode_bursts_per_s\":{:.3},\"blocks\":{},\"plain_blocks\":{},\
         \"underrun_frames\":{},\"threads\":{{{}}}}}",
        usage.seconds,
        (now.engine_wakes - since.engine_wakes) as f64 / usage.seconds,
        (now.decode_bursts - since.decode_bursts) as f64 / usage.seconds,
        now.blocks - since.blocks,
        now.plain_blocks - since.plain_blocks,
        now.output.underrun_frames - since.output.underrun_frames,
        threads.join(",")
    );
    *since = now;
}

fn main() -> Result<(), shared::Error> {
    let options = shared::options(&["--output", "--for", "--report"])?;
    let extra = |name: &str| options.extra.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let run_for: Option<f64> = extra("--for").map(str::parse).transpose()?;
    let report_every: Option<f64> = extra("--report").map(str::parse).transpose()?;

    let output: Box<dyn Output> = match extra("--output").unwrap_or("device") {
        null if null == "null" || null.starts_with("null:") => {
            let rate = null.strip_prefix("null:").map_or(Ok(48_000), str::parse)?;
            Box::new(NullOutput::new(rate, 1024))
        }
        "device" => {
            #[cfg(feature = "device")]
            {
                let device = rustyamp::device::DeviceOutput::open_default()?;
                let f = device.format();
                eprintln!("output: {} Hz, {} channels, {}", f.rate, f.channels, f.sample);
                Box::new(device)
            }
            #[cfg(not(feature = "device"))]
            return Err("built without audio device support; use --output null".into());
        }
        other => return Err(format!("unknown output {other}").into()),
    };
    let rate = output.rate();

    let mut items: Vec<QueueItem> =
        options.tracks.iter().enumerate().map(|(i, path)| QueueItem::file(i as u64, path.clone())).collect();
    if !options.no_analysis {
        for (item, analysis) in items.iter_mut().zip(shared::analyse(&options, rate)?) {
            item.analysis = Some(Arc::new(analysis));
        }
    }
    // Tags give album, disc and track for the album rule, and gains for
    // leveling.
    for (item, path) in items.iter_mut().zip(&options.tracks) {
        if let Ok(track) = rustyamp::decode::TrackDecoder::open_file(path) {
            let tags = &track.info().tags;
            item.tag = tags.track_tag();
            item.level = rustyamp::leveling::LevelFacts::from_tags(tags);
        }
    }
    let last = items.len() - 1;
    let name = |index: usize| options.tracks[index].file_name().unwrap_or_default().to_string_lossy().into_owned();

    let player_options = PlayerOptions { fades: options.settings, leveling: options.leveling, ..Default::default() };
    let player = Player::new(output, player_options)?;
    let mut meter = meter::Meter::start();
    let mut since = player.stats();
    let started = Instant::now();
    let mut next_report = report_every.map(|every| started + Duration::from_secs_f64(every));
    let mut stop_at = run_for.map(|secs| started + Duration::from_secs_f64(secs));
    player.set_queue(items, 0, (f64::from(options.start) * f64::from(rate)) as u64);
    if options.paused {
        // Play a moment, then sit paused: what an idle player costs.
        std::thread::sleep(Duration::from_secs(2));
        player.pause();
        std::thread::sleep(Duration::from_secs(1));
        meter.reset();
        since = player.stats();
    }

    loop {
        match player.events().recv_timeout(Duration::from_secs(1)) {
            Ok(PlayerEvent::NowPlaying { index, .. }) => {
                eprintln!("now playing {}", name(index));
                if let (Some(tail), true) = (options.tail, index == last && last > 0) {
                    stop_at = Some(Instant::now() + Duration::from_secs_f32(tail));
                }
            }
            Ok(PlayerEvent::JoinPlanned { plan, .. }) => {
                eprintln!("next: {} | {}", plan.mv.name(), describe(&plan));
                if let Some(tail) = options.tail {
                    player.audition(tail);
                }
            }
            Ok(PlayerEvent::TrackError { index, message, .. }) => eprintln!("{}: {message}", name(index)),
            Ok(PlayerEvent::Buffering { waiting }) => eprintln!("{}", if waiting { "waiting for data" } else { "playing again" }),
            Ok(PlayerEvent::RateChanged { rate }) => eprintln!("output now at {rate} Hz"),
            Ok(PlayerEvent::OutputLost { message }) => eprintln!("output lost: {message}"),
            Ok(PlayerEvent::QueueEnded) => break,
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        meter.sample();
        let now = Instant::now();
        if let (Some(at), Some(every)) = (next_report, report_every) {
            if now >= at {
                report("window", &meter.usage(), &player, &mut since);
                meter.reset();
                next_report = Some(at + Duration::from_secs_f64(every));
            }
        }
        if stop_at.is_some_and(|at| now >= at) {
            break;
        }
    }
    if report_every.is_some() {
        report("last", &meter.usage(), &player, &mut since);
    }
    // Let what is buffered play out.
    if stop_at.is_none() {
        std::thread::sleep(Duration::from_millis(1200));
    }
    Ok(())
}
