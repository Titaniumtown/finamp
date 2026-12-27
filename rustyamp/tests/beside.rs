//! Going over from one output to another that plays seconds ahead, in the
//! middle of the music: both are heard in one room, and there is no gap, no
//! dip and nothing twice.

use rustyamp::offload::{Behind, Offload, Track};
use rustyamp::output::{Output, SharedDrain};
use rustyamp::player::{Player, PlayerOptions, PowerUse, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RATE: f64 = 48_000.0;
/// How long audio takes through the ordinary output, in frames.
const DELAY: i64 = 5_300;

/// What is heard, frame by frame since the start, of one channel.
struct Room {
    since: Instant,
    heard: Mutex<Vec<f32>>,
    /// The other output's frame 0 is heard at this frame of the room.
    first: AtomicI64,
    given: AtomicI64,
    /// How far off the times are that the hardware gives, at most.
    off_by: AtomicI64,
    /// The hardware takes this long to begin, in milliseconds.
    begins_after: AtomicUsize,
    beside: AtomicBool,
    over: AtomicBool,
    starts: AtomicUsize,
}

impl Room {
    fn now(&self) -> f64 {
        self.since.elapsed().as_secs_f64() * RATE
    }
    fn plays(&self, at: i64, audio: &[f32]) {
        let mut heard = self.heard.lock().unwrap();
        let end = at.max(0) as usize + audio.len() / CHANNELS;
        if heard.len() < end {
            heard.resize(end, 0.0);
        }
        for (i, frame) in audio.chunks(CHANNELS).enumerate() {
            heard[at as usize + i] += frame[0];
        }
    }
    /// Different every time it is asked, and never the same way.
    fn error(&self) -> f64 {
        let most = self.off_by.load(Ordering::Acquire) as f64;
        (self.since.elapsed().subsec_nanos() % 1_000) as f64 / 500.0 * most - most
    }
}

struct Hardware {
    room: Arc<Room>,
    /// What it was given, when it began, and whether it is stopped.
    state: Mutex<(Vec<f32>, Option<i64>, bool)>,
}

impl Track for Hardware {
    fn write(&self, audio: &[f32], wait: bool) -> Result<usize, String> {
        loop {
            let mut state = self.state.lock().unwrap();
            if state.2 {
                return Ok(0);
            }
            let played = state.1.map_or(0, |at| (self.room.now() as i64 - at).max(0)) as usize;
            assert!(played <= state.0.len() / CHANNELS, "it ran dry");
            let n = (4 * RATE as usize + played - state.0.len() / CHANNELS).min(audio.len() / CHANNELS);
            if n > 0 || !wait {
                state.0.extend_from_slice(&audio[..n * CHANNELS]);
                return Ok(n);
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn start(&self) -> Result<(), String> {
        let after = self.room.begins_after.load(Ordering::Acquire) as f64 / 1_000.0 * RATE;
        self.state.lock().unwrap().1 = Some((self.room.now() + after) as i64);
        Ok(())
    }
    fn heard(&self) -> Option<u64> {
        let at = self.state.lock().unwrap().1?;
        let heard = self.room.now() - at as f64;
        (heard > 0.0).then_some((heard + self.room.error()).max(0.0) as u64)
    }
    fn halt(&self) {
        let mut state = self.state.lock().unwrap();
        if std::mem::replace(&mut state.2, true) {
            return;
        }
        if let Some(at) = state.1 {
            let n = ((self.room.now() as i64 - at).max(0) as usize).min(state.0.len() / CHANNELS);
            self.room.plays(at, &state.0[..n * CHANNELS]);
        }
    }
}

struct Both {
    room: Arc<Room>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    beside: Option<Offload>,
}

impl Both {
    fn end_ordinary(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

impl Output for Both {
    fn rate(&self) -> u32 {
        RATE as u32
    }
    fn start(&mut self, drain: SharedDrain) -> Result<(), String> {
        self.stop();
        self.stop = Arc::new(AtomicBool::new(false));
        let (room, stop) = (self.room.clone(), self.stop.clone());
        let begins = room.now() as i64;
        room.given.store(0, Ordering::Release);
        room.first.store(begins + DELAY, Ordering::Release);
        self.thread = Some(std::thread::spawn(move || {
            let mut block = vec![0.0; 960 * CHANNELS];
            for i in 0.. {
                let due = Duration::from_secs_f64((begins + i * 960) as f64 / RATE);
                std::thread::sleep(due.saturating_sub(room.since.elapsed()));
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let mut drain = drain.lock().unwrap();
                drain.set_latency_frames(DELAY as u64);
                drain.fill(&mut block);
                room.given.fetch_add(960, Ordering::AcqRel);
                drop(drain);
                room.plays(begins + DELAY + i * 960, &block);
            }
        }));
        Ok(())
    }
    fn stop(&mut self) {
        self.beside = None;
        self.end_ordinary();
        self.room.beside.store(false, Ordering::Release);
        self.room.over.store(false, Ordering::Release);
    }
    fn start_beside(&mut self, drain: SharedDrain) -> bool {
        let track = Hardware { room: self.room.clone(), state: Mutex::default() };
        let room = self.room.clone();
        let behind: Behind = Arc::new(move || {
            let heard = room.now() - room.first.load(Ordering::Acquire) as f64;
            Some(room.given.load(Ordering::Acquire) as f64 - heard + room.error())
        });
        let trouble = |message: String| panic!("{message}");
        self.beside = Some(Offload::start_beside(Arc::new(track), drain, RATE as u32, behind, trouble).unwrap());
        self.room.beside.store(true, Ordering::Release);
        self.room.starts.fetch_add(1, Ordering::AcqRel);
        true
    }
    fn end_beside(&mut self, over: bool) {
        if over {
            self.end_ordinary();
            self.room.over.store(true, Ordering::Release);
        } else {
            self.beside = None;
        }
        self.room.beside.store(false, Ordering::Release);
    }
}

/// Each frame says which it is, and there is never silence.
struct Counting(u64);

fn said(frame: u64) -> f32 {
    0.25 + frame as f32 / 8_388_608.0
}

impl PcmSource for Counting {
    fn read(&mut self, out: &mut [f32]) -> usize {
        for frame in out.chunks_exact_mut(CHANNELS) {
            frame.fill(said(self.0));
            self.0 += 1;
        }
        out.len() / CHANNELS
    }
    fn seek(&mut self, frame: u64) -> bool {
        self.0 = frame;
        true
    }
}

fn setup(begins_after: usize, off_by: i64) -> (Player, Arc<Room>) {
    let room = Arc::new(Room {
        since: Instant::now(),
        heard: Mutex::default(),
        first: AtomicI64::new(0),
        given: AtomicI64::new(0),
        off_by: AtomicI64::new(off_by),
        begins_after: AtomicUsize::new(begins_after),
        beside: AtomicBool::new(false),
        over: AtomicBool::new(false),
        starts: AtomicUsize::new(0),
    });
    let output = Both { room: room.clone(), stop: Arc::default(), thread: None, beside: None };
    let options = PlayerOptions {
        ahead_after: Duration::from_millis(300),
        rest_after: Some(Duration::from_millis(300)),
        limiter: false,
        ..Default::default()
    };
    let player = Player::new(Box::new(output), options).expect("starts");
    let track = QueueItem::source(1, Arc::new(|_| Ok(Box::new(Counting(0)) as Box<dyn PcmSource>)));
    player.set_queue(vec![track], 0, 0);
    player.set_power(PowerUse { in_sight: false, far_ahead: true });
    (player, room)
}

fn until(what: &str, test: impl Fn() -> bool) {
    let since = Instant::now();
    while !test() {
        assert!(since.elapsed() < Duration::from_secs(8), "waited for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn frame(player: &Player) -> i64 {
    player.position().expect("plays").frame as i64
}

/// That every frame of the track was heard in its place, give or take
/// `off_by`, with no gap and no dip on the way. Returns how many were.
fn check_whole(room: &Room, off_by: i64) -> usize {
    let heard = room.heard.lock().unwrap();
    let begins = heard.iter().position(|s| *s != 0.0).expect("something is heard");
    let ends = heard.iter().rposition(|s| *s != 0.0).unwrap();
    let place = |s: f32| ((s - 0.25) * 8_388_608.0).round() as i64;
    // Without the ends, where it fades.
    let heard = &heard[begins + 1_000..ends - 1_000];
    let first = place(heard[0]);
    let loud = |(i, s): (usize, &f32)| (s / said(first as u64 + i as u64) - 1.0).abs();
    let worst = heard.iter().enumerate().map(loud).fold(0.0, f32::max);
    let off = place(heard[heard.len() - 1]) - first - heard.len() as i64 + 1;
    println!("off by {off} frames in the end, of {}; by {:.2} % in loudness", heard.len(), worst * 100.0);
    assert!(off.abs() <= off_by, "off by {off}");
    assert!(worst < 0.06, "{worst}");
    heard.len()
}

#[test]
fn it_goes_over_in_the_middle_of_the_music_with_nothing_to_be_heard() {
    for begins_after in [40, 330] {
        let (player, room) = setup(begins_after, 0);
        until("the other to have taken over", || room.over.load(Ordering::Acquire));
        println!("over after {:?}", room.since.elapsed());
        std::thread::sleep(Duration::from_millis(700));
        assert!(player.stats().output.latency_frames > 2 * RATE as u64, "{:?}", player.stats());
        // The place that is shown is the one that is heard.
        let shown = frame(&player);
        player.pause();
        until("silence", || !room.over.load(Ordering::Acquire));
        let length = check_whole(&room, 3);
        let at = frame(&player);
        assert!((at - shown).abs() < 2_000, "shown {shown}, stopped at {at}");
        assert!((at - length as i64 - 2_000).abs() < 1_000, "{length} heard, stopped at {at}");
        assert_eq!(player.stats().output.underrun_frames, 0);
    }
}

#[test]
fn times_that_are_a_little_off_do_not_matter() {
    // Up to half a millisecond each.
    let (player, room) = setup(120, 24);
    until("the other to have taken over", || room.over.load(Ordering::Acquire));
    std::thread::sleep(Duration::from_millis(300));
    player.pause();
    until("silence", || !room.over.load(Ordering::Acquire));
    check_whole(&room, 50);
}

#[test]
fn times_that_make_no_sense_change_nothing() {
    let (player, room) = setup(120, 2_400);
    until("it to be tried", || room.starts.load(Ordering::Acquire) == 1);
    let since = Instant::now();
    until("it to be given up", || !room.beside.load(Ordering::Acquire));
    println!("given up after {:?}", since.elapsed());
    std::thread::sleep(Duration::from_millis(1_000));
    assert!(!room.over.load(Ordering::Acquire));
    assert_eq!(room.starts.load(Ordering::Acquire), 1, "it is not tried again");
    drop(player);
    check_whole(&room, 0);
}

#[test]
fn a_pause_at_any_moment_of_it_loses_nothing() {
    // Before, while and after the other takes over.
    let tries: Vec<_> = (0..48)
        .map(|i| {
            std::thread::spawn(move || {
                let (player, room) = setup(100, 0);
                until("it to be tried", || room.beside.load(Ordering::Acquire));
                std::thread::sleep(Duration::from_millis(330 + 12 * i));
                player.pause();
                std::thread::sleep(Duration::from_millis(500));
                let at = frame(&player);
                // What the ordinary output still held is heard after it.
                let heard = room.heard.lock().unwrap().iter().filter(|s| **s != 0.0).count() as i64;
                println!("{i}: {heard} heard, paused at {at}");
                // The rest is for a computer with much to do; less than
                // counting that delay twice would make.
                assert!((-1_000..DELAY + 4_000).contains(&(heard - at)), "{i}: {heard} heard, paused at {at}");
                player.resume();
                std::thread::sleep(Duration::from_millis(500));
                let on = frame(&player);
                assert!(on > at && on < at + 26_000, "{i}: from {at} on to {on}");
            })
        })
        .collect();
    let failed = tries.into_iter().filter_map(|t| t.join().err()).count();
    assert_eq!(failed, 0);
}
