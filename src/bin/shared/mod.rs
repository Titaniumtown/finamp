//! What the player and the renderer have in common: options, analysis and
//! running a queue of tracks through the queue mixer.

#![allow(dead_code)]

use std::path::PathBuf;

use rustyamp::ahead::{AheadOptions, DecodeAhead};
use rustyamp::cache::{analysis_namespace, analyze_cached, TrackAnalysis};
use rustyamp::decode::{analyze_full, FileSource};
use rustyamp::source::PcmSource;
use rustyamp::dsp::Limiter;
use rustyamp::fades::{plan_join, FadeMode, FadeSettings, JoinTrack};
use rustyamp::store::Store;
use rustyamp::sweeter::planner::describe;
use rustyamp::sweeter::policy::TrackTag;
use rustyamp::sweeter::queue::{QueueEvent, QueueMixer};
use rustyamp::CHANNELS;

pub type Error = Box<dyn std::error::Error>;

pub struct Options {
    pub settings: FadeSettings,
    /// Keep only this many seconds before each transition and after the
    /// last one.
    pub tail: Option<f32>,
    /// Where in the first track to start, in seconds.
    pub start: f32,
    pub cache_dir: Option<PathBuf>,
    /// Play without analysing: tracks join end to end.
    pub no_analysis: bool,
    pub paused: bool,
    pub leveling: rustyamp::leveling::Leveling,
    pub tracks: Vec<PathBuf>,
    /// Options the tool handles itself, as `(name, value)`.
    pub extra: Vec<(String, String)>,
}

fn default_cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .map(|d| d.join("rustyamp"))
}

/// Reads the command line. `own` lists options with a value that the
/// calling tool handles itself.
pub fn options(own: &[&str]) -> Result<Options, Error> {
    let mut o = Options {
        settings: FadeSettings { mode: FadeMode::Sweeter, max_fade_secs: 12.0, ..Default::default() },
        tail: None,
        start: 0.0,
        cache_dir: default_cache_dir(),
        no_analysis: false,
        paused: false,
        leveling: Default::default(),
        tracks: Vec::new(),
        extra: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--fade" | "--style" => {
                o.settings.mode = match value("--fade")?.as_str() {
                    "off" | "gapless" => FadeMode::Off,
                    "crossfade" => FadeMode::Crossfade,
                    "sweet" | "smart" => FadeMode::Sweet,
                    "sweeter" => FadeMode::Sweeter,
                    other => return Err(format!("unknown fade mode {other}").into()),
                }
            }
            "--max" => o.settings.max_fade_secs = value("--max")?.parse()?,
            "--crossfade" => o.settings.crossfade_secs = value("--crossfade")?.parse()?,
            "--tail" | "--lead" => o.tail = Some(value("--tail")?.parse()?),
            "--start" => o.start = value("--start")?.parse()?,
            "--cache" => o.cache_dir = Some(value("--cache")?.into()),
            "--no-cache" => o.cache_dir = None,
            "--no-analysis" => o.no_analysis = true,
            "--paused" => o.paused = true,
            "--leveling" => {
                o.leveling.mode = match value("--leveling")?.as_str() {
                    "off" => rustyamp::leveling::LevelMode::Off,
                    "track" => rustyamp::leveling::LevelMode::Track,
                    "album" => rustyamp::leveling::LevelMode::Album,
                    other => return Err(format!("unknown leveling mode {other}").into()),
                }
            }
            "--target" => o.leveling.target_lufs = value("--target")?.parse()?,
            name if own.contains(&name) => {
                let v = value(name)?;
                o.extra.push((name.to_string(), v));
            }
            _ => o.tracks.push(a.into()),
        }
    }
    if o.tracks.is_empty() {
        return Err("need at least one track".into());
    }
    Ok(o)
}

/// What a file's analysis is stored under. It changes when the file does.
pub fn cache_key(path: &std::path::Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let stamp = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok());
    let full = std::fs::canonicalize(path).ok()?;
    Some(format!("file:{}:{}:{}", full.display(), meta.len(), stamp.map_or(0, |d| d.as_nanos())))
}

/// Analyses every track, through the cache when there is one.
pub fn analyse(o: &Options, rate: u32) -> Result<Vec<TrackAnalysis>, Error> {
    let cache = o.cache_dir.clone().map(|d| analysis_namespace(&Store::new(d), None));
    let mut analysed = Vec::new();
    for t in &o.tracks {
        let name = t.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let started = std::time::Instant::now();
        let a = match &cache {
            Some(ns) => {
                let key = cache_key(t).ok_or_else(|| format!("{}: cannot be read", t.display()))?;
                analyze_cached(ns, &key, t, rate)?
            }
            None => {
                let (profile, edges) = analyze_full(t, rate)?;
                TrackAnalysis { profile, edges }
            }
        };
        eprintln!("analysis of {name}: {:.0} ms", started.elapsed().as_secs_f64() * 1000.0);
        analysed.push(a);
    }
    Ok(analysed)
}

/// Plays the queue through the queue mixer and a limiter, handing every
/// block of interleaved stereo to `sink`. With `tail` set, each track is
/// skipped to that long before its transition and the last one stops that
/// long after it came in.
pub fn run(
    o: &Options,
    analysed: &[TrackAnalysis],
    rate: u32,
    mut sink: impl FnMut(&[f32]) -> Result<(), Error>,
) -> Result<(), Error> {
    let tracks = &o.tracks;
    let tag = TrackTag::default();
    let plan_for = |i: usize| {
        let p = plan_join(
            &o.settings,
            false,
            &JoinTrack { analysis: &analysed[i - 1], tag: &tag, gain_db: 0.0 },
            &JoinTrack { analysis: &analysed[i], tag: &tag, gain_db: 0.0 },
        );
        eprintln!("next: {} | {}", p.mv.name(), describe(&p));
        p
    };
    // Each track is opened and decoded ahead on a thread of its own, so a
    // track lined up next is ready long before its transition.
    let open = |i: usize| -> Result<Box<DecodeAhead>, Error> {
        let path = tracks[i].clone();
        Ok(Box::new(DecodeAhead::start(rate, AheadOptions::default(), move || {
            let source = FileSource::open(&path, rate).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(Box::new(source) as Box<dyn PcmSource>)
        })))
    };
    let tail_frames = o.tail.map(|t| (t.max(0.0) * rate as f32) as u64);

    let mut mixer = QueueMixer::new(rate);
    let mut limiter = Limiter::new(rate);
    mixer.play_now(0, open(0)?, analysed[0].profile.frames_total);
    if o.start > 0.0 {
        mixer.seek_current((o.start as f64 * rate as f64) as u64);
    }
    let mut next = 1usize;
    let queue_next = |mixer: &mut QueueMixer, next: usize| -> Result<(), Error> {
        if next < tracks.len() {
            let p = plan_for(next);
            mixer.set_next(next as u64, open(next)?, analysed[next].profile.frames_total, p);
            // When auditioning, jump to shortly before the transition.
            if let (Some(lead), Some(start)) = (tail_frames, mixer.next_starts_at()) {
                mixer.skip_current_to(start.saturating_sub(lead));
            }
        }
        Ok(())
    };
    queue_next(&mut mixer, next)?;

    let mut block = vec![0.0f32; 1024 * CHANNELS];
    let mut stop_after: Option<u64> = None;
    loop {
        mixer.render(&mut block);
        let events: Vec<QueueEvent> = mixer.drain_events().collect();
        mixer.drop_retired();
        for ev in events {
            match ev {
                QueueEvent::NowPlaying { id } if id > 0 => {
                    eprintln!("now playing {}", tracks[id as usize].file_name().unwrap_or_default().to_string_lossy());
                }
                QueueEvent::Ended { .. } => {
                    next += 1;
                    if next < tracks.len() {
                        queue_next(&mut mixer, next)?;
                    } else if let Some(t) = tail_frames {
                        stop_after = Some(t);
                    }
                }
                _ => {}
            }
        }
        limiter.process(&mut block);
        sink(&block)?;
        if let Some(left) = stop_after.as_mut() {
            let frames = (block.len() / CHANNELS) as u64;
            if *left <= frames {
                break;
            }
            *left -= frames;
        }
        if mixer.is_idle() {
            break;
        }
    }
    Ok(())
}
