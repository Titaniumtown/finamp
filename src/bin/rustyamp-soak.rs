//! Plays for hours with someone impatient at the controls, to find what
//! only shows with time: memory, threads or files that are never given
//! back, a hang, a sample out of range.
//!
//! Usage: rustyamp-soak [--minutes N] [--seed N] [--cache DIR] TRACK [TRACK...]
//!
//! The audio goes nowhere and is taken as fast as it can be made, so a
//! minute here is an hour or more of music. Meanwhile, at random: seeks,
//! skips, jumps, pauses, new queues, tracks appended, every fade mode and
//! leveling setting, the device lost and found again, and its rate
//! changed. Tracks are analysed in the background as a player would.
//!
//! Checked all along: every sample is a number and within full scale,
//! silence while paused, audio keeps coming, and the counts of memory,
//! threads and open files level off. Prints a line a minute and a summary;
//! exits with 1 if anything was wrong. The same seed gives the same
//! commands.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analyzer::{AnalysisJob, Analyzer, AnalyzerEvent, Urgency};
use rustyamp::cache::{analysis_namespace, TrackAnalysis};
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::leveling::{LevelMode, Leveling};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::store::Store;
use rustyamp::CHANNELS;

#[path = "shared/heap.rs"]
mod heap;

#[global_allocator]
static HEAP: heap::Counting = heap::Counting;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn between(&mut self, low: f32, high: f32) -> f32 {
        low + (high - low) * (self.next() % 10_000) as f32 / 10_000.0
    }
}

fn count_in(dir: &str) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.count())
}

struct Soak {
    player: Player,
    out: ManualPull,
    analyzer: Analyzer,
    random: Random,
    tracks: Vec<PathBuf>,
    known: HashMap<u64, Arc<TrackAnalysis>>,
    queue_len: usize,
    rate: u32,
    lost: bool,
    paused: bool,
    wrong: Vec<String>,
    commands: u64,
    frames: u64,
    seconds_played: f64,
    ended: u64,
    errors: u64,
}

impl Soak {
    fn fault(&mut self, what: String) {
        if self.wrong.len() < 20 {
            eprintln!("WRONG: {what}");
        }
        self.wrong.push(what);
    }

    fn item(&mut self) -> QueueItem {
        let id = self.random.below(self.tracks.len()) as u64;
        let mut item = QueueItem::file(id, self.tracks[id as usize].clone());
        match self.known.get(&id) {
            Some(analysis) => item.analysis = Some(analysis.clone()),
            None => {
                let key = Some(format!("soak:{}", self.tracks[id as usize].display()));
                self.analyzer.submit(AnalysisJob { id, open: item.open.clone(), key, ends: None }, Urgency::Background);
            }
        }
        item
    }

    fn new_queue(&mut self) {
        let n = 2 + self.random.below(8);
        let items: Vec<QueueItem> = (0..n).map(|_| self.item()).collect();
        // The first two are wanted first.
        for item in items.iter().take(2).filter(|i| i.analysis.is_none()) {
            let key = Some(format!("soak:{}", self.tracks[item.id as usize].display()));
            self.analyzer.submit(AnalysisJob { id: item.id, open: item.open.clone(), key, ends: None }, Urgency::Soon);
        }
        self.queue_len = n;
        let index = self.random.below(n);
        self.player.set_queue(items, index, 0);
    }

    /// Takes `secs` of audio at the output's rate, checking every sample.
    fn take(&mut self, secs: f32) {
        let mut block = vec![0.0f32; 1024 * CHANNELS];
        let mut left = (secs * self.rate as f32) as usize;
        let mut stuck_since: Option<Instant> = None;
        while left > 0 {
            self.events();
            if self.lost {
                // Nothing can be taken; the engine must not mind.
                std::thread::sleep(Duration::from_millis(2));
                left = left.saturating_sub(4096);
                continue;
            }
            let n = left.min(1024);
            let piece = &mut block[..n * CHANNELS];
            let got = self.out.pull(piece, Duration::from_millis(200));
            let mut loudest = 0.0f32;
            let mut all_numbers = true;
            for &s in piece.iter() {
                all_numbers &= s.is_finite();
                loudest = loudest.max(s.abs());
            }
            if !all_numbers {
                self.fault(format!("a sample that is not a number, {:.0} s in", self.seconds_played));
            }
            if loudest > 1.0 {
                self.fault(format!("a sample of {loudest}, {:.0} s in", self.seconds_played));
            }
            if self.paused && got > 0 && loudest > 0.0 && stuck_since.is_none() {
                // The fade to silence takes 12 ms; after that, nothing.
                stuck_since = Some(Instant::now());
            } else if self.paused && loudest > 0.0 && stuck_since.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
                self.fault("sound two seconds after pausing".into());
                stuck_since = None;
            }
            if got == 0 && !self.paused {
                // Nothing came. Fine at the end of a queue or while a
                // track is fetched, but not for long.
                let since = *stuck_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(30) {
                    self.fault(format!(
                        "no audio for 30 s: position {:?}, stats {:?}",
                        self.player.position(),
                        self.player.stats()
                    ));
                    self.new_queue();
                    stuck_since = None;
                }
                if self.queue_len == 0 {
                    return;
                }
            } else if !self.paused {
                stuck_since = None;
            }
            self.frames += got as u64;
            self.seconds_played += got as f64 / f64::from(self.rate);
            left -= n;
        }
    }

    fn events(&mut self) {
        let analysed: Vec<AnalyzerEvent> = self.analyzer.events().try_iter().collect();
        for event in analysed {
            match event {
                AnalyzerEvent::Done { id, analysis, .. } => {
                    self.known.insert(id, analysis.clone());
                    self.player.set_analysis(id, analysis);
                }
                AnalyzerEvent::Failed { id, error } => self.fault(format!("analysis of track {id}: {error}")),
            }
        }
        let events: Vec<PlayerEvent> = self.player.events().try_iter().collect();
        for event in events {
            match event {
                PlayerEvent::Ended { .. } => self.ended += 1,
                PlayerEvent::TrackError { error, .. } => {
                    self.errors += 1;
                    self.fault(format!("track error: {error}"));
                }
                PlayerEvent::TrackDamaged { id, gaps, .. } => {
                    self.fault(format!("track {id}: {gaps} stretches of damage in a sound file"));
                }
                PlayerEvent::QueueEnded => self.queue_len = 0,
                PlayerEvent::RateChanged { rate } => self.rate = rate,
                PlayerEvent::OutputLost { .. } => self.lost = true,
                PlayerEvent::OutputRestored { .. } => self.lost = false,
                _ => {}
            }
        }
    }

    fn command(&mut self) {
        self.commands += 1;
        if self.queue_len == 0 {
            self.new_queue();
            return;
        }
        match self.random.below(100) {
            0..=24 => {
                // To a few seconds before the end of the track, where the
                // transitions are.
                let length = self.player.position().and_then(|p| self.known.get(&p.id)).map(|a| a.edges.duration);
                if let Some(length) = length {
                    let before = self.random.between(4.0, 25.0);
                    self.player.seek_seconds(f64::from((length - before).max(0.0)));
                }
            }
            25..=39 => {
                let to = self.random.between(0.0, 400.0);
                self.player.seek_seconds(f64::from(to));
            }
            40..=49 => self.player.next(),
            50..=56 => self.player.jump(self.random.below(self.queue_len + 1)),
            57..=64 => {
                self.player.pause();
                self.paused = true;
                self.take(0.3);
                if self.random.below(3) == 0 {
                    self.player.seek_seconds(f64::from(self.random.between(0.0, 200.0)));
                }
                self.player.resume();
                self.paused = false;
            }
            65..=74 => {
                let mode = [FadeMode::Off, FadeMode::Crossfade, FadeMode::Sweet, FadeMode::Sweeter][self.random.below(4)];
                self.player.set_fades(FadeSettings {
                    mode,
                    max_fade_secs: self.random.between(0.0, 20.0),
                    crossfade_secs: self.random.between(0.0, 12.0),
                    leveling: false,
                });
            }
            75..=79 => {
                let mode = [LevelMode::Off, LevelMode::Track, LevelMode::Album][self.random.below(3)];
                self.player.set_leveling(Leveling {
                    mode,
                    target_lufs: self.random.between(-23.0, -9.0),
                    preamp_db: self.random.between(-3.0, 6.0),
                    prevent_clipping: self.random.below(2) == 0,
                    never_boost: false,
                });
            }
            80..=85 => {
                let n = 1 + self.random.below(3);
                let items: Vec<QueueItem> = (0..n).map(|_| self.item()).collect();
                self.queue_len += n;
                self.player.append(items);
            }
            86..=90 => self.new_queue(),
            91..=93 => {
                self.player.stop();
                self.take(0.2);
                self.new_queue();
            }
            94..=96 => {
                let rate = [44_100, 48_000, 96_000][self.random.below(3)];
                self.out.device_at(rate);
                self.player.resume();
            }
            _ => {
                self.out.lose_device("soak");
                self.player.resume();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !self.lost && Instant::now() < deadline {
                    self.events();
                    std::thread::sleep(Duration::from_millis(1));
                }
                // A command or two in the dark, then it is back.
                if self.random.below(2) == 0 {
                    self.player.next();
                }
                self.take(0.5);
                let rate = if self.random.below(2) == 0 { self.rate } else { 48_000 };
                self.out.device_at(rate);
                self.player.resume();
                let deadline = Instant::now() + Duration::from_secs(5);
                while self.lost && Instant::now() < deadline {
                    self.events();
                    std::thread::sleep(Duration::from_millis(1));
                }
                if self.lost {
                    self.fault("the output did not come back within 5 s".into());
                }
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut minutes = 10.0f64;
    let mut seed = 1u64;
    let mut cache = std::env::temp_dir().join("rustyamp-soak-cache");
    let mut tracks = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--minutes" => minutes = args.next().ok_or("--minutes needs a number")?.parse()?,
            "--seed" => seed = args.next().ok_or("--seed needs a number")?.parse()?,
            "--cache" => cache = args.next().ok_or("--cache needs a folder")?.into(),
            _ => tracks.push(PathBuf::from(arg)),
        }
    }
    if tracks.is_empty() {
        return Err("need at least one track".into());
    }
    let rate = 44_100;
    let (output, out) = ManualOutput::new(rate);
    let player = Player::new(Box::new(output), PlayerOptions::default())?;
    let analyzer = Analyzer::new(rate, Some(Arc::new(analysis_namespace(&Store::new(cache), None))));
    let mut soak = Soak {
        player,
        out,
        analyzer,
        random: Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
        tracks,
        known: HashMap::new(),
        queue_len: 0,
        rate,
        lost: false,
        paused: false,
        wrong: Vec::new(),
        commands: 0,
        frames: 0,
        seconds_played: 0.0,
        ended: 0,
        errors: 0,
    };

    let started = Instant::now();
    let total = Duration::from_secs_f64(minutes * 60.0);
    let mut next_line = Duration::from_secs(60).min(total / 4);
    let every = next_line;
    // Heap, threads and open files at each line.
    let mut samples: Vec<(f64, usize, usize)> = Vec::new();
    println!("{:>7} {:>9} {:>9} {:>8} {:>8} {:>8} {:>6}", "minutes", "hours", "commands", "heap MB", "threads", "files", "wrong");
    while started.elapsed() < total {
        soak.command();
        let secs = match soak.random.below(10) {
            0..=3 => soak.random.between(0.05, 1.0),
            4..=7 => soak.random.between(1.0, 12.0),
            _ => soak.random.between(12.0, 60.0),
        };
        soak.take(secs);
        if started.elapsed() >= next_line {
            next_line += every;
            let sample = (heap::live() as f64 / 1e6, count_in("/proc/self/task"), count_in("/proc/self/fd"));
            println!(
                "{:>7.1} {:>9.2} {:>9} {:>8.1} {:>8} {:>8} {:>6}",
                started.elapsed().as_secs_f64() / 60.0,
                soak.seconds_played / 3600.0,
                soak.commands,
                sample.0,
                sample.1,
                sample.2,
                soak.wrong.len()
            );
            samples.push(sample);
        }
    }

    // Does anything keep growing? The first quarter against the last.
    if samples.len() >= 4 {
        let quarter = samples.len() / 4;
        let mean = |part: &[(f64, usize, usize)], pick: fn(&(f64, usize, usize)) -> f64| {
            part.iter().map(pick).sum::<f64>() / part.len() as f64
        };
        let (early, late) = (&samples[..quarter], &samples[samples.len() - quarter..]);
        for (name, pick, slack) in [
            ("heap", (|s| s.0) as fn(&(f64, usize, usize)) -> f64, 1.5),
            ("threads", |s| s.1 as f64, 1.5),
            ("open files", |s| s.2 as f64, 1.5),
        ] {
            let (was, is) = (mean(early, pick), mean(late, pick));
            if is > was * slack + 1.0 {
                soak.fault(format!("{name} grew from {was:.1} to {is:.1}"));
            }
        }
    }
    let stats = soak.player.stats();
    println!(
        "\n{:.1} hours of audio in {:.1} minutes, {} commands, {} tracks ended, {} track errors, {} tracks analysed",
        soak.seconds_played / 3600.0,
        started.elapsed().as_secs_f64() / 60.0,
        soak.commands,
        soak.ended,
        soak.errors,
        soak.known.len()
    );
    println!("heap at most {:.1} MB; {} blocks rendered; seed {seed}", heap::peak() as f64 / 1e6, stats.blocks);
    if soak.wrong.is_empty() {
        println!("nothing wrong");
        Ok(())
    } else {
        println!("{} things wrong; the first:", soak.wrong.len());
        for w in soak.wrong.iter().take(10) {
            println!("  {w}");
        }
        std::process::exit(1);
    }
}
