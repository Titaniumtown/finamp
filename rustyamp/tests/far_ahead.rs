//! Audio handed over seconds ahead, to hardware that plays it by itself:
//! nothing is lost or heard twice on the way in and out, and pausing and
//! skipping stay immediate.

use rustyamp::dsp::EqSettings;
use rustyamp::offload::{Dropped, Offload, Track};
use rustyamp::output::{Output, OutputChange, SharedDrain};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, PowerUse, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::store::{Namespace, Store};
use rustyamp::CHANNELS;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RATE: u32 = 48_000;

/// Every sample heard, whichever way it was played, and what was going on.
#[derive(Default)]
struct Room {
    heard: Mutex<Vec<f32>>,
    ahead: AtomicBool,
    refuses: AtomicBool,
    opened: AtomicUsize,
    /// Loses a block when told that it is in sight again, as PipeWire does.
    skips: AtomicBool,
    lose: AtomicBool,
    unseen: AtomicBool,
    /// How long the hardware takes to begin, and since when nothing plays:
    /// that time is heard as silence.
    begins_after: Mutex<Duration>,
    misleads: AtomicBool,
    stopped: Mutex<Option<Instant>>,
    /// The hardware can drop audio from a frame on, and how often it did.
    can_drop: AtomicBool,
    dropped: AtomicUsize,
    /// Every stream that plays ahead stops working this long after its
    /// start; and that one has.
    breaks: AtomicBool,
    broke: AtomicBool,
    /// How far the ordinary way is behind, in frames.
    delay: AtomicUsize,
    starts: AtomicUsize,
}

impl Room {
    fn nothing_until(&self, now: Instant) {
        if let Some(since) = self.stopped.lock().unwrap().take() {
            let frames = (now.saturating_duration_since(since).as_secs_f64() * f64::from(RATE)) as usize;
            self.heard.lock().unwrap().extend(std::iter::repeat_n(0.0, frames * CHANNELS));
        }
    }
}

/// Hardware with room for so many frames, playing at the pace of time.
struct Hardware {
    room: Arc<Room>,
    holds: usize,
    state: Mutex<(Vec<f32>, Option<Instant>, bool)>,
}

impl Hardware {
    fn played(state: &(Vec<f32>, Option<Instant>, bool)) -> usize {
        let gone = state.1.map_or(0, |since| (Instant::now().saturating_duration_since(since).as_secs_f64() * f64::from(RATE)) as usize);
        gone.min(state.0.len() / CHANNELS)
    }
}

impl Track for Hardware {
    fn write(&self, audio: &[f32], wait: bool) -> Result<usize, String> {
        loop {
            let mut state = self.state.lock().unwrap();
            if state.2 {
                return Ok(0);
            }
            let free = self.holds - (state.0.len() / CHANNELS - Self::played(&state));
            let n = free.min(audio.len() / CHANNELS);
            if n > 0 || !wait {
                state.0.extend_from_slice(&audio[..n * CHANNELS]);
                return Ok(n);
            }
            if self.room.breaks.load(Ordering::Acquire) && Self::played(&state) > RATE as usize {
                return Err("it broke".into());
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn start(&self) -> Result<(), String> {
        let begins = Instant::now() + *self.room.begins_after.lock().unwrap();
        self.room.nothing_until(begins);
        self.state.lock().unwrap().1 = Some(begins);
        Ok(())
    }
    fn heard(&self) -> Option<u64> {
        let state = self.state.lock().unwrap();
        // To begin with it says what it has taken in, and not what is heard.
        let new = state.1.is_some_and(|since| Instant::now().saturating_duration_since(since) < Duration::from_millis(150));
        let frames = if new && self.room.misleads.load(Ordering::Acquire) { state.0.len() / CHANNELS } else { Self::played(&state) };
        state.1.map(|_| frames as u64)
    }
    fn can_drop(&self) -> bool {
        self.room.can_drop.load(Ordering::Acquire)
    }
    fn drop_from(&self, frame: u64) -> Dropped {
        let mut state = self.state.lock().unwrap();
        // As Android 17 does: a tenth of a second is played whatever comes.
        let safe = Self::played(&state) + RATE as usize / 10 + 960;
        if state.2 || safe > state.0.len() / CHANNELS || frame as usize * CHANNELS > state.0.len() {
            return Dropped::No;
        }
        if (frame as usize) < safe {
            return Dropped::NotBefore(safe as u64);
        }
        state.0.truncate(frame as usize * CHANNELS);
        self.room.dropped.fetch_add(1, Ordering::AcqRel);
        Dropped::Yes
    }
    fn halt(&self) {
        let mut state = self.state.lock().unwrap();
        if !std::mem::replace(&mut state.2, true) {
            let n = Self::played(&state) * CHANNELS;
            self.room.heard.lock().unwrap().extend_from_slice(&state.0[..n]);
        }
    }
}

/// An output with both ways of playing.
struct Both {
    room: Arc<Room>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    ahead: Option<Offload>,
}

impl Output for Both {
    fn rate(&self) -> u32 {
        RATE
    }
    fn start(&mut self, drain: SharedDrain) -> Result<(), String> {
        self.stop();
        self.stop = Arc::new(AtomicBool::new(false));
        let (room, stop) = (self.room.clone(), self.stop.clone());
        room.nothing_until(Instant::now());
        self.thread = Some(std::thread::spawn(move || {
            let mut block = vec![0.0; 480 * CHANNELS];
            let mut due = Instant::now();
            while !stop.load(Ordering::Acquire) {
                if room.lose.swap(false, Ordering::AcqRel) {
                    drain.lock().unwrap().fill(&mut [0.0; 2048 * CHANNELS]);
                }
                drain.lock().unwrap().set_latency_frames(room.delay.load(Ordering::Acquire) as u64);
                drain.lock().unwrap().fill(&mut block);
                room.heard.lock().unwrap().extend_from_slice(&block);
                due += Duration::from_millis(10);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        }));
        Ok(())
    }
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
            *self.room.stopped.lock().unwrap() = Some(Instant::now());
        }
        self.ahead = None;
        self.room.ahead.store(false, Ordering::Release);
    }
    fn poll(&mut self) -> Option<OutputChange> {
        self.room.broke.swap(false, Ordering::AcqRel).then_some(OutputChange::Rate(RATE))
    }
    fn known_as(&self) -> Option<String> {
        Some("the room".into())
    }
    fn in_sight(&mut self, seen: bool) {
        self.room.unseen.store(!seen, Ordering::Release);
        self.room.lose.store(seen && self.skips_into_sight(), Ordering::Release);
    }
    fn skips_into_sight(&self) -> bool {
        self.room.skips.load(Ordering::Acquire)
    }
    fn ready_far_ahead(&mut self) -> bool {
        self.room.opened.fetch_add(1, Ordering::AcqRel);
        !self.room.refuses.load(Ordering::Acquire)
    }
    fn take_back(&mut self) -> bool {
        self.ahead.as_ref().is_some_and(Offload::take_back)
    }
    fn go_on(&mut self) {
        if let Some(ahead) = &self.ahead {
            ahead.go_on();
        }
    }
    fn start_far_ahead(&mut self, drain: SharedDrain) -> Result<(), String> {
        let track = Hardware { room: self.room.clone(), holds: 4 * RATE as usize, state: Mutex::default() };
        let (room, engine) = (self.room.clone(), drain.clone());
        let trouble = move |message: String| {
            assert!(room.breaks.load(Ordering::Acquire), "{message}");
            room.broke.store(true, Ordering::Release);
            engine.lock().unwrap().wake_engine();
        };
        self.ahead = Some(Offload::start(Arc::new(track), drain, RATE, trouble)?);
        self.room.starts.fetch_add(1, Ordering::AcqRel);
        self.room.ahead.store(true, Ordering::Release);
        Ok(())
    }
}

/// Says in every sample which frame it is, with a silence of a quarter
/// second after each second.
struct Counting {
    at: u64,
    end: u64,
    sign: f32,
}

impl PcmSource for Counting {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let n = (out.len() / CHANNELS).min((self.end - self.at) as usize);
        for frame in out[..n * CHANNELS].chunks_exact_mut(CHANNELS) {
            let silent = self.at % 60_000 >= 48_000;
            frame[0] = if silent { 0.0 } else { self.sign * (0.1 + self.at as f32 / 8_388_608.0) };
            // Tells what has been faded from what has not.
            frame[1] = if silent { 0.0 } else { self.sign * 0.5 };
            self.at += 1;
        }
        n
    }
    fn seek(&mut self, frame: u64) -> bool {
        self.at = frame.min(self.end);
        true
    }
}

fn track(id: u64, secs: u64, sign: f32) -> QueueItem {
    let end = secs * u64::from(RATE);
    QueueItem::source(id, Arc::new(move |_| Ok(Box::new(Counting { at: 0, end, sign }) as Box<dyn PcmSource>)))
}

fn setup() -> (Player, Arc<Room>) {
    setup_knowing(None)
}

fn setup_knowing(known_outputs: Option<Arc<Namespace>>) -> (Player, Arc<Room>) {
    let room = Arc::new(Room::default());
    let output = Both { room: room.clone(), stop: Arc::default(), thread: None, ahead: None };
    let options = PlayerOptions {
        ahead_after: Duration::from_millis(200),
        rest_after: Some(Duration::from_millis(300)),
        limiter: false,
        known_outputs,
        ..Default::default()
    };
    (Player::new(Box::new(output), options).expect("starts"), room)
}

fn until(what: &str, mut test: impl FnMut() -> bool) {
    let since = Instant::now();
    while !test() {
        assert!(since.elapsed() < Duration::from_secs(8), "waited for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

const AWAY: PowerUse = PowerUse { in_sight: false, far_ahead: true };

/// The frames of the track that were heard at full level, in order.
fn frames(audio: &[f32]) -> Vec<u64> {
    let said = |s: f32| ((s.abs() - 0.1) * 8_388_608.0).round() as u64;
    audio.chunks(CHANNELS).filter(|f| f[1].abs() == 0.5).map(|f| said(f[0])).collect()
}

/// That the counting goes on, with nothing repeated and with nothing
/// missing but what is faded (a few milliseconds each time) or silent.
fn check_whole(heard: &[u64]) {
    for pair in heard.windows(2) {
        let step = pair[1] as i64 - pair[0] as i64;
        // The silences are 12 000 frames; a fade each side is 1 200.
        assert!(step == 1 || (1..=13_300).contains(&step), "from {} to {}", pair[0], pair[1]);
        let silent = pair[0] % 60_000 >= 46_700 || pair[1] % 60_000 <= 1_300;
        assert!(step <= 1_300 || silent, "{step} frames missing at {}", pair[0]);
    }
}

#[test]
fn nothing_is_lost_or_repeated_on_the_way_in_and_out() {
    let (player, room) = setup();
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    player.set_power(AWAY);
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    std::thread::sleep(Duration::from_millis(1500));
    // Four seconds are handed over, and the position is what is heard.
    let before = player.position().expect("plays").frame;
    std::thread::sleep(Duration::from_millis(500));
    let moved = player.position().expect("plays").frame - before;
    assert!((21_000..28_000).contains(&moved), "moved on by {moved}");
    assert!(player.stats().output.latency_frames > 2 * u64::from(RATE), "{:?}", player.stats());

    player.pause();
    until("back", || !room.ahead.load(Ordering::Acquire));
    let paused_at = player.position().expect("plays").frame;
    assert!((before + moved..before + moved + 9_600).contains(&paused_at), "paused at {paused_at}, was {before}+{moved}");
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(player.position().expect("plays").frame, paused_at, "it stays there");
    player.resume();
    std::thread::sleep(Duration::from_millis(700));
    let heard = frames(&room.heard.lock().unwrap());
    check_whole(&heard);
    assert_eq!(player.stats().output.underrun_frames, 0);
}

#[test]
fn it_goes_ahead_where_the_music_is_silent() {
    let (player, room) = setup();
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    player.set_power(AWAY);
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    let at = *frames(&room.heard.lock().unwrap()).last().unwrap();
    assert!((46_700..48_000).contains(&(at % 60_000)), "went ahead at {at}");
}

#[test]
fn a_skip_is_heard_at_once() {
    let (player, room) = setup();
    player.set_queue(vec![track(1, 60, 1.0), track(2, 60, -1.0)], 0, 0);
    player.set_power(AWAY);
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    std::thread::sleep(Duration::from_millis(500));
    player.next();
    let asked = Instant::now();
    until("the next track", || room.heard.lock().unwrap().iter().any(|s| *s < -0.05));
    assert!(asked.elapsed() < Duration::from_millis(400), "took {:?}", asked.elapsed());
    std::thread::sleep(Duration::from_millis(300));
    let heard = room.heard.lock().unwrap();
    let turn = heard.iter().position(|s| *s < 0.0).unwrap();
    assert!(heard[turn..].iter().all(|s| *s <= 0.0), "the old track is not heard again");
    assert_eq!(player.position().map(|p| p.id), Some(2));
}

#[test]
fn the_queue_is_played_to_its_end() {
    let (player, room) = setup();
    player.set_queue(vec![track(1, 3, 1.0), track(2, 3, -1.0)], 0, 0);
    player.set_power(AWAY);
    let began = Instant::now();
    let mut started = Vec::new();
    until("the end", || {
        for event in player.events().try_iter() {
            match event {
                PlayerEvent::Started { id, .. } => started.push((id, began.elapsed().as_secs_f32())),
                PlayerEvent::QueueEnded => return true,
                _ => {}
            }
        }
        false
    });
    assert_eq!(started.iter().map(|s| s.0).collect::<Vec<_>>(), [1, 2]);
    assert!((2.8..3.6).contains(&started[1].1), "said when it is heard: {started:?}");
    until("rest", || !room.ahead.load(Ordering::Acquire));
    let heard = room.heard.lock().unwrap();
    let second: Vec<f32> = heard.iter().copied().filter(|s| *s < 0.0).collect();
    let second = frames(&second);
    check_whole(&second);
    // Its last half second is one of the silences' neighbours: see Counting.
    assert!(*second.last().unwrap() > 3 * 48_000 - 1_300, "to {:?}", second.last());
}

#[test]
fn without_such_hardware_it_asks_once_and_plays_on() {
    let (player, room) = setup();
    room.refuses.store(true, Ordering::Release);
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    player.set_power(AWAY);
    std::thread::sleep(Duration::from_millis(2_800));
    assert_eq!(room.opened.load(Ordering::Acquire), 1);
    let heard = frames(&room.heard.lock().unwrap());
    check_whole(&heard);
    assert!(heard.len() > 90_000, "{}", heard.len());
}

#[test]
fn it_is_not_done_in_sight_or_when_not_allowed() {
    let (player, room) = setup();
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    player.set_power(PowerUse { in_sight: true, far_ahead: true });
    std::thread::sleep(Duration::from_millis(700));
    player.set_power(PowerUse { in_sight: false, far_ahead: false });
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(room.opened.load(Ordering::Acquire), 0);
    // A look at the application alone changes nothing; the equalizer does.
    player.set_power(AWAY);
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    player.set_power(PowerUse { in_sight: true, far_ahead: true });
    std::thread::sleep(Duration::from_millis(200));
    assert!(room.ahead.load(Ordering::Acquire));
    player.set_volume(0.5);
    until("back", || !room.ahead.load(Ordering::Acquire));
}

const HIDDEN: PowerUse = PowerUse { in_sight: false, far_ahead: false };

const SEEN: PowerUse = PowerUse { in_sight: true, far_ahead: false };

#[test]
fn an_output_that_skips_is_told_in_a_silence_and_nothing_is_lost() {
    let (player, room) = setup();
    room.skips.store(true, Ordering::Release);
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    std::thread::sleep(Duration::from_millis(200));
    player.set_power(HIDDEN);
    std::thread::sleep(Duration::from_millis(100));
    assert!(room.unseen.load(Ordering::Acquire), "going out of sight waits for nothing");
    player.set_power(SEEN);
    until("the change", || !room.unseen.load(Ordering::Acquire));
    let at = *frames(&room.heard.lock().unwrap()).last().unwrap();
    assert!((46_700..48_000).contains(&(at % 60_000)), "changed at {at}");
    std::thread::sleep(Duration::from_millis(1_100));
    let heard = frames(&room.heard.lock().unwrap());
    check_whole(&heard);
    assert!(heard.windows(2).any(|p| p[0] == 47_999 && p[1] == 60_000), "no sample is missing around it");
}

#[test]
fn an_output_that_skips_is_left_alone_until_silence_or_a_pause() {
    let (player, room) = setup();
    room.skips.store(true, Ordering::Release);
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    player.set_power(HIDDEN);
    std::thread::sleep(Duration::from_millis(200));
    player.set_power(SEEN);
    std::thread::sleep(Duration::from_millis(300));
    assert!(room.unseen.load(Ordering::Acquire));
    player.pause();
    until("the change", || !room.unseen.load(Ordering::Acquire));
}

/// The longest silence between music, of what was heard from sample `from`
/// on, in seconds. The track's own are a quarter of a second.
fn longest_silence(heard: &[f32]) -> f64 {
    let loud: Vec<usize> = heard.chunks(CHANNELS).enumerate().filter(|(_, f)| f[1] != 0.0).map(|(i, _)| i).collect();
    loud.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(0) as f64 / f64::from(RATE)
}

#[test]
fn the_silence_it_goes_ahead_in_is_as_long_as_it_was() {
    let (player, room) = setup();
    *room.begins_after.lock().unwrap() = Duration::from_millis(90);
    room.misleads.store(true, Ordering::Release);
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    let (mut lengths, mut from) = (Vec::new(), 0);
    for _ in 0..2 {
        player.set_power(AWAY);
        until("far ahead", || room.ahead.load(Ordering::Acquire));
        std::thread::sleep(Duration::from_millis(700));
        // Brings it back, and playback goes on.
        player.set_volume(1.0);
        until("back", || !room.ahead.load(Ordering::Acquire));
        let heard = room.heard.lock().unwrap();
        lengths.push(longest_silence(&heard[from..]));
        from = heard.len();
        drop(heard);
    }
    println!("{lengths:?}");
    assert!((lengths[0] - 0.25).abs() < 0.06, "{lengths:?}");
    assert!((lengths[1] - 0.25).abs() < 0.03, "how long it takes is known by now: {lengths:?}");
}

#[test]
fn music_is_never_interrupted_to_go_ahead() {
    /// Never silent for longer than a twentieth of a second.
    struct Restless(u64);
    impl PcmSource for Restless {
        fn read(&mut self, out: &mut [f32]) -> usize {
            for frame in out.chunks_exact_mut(CHANNELS) {
                frame.fill(if self.0 % 24_000 >= 21_600 { 0.0 } else { 0.5 });
                self.0 += 1;
            }
            out.len() / CHANNELS
        }
        fn seek(&mut self, frame: u64) -> bool {
            self.0 = frame;
            true
        }
    }
    let (player, room) = setup();
    let restless = QueueItem::source(1, Arc::new(|_| Ok(Box::new(Restless(0)) as Box<dyn PcmSource>)));
    player.set_queue(vec![restless], 0, 0);
    player.set_power(AWAY);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(room.starts.load(Ordering::Acquire), 0);
    let heard = room.heard.lock().unwrap().clone();
    let begins = heard.chunks(CHANNELS).position(|f| f[1] != 0.0).unwrap();
    let mut silent = (0, 0);
    for frame in heard[begins * CHANNELS..].chunks(CHANNELS) {
        silent.0 = if frame[1] == 0.0 { silent.0 + 1 } else { 0 };
        silent.1 = silent.1.max(silent.0);
    }
    assert!(silent.1 < 2_500, "{} frames of silence", silent.1);
}

#[test]
fn an_output_that_breaks_ahead_is_not_gone_back_to_over_and_over() {
    let (player, room) = setup();
    room.breaks.store(true, Ordering::Release);
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    player.set_power(AWAY);
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    until("it to break", || !room.ahead.load(Ordering::Acquire));
    let at = player.position().expect("plays").frame;
    std::thread::sleep(Duration::from_millis(2500));
    let moved = player.position().expect("plays").frame - at;
    assert!((100_000..140_000).contains(&moved), "it plays on: {moved}");
    assert_eq!(room.starts.load(Ordering::Acquire), 1);
    check_whole(&frames(&room.heard.lock().unwrap()));
}

#[test]
fn how_long_an_output_takes_to_begin_is_known_the_next_time() {
    let dir = std::env::temp_dir().join(format!("rustyamp-outputs-{}", std::process::id()));
    let kept = || Some(Arc::new(Store::new(&dir).namespace("outputs", 1, None)));
    let longest = |known| {
        let (player, room) = setup_knowing(known);
        *room.begins_after.lock().unwrap() = Duration::from_millis(130);
        player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
        player.set_power(AWAY);
        until("far ahead", || room.ahead.load(Ordering::Acquire));
        std::thread::sleep(Duration::from_millis(800));
        player.pause();
        until("silence", || !room.ahead.load(Ordering::Acquire));
        let heard = room.heard.lock().unwrap().clone();
        let begins = heard.chunks(CHANNELS).position(|f| f[1] != 0.0).unwrap();
        let sounds: Vec<usize> =
            heard.chunks(CHANNELS).enumerate().skip(begins).filter(|(_, f)| f[1] != 0.0).map(|(i, _)| i).collect();
        sounds.windows(2).map(|w| w[1] - w[0]).max().unwrap() as f64 / f64::from(RATE)
    };
    let (first, second) = (longest(kept()), longest(kept()));
    println!("a silence of 0.25 s was {first:.3} s, then {second:.3} s");
    let _ = std::fs::remove_dir_all(&dir);
    assert!((second - 0.25).abs() < 0.03, "{second}");
}

/// Far ahead, on hardware that can drop audio from a frame on.
fn setup_dropping(queue: Vec<QueueItem>) -> (Player, Arc<Room>) {
    let (player, room) = setup();
    room.can_drop.store(true, Ordering::Release);
    player.set_queue(queue, 0, 0);
    player.set_power(AWAY);
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    // The hardware is full, and has four seconds.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(player.stats().output.latency_frames > 3 * u64::from(RATE), "{:?}", player.stats());
    (player, room)
}

/// Everything heard, once it is stopped.
fn all_heard(player: &Player, room: &Room) -> Vec<f32> {
    assert!(room.ahead.load(Ordering::Acquire), "it stayed ahead");
    assert_eq!(player.stats().output.underrun_frames, 0);
    player.pause();
    until("silence", || !room.ahead.load(Ordering::Acquire));
    let heard = room.heard.lock().unwrap().clone();
    heard
}

/// The place in the track that each frame heard is from, whatever the
/// volume: the two channels keep their proportion.
fn places(audio: &[f32]) -> Vec<(u64, f32)> {
    let place = |f: &[f32]| ((f[0] / f[1] * 0.5 - 0.1) * 8_388_608.0).round() as u64;
    audio.chunks(CHANNELS).filter(|f| f[1].abs() > 0.05).map(|f| (place(f), f[1].abs() * 2.0)).collect()
}

/// That each place follows the one before, but for a few milliseconds
/// `cuts` times, and where the music itself is silent.
fn check_goes_on(places: &[(u64, f32)], cuts: usize) {
    let mut found = 0;
    for pair in places.windows(2) {
        let step = pair[1].0 as i64 - pair[0].0 as i64;
        // Quiet samples tell their place less exactly.
        let silent = pair[0].0 % 60_000 >= 46_700 && step < 13_300;
        if (step - 1).abs() > 60 && !silent {
            assert!(step.abs() < 1_300, "from {} to {}", pair[0].0, pair[1].0);
            found += 1;
        }
    }
    assert!(found <= cuts, "{found} cuts");
}

#[test]
fn a_change_of_volume_is_heard_at_once_and_it_stays_ahead() {
    let (player, room) = setup_dropping(vec![track(1, 60, 1.0)]);
    let at = player.position().expect("plays").frame;
    player.set_volume(0.5);
    until("the audio is taken back", || room.dropped.load(Ordering::Acquire) == 1);
    std::thread::sleep(Duration::from_millis(900));
    let places = places(&all_heard(&player, &room));
    check_goes_on(&places, 0);
    let first = places.iter().find(|(_, level)| *level < 0.55).expect("quieter").0;
    assert!((at..at + 48_000).contains(&first), "asked for at {at}, heard at {first}");
    // From one volume to the other without a step.
    let largest = places.windows(2).map(|w| (w[1].1 - w[0].1).abs()).fold(0.0, f32::max);
    println!("{} frames later, largest step {largest}", first - at);
    assert!(largest < 0.12 || places.windows(2).all(|w| (w[1].1 - w[0].1).abs() < 0.12), "{largest}");
}

#[test]
fn the_equalizer_is_heard_at_once_and_nothing_is_lost() {
    let (player, room) = setup_dropping(vec![track(1, 60, 1.0)]);
    let at = player.position().expect("plays").frame;
    player.set_equalizer(EqSettings { enabled: true, preamp_db: -6.0, bands: Vec::new() });
    until("the audio is taken back", || room.dropped.load(Ordering::Acquire) == 1);
    std::thread::sleep(Duration::from_millis(1100));
    let moved = player.position().expect("plays").frame - at;
    assert!((45_000..85_000).contains(&moved), "the position goes on: {moved}");
    let places = places(&all_heard(&player, &room));
    check_goes_on(&places, 1);
    let first = places.iter().find(|(_, level)| (level - 0.501).abs() < 0.005).expect("quieter").0;
    println!("{} frames later", first as i64 - at as i64);
    assert!((at..at + 48_000).contains(&first), "asked for at {at}, heard at {first}");
}

#[test]
fn skips_and_seeks_are_heard_at_once_and_it_stays_ahead() {
    let (player, room) = setup_dropping((1..=6).map(|id| track(id, 60, if id % 2 == 0 { -1.0 } else { 1.0 })).collect());
    let heard_id = || player.position().map(|p| p.id);
    let asked = Instant::now();
    player.next();
    until("the next track", || heard_id() == Some(2));
    println!("skipped in {:?}", asked.elapsed());
    std::thread::sleep(Duration::from_millis(700));
    player.seek(480_000);
    std::thread::sleep(Duration::from_millis(700));
    let at = player.position().expect("plays").frame;
    assert!((490_000..520_000).contains(&at), "at {at}");
    // One right after the other: whatever cannot be taken back in time
    // is dealt with as before.
    player.next();
    player.next();
    player.set_volume(0.5);
    until("the last one", || heard_id() == Some(4));
    std::thread::sleep(Duration::from_millis(500));
    assert!(room.dropped.load(Ordering::Acquire) >= 2);
    player.pause();
    until("silence", || !room.ahead.load(Ordering::Acquire));
    let heard = room.heard.lock().unwrap().clone();
    // The second track sounds within half a second of being asked for,
    // and nothing of what was dropped comes back.
    let signs: Vec<bool> = heard.chunks(CHANNELS).filter(|f| f[1].abs() > 0.1).map(|f| f[1] > 0.0).collect();
    let turns = signs.windows(2).filter(|w| w[0] != w[1]).count();
    assert!((1..=3).contains(&turns), "{turns} changes of track");
    assert_eq!(player.stats().output.underrun_frames, 0);
    // It begins at its very beginning, right after the one before.
    let begins = heard.chunks(CHANNELS).position(|f| f[1] < 0.0).unwrap();
    let gap = heard[..begins * CHANNELS].chunks(CHANNELS).rev().take_while(|f| f[1] == 0.0).count();
    println!("a gap of {gap} frames");
    assert!(frames(&heard[begins * CHANNELS..])[0] < 5, "{:?}", &frames(&heard[begins * CHANNELS..])[..3]);
    assert!(gap < 13_300, "{gap}");
}

#[test]
fn after_a_pause_it_goes_on_far_ahead_at_once_and_from_the_same_place() {
    let (player, room) = setup();
    *room.begins_after.lock().unwrap() = Duration::from_millis(90);
    player.set_queue(vec![track(1, 60, 1.0)], 0, 0);
    player.set_power(AWAY);
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    std::thread::sleep(Duration::from_millis(500));
    // Both a short pause, and one the output is let go of in.
    for pause in [50, 600] {
        player.pause();
        until("silence", || !room.ahead.load(Ordering::Acquire));
        std::thread::sleep(Duration::from_millis(pause));
        let paused_at = player.position().expect("plays").frame;
        let asked = Instant::now();
        player.resume();
        until("far ahead again", || room.ahead.load(Ordering::Acquire));
        assert!(asked.elapsed() < Duration::from_millis(150), "took {:?}", asked.elapsed());
        std::thread::sleep(Duration::from_millis(600));
        let moved = player.position().expect("plays").frame - paused_at;
        assert!((14_000..30_000).contains(&moved), "moved on by {moved}");
    }
    player.pause();
    until("silence", || !room.ahead.load(Ordering::Acquire));
    check_whole(&frames(&room.heard.lock().unwrap()));
    assert_eq!(player.stats().output.underrun_frames, 0);
}

/// A second of music and a second of silence, over and over.
struct Pausing(u64);

impl PcmSource for Pausing {
    fn read(&mut self, out: &mut [f32]) -> usize {
        for frame in out.chunks_exact_mut(CHANNELS) {
            frame.fill(if self.0 % 96_000 < 48_000 { 0.5 } else { 0.0 });
            self.0 += 1;
        }
        out.len() / CHANNELS
    }
}

#[test]
fn a_silence_it_comes_into_sight_in_is_as_long_as_it_was() {
    let (player, room) = setup();
    room.skips.store(true, Ordering::Release);
    let item = QueueItem::source(1, Arc::new(|_| Ok(Box::new(Pausing(0)) as Box<dyn PcmSource>)));
    player.set_queue(vec![item], 0, 0);
    player.set_power(HIDDEN);
    std::thread::sleep(Duration::from_millis(50));
    player.set_power(SEEN);
    until("the change", || !room.unseen.load(Ordering::Acquire));
    std::thread::sleep(Duration::from_millis(1_200));
    let length = longest_silence(&room.heard.lock().unwrap());
    println!("{length}");
    // The rig loses 2048 frames without a word, as an output may.
    assert!((0.94..1.03).contains(&length), "{length}");
}

/// Whether the track `id` was reported as playing.
fn shows(player: &Player, id: u64) -> bool {
    player.events().try_iter().any(|e| matches!(e, PlayerEvent::NowPlaying { id: shown, .. } if shown == id))
}

/// A player that was paused in its first track, and plays on out of sight.
fn resumed_far_ahead(secs: u64, begins_after: Duration, delay: usize, misleads: bool) -> (Player, Arc<Room>) {
    let (player, room) = setup();
    *room.begins_after.lock().unwrap() = begins_after;
    room.delay.store(delay, Ordering::Release);
    room.misleads.store(misleads, Ordering::Release);
    player.set_queue(vec![track(1, secs, 1.0), track(2, 60, -1.0)], 0, 0);
    std::thread::sleep(Duration::from_millis(300));
    player.pause();
    player.set_power(AWAY);
    std::thread::sleep(Duration::from_millis(700));
    player.resume();
    until("far ahead", || room.ahead.load(Ordering::Acquire));
    (player, room)
}

#[test]
fn a_wrong_first_count_does_not_cost_the_rest_of_the_track() {
    let (player, room) = resumed_far_ahead(2, Duration::from_millis(90), 0, true);
    until("word of the second", || {
        // Asking wakes the engine, as a decoder with more audio does.
        player.signal();
        shows(&player, 2)
    });
    std::thread::sleep(Duration::from_millis(500));
    // As the C interface does when the speed is set.
    player.set_speed(1.0, player.position().map(|place| place.frame));
    std::thread::sleep(Duration::from_millis(2_500));
    player.pause();
    std::thread::sleep(Duration::from_millis(300));
    let heard = room.heard.lock().unwrap().clone();
    let first: Vec<f32> = heard.chunks(CHANNELS).filter(|f| f[1] > 0.0).flatten().copied().collect();
    assert!(*frames(&first).last().unwrap() > 90_000);
}

#[test]
fn a_track_is_not_reported_early_once_it_plays_the_ordinary_way_again() {
    // An ordinary output that is 0.4 s behind.
    let (player, room) = resumed_far_ahead(3, Duration::from_millis(800), 19_200, false);
    std::thread::sleep(Duration::from_millis(1_500));
    player.set_volume(0.9);
    until("back", || !room.ahead.load(Ordering::Acquire));
    until("the second taken", || room.heard.lock().unwrap().iter().any(|s| *s < -0.05));
    let taken = Instant::now();
    until("word of the second", || shows(&player, 2));
    assert!(taken.elapsed() > Duration::from_millis(250), "{:?} after it was taken", taken.elapsed());
}

#[test]
fn a_track_that_is_reported_after_a_resume_out_of_sight_is_heard() {
    let (player, room) = setup();
    *room.begins_after.lock().unwrap() = Duration::from_millis(800);
    player.set_queue(vec![track(1, 2, 1.0), track(2, 60, -1.0)], 0, 0);
    std::thread::sleep(Duration::from_millis(200));
    player.pause();
    player.set_power(AWAY);
    std::thread::sleep(Duration::from_millis(700));
    player.resume();
    until("word of the second", || {
        player.events().try_iter().any(|e| matches!(e, PlayerEvent::NowPlaying { id: 2, .. }))
    });
    std::thread::sleep(Duration::from_millis(300));
    let place = player.position().unwrap();
    assert!(place.id == 2 && place.frame > 9_000, "{place:?}");
}
