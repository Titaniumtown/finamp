//! What goes wrong is said, and said in a form a program can act on.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analyzer::{AnalysisJob, Analyzer, AnalyzerEvent, Urgency};
use rustyamp::cache::analysis_namespace;
use rustyamp::error::{Error, ErrorKind, Trouble};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::store::Store;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;

/// A quiet tone that has this to say for itself when it ends.
struct Troubled {
    left: u64,
    at: u64,
    says: Trouble,
}

impl PcmSource for Troubled {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let n = ((out.len() / CHANNELS) as u64).min(self.left) as usize;
        for (i, frame) in out[..n * CHANNELS].chunks_exact_mut(CHANNELS).enumerate() {
            frame.fill(0.1 * ((self.at + i as u64) as f32 * 0.03).sin());
        }
        self.left -= n as u64;
        self.at += n as u64;
        n
    }

    fn trouble(&self) -> Trouble {
        if self.left == 0 {
            self.says.clone()
        } else {
            Trouble::default()
        }
    }
}

fn troubled(id: u64, frames: u64, says: Trouble) -> QueueItem {
    QueueItem {
        id,
        open: Arc::new(move |_| Ok(Box::new(Troubled { left: frames, at: 0, says: says.clone() }) as Box<dyn PcmSource>)),
        analysis: None,
        tag: Default::default(),
        level: Default::default(),
        rate: None,
    }
}

fn player() -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    (Player::new(Box::new(output), PlayerOptions::default()).expect("starts"), pull)
}

/// Plays the queue out. Returns what happened and how many frames sounded.
fn play_out(player: &Player, out: &ManualPull) -> (Vec<PlayerEvent>, usize) {
    let mut events = Vec::new();
    let mut sounded = 0;
    let mut block = vec![0.0f32; 4_800 * CHANNELS];
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut quiet = 0;
    while quiet < 3 {
        assert!(Instant::now() < deadline, "never ended: {events:?}");
        out.pull(&mut block, Duration::from_millis(300));
        let heard = block.chunks(CHANNELS).filter(|f| f[0] != 0.0).count();
        sounded += heard;
        events.extend(player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })));
        quiet = if events.contains(&PlayerEvent::QueueEnded) && heard == 0 { quiet + 1 } else { 0 };
    }
    (events, sounded)
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("rustyamp-errors-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    dir
}

#[test]
fn a_missing_file_and_a_file_that_is_not_audio_are_told_apart() {
    let dir = scratch("kinds");
    let junk = dir.join("notes.flac");
    std::fs::write(&junk, vec![0x5au8; 20_000]).expect("written");
    let missing = dir.join("gone.flac");
    let (player, out) = player();
    player.set_queue(
        vec![QueueItem::file(1, &missing), QueueItem::file(2, &junk), troubled(3, 24_000, Trouble::default())],
        0,
        0,
    );
    let (events, sounded) = play_out(&player, &out);
    let errors: Vec<(u64, ErrorKind, String)> = events
        .iter()
        .filter_map(|e| match e {
            PlayerEvent::TrackError { id, error, .. } => Some((*id, error.kind, error.message.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(errors.len(), 2, "{events:?}");
    assert_eq!((errors[0].0, errors[0].1), (1, ErrorKind::NotFound), "{errors:?}");
    assert!(errors[0].2.contains("gone.flac"), "the message names the file: {errors:?}");
    assert_eq!((errors[1].0, errors[1].1), (2, ErrorKind::Unsupported), "{errors:?}");
    assert!(errors[1].2.contains("notes.flac"), "{errors:?}");
    // And the one that can be played is played.
    assert!(sounded > 23_000, "{sounded} frames");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn damage_that_was_played_through_is_reported_once_the_track_is_over() {
    let (player, out) = player();
    player.set_queue(
        vec![troubled(1, 30_000, Trouble { gaps: 3, cut_short: None }), troubled(2, 30_000, Trouble::default())],
        0,
        0,
    );
    let (events, sounded) = play_out(&player, &out);
    assert!(events.contains(&PlayerEvent::TrackDamaged { id: 1, index: 0, gaps: 3 }), "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, PlayerEvent::TrackDamaged { id: 2, .. } | PlayerEvent::TrackError { .. })));
    assert!(sounded > 59_000, "{sounded} frames");
}

#[test]
fn a_track_that_breaks_off_plays_what_there_is_and_says_why() {
    let why = Error::new(ErrorKind::Io, "the share went away");
    let (player, out) = player();
    player.set_queue(
        vec![
            troubled(1, 30_000, Trouble { gaps: 0, cut_short: Some(why.clone()) }),
            troubled(2, 30_000, Trouble::default()),
        ],
        0,
        0,
    );
    let (events, sounded) = play_out(&player, &out);
    let at = |wanted: &PlayerEvent| events.iter().position(|e| e == wanted).unwrap_or_else(|| panic!("{events:?}"));
    let error = at(&PlayerEvent::TrackError { id: 1, index: 0, error: why });
    // Said when the track is over, and the next one plays.
    assert!(error < at(&PlayerEvent::Ended { id: 1, index: 0 }));
    assert!(at(&PlayerEvent::Ended { id: 1, index: 0 }) < at(&PlayerEvent::Ended { id: 2, index: 1 }));
    assert!(sounded > 59_000, "what there was of the first, and the second: {sounded} frames");
}

#[test]
fn an_analysis_of_a_track_whose_data_stopped_coming_is_not_kept() {
    let dir = scratch("analysis");
    let cache = Arc::new(analysis_namespace(&Store::new(&dir), None));
    let analyzer = Analyzer::new(RATE, Some(cache));
    let job = |id: u64, says: Trouble| AnalysisJob {
        id,
        open: Arc::new(move |_| Ok(Box::new(Troubled { left: 96_000, at: 0, says: says.clone() }) as Box<dyn PcmSource>)),
        key: Some("the-track".into()),
        ends: None,
    };
    let next = || analyzer.events().recv_timeout(Duration::from_secs(20)).expect("an answer");
    // The share goes away part-way: no result, and worth another try.
    let gone = Error::new(ErrorKind::Io, "the share went away");
    analyzer.submit(job(1, Trouble { gaps: 0, cut_short: Some(gone.clone()) }), Urgency::Soon);
    match next() {
        AnalyzerEvent::Failed { id: 1, error } => assert_eq!(error, gone),
        other => panic!("{other:?}"),
    }
    // The next try reads it all, and is not handed a result from before.
    analyzer.submit(job(2, Trouble::default()), Urgency::Soon);
    match next() {
        AnalyzerEvent::Done { id: 2, from_cache, .. } => assert!(!from_cache),
        other => panic!("{other:?}"),
    }
    // A damaged file is what it is: what could be read of it is kept.
    analyzer.submit(job(3, Trouble { gaps: 2, cut_short: Some(Error::new(ErrorKind::Damaged, "cut short")) }), Urgency::Soon);
    match next() {
        AnalyzerEvent::Done { id: 3, from_cache, .. } => assert!(from_cache),
        other => panic!("{other:?}"),
    }
    drop(analyzer);
    let _ = std::fs::remove_dir_all(dir);
}
