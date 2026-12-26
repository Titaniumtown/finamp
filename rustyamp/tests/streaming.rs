//! Playing a track while it is still being downloaded. The download is a
//! stand-in that hands over bytes at a chosen speed; the output is taken
//! at the speed a sound device takes it.

#[path = "../src/bin/shared/slow.rs"]
mod slow;

use std::f64::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustyamp::analyzer::{AnalysisJob, Analyzer, AnalyzerEvent, Urgency};
use rustyamp::decode::{ByteSource, MemoryBytes};
use rustyamp::error::ErrorKind;
use rustyamp::growing::{grow, GrowingBytes};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{BytesOpener, Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::store::{Namespace, Store};
use rustyamp::CHANNELS;
use slow::{download, Speed};

const RATE: u32 = 48_000;
/// What a second of the test tracks takes: 16 bits, two channels.
const BYTES_PER_SECOND: u64 = RATE as u64 * 4;
const AMP: f64 = 0.4;

fn wav(frames: u32, sample: impl Fn(u32) -> i16) -> Arc<[u8]> {
    let data_len = frames * 4;
    let mut v = Vec::with_capacity(44 + data_len as usize);
    v.extend_from_slice(b"RIFF");
    v.extend_from_slice(&(36 + data_len).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&RATE.to_le_bytes());
    v.extend_from_slice(&(RATE * 4).to_le_bytes());
    v.extend_from_slice(&4u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        let s = sample(i).to_le_bytes();
        v.extend_from_slice(&s);
        v.extend_from_slice(&s);
    }
    v.into()
}

/// A 240 Hz tone: whole cycles every 200 frames, so it starts and ends at zero.
fn tone(i: u32) -> i16 {
    (AMP * (TAU * 240.0 * f64::from(i) / f64::from(RATE)).sin() * 32767.0).round() as i16
}

/// A count of frames, to tell where in the track a sample is from.
fn count(i: u32) -> i16 {
    (i % 30_000) as i16
}

fn cache(name: &str) -> (Store, Arc<Namespace>) {
    let dir = std::env::temp_dir().join(format!("rustyamp-streaming-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::new(dir);
    let audio = Arc::new(store.namespace("audio", 1, None));
    (store, audio)
}

fn opener(bytes: GrowingBytes) -> BytesOpener {
    Arc::new(move || Ok(Box::new(bytes.reader()) as Box<dyn ByteSource>))
}

/// Takes the output as a sound device does: ten milliseconds every ten
/// milliseconds, whatever is there.
struct Listener {
    heard: Arc<Mutex<Vec<f32>>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Listener {
    fn start(out: ManualPull) -> Self {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (into, stopping) = (heard.clone(), stop.clone());
        let thread = thread::spawn(move || {
            let started = Instant::now();
            let mut block = vec![0.0f32; 480 * CHANNELS];
            let mut blocks = 0u32;
            while !stopping.load(Ordering::Acquire) {
                // Kept to the clock: a late turn is made up for.
                let due = Duration::from_millis(10) * blocks;
                thread::sleep(due.saturating_sub(started.elapsed()));
                if out.fill(&mut block) {
                    let mut heard = into.lock().expect("lock");
                    for frame in block.chunks(CHANNELS) {
                        assert_eq!(frame[0], frame[1]);
                        heard.push(frame[0]);
                    }
                }
                blocks += 1;
            }
        });
        Self { heard, stop, thread: Some(thread) }
    }

    fn so_far(&self) -> Vec<f32> {
        self.heard.lock().expect("lock").clone()
    }

    fn finish(mut self) -> Vec<f32> {
        self.stop.store(true, Ordering::Release);
        self.thread.take().expect("running").join().expect("listened");
        self.so_far()
    }
}

struct Session {
    player: Player,
    listener: Listener,
    events: Vec<PlayerEvent>,
}

impl Session {
    fn start() -> Self {
        let (output, pull) = ManualOutput::new(RATE);
        let player = Player::new(Box::new(output.paced()), PlayerOptions::default()).expect("starts");
        Self { player, listener: Listener::start(pull), events: Vec::new() }
    }

    fn note(&mut self) {
        self.events.extend(self.player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })));
    }

    /// Waits for the queue to end and the last of it to be heard.
    fn play_out(mut self, within: Duration) -> (Vec<f32>, Vec<PlayerEvent>) {
        let deadline = Instant::now() + within;
        while !self.events.contains(&PlayerEvent::QueueEnded) {
            assert!(Instant::now() < deadline, "never ended: {:?}", self.events);
            thread::sleep(Duration::from_millis(10));
            self.note();
        }
        // The engine is up to a second ahead of what is heard.
        loop {
            thread::sleep(Duration::from_millis(100));
            let heard = self.listener.so_far();
            if heard.len() > 9_600 && heard[heard.len() - 9_600..].iter().all(|&s| s == 0.0) {
                break;
            }
            assert!(Instant::now() < deadline + Duration::from_secs(3));
        }
        self.note();
        (self.listener.finish(), self.events)
    }
}

/// The largest step between neighbouring samples must be one the tone makes.
fn assert_no_click(heard: &[f32], what: &str) {
    let natural = (AMP * TAU * 240.0 / f64::from(RATE)) as f32;
    let (step, at) =
        heard.windows(2).enumerate().fold((0.0f32, 0), |m, (i, w)| if (w[1] - w[0]).abs() > m.0 { ((w[1] - w[0]).abs(), i) } else { m });
    assert!(step <= natural * 1.2 + 0.002, "{what}: a step of {step:.4} at frame {at}, where the tone makes {natural:.4}");
}

fn sounding(heard: &[f32]) -> usize {
    // The tone itself is zero twice in each of its 200-frame cycles.
    heard.iter().filter(|&&s| s != 0.0).count() * 100 / 99
}

#[test]
fn a_download_that_keeps_ahead_plays_as_a_file_does_and_ends_up_in_the_cache() {
    let (store, audio) = cache("fast");
    let frames = 3 * RATE;
    let data = wav(frames, tone);
    let (filler, bytes) = grow(&audio, "track", Some(data.len() as u64)).expect("starts");
    let fetching = download(data.clone(), filler, Speed::of(4 * BYTES_PER_SECOND));
    let session = Session::start();
    session.player.set_queue(vec![QueueItem::bytes(1, opener(bytes), Some("wav"))], 0, 0);
    let (heard, events) = session.play_out(Duration::from_secs(20));
    assert!(!events.iter().any(|e| matches!(e, PlayerEvent::TrackError { .. } | PlayerEvent::Buffering { .. })), "{events:?}");
    // Every sample, in one piece.
    let first = heard.iter().position(|&s| s != 0.0).expect("audio") - 1;
    for i in 0..frames as usize {
        assert_eq!(heard[first + i], f32::from(tone(i as u32)) / 32768.0, "frame {i}");
    }
    let fetched = fetching.join().expect("fetched");
    assert!(fetched.kept);
    assert_eq!(fetched.requests, 1, "from start to end in one go, with no look at the end first");
    assert_eq!(audio.verify("track"), Some(true));

    // The next time it is simply there.
    let cached = audio.clone();
    let from_cache: BytesOpener = Arc::new(move || {
        let entry = cached.open("track").ok_or("not in the cache")?;
        Ok(Box::new(entry) as Box<dyn ByteSource>)
    });
    let session = Session::start();
    session.player.set_queue(vec![QueueItem::bytes(2, from_cache, Some("wav"))], 0, 0);
    let (again, events) = session.play_out(Duration::from_secs(20));
    assert!(!events.iter().any(|e| matches!(e, PlayerEvent::TrackError { .. })), "{events:?}");
    let start = again.iter().position(|&s| s != 0.0).expect("audio") - 1;
    assert_eq!(again[start..start + frames as usize], heard[first..first + frames as usize]);
    let _ = std::fs::remove_dir_all(store.root());
}

#[test]
fn a_download_slower_than_the_music_waits_and_carries_on_without_a_click() {
    let (store, audio) = cache("slow");
    let frames = 2 * RATE;
    let data = wav(frames, tone);
    let (filler, bytes) = grow(&audio, "track", Some(data.len() as u64)).expect("starts");
    // Half of what the music needs: two seconds of it take four to arrive.
    let fetching = download(data.clone(), filler, Speed::of(BYTES_PER_SECOND / 2));
    let session = Session::start();
    session.player.set_queue(vec![QueueItem::bytes(1, opener(bytes), Some("wav"))], 0, 0);
    let (heard, events) = session.play_out(Duration::from_secs(30));
    assert!(!events.iter().any(|e| matches!(e, PlayerEvent::TrackError { .. })), "{events:?}");
    let waits = events.iter().filter(|e| **e == PlayerEvent::Buffering { waiting: true }).count();
    let resumes = events.iter().filter(|e| **e == PlayerEvent::Buffering { waiting: false }).count();
    assert!(waits >= 1, "it had to wait: {events:?}");
    assert_eq!(waits, resumes, "and every wait ended: {events:?}");
    assert_no_click(&heard, "waiting for a slow download");
    // All of the music was played, around the waits.
    let sounded = sounding(&heard);
    assert!(sounded >= frames as usize * 98 / 100 && sounded <= frames as usize + 500, "{sounded} of {frames} frames");
    assert!(fetching.join().expect("fetched").kept);
    let _ = std::fs::remove_dir_all(store.root());
}

#[test]
fn a_seek_past_what_has_arrived_is_fetched_for_at_once() {
    let (store, audio) = cache("seek");
    let frames = 20 * RATE;
    let data = wav(frames, count);
    let (filler, bytes) = grow(&audio, "track", Some(data.len() as u64)).expect("starts");
    // A little faster than the music: all of it takes over thirteen seconds.
    let fetching = download(data.clone(), filler, Speed::of(BYTES_PER_SECOND * 3 / 2));
    let session = Session::start();
    session.player.set_queue(vec![QueueItem::bytes(1, opener(bytes), Some("wav"))], 0, 0);
    thread::sleep(Duration::from_millis(600));
    // Fifteen seconds in: the download would get there in ten.
    let target = 15 * RATE + 12_345;
    let before = session.listener.so_far().len();
    session.player.seek(u64::from(target));
    let asked = Instant::now();
    let wanted = f32::from(count(target + 2_000)) / 32768.0;
    let found = loop {
        let heard = session.listener.so_far();
        if let Some(at) = heard[before..].iter().position(|&s| s == wanted) {
            break before + at;
        }
        assert!(asked.elapsed() < Duration::from_secs(4), "the music from the new place never came");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(asked.elapsed() < Duration::from_millis(2_500), "it took {:?}", asked.elapsed());
    // And it runs on from there, frame after frame.
    thread::sleep(Duration::from_millis(300));
    let heard = session.listener.so_far();
    for i in 0..4_800 {
        assert_eq!(heard[found + i], f32::from(count(target + 2_000 + i as u32)) / 32768.0, "frame {i} on");
    }
    let position = session.player.position().expect("a position");
    assert!(position.frame > u64::from(target) && position.frame < u64::from(target + 3 * RATE), "{position:?}");
    session.player.stop();
    drop(session);
    let fetched = fetching.join().expect("fetched");
    assert!(fetched.requests >= 2 && fetched.requests <= 6, "{fetched:?}");
    assert!(fetched.kept, "and the rest was fetched afterwards, for the cache");
    assert_eq!(audio.get("track").as_deref(), Some(&data[..]));
    let _ = std::fs::remove_dir_all(store.root());
}

#[test]
fn a_connection_that_drops_ends_the_track_softly_and_the_next_one_plays() {
    let (store, audio) = cache("drop");
    let frames = 3 * RATE;
    let data = wav(frames, tone);
    let (filler, bytes) = grow(&audio, "track", Some(data.len() as u64)).expect("starts");
    // Gone after two seconds' worth, less the 44 bytes that are not
    // audio: eleven frames short of two seconds, in the middle of a cycle.
    let cut = 2 * BYTES_PER_SECOND;
    let speed = Speed { dies_after: Some(cut), ..Speed::of(4 * BYTES_PER_SECOND) };
    let fetching = download(data.clone(), filler, speed);
    let whole = wav(RATE, tone);
    let second: BytesOpener = Arc::new(move || Ok(Box::new(MemoryBytes(whole.clone())) as Box<dyn ByteSource>));
    let session = Session::start();
    session.player.set_queue(
        vec![QueueItem::bytes(1, opener(bytes), Some("wav")), QueueItem::bytes(2, second, Some("wav"))],
        0,
        0,
    );
    let (heard, events) = session.play_out(Duration::from_secs(20));
    let error = events
        .iter()
        .find_map(|e| match e {
            PlayerEvent::TrackError { id: 1, error, .. } => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no error for the first: {events:?}"));
    assert_eq!(error.kind, ErrorKind::Io, "{error}");
    assert!(error.message.contains("the connection dropped"), "{error}");
    assert!(error.message.starts_with("the track stops at 2.0 s of 3.0 s"), "{error}");
    assert!(events.contains(&PlayerEvent::Ended { id: 2, index: 1 }), "{events:?}");
    assert!(!events.iter().any(|e| matches!(e, PlayerEvent::TrackError { id: 2, .. })));
    // What had arrived of the first, and all of the second, with no
    // click where the first breaks off.
    assert_no_click(&heard, "a download that dropped");
    let sounded = sounding(&heard);
    let fetched = fetching.join().expect("fetched");
    // A few bytes over: the decoder's look at the end of the file.
    assert!(!fetched.kept && fetched.bytes >= cut && fetched.bytes < cut + 2_000, "{fetched:?}");
    let expected = 2 * RATE as usize - 11 + RATE as usize;
    assert!(sounded + 1_500 >= expected && sounded <= expected + 500, "{sounded} frames, {expected} expected");
    // The break is where the first stops, not at the end of a cycle.
    assert_ne!(tone(2 * RATE - 12), 0);
    assert_eq!(audio.usage().entries, 0, "half a track is not kept");
    let _ = std::fs::remove_dir_all(store.root());
}

#[test]
fn a_download_that_goes_quiet_is_given_up_on_after_the_readers_patience() {
    let (store, audio) = cache("stall");
    let data = wav(3 * RATE, tone);
    let (filler, bytes) = grow(&audio, "track", Some(data.len() as u64)).expect("starts");
    // A second of music arrives in a quarter of one; then nothing for five.
    let speed = Speed { stalls: Some((BYTES_PER_SECOND, Duration::from_secs(5))), ..Speed::of(4 * BYTES_PER_SECOND) };
    let fetching = download(data.clone(), filler, speed);
    // Long enough for the second that came to be played out first.
    let impatient = bytes.with_patience(Duration::from_millis(1_800));
    let session = Session::start();
    session.player.set_queue(vec![QueueItem::bytes(1, opener(impatient), Some("wav"))], 0, 0);
    let started = Instant::now();
    let (heard, events) = session.play_out(Duration::from_secs(20));
    assert!(started.elapsed() < Duration::from_millis(4_500), "given up on before the download woke: {:?}", started.elapsed());
    let error = events
        .iter()
        .find_map(|e| match e {
            PlayerEvent::TrackError { error, .. } => Some(error.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no error: {events:?}"));
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(error.message.contains("no data for"), "{error}");
    // The wait was made known before that.
    assert!(events.contains(&PlayerEvent::Buffering { waiting: true }), "{events:?}");
    assert_no_click(&heard, "a download that went quiet");
    let sounded = sounding(&heard);
    assert!(sounded > RATE as usize * 9 / 10 && sounded < RATE as usize * 13 / 10, "about the third that came: {sounded}");
    drop(fetching.join());
    let _ = std::fs::remove_dir_all(store.root());
}

#[test]
fn a_track_can_be_analysed_while_it_arrives() {
    let (store, audio) = cache("analyse");
    let data = wav(4 * RATE, tone);
    let (filler, bytes) = grow(&audio, "track", Some(data.len() as u64)).expect("starts");
    let item = QueueItem::bytes(1, opener(bytes), Some("wav"));
    let analyzer = Analyzer::new(RATE, None);
    analyzer.submit(AnalysisJob { id: 1, open: item.open.clone(), key: None, ends: None }, Urgency::Soon);
    let started = Instant::now();
    // A second and a third for it all to come.
    let fetching = download(data.clone(), filler, Speed::of(3 * BYTES_PER_SECOND));
    match analyzer.events().recv_timeout(Duration::from_secs(20)).expect("an answer") {
        AnalyzerEvent::Done { id: 1, analysis, from_cache: false } => {
            assert_eq!(analysis.profile.frames_total, u64::from(4 * RATE));
        }
        other => panic!("{other:?}"),
    }
    assert!(started.elapsed() >= Duration::from_millis(1_200), "it had to wait for the end: {:?}", started.elapsed());
    assert!(fetching.join().expect("fetched").kept);
    let _ = std::fs::remove_dir_all(store.root());
}
