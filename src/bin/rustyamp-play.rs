//! Plays a list of tracks with transitions.
//!
//! Usage: rustyamp-play [--fade off|crossfade|sweet|sweeter] [--max SECS]
//!                [--crossfade SECS] [--cache DIR | --no-cache] [--tail SECS] [--start SECS]
//!                [--output device|null] [--no-analysis] [--for SECS] [--report SECS]
//!                [--leveling off|track|album] [--target LUFS]
//!                [--analysis first|background]
//!                TRACK [TRACK...]
//!
//! `--max` is the longest Sweet or Sweeter fade. `--tail` skips each track
//! to that many seconds before its transition, and stops that many seconds
//! into the last track, to audition transitions. Analyses are kept in the
//! cache directory (default: the user cache directory).
//!
//! `--analysis background` starts playing at once and analyses the tracks
//! meanwhile on a background thread, the first two ahead of the rest;
//! each join is planned as soon as both its tracks are known. The default,
//! `first`, analyses everything before playing. `--tail` needs `first`.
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
//!
//! `--slow-download KB` plays each file as if it were being downloaded at
//! that many kilobytes a second while it plays: the bytes are handed to
//! the engine at that speed, in the order the engine needs them, with
//! each new request costing `--request-ms` (default 80). At the end it
//! says how many requests each track took.

use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analyzer::{AnalysisJob, Analyzer, AnalyzerEvent, Urgency};
use rustyamp::cache::analysis_namespace;
use rustyamp::store::Store;

use rustyamp::output::{NullOutput, Output};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::sweeter::planner::describe;

#[path = "shared/heap.rs"]
mod heap;
#[path = "shared/meter.rs"]
mod meter;

#[global_allocator]
static HEAP: heap::Counting = heap::Counting;
#[path = "shared/mod.rs"]
mod shared;
#[path = "shared/slow.rs"]
mod slow;

/// The count of allocations at the last report.
static ALLOCATIONS_BEFORE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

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
         \"underrun_frames\":{},\"heap_mb\":{:.2},\"heap_peak_mb\":{:.2},\"allocations_per_s\":{:.1},\
         \"threads\":{{{}}}}}",
        usage.seconds,
        (now.engine_wakes - since.engine_wakes) as f64 / usage.seconds,
        (now.decode_bursts - since.decode_bursts) as f64 / usage.seconds,
        now.blocks - since.blocks,
        now.plain_blocks - since.plain_blocks,
        now.output.underrun_frames - since.output.underrun_frames,
        heap::live() as f64 / 1e6,
        heap::peak() as f64 / 1e6,
        (heap::allocations() - ALLOCATIONS_BEFORE.swap(heap::allocations(), std::sync::atomic::Ordering::Relaxed)) as f64
            / usage.seconds,
        threads.join(",")
    );
    heap::reset_peak();
    *since = now;
}

fn main() -> Result<(), shared::Error> {
    // RUSTYAMP_HEAP_TRACE=BYTES prints where every request for that much
    // memory or more comes from.
    if let Some(bytes) = std::env::var("RUSTYAMP_HEAP_TRACE").ok().and_then(|v| v.parse().ok()) {
        heap::trace_from(bytes);
    }
    let options = shared::options(&["--output", "--for", "--report", "--analysis", "--slow-download", "--request-ms"])?;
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

    let slow_kb: Option<u64> = extra("--slow-download").map(str::parse).transpose()?;
    let request_ms: u64 = extra("--request-ms").map(str::parse).transpose()?.unwrap_or(80);
    let mut downloads = Vec::new();
    let mut scratch_cache = None;
    let mut items: Vec<QueueItem> = match slow_kb {
        None => options.tracks.iter().enumerate().map(|(i, path)| QueueItem::file(i as u64, path.clone())).collect(),
        Some(kb) => {
            use rustyamp::decode::ByteSource;
            let dir = std::env::temp_dir().join(format!("rustyamp-play-download-{}", std::process::id()));
            let audio = Arc::new(Store::new(&dir).namespace("audio", 1, None));
            scratch_cache = Some(dir);
            let speed = slow::Speed { per_request: Duration::from_millis(request_ms), ..slow::Speed::of(kb * 1000) };
            let mut items = Vec::new();
            for (i, path) in options.tracks.iter().enumerate() {
                let data: Arc<[u8]> = std::fs::read(path)?.into();
                let (filler, bytes) = rustyamp::growing::grow(&audio, &path.to_string_lossy(), Some(data.len() as u64))?;
                let progress = Arc::new(slow::Progress::default());
                downloads.push((i, data.len(), progress.clone(), slow::download_watched(data, filler, speed, progress)));
                let open: rustyamp::player::BytesOpener = Arc::new(move || Ok(Box::new(bytes.reader()) as Box<dyn ByteSource>));
                items.push(QueueItem::bytes(i as u64, open, path.extension().and_then(|e| e.to_str())));
            }
            items
        }
    };
    let background = match extra("--analysis").unwrap_or("first") {
        "first" => false,
        "background" if options.tail.is_none() => true,
        "background" => return Err("--tail needs --analysis first".into()),
        other => return Err(format!("unknown analysis order {other}").into()),
    };
    if !options.no_analysis && !background {
        for (item, analysis) in items.iter_mut().zip(shared::analyse(&options, rate)?) {
            item.analysis = Some(Arc::new(analysis));
        }
    }
    let analyzer = (background && !options.no_analysis).then(|| {
        let cache = options.cache_dir.clone().map(|d| Arc::new(analysis_namespace(&Store::new(d), None)));
        let analyzer = Analyzer::new(rate, cache);
        for (i, (item, path)) in items.iter().zip(&options.tracks).enumerate() {
            let job = AnalysisJob { id: item.id, open: item.open.clone(), key: shared::cache_key(path), ends: None };
            analyzer.submit(job, if i < 2 { Urgency::Soon } else { Urgency::Background });
        }
        analyzer
    });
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
        // Results of the background analysis go to the player as they come.
        let mut waiting = 0;
        if let Some(analyzer) = analyzer.as_ref() {
            for event in analyzer.events().try_iter() {
                match event {
                    AnalyzerEvent::Done { id, analysis, from_cache } => {
                        eprintln!("analysed {}{}", name(id as usize), if from_cache { " (from the cache)" } else { "" });
                        player.set_analysis(id, analysis);
                    }
                    AnalyzerEvent::Failed { id, error } => eprintln!("{}: {error}", name(id as usize)),
                }
            }
            waiting = analyzer.stats().waiting;
        }
        // Look again soon while results are still to come.
        let patience = Duration::from_millis(if waiting > 0 { 50 } else { 1000 });
        match player.events().recv_timeout(patience) {
            Ok(PlayerEvent::Started { index, .. }) if slow_kb.is_some() => {
                eprintln!("first audio of {} after {:.2} s", name(index), started.elapsed().as_secs_f32());
            }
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
            Ok(PlayerEvent::TrackError { index, error, .. }) => eprintln!("{}: {error} ({:?})", name(index), error.kind),
            Ok(PlayerEvent::TrackDamaged { index, gaps, .. }) => {
                eprintln!("{}: {gaps} damaged stretches were played as silence", name(index));
            }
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
    drop(player);
    for (i, len, progress, download) in downloads {
        use std::sync::atomic::Ordering::Relaxed;
        eprintln!(
            "{}: {} of {} kB in {} requests{}",
            name(i),
            progress.bytes.load(Relaxed) / 1000,
            len / 1000,
            progress.requests.load(Relaxed),
            if download.is_finished() { ", done" } else { ", still downloading" }
        );
    }
    if let Some(dir) = scratch_cache {
        let _ = std::fs::remove_dir_all(dir);
    }
    Ok(())
}
