//! The background analyzer: order, holding back, cancelling, the cache,
//! and sources that fail.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analyzer::{AnalysisJob, Analyzer, AnalyzerEvent, Urgency};
use rustyamp::cache::analysis_namespace;
use rustyamp::decode::analyze_source;
use rustyamp::player::Opener;
use rustyamp::source::PcmSource;
use rustyamp::store::Store;
use rustyamp::CHANNELS;

const RATE: u32 = 44_100;

/// A few seconds of a beating tone, read no faster than `pace` a block.
struct Tone {
    at: u64,
    frames: u64,
    pitch: f32,
    pace: Duration,
    reads: Arc<AtomicU64>,
    breaks_at: Option<u64>,
}

impl PcmSource for Tone {
    fn read(&mut self, out: &mut [f32]) -> usize {
        self.reads.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.pace);
        if self.breaks_at.is_some_and(|at| self.at >= at) {
            panic!("a source that breaks");
        }
        let n = ((out.len() / CHANNELS) as u64).min(self.frames - self.at) as usize;
        for (i, frame) in out[..n * CHANNELS].chunks_exact_mut(CHANNELS).enumerate() {
            let t = (self.at + i as u64) as f32 / RATE as f32;
            let beat = if (t * 2.0).fract() < 0.2 { 1.0 } else { 0.3 };
            frame.fill(0.4 * beat * (std::f32::consts::TAU * self.pitch * t).sin());
        }
        self.at += n as u64;
        n
    }
}

/// A track and the counts of how often it was opened and read.
struct Track {
    job: AnalysisJob,
    opened: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
}

fn track_with(id: u64, secs: f32, pace_ms: u64, breaks_at: Option<u64>) -> Track {
    let (opened, reads) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let open: Opener = {
        let (opened, reads) = (opened.clone(), reads.clone());
        Arc::new(move |rate| {
            assert_eq!(rate, RATE);
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Tone {
                at: 0,
                frames: (secs * RATE as f32) as u64,
                pitch: 200.0 + 40.0 * id as f32,
                pace: Duration::from_millis(pace_ms),
                reads: reads.clone(),
                breaks_at,
            }) as Box<dyn PcmSource>)
        })
    };
    Track { job: AnalysisJob { id, open, key: Some(format!("track-{id}")), ends: None }, opened, reads }
}

fn track(id: u64, pace_ms: u64) -> Track {
    track_with(id, 3.0, pace_ms, None)
}

fn next(analyzer: &Analyzer) -> AnalyzerEvent {
    analyzer.events().recv_timeout(Duration::from_secs(60)).expect("an event within a minute")
}

fn done_id(event: &AnalyzerEvent) -> u64 {
    match event {
        AnalyzerEvent::Done { id, .. } => *id,
        AnalyzerEvent::Failed { id, error } => panic!("track {id} failed: {error}"),
    }
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready() {
        assert!(Instant::now() < deadline, "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn quiet(analyzer: &Analyzer, for_ms: u64) {
    if let Ok(event) = analyzer.events().recv_timeout(Duration::from_millis(for_ms)) {
        panic!("an event that should not have come: {event:?}");
    }
}

#[test]
fn the_result_is_what_analysing_directly_gives() {
    let analyzer = Analyzer::new(RATE, None);
    let t = track_with(1, 20.0, 0, None);
    analyzer.submit(t.job.clone(), Urgency::Background);
    let AnalyzerEvent::Done { id: 1, analysis, from_cache: false } = next(&analyzer) else { panic!("not done") };
    let mut source = (t.job.open)(RATE).unwrap();
    let (profile, edges) = analyze_source(source.as_mut(), RATE, &mut || true).unwrap();
    assert_eq!(analysis.profile.frames_total, 20 * u64::from(RATE));
    assert_eq!(analysis.profile.frames_total, profile.frames_total);
    assert_eq!(analysis.profile.loudness_lufs, profile.loudness_lufs);
    assert!(analysis.profile.loudness_lufs.is_some());
    assert_eq!(analysis.edges.duration, edges.duration);
    assert_eq!(analysis.edges.head.level, edges.head.level);
    assert_eq!(analysis.edges.tail.beats, edges.tail.beats);
    let stats = analyzer.stats();
    assert_eq!((stats.waiting, stats.analysed, stats.from_cache, stats.failed), (0, 1, 0, 0));
}

#[test]
fn a_track_wanted_soon_goes_first_and_the_one_in_hand_starts_over_after_it() {
    let analyzer = Analyzer::new(RATE, None);
    let (a, b, c, d) = (track(1, 5), track(2, 0), track(3, 0), track(4, 0));
    for t in [&a, &b, &c] {
        analyzer.submit(t.job.clone(), Urgency::Background);
    }
    until("the first to be in hand", || a.reads.load(Ordering::SeqCst) >= 2);
    assert_eq!(analyzer.stats().waiting, 3);
    analyzer.submit(d.job.clone(), Urgency::Soon);
    let order: Vec<u64> = (0..4).map(|_| done_id(&next(&analyzer))).collect();
    assert_eq!(order, [4, 1, 2, 3]);
    assert_eq!(a.opened.load(Ordering::SeqCst), 2, "the one set aside is done again from its start");
    assert_eq!(analyzer.stats().set_aside, 1);
    assert_eq!(analyzer.stats().waiting, 0);
}

#[test]
fn asking_again_changes_how_soon_and_does_not_do_the_work_twice() {
    let analyzer = Analyzer::new(RATE, None);
    analyzer.hold_background(true);
    let (a, b, c) = (track(1, 0), track(2, 0), track(3, 0));
    for t in [&a, &b, &c, &b] {
        analyzer.submit(t.job.clone(), Urgency::Background);
    }
    assert_eq!(analyzer.stats().waiting, 3);
    // The last becomes the first.
    analyzer.submit(c.job.clone(), Urgency::Soon);
    assert_eq!(done_id(&next(&analyzer)), 3);
    analyzer.hold_background(false);
    // The second was asked for again, so it went to the back.
    assert_eq!([done_id(&next(&analyzer)), done_id(&next(&analyzer))], [1, 2]);
    quiet(&analyzer, 50);
    for t in [&a, &b, &c] {
        assert_eq!(t.opened.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn background_work_can_be_held_back_before_and_in_the_middle() {
    let analyzer = Analyzer::new(RATE, None);
    analyzer.hold_background(true);
    let (a, soon) = (track(1, 4), track(2, 0));
    analyzer.submit(a.job.clone(), Urgency::Background);
    quiet(&analyzer, 80);
    assert_eq!(a.opened.load(Ordering::SeqCst), 0, "held work was started");
    // What is wanted soon is done all the same.
    analyzer.submit(soon.job.clone(), Urgency::Soon);
    assert_eq!(done_id(&next(&analyzer)), 2);
    assert_eq!(a.opened.load(Ordering::SeqCst), 0);

    // Let it start, then hold it in the middle.
    analyzer.hold_background(false);
    until("the work to be under way", || a.reads.load(Ordering::SeqCst) >= 3);
    analyzer.hold_background(true);
    std::thread::sleep(Duration::from_millis(40));
    let reads = a.reads.load(Ordering::SeqCst);
    quiet(&analyzer, 150);
    assert_eq!(a.reads.load(Ordering::SeqCst), reads, "work went on while held");
    assert_eq!(analyzer.stats().waiting, 1);
    // It carries on from where it was, not from the start.
    analyzer.hold_background(false);
    assert_eq!(done_id(&next(&analyzer)), 1);
    assert_eq!(a.opened.load(Ordering::SeqCst), 1);
}

#[test]
fn a_cancelled_track_is_not_reported_waiting_or_in_hand() {
    let analyzer = Analyzer::new(RATE, None);
    let (a, b, c) = (track(1, 5), track(2, 0), track(3, 0));
    for t in [&a, &b, &c] {
        analyzer.submit(t.job.clone(), Urgency::Background);
    }
    until("the first to be in hand", || a.reads.load(Ordering::SeqCst) >= 2);
    analyzer.cancel(1);
    analyzer.cancel(2);
    assert_eq!(done_id(&next(&analyzer)), 3);
    quiet(&analyzer, 50);
    assert_eq!(b.opened.load(Ordering::SeqCst), 0);

    // Cancelled in hand and asked for again at once: done, once.
    let d = track(4, 5);
    analyzer.submit(d.job.clone(), Urgency::Background);
    until("the track to be in hand", || d.reads.load(Ordering::SeqCst) >= 2);
    analyzer.cancel(4);
    analyzer.submit(d.job.clone(), Urgency::Background);
    assert_eq!(done_id(&next(&analyzer)), 4);
    quiet(&analyzer, 50);

    // And the whole queue at once.
    let (e, f) = (track(5, 5), track(6, 0));
    analyzer.submit(e.job.clone(), Urgency::Soon);
    analyzer.submit(f.job.clone(), Urgency::Background);
    until("the track to be in hand", || e.reads.load(Ordering::SeqCst) >= 2);
    analyzer.clear();
    quiet(&analyzer, 80);
    assert_eq!(analyzer.stats().waiting, 0);
    assert_eq!(f.opened.load(Ordering::SeqCst), 0);
}

#[test]
fn a_result_in_the_cache_is_not_worked_out_again() {
    let dir = std::env::temp_dir().join(format!("rustyamp-analyzer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache = Arc::new(analysis_namespace(&Store::new(&dir), None));
    let t = track(1, 0);
    let first = {
        let analyzer = Analyzer::new(RATE, Some(cache.clone()));
        analyzer.submit(t.job.clone(), Urgency::Background);
        let AnalyzerEvent::Done { analysis, from_cache: false, .. } = next(&analyzer) else { panic!("not fresh") };
        analysis
    };
    // Another analyzer, as after a restart, and at another sample rate.
    let analyzer = Analyzer::new(RATE, Some(cache.clone()));
    analyzer.submit(t.job.clone(), Urgency::Background);
    let AnalyzerEvent::Done { analysis, from_cache: true, .. } = next(&analyzer) else { panic!("not from the cache") };
    assert_eq!(t.opened.load(Ordering::SeqCst), 1);
    assert_eq!(analysis.profile.frames_total, first.profile.frames_total);
    assert_eq!(analysis.edges.head.level, first.edges.head.level);
    assert_eq!(analyzer.stats().from_cache, 1);
    // Without a key nothing is looked up or kept.
    let unnamed = AnalysisJob { key: None, ..t.job.clone() };
    analyzer.submit(unnamed, Urgency::Background);
    let AnalyzerEvent::Done { from_cache: false, .. } = next(&analyzer) else { panic!("not fresh") };
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_track_that_fails_is_reported_and_the_rest_go_on() {
    let analyzer = Analyzer::new(RATE, None);
    let unopenable = AnalysisJob { id: 1, open: Arc::new(|_| Err("no such track".into())), key: None, ends: None };
    let breaking = track_with(2, 3.0, 0, Some(40_000));
    let fine = track(3, 0);
    analyzer.submit(unopenable, Urgency::Background);
    analyzer.submit(breaking.job.clone(), Urgency::Background);
    analyzer.submit(fine.job.clone(), Urgency::Background);
    let AnalyzerEvent::Failed { id: 1, error } = next(&analyzer) else { panic!("the first did not fail") };
    assert_eq!(error.message, "no such track");
    let AnalyzerEvent::Failed { id: 2, .. } = next(&analyzer) else { panic!("the second did not fail") };
    assert_eq!(done_id(&next(&analyzer)), 3);
    let stats = analyzer.stats();
    assert_eq!((stats.analysed, stats.failed, stats.waiting), (1, 2, 0));
}

#[test]
fn dropping_the_analyzer_stops_work_in_hand() {
    let t = track_with(1, 600.0, 2, None);
    let analyzer = Analyzer::new(RATE, None);
    analyzer.submit(t.job.clone(), Urgency::Background);
    until("the work to be under way", || t.reads.load(Ordering::SeqCst) >= 2);
    let begin = Instant::now();
    drop(analyzer);
    assert!(begin.elapsed() < Duration::from_secs(2), "took {:?} to stop", begin.elapsed());
}
