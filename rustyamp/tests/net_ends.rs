//! A streamed track analysed from its two ends, before it has all come
//! in. By itself, so that its work does not disturb the tests in
//! `net_stream.rs`, which keep time.

#[path = "common/server.rs"]
mod server;

use std::f64::consts::TAU;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analyzer::{Analyzer, AnalyzerEvent, Urgency};
use rustyamp::net::stream::{Delivery, StreamOptions, StreamSpec, StreamTrack, Variant};
use rustyamp::net::{Net, NetOptions, Request};
use rustyamp::source::PcmSource;
use rustyamp::store::Store;
use server::Server;

const RATE: u32 = 48_000;
const FILE: u64 = 48_000 * 4;
const CHANNELS: usize = 2;

/// The track, at `seconds`: tones that never line up with themselves.
fn signal(seconds: f64) -> f64 {
    [(97.3, 0.20), (151.7, 0.15), (233.1, 0.12), (311.9, 0.10), (389.3, 0.08)]
        .iter()
        .map(|(hz, amp)| amp * (TAU * hz * seconds).sin())
        .sum()
}

/// The track from `start` seconds to `end`, as a WAV file at `rate`.
fn wav(rate: u32, start: f64, end: f64) -> Vec<u8> {
    let first = (start * f64::from(rate)).round() as u64;
    let last = (end * f64::from(rate)).round() as u64;
    let data_len = ((last - first) * 4) as u32;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * 4).to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for i in first..last {
        let s = ((signal(i as f64 / f64::from(rate)) * 32767.0).round() as i16).to_le_bytes();
        v.extend_from_slice(&s);
        v.extend_from_slice(&s);
    }
    v
}

#[test]
fn a_track_that_is_still_coming_in_is_analysed_from_its_two_ends() {
    let dir = std::env::temp_dir().join(format!("rustyamp-ends-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::new(dir);
    let cache = Arc::new(store.namespace("audio", 1, None));
    let server = Server::start();
    server.file("/file", wav(RATE, 0.0, 200.0));
    let net = Net::new(NetOptions::default()).unwrap();
    let whole = FILE * 200;
    // The whole of it would take nearly ten seconds.
    server.set_rate(4_000_000);
    let spec = StreamSpec {
        variants: vec![Variant {
            name: "file".into(),
            bits_per_second: (FILE * 8) as u32,
            delivery: Delivery::File(Request::get(server.url("/file"))),
            extension: Some("wav".into()),
            cache_key: Some("track".into()),
        }],
        seconds: Some(200.0),
    };
    let track = StreamTrack::new(&net, &cache, spec, StreamOptions::default());
    assert!(track.link_is_free());
    let job = track.ends_analysis(7).expect("a file that is not here yet");
    let analyzer = Analyzer::new(RATE, None);
    let started = Instant::now();
    analyzer.submit(job, Urgency::Soon);
    let analysis = loop {
        match analyzer.events().recv_timeout(Duration::from_secs(20)).expect("an answer") {
            AnalyzerEvent::Done { id: 7, analysis, .. } => break analysis,
            AnalyzerEvent::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    };
    let took = started.elapsed();
    let sent = server.sent();
    // Its ends are two thirds of it; the fetch went on while they were
    // looked at, as it would for a track that is up next.
    assert!(sent < whole * 9 / 10, "{sent} of {whole} bytes were fetched for it, in {took:?}");
    assert!(!cache.contains("track"));
    assert_eq!(analysis.profile.frames_total, u64::from(RATE) * 200);
    let edges = &analysis.edges;
    assert!((edges.duration - 200.0).abs() < 0.01 && edges.tail_start > 130.0, "{} {}", edges.duration, edges.tail_start);
    assert!(!analysis.profile.start_ramp.is_empty() && !analysis.profile.end_ramp.is_empty());
    // Played, it has both ends already and fetches only what is between.
    server.set_rate(0);
    let mut source = track.open(RATE).unwrap();
    let mut audio = vec![0.0f32; 4800 * CHANNELS];
    assert_eq!(source.read(&mut audio), 4800);
    let started = Instant::now();
    while !cache.contains("track") && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(cache.contains("track"));
    let sent = server.sent();
    assert!(sent < whole + whole / 20, "{sent} of {whole}: nothing is fetched twice");
    // Once it is in the cache the whole of it is what is analysed.
    assert!(track.ends_analysis(8).is_none() && track.analysis(8).is_some());
}

fn analysed(analyzer: &Analyzer, id: u64) -> Arc<rustyamp::cache::TrackAnalysis> {
    loop {
        match analyzer.events().recv_timeout(Duration::from_secs(20)).expect("an answer") {
            AnalyzerEvent::Done { id: done, analysis, .. } if done == id => break analysis,
            AnalyzerEvent::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
}

fn kept(cache: &rustyamp::store::Namespace, key: &str) -> bool {
    let started = Instant::now();
    while !cache.contains(key) && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    cache.contains(key)
}

/// A short track, and one the server makes on request, have no ends to
/// fetch by themselves: all of them is fetched ahead, once, and played
/// from that.
#[test]
fn a_short_track_and_one_made_on_request_are_analysed_ahead_and_fetched_once() {
    let dir = std::env::temp_dir().join(format!("rustyamp-ahead-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::new(dir);
    let cache = Arc::new(store.namespace("audio", 1, None));
    let server = Server::start();
    server.file("/short", wav(RATE, 0.0, 60.0));
    server.made("/made", |start| wav(RATE, start, 60.0));
    let net = Net::new(NetOptions::default()).unwrap();
    let whole = FILE * 60;
    let analyzer = Analyzer::new(RATE, None);
    let mut audio = vec![0.0f32; 4800 * CHANNELS];

    let short = StreamSpec {
        variants: vec![Variant {
            name: "file".into(),
            bits_per_second: (FILE * 8) as u32,
            delivery: Delivery::File(Request::get(server.url("/short"))),
            extension: Some("wav".into()),
            cache_key: Some("short".into()),
        }],
        seconds: Some(60.0),
    };
    let track = StreamTrack::new(&net, &cache, short, StreamOptions::default());
    assert!(track.ends_analysis(1).is_none(), "too short for its ends alone");
    analyzer.submit(track.ahead_analysis(1).expect("a way to analyse it"), Urgency::Soon);
    let analysis = analysed(&analyzer, 1);
    assert_eq!(analysis.profile.frames_total, u64::from(RATE) * 60);
    let mut source = track.open(RATE).unwrap();
    assert_eq!(source.read(&mut audio), 4800);
    assert!(kept(&cache, "short"));
    assert!(server.sent() < whole + whole / 20, "{} of {whole}: nothing is fetched twice", server.sent());
    assert!(track.ahead_analysis(2).is_none(), "in the cache, there is nothing to do ahead");
    drop(source);

    let url = server.url("/made");
    let made = StreamSpec {
        variants: vec![Variant {
            name: "made".into(),
            bits_per_second: (FILE * 8) as u32,
            delivery: Delivery::Made(Arc::new(move |start: f64| {
                Request::get(format!("{url}?startTimeTicks={}", (start * 1e7).round() as u64))
            })),
            extension: Some("wav".into()),
            cache_key: Some("made".into()),
        }],
        seconds: Some(60.0),
    };
    // Slow enough that it is still coming when it is opened to be played.
    server.set_rate(whole / 3);
    let track = StreamTrack::new(&net, &cache, made, StreamOptions::default());
    analyzer.submit(track.ahead_analysis(3).expect("a way to analyse it"), Urgency::Soon);
    std::thread::sleep(Duration::from_millis(500));
    let mut source = track.open(RATE).unwrap();
    assert_eq!(source.read(&mut audio), 4800);
    let expected = (signal(0.05) * 32767.0).round() / 32767.0;
    assert!((f64::from(audio[4800]) - expected).abs() < 1e-3, "it plays from its start");
    let analysis = analysed(&analyzer, 3);
    assert_eq!(analysis.profile.frames_total, u64::from(RATE) * 60);
    assert!(kept(&cache, "made"));
    assert_eq!(server.hits_to("/made").len(), 1, "the server was asked to make it once");
    drop(source);

    // The other way about: it is opened to be played, and then asked
    // for to be analysed.
    server.made("/again", |start| wav(RATE, start, 60.0));
    let url = server.url("/again");
    let again = StreamSpec {
        variants: vec![Variant {
            name: "made".into(),
            bits_per_second: (FILE * 8) as u32,
            delivery: Delivery::Made(Arc::new(move |start: f64| {
                Request::get(format!("{url}?startTimeTicks={}", (start * 1e7).round() as u64))
            })),
            extension: Some("wav".into()),
            cache_key: Some("again".into()),
        }],
        seconds: Some(60.0),
    };
    let track = StreamTrack::new(&net, &cache, again, StreamOptions::default());
    let mut source = track.open(RATE).unwrap();
    assert_eq!(source.read(&mut audio), 4800);
    analyzer.submit(track.ahead_analysis(4).expect("a way to analyse it"), Urgency::Soon);
    assert_eq!(analysed(&analyzer, 4).profile.frames_total, u64::from(RATE) * 60);
    assert!(kept(&cache, "again"));
    assert_eq!(server.hits_to("/again").len(), 1, "the server was asked to make it once");
}
