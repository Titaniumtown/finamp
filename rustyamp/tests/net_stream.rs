//! A track played from a server while the link changes under it. The
//! server is a stand-in with a link of a chosen speed; the track is a
//! signal known at every frame, offered as a file and as two lesser
//! qualities made on request; playing is at the speed of a sound device.

#![cfg(feature = "net")]

#[path = "common/server.rs"]
mod server;

use std::f64::consts::TAU;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustyamp::error::ErrorKind;
use rustyamp::net::stream::{Delivery, StreamEvent, StreamOptions, StreamSource, StreamSpec, StreamTrack, Variant, Why};
use rustyamp::net::{Net, NetOptions, Network, Request};
use rustyamp::source::PcmSource;
use rustyamp::store::{Namespace, Store};
use server::Server;

const RATE: u32 = 48_000;
/// Bytes a second of the three qualities: 16 bits, two channels.
const FILE: u64 = 48_000 * 4;
const MID: u64 = 16_000 * 4;
const LOW: u64 = 8_000 * 4;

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

struct Rig {
    server: Server,
    net: Net,
    cache: Arc<Namespace>,
    events: Arc<Mutex<Vec<StreamEvent>>>,
    seconds: f64,
    _store: Store,
}

fn rig(name: &str, seconds: f64) -> Rig {
    let dir = std::env::temp_dir().join(format!("rustyamp-stream-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::new(dir);
    let cache = Arc::new(store.namespace("audio", 1, None));
    let server = Server::start();
    server.file("/file", wav(RATE, 0.0, seconds));
    server.made("/mid", move |start| wav(16_000, start, seconds));
    server.made("/low", move |start| wav(8_000, start, seconds));
    let options =
        NetOptions { quiet_timeout: Duration::from_secs(2), give_up: Duration::from_secs(5), ..NetOptions::default() };
    Rig {
        server,
        net: Net::new(options).unwrap(),
        cache,
        events: Arc::new(Mutex::new(Vec::new())),
        seconds,
        _store: store,
    }
}

impl Rig {
    fn spec(&self) -> StreamSpec {
        let made = |path: &str| {
            let url = self.server.url(path);
            Delivery::Made(Arc::new(move |start: f64| {
                Request::get(format!("{url}?startTimeTicks={}", (start * 1e7).round() as u64))
            }))
        };
        let variant = |name: &str, bytes: u64, delivery, key: Option<&str>| Variant {
            name: name.into(),
            bits_per_second: (bytes * 8) as u32,
            delivery,
            extension: Some("wav".into()),
            cache_key: key.map(str::to_string),
        };
        StreamSpec {
            variants: vec![
                variant("file", FILE, Delivery::File(Request::get(self.server.url("/file"))), Some("track")),
                variant("mid", MID, made("/mid"), None),
                variant("low", LOW, made("/low"), None),
            ],
            seconds: Some(self.seconds),
        }
    }

    fn options(&self) -> StreamOptions {
        let events = self.events.clone();
        StreamOptions {
            // Quicker than in life, for tracks of twenty seconds.
            down_lead: 8.0,
            up_proof: 2.0,
            up_again: Duration::from_secs(2),
            patience: Duration::from_secs(8),
            listener: Some(Arc::new(move |event| events.lock().unwrap().push(event))),
            ..StreamOptions::default()
        }
    }

    fn track(&self) -> StreamTrack {
        StreamTrack::new(&self.net, &self.cache, self.spec(), self.options())
    }

    /// The qualities played, in order, and why.
    fn played(&self) -> Vec<(String, Why)> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                StreamEvent::Playing { name, why, .. } => Some((name.clone(), *why)),
                StreamEvent::Waiting { .. } | StreamEvent::Kept { .. } => None,
            })
            .collect()
    }

    fn waits(&self) -> usize {
        self.events.lock().unwrap().iter().filter(|e| matches!(e, StreamEvent::Waiting { .. })).count()
    }
}

/// What came out, and how long playing stood still for want of it.
struct Played {
    audio: Vec<f32>,
    stalled: Duration,
}

/// Plays `source` to its end as a sound device would: a hundredth of a
/// second at a time, on time. `at` is called with the seconds played.
fn play(source: &mut StreamSource, limit: f64, mut at: impl FnMut(f64, &mut StreamSource)) -> Played {
    let block = (RATE / 100) as usize;
    let mut audio = Vec::new();
    let mut buf = vec![0.0f32; block * 2];
    let mut started = Instant::now();
    let mut stalled = Duration::ZERO;
    loop {
        let seconds = (audio.len() / 2) as f64 / f64::from(RATE);
        if seconds >= limit {
            break;
        }
        at(seconds, source);
        let before = Instant::now();
        let n = source.read(&mut buf);
        let took = before.elapsed();
        // The first read waits for the first of the track to arrive:
        // that is starting, not standing still.
        if took > Duration::from_millis(30) && !audio.is_empty() {
            eprintln!("  a read at {seconds:.2} s took {took:?}");
            stalled += took;
        }
        audio.extend_from_slice(&buf[..n * 2]);
        if n < block {
            break;
        }
        // When this block should have been played by.
        if audio.len() == n * 2 {
            started = Instant::now() - Duration::from_secs_f64(n as f64 / f64::from(RATE));
        }
        let due = Duration::from_secs_f64((audio.len() / 2) as f64 / f64::from(RATE)) + stalled;
        thread::sleep(due.saturating_sub(started.elapsed()));
    }
    Played { audio, stalled }
}

/// The largest difference between `audio`, which starts at frame
/// `first` of the track, and the track itself; and where.
fn worst(audio: &[f32], first: u64) -> (f64, f64) {
    let mut worst = (0.0f64, 0.0f64);
    for (i, frame) in audio.chunks_exact(2).enumerate() {
        let seconds = (first + i as u64) as f64 / f64::from(RATE);
        let off = (f64::from(frame[0]) - signal(seconds)).abs().max((f64::from(frame[1]) - signal(seconds)).abs());
        if off > worst.0 {
            worst = (off, seconds);
        }
    }
    worst
}

/// `audio` without its last hundredth of a second: a lesser quality
/// ends on a signal cut off in full swing, which no rate conversion
/// renders as it is.
fn body(audio: &[f32]) -> &[f32] {
    &audio[..audio.len().saturating_sub(960)]
}

/// A 16-bit file read back: nothing but rounding.
const EXACT: f64 = 1.0 / 16_384.0;
/// A lesser quality brought up to the engine's rate, and the crossing
/// from one to another.
const CLOSE: f64 = 0.01;

#[test]
fn a_good_link_plays_the_file_itself_and_the_next_time_it_is_already_here() {
    let rig = rig("good", 6.0);
    let track = rig.track();
    let mut source = track.open(RATE).unwrap();
    let played = play(&mut source, 99.0, |_, _| {});
    assert_eq!(played.audio.len() / 2, 6 * RATE as usize);
    let (off, at) = worst(&played.audio, 0);
    assert!(off < EXACT, "off by {off} at {at} s");
    assert_eq!(rig.played(), [("file".to_string(), Why::Start)]);
    assert_eq!(rig.server.hits().len(), 1);
    assert_eq!(track.counts(), (0, 0));
    drop(source);

    let deadline = Instant::now() + Duration::from_secs(5);
    while !rig.cache.contains("track") {
        assert!(Instant::now() < deadline, "the track was not kept");
        thread::sleep(Duration::from_millis(10));
    }
    let mut again = rig.track().open(RATE).unwrap();
    let played = play(&mut again, 1.0, |_, _| {});
    assert!(worst(&played.audio, 0).0 < EXACT);
    assert_eq!(rig.server.hits().len(), 1, "it was fetched again");
    let events = rig.events.lock().unwrap();
    assert!(matches!(events.last(), Some(StreamEvent::Playing { cached: true, .. })), "{events:?}");
}

#[test]
fn a_link_too_slow_for_the_file_is_found_out_at_once() {
    let rig = rig("slow", 12.0);
    // Enough for the middle quality and not for the file.
    rig.server.set_rate(100_000);
    let mut source = rig.track().open(RATE).unwrap();
    let played = play(&mut source, 99.0, |_, _| {});
    assert_eq!(played.audio.len() / 2, 12 * RATE as usize);
    assert_eq!(rig.played(), [("file".to_string(), Why::Start), ("mid".to_string(), Why::Slow)]);
    // The first second holds the move; after it, the track as it is.
    let (off, at) = worst(body(&played.audio[RATE as usize * 2..]), u64::from(RATE));
    assert!(off < CLOSE, "off by {off} at {at} s");
    assert!(played.stalled < Duration::from_millis(1500), "stood still for {:?}", played.stalled);
}

#[test]
fn a_link_that_gets_worse_is_met_with_a_lesser_quality_joined_on_the_sample() {
    let rig = rig("worse", 20.0);
    // Twice what the file needs; then, three seconds in, a sixth of it.
    rig.server.set_rate(FILE * 2);
    let mut source = rig.track().open(RATE).unwrap();
    let mut dropped = false;
    let played = play(&mut source, 99.0, |seconds, _| {
        if seconds >= 3.0 && !dropped {
            dropped = true;
            rig.server.set_rate(LOW + LOW / 3);
        }
    });
    assert_eq!(played.audio.len() / 2, 20 * RATE as usize);
    assert_eq!(rig.played(), [("file".to_string(), Why::Start), ("low".to_string(), Why::Slow)]);
    // Not a frame out of place, through the join.
    let (off, at) = worst(body(&played.audio), 0);
    assert!(off < CLOSE, "off by {off} at {at} s");
    assert_eq!(played.stalled, Duration::ZERO, "it stood still");
    assert_eq!(rig.waits(), 0);
    // What the file had fetched was played first: the join is well
    // after the link fell.
    let events = rig.events.lock().unwrap();
    let Some(StreamEvent::Playing { seconds, .. }) = events.last() else { panic!() };
    assert!(*seconds > 4.0, "joined at {seconds} s");
}

#[test]
fn a_link_that_gets_better_is_tried_and_then_used() {
    let rig = rig("better", 22.0);
    rig.net.network_changed(Some(300_000.0));
    rig.server.set_rate(LOW + LOW / 2);
    let mut source = rig.track().open(RATE).unwrap();
    let mut raised = false;
    let played = play(&mut source, 99.0, |seconds, _| {
        if seconds >= 4.0 && !raised {
            raised = true;
            rig.server.set_rate(FILE * 3);
        }
    });
    assert_eq!(played.audio.len() / 2, 22 * RATE as usize);
    let moves = rig.played();
    assert_eq!(moves.first(), Some(&("low".to_string(), Why::Start)), "{moves:?}");
    assert_eq!(moves.last(), Some(&("file".to_string(), Why::Room)), "{moves:?}");
    let (off, at) = worst(&played.audio[RATE as usize * 2..], u64::from(RATE));
    assert!(off < CLOSE, "off by {off} at {at} s");
    assert_eq!(played.stalled, Duration::ZERO);
    // The end of it is the file, to the bit.
    let tail = 19 * RATE as usize;
    assert!(worst(&played.audio[tail * 2..], tail as u64).0 < EXACT);
}

#[test]
fn a_limit_is_kept_to_and_lifting_it_is_noticed() {
    let rig = rig("limit", 16.0);
    rig.net.set_ceiling(Some((MID * 8) as u32));
    let mut source = rig.track().open(RATE).unwrap();
    let mut lifted = false;
    let played = play(&mut source, 99.0, |seconds, _| {
        if seconds >= 3.0 && !lifted {
            lifted = true;
            assert!(rig.server.hits_to("/file").is_empty(), "the file was fetched under a limit that rules it out");
            rig.net.set_ceiling(None);
        }
    });
    assert_eq!(played.audio.len() / 2, 16 * RATE as usize);
    assert_eq!(rig.played(), [("mid".to_string(), Why::Start), ("file".to_string(), Why::Room)]);
    let (off, at) = worst(&played.audio[RATE as usize * 2..], u64::from(RATE));
    assert!(off < CLOSE, "off by {off} at {at} s");
}

#[test]
fn a_new_limit_moves_a_playing_track_down_at_the_end_of_what_it_has() {
    let rig = rig("newlimit", 16.0);
    rig.server.set_rate(FILE * 3 / 2);
    let mut source = rig.track().open(RATE).unwrap();
    let mut set = false;
    let played = play(&mut source, 99.0, |seconds, _| {
        if seconds >= 3.0 && !set {
            set = true;
            rig.net.set_ceiling(Some((LOW * 8) as u32));
        }
    });
    assert_eq!(played.audio.len() / 2, 16 * RATE as usize);
    assert_eq!(rig.played(), [("file".to_string(), Why::Start), ("low".to_string(), Why::Limit)]);
    let (off, at) = worst(body(&played.audio), 0);
    assert!(off < CLOSE, "off by {off} at {at} s");
    assert_eq!(played.stalled, Duration::ZERO);
    // No more of the file was fetched than was on its way.
    assert!(rig.server.sent() < FILE * 8, "{} bytes sent", rig.server.sent());
}

#[test]
fn seeking_goes_where_it_is_told_in_either_kind() {
    let rig = rig("seek", 30.0);
    rig.server.set_rate(FILE * 2);
    let mut source = rig.track().open(RATE).unwrap();
    play(&mut source, 0.5, |_, _| {});
    // Far past what has been fetched: a range request.
    let started = Instant::now();
    assert!(source.seek(25 * u64::from(RATE)));
    let played = play(&mut source, 1.0, |_, _| {});
    assert!(started.elapsed() < Duration::from_millis(1800), "{:?}", started.elapsed());
    assert!(worst(&played.audio, 25 * u64::from(RATE)).0 < EXACT);
    assert_eq!(rig.server.hits_to("/file").len(), 2);
    drop(source);

    // And in a quality made on request: a new request, from there.
    let rig = rig_slow("seekmade");
    let mut source = rig.track().open(RATE).unwrap();
    play(&mut source, 1.0, |_, _| {});
    assert!(source.seek(20 * u64::from(RATE)));
    let played = play(&mut source, 2.0, |_, _| {});
    let (off, at) = worst(&played.audio[4800 * 2..], 20 * u64::from(RATE) + 4800);
    assert!(off < CLOSE, "off by {off} at {at} s");
    let hits = rig.server.hits_to("/low");
    assert_eq!(hits.last().unwrap().start, Some(20.0), "{hits:?}");
    // And back, likewise.
    assert!(source.seek(5 * u64::from(RATE)));
    let played = play(&mut source, 1.0, |_, _| {});
    assert!(worst(&played.audio[4800 * 2..], 5 * u64::from(RATE) + 4800).0 < CLOSE);
}

/// A link known to carry only the least quality.
fn rig_slow(name: &str) -> Rig {
    let rig = rig(name, 30.0);
    rig.net.network_changed(Some(300_000.0));
    rig.server.set_rate(LOW + LOW / 4);
    rig
}

#[test]
fn a_quality_that_fails_is_left_for_another_and_only_all_failing_fails_the_track() {
    // The file is gone from the server: the best that is made is played.
    let rig = rig("nofile", 5.0);
    rig.server.file("/file", Vec::new()).faults.lock().unwrap().statuses.extend([404; 8]);
    let mut source = rig.track().open(RATE).unwrap();
    let played = play(&mut source, 99.0, |_, _| {});
    assert_eq!(played.audio.len() / 2, 5 * RATE as usize);
    assert_eq!(rig.played(), [("mid".to_string(), Why::Start)]);
    assert!(worst(&played.audio[4800 * 2..], 4800).0 < CLOSE);
    drop(source);

    // A stream that breaks off is asked for again from where it broke.
    let rig = rig_slow("breaks");
    let rig_fn = self::rig;
    let route = rig.server.made("/low", |start| wav(8_000, start, 30.0));
    route.faults.lock().unwrap().drops.push_back(LOW * 6);
    let mut source = rig.track().open(RATE).unwrap();
    let played = play(&mut source, 12.0, |_, _| {});
    assert_eq!(played.audio.len() / 2, 12 * RATE as usize);
    assert_eq!(rig.played(), [("low".to_string(), Why::Start), ("low".to_string(), Why::Failed)]);
    let (off, at) = worst(&played.audio[RATE as usize * 2..], u64::from(RATE));
    // The crossing in is a fade from nothing: that much is not the track.
    let hits = rig.server.hits_to("/low");
    let again = hits.last().unwrap().start.unwrap();
    assert!(again > 4.0 && again < 8.0, "asked again from {again} s");
    assert!(off < CLOSE || (at - again).abs() < 0.05, "off by {off} at {at} s");
    drop(source);

    // Nothing to be had at all.
    let rig = rig_fn("nothing", 5.0);
    for path in ["/file", "/mid", "/low"] {
        rig.server.file(path, Vec::new()).faults.lock().unwrap().statuses.extend([403; 8]);
    }
    let error = rig.track().open(RATE).err().expect("no track");
    assert_eq!(error.kind, ErrorKind::Denied, "{error:?}");
}

#[test]
fn a_track_at_any_rate_comes_out_on_the_frame() {
    use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
    for out in [44_100u32, 48_000] {
        for rate in [8_000u32, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000, 192_000] {
            let bytes: Arc<[u8]> = wav(rate, 0.0, 3.0).into();
            let track = TrackDecoder::open(Box::new(MemoryBytes(bytes)), Some("wav")).unwrap();
            let mut source = FileSource::new(track, out).unwrap();
            let mut audio = vec![0.0f32; 4 * out as usize * 2];
            let n = source.read(&mut audio);
            assert_eq!(n, 3 * out as usize, "{rate} to {out}");
            let middle = &audio[out as usize * 2..2 * out as usize * 2];
            let off = middle
                .chunks_exact(2)
                .enumerate()
                .map(|(i, f)| (f64::from(f[0]) - signal((out as usize + i) as f64 / f64::from(out))).abs())
                .fold(0.0, f64::max);
            assert!(off < 0.001, "{rate} to {out}: off by {off}");
        }
    }
}

/// Away from every network, a track that is here in a lesser quality
/// plays in that, and does not wait for the file.
#[test]
fn without_a_connection_what_is_here_is_played_whatever_its_quality() {
    let rig = rig("offline-lesser", 8.0);
    assert!(rig.cache.put("low", &wav(8_000, 0.0, 8.0)));
    let mut spec = rig.spec();
    spec.variants[2].cache_key = Some("low".into());
    let track = StreamTrack::new(&rig.net, &rig.cache, spec, rig.options());
    rig.net.set_network(Network { online: false, ..Network::default() });
    let started = Instant::now();
    let mut source = track.open(RATE).unwrap();
    let mut audio = vec![0.0f32; 9600];
    assert_eq!(source.read(&mut audio), 4800);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    assert!(rig.server.hits().is_empty());
    assert_eq!(rig.played()[0].0, "low");
}
