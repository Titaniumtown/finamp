//! The player as a whole: queue, commands, events and position, pulled
//! through a manual output.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::sweeter::policy::TrackTag;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;
/// The limiter looks ahead, but its leading silence is not passed on: nothing is late.
const DELAY: usize = 0;
const PATIENCE: Duration = Duration::from_secs(5);

/// A 16-bit stereo WAV file: the left channel counts frames from `base`
/// (wrapping at 30000), the right channel holds `mark`.
fn wav(frames: u32, base: u32, mark: i16) -> Arc<[u8]> {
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
        v.extend_from_slice(&(((base + i) % 30_000) as i16).to_le_bytes());
        v.extend_from_slice(&mark.to_le_bytes());
    }
    v.into()
}

fn left(frame: u32) -> f32 {
    (frame % 30_000) as f32 / 32768.0
}

fn item(id: u64, bytes: Arc<[u8]>) -> QueueItem {
    QueueItem {
        id,
        open: Arc::new(move |rate| {
            let track = TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).map_err(|e| e.to_string())?;
            Ok(Box::new(FileSource::new(track, rate).map_err(|e| e.to_string())?) as Box<dyn PcmSource>)
        }),
        analysis: None,
        tag: TrackTag::default(),
        level: Default::default(),
        rate: None,
    }
}

fn player() -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    (Player::new(Box::new(output), PlayerOptions::default()).expect("starts"), pull)
}

/// Pulls `frames` of audio in device-sized pieces.
fn pull(from: &ManualPull, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for block in out.chunks_mut(480 * CHANNELS) {
        from.pull(block, PATIENCE);
    }
    out
}

/// What the player has reported, leaving out the plans for joins.
fn events(player: &Player) -> Vec<PlayerEvent> {
    player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })).collect()
}

#[test]
fn a_queue_plays_through_bit_for_bit() {
    let (player, out) = player();
    // Full-scale samples included: nothing may be turned down.
    let loud = wav(20_000, 29_990, i16::MIN);
    player.set_queue(vec![item(7, wav(50_000, 0, 1000)), item(8, loud), item(9, wav(10_000, 5, 3000))], 0, 0);
    let audio = pull(&out, 85_000);
    assert!(audio[..DELAY * CHANNELS].iter().all(|&s| s == 0.0));
    let at = |frame: usize| (audio[(DELAY + frame) * 2], audio[(DELAY + frame) * 2 + 1]);
    for i in 0..50_000 {
        assert_eq!(at(i), (left(i as u32), 1000.0 / 32768.0), "first track, frame {i}");
    }
    for i in 0..20_000 {
        assert_eq!(at(50_000 + i), (left(29_990 + i as u32), -1.0), "second track, frame {i}");
    }
    for i in 0..10_000 {
        assert_eq!(at(70_000 + i), (left(5 + i as u32), 3000.0 / 32768.0), "third track, frame {i}");
    }
    assert!(audio[(DELAY + 80_000) * 2..].iter().all(|&s| s == 0.0));
    let seen = events(&player);
    // The first track is the one to show as soon as the queue is set;
    // it has started when it is heard.
    let expected = [
        PlayerEvent::NowPlaying { id: 7, index: 0 },
        PlayerEvent::Started { id: 7, index: 0 },
        PlayerEvent::Ended { id: 7, index: 0 },
        PlayerEvent::Started { id: 8, index: 1 },
        PlayerEvent::NowPlaying { id: 8, index: 1 },
        PlayerEvent::Ended { id: 8, index: 1 },
        PlayerEvent::Started { id: 9, index: 2 },
        PlayerEvent::NowPlaying { id: 9, index: 2 },
        PlayerEvent::Ended { id: 9, index: 2 },
        PlayerEvent::QueueEnded,
    ];
    assert_eq!(seen, expected);
    let stats = player.stats();
    assert_eq!(stats.output.underrun_frames, 0);
    assert_eq!(stats.blocks, stats.plain_blocks, "every block was a plain copy");
}

#[test]
fn the_position_is_what_has_been_heard() {
    let (player, out) = player();
    player.set_queue(vec![item(1, wav(100_000, 0, 0)), item(2, wav(100_000, 0, 0))], 0, 0);
    pull(&out, 30_000);
    let p = player.position().expect("playing");
    assert_eq!((p.id, p.index, p.frame), (1, 0, 30_000 - DELAY as u64));
    pull(&out, 90_000);
    let p = player.position().expect("playing");
    assert_eq!((p.id, p.index, p.frame), (2, 1, 20_000 - DELAY as u64));
    assert!((p.seconds() - (20_000 - DELAY) as f64 / 48_000.0).abs() < 1e-9);
}

#[test]
fn pause_holds_the_position_and_resume_carries_on() {
    let (player, out) = player();
    player.set_queue(vec![item(1, wav(200_000, 0, 0))], 0, 0);
    pull(&out, 20_000);
    player.pause();
    while !player.is_paused() {
        std::thread::yield_now();
    }
    let faded = pull(&out, 4_800);
    assert!(faded[2_000 * 2..].iter().all(|&s| s == 0.0), "silent once the fade is over");
    let held = player.position().expect("paused").frame;
    assert!(pull(&out, 9_600).iter().all(|&s| s == 0.0));
    assert_eq!(player.position().expect("paused").frame, held);
    player.resume();
    while player.is_paused() {
        std::thread::yield_now();
    }
    let audio = pull(&out, 4_800);
    // After the fade-in the track carries on from where it stopped.
    let first = held as usize + DELAY;
    for i in 1_000..4_800 {
        assert_eq!(audio[i * 2], left((first + i - DELAY) as u32), "frame {i} after resuming");
    }
}

#[test]
fn a_seek_is_heard_at_once() {
    let (player, out) = player();
    player.set_queue(vec![item(1, wav(900_000, 0, 0))], 0, 0);
    pull(&out, 20_000);
    player.seek(600_000);
    // Give the command time to be taken.
    std::thread::sleep(Duration::from_millis(100));
    let audio = pull(&out, 9_600);
    // Within 200 ms of asking, what plays is from the target on, though a
    // second of the old position was buffered.
    let tail = audio[9_000 * 2];
    let frame = (tail * 32768.0).round() as u32;
    assert!((0..30_000).contains(&frame));
    let p = player.position().expect("playing");
    assert!((600_000..620_000).contains(&p.frame), "position {} after the seek", p.frame);
    assert_eq!(left(p.frame as u32 - 600), audio[9_000 * 2]);
}

#[test]
fn next_and_jump_move_through_the_queue() {
    let (player, out) = player();
    let queue = vec![item(1, wav(300_000, 0, 100)), item(2, wav(300_000, 0, 200)), item(3, wav(300_000, 0, 300))];
    player.set_queue(queue, 0, 0);
    pull(&out, 10_000);
    player.next();
    std::thread::sleep(Duration::from_millis(100));
    let audio = pull(&out, 9_600);
    assert_eq!(audio[9_000 * 2 + 1], 200.0 / 32768.0);
    assert_eq!(player.position().expect("playing").index, 1);
    player.jump(0);
    std::thread::sleep(Duration::from_millis(100));
    let audio = pull(&out, 9_600);
    assert_eq!(audio[9_000 * 2 + 1], 100.0 / 32768.0);
    player.stop();
    std::thread::sleep(Duration::from_millis(100));
    assert!(pull(&out, 9_600)[4_800 * 2..].iter().all(|&s| s == 0.0));
    let seen = events(&player);
    assert!(seen.contains(&PlayerEvent::NowPlaying { id: 2, index: 1 }));
    assert!(seen.contains(&PlayerEvent::Ended { id: 1, index: 0 }));
}

#[test]
fn a_track_that_cannot_be_opened_is_reported_and_skipped() {
    let (player, out) = player();
    let broken = QueueItem {
        id: 2,
        open: Arc::new(|_| Err("no such file".into())),
        analysis: None,
        tag: TrackTag::default(),
        level: Default::default(),
        rate: None,
    };
    player.set_queue(vec![item(1, wav(20_000, 0, 100)), broken, item(3, wav(20_000, 0, 300))], 0, 0);
    let audio = pull(&out, 45_000);
    assert_eq!(audio[(DELAY + 19_999) * 2 + 1], 100.0 / 32768.0);
    // The broken track costs at most a couple of blocks of silence.
    let gap = audio[(DELAY + 20_000) * 2..].chunks(2).position(|f| f[1] != 0.0).expect("the third track plays");
    assert!(gap <= 2048, "{gap} frames of silence");
    assert_eq!(audio[(DELAY + 20_000 + gap) * 2 + 1], 300.0 / 32768.0);
    let seen = events(&player);
    assert!(seen.contains(&PlayerEvent::TrackError { id: 2, index: 1, error: "no such file".into() }));
    assert!(seen.contains(&PlayerEvent::QueueEnded));
}

/// A source that gives nothing until it is let go.
struct Gated {
    inner: Box<dyn PcmSource>,
    open: Arc<AtomicBool>,
}

impl PcmSource for Gated {
    fn read(&mut self, out: &mut [f32]) -> usize {
        while !self.open.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(2));
        }
        self.inner.read(out)
    }
}

#[test]
fn a_slow_track_makes_playback_wait_not_glitch() {
    let (output, out) = ManualOutput::new(RATE);
    let player = Player::new(Box::new(output.paced()), PlayerOptions::default()).expect("starts");
    let gate = Arc::new(AtomicBool::new(true));
    let (bytes, for_open) = (wav(1_500_000, 0, 100), gate.clone());
    let slow = QueueItem {
        id: 1,
        open: Arc::new(move |rate| {
            let track = TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).map_err(|e| e.to_string())?;
            let inner = Box::new(FileSource::new(track, rate).map_err(|e| e.to_string())?);
            Ok(Box::new(Gated { inner, open: for_open.clone() }) as Box<dyn PcmSource>)
        }),
        analysis: None,
        tag: TrackTag::default(),
        level: Default::default(),
        rate: None,
    };
    player.set_queue(vec![slow], 0, 0);
    pull(&out, 10_000);
    // The source stops delivering. Everything decoded ahead still plays.
    std::thread::sleep(Duration::from_millis(500));
    gate.store(false, Ordering::Release);
    let mut seen = Vec::new();
    let mut block = vec![0.0f32; 480 * CHANNELS];
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !seen.contains(&PlayerEvent::Buffering { waiting: true }) {
        assert!(
            std::time::Instant::now() < deadline,
            "playback never reported waiting: {:?} {:?} {seen:?}",
            player.position(),
            player.stats()
        );
        out.pull(&mut block, Duration::from_millis(1));
        seen.extend(events(&player));
    }
    let heard = player.position().expect("waiting").frame;
    assert!(heard > 300_000, "about eight seconds were buffered, heard {heard}");
    // While waiting, the output is silent and the position stays put.
    // The output may be held, and then gives nothing to wait for.
    let mut silent = vec![0.0f32; 4_800 * CHANNELS];
    for block in silent.chunks_mut(480 * CHANNELS) {
        out.pull(block, Duration::from_millis(50));
    }
    assert!(silent[2_000 * 2..].iter().all(|&s| s == 0.0));
    let waiting_at = player.position().expect("waiting").frame;
    // Let it go again: playback picks up where it stopped.
    gate.store(true, Ordering::Release);
    assert_eq!(waiting_at, player.position().expect("waiting").frame);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !events(&player).contains(&PlayerEvent::Buffering { waiting: false }) {
        assert!(std::time::Instant::now() < deadline, "playback never started again");
        out.pull(&mut block, Duration::from_millis(1));
    }
    let audio = pull(&out, 48_000);
    let p = player.position().expect("playing");
    assert!(p.frame > waiting_at);
    let last = audio[47_999 * 2];
    assert_eq!(last, left(p.frame as u32 - 1));
    assert_eq!(player.stats().output.underrun_frames, 0);
}

/// A track that does not get going says so as well, but not at once: a
/// moment to start in is no wait.
#[test]
fn a_track_that_does_not_begin_is_reported_as_waited_for() {
    let (output, out) = ManualOutput::new(RATE);
    let player = Player::new(Box::new(output.paced()), PlayerOptions::default()).expect("starts");
    let gate = Arc::new(AtomicBool::new(false));
    let (bytes, for_open) = (wav(500_000, 0, 100), gate.clone());
    let mut slow = item(1, wav(10, 0, 100));
    slow.open = Arc::new(move |rate| {
        let track = TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).map_err(|e| e.to_string())?;
        let inner = Box::new(FileSource::new(track, rate).map_err(|e| e.to_string())?);
        Ok(Box::new(Gated { inner, open: for_open.clone() }) as Box<dyn PcmSource>)
    });
    let wait_for = |waiting: bool| {
        let since = std::time::Instant::now();
        let mut block = vec![0.0f32; 480 * CHANNELS];
        while !events(&player).contains(&PlayerEvent::Buffering { waiting }) {
            assert!(since.elapsed() < Duration::from_secs(10), "waiting: {waiting} never came");
            out.pull(&mut block, Duration::from_millis(1));
        }
        since.elapsed()
    };
    player.set_queue(vec![slow], 0, 0);
    assert!(wait_for(true) > Duration::from_millis(700), "too soon");
    // Sent elsewhere it is another start, and as slow.
    player.seek(50_000);
    wait_for(true);
    gate.store(true, Ordering::Release);
    wait_for(false);
}

#[test]
fn appending_after_the_end_carries_on() {
    let (player, out) = player();
    player.set_queue(vec![item(1, wav(10_000, 0, 100))], 0, 0);
    pull(&out, 15_000);
    assert!(events(&player).contains(&PlayerEvent::QueueEnded));
    let ended_at = player.position().expect("ended");
    assert_eq!(ended_at.index, 0);
    assert!((10_000..11_100).contains(&ended_at.frame), "stopped at {}", ended_at.frame);
    player.append(vec![item(2, wav(10_000, 0, 200))]);
    std::thread::sleep(Duration::from_millis(100));
    let audio = pull(&out, 9_600);
    assert_eq!(audio[5_000 * 2 + 1], 200.0 / 32768.0);
    assert!(events(&player).contains(&PlayerEvent::NowPlaying { id: 2, index: 1 }));
}

#[test]
fn leveling_turns_a_track_by_its_gain_and_leaves_others_alone() {
    use rustyamp::leveling::{LevelFacts, LevelMode, Leveling};
    let (output, out) = ManualOutput::new(RATE);
    let options = PlayerOptions { leveling: Leveling { mode: LevelMode::Track, ..Default::default() }, ..Default::default() };
    let player = Player::new(Box::new(output), options).expect("starts");
    let quiet = item(1, wav(20_000, 0, 8000)).with_level(LevelFacts { fixed_gain_db: Some(-6.0), ..Default::default() });
    // Nothing is known about the second track, so it plays as it is.
    player.set_queue(vec![quiet, item(2, wav(20_000, 0, 8000))], 0, 0);
    let audio = pull(&out, 41_000);
    let gain = 10f32.powf(-6.0 / 20.0);
    for i in (0..20_000).step_by(97) {
        assert_eq!(audio[(DELAY + i) * 2], left(i as u32) * gain, "leveled track, frame {i}");
        assert_eq!(audio[(DELAY + 20_000 + i) * 2], left(i as u32), "plain track, frame {i}");
    }
    assert_eq!(audio[(DELAY + 100) * 2 + 1], 8000.0 / 32768.0 * gain);
}

/// The right channel holds one value: what it comes out as shows the
/// gain it was played at.
fn right_gains(audio: &[f32], mark: f32) -> Vec<f32> {
    audio.chunks_exact(CHANNELS).map(|frame| frame[1] / (mark / 32768.0)).collect()
}

#[test]
fn leveling_changed_while_a_track_plays_is_heard_without_a_step() {
    use rustyamp::leveling::{LevelFacts, LevelMode, Leveling};
    let (player, out) = player();
    let quiet = item(1, wav(400_000, 0, 8000)).with_level(LevelFacts { fixed_gain_db: Some(-6.0), ..Default::default() });
    player.set_queue(vec![quiet], 0, 0);
    let before = right_gains(&pull(&out, 20_000), 8000.0);
    assert!(before.iter().all(|g| *g == 1.0), "without leveling the track plays as it is");
    player.set_leveling(Leveling { mode: LevelMode::Track, ..Default::default() });
    // What was already rendered for the output comes first.
    let after = right_gains(&pull(&out, 150_000), 8000.0);
    let gain = 10f32.powf(-6.0 / 20.0);
    assert!((after[after.len() - 1] - gain).abs() < 1e-6, "the track is turned down: {}", after[after.len() - 1]);
    let largest = after.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(largest < 0.01, "the gain glides: a step of {largest}");
    assert!(after.windows(2).all(|w| w[1] <= w[0] + 1e-6), "and only goes one way");
    player.set_leveling(Leveling::default());
    let back = right_gains(&pull(&out, 150_000), 8000.0);
    assert_eq!(back[back.len() - 1], 1.0, "and off again, the track is exactly as it is");
}

#[test]
fn a_gain_learnt_while_a_track_plays_is_taken_up_and_only_by_that_track() {
    use rustyamp::leveling::{LevelFacts, LevelMode, Leveling};
    let (output, out) = ManualOutput::new(RATE);
    let options = PlayerOptions { leveling: Leveling { mode: LevelMode::Track, ..Default::default() }, ..Default::default() };
    let player = Player::new(Box::new(output), options).expect("starts");
    let by_track = LevelFacts { track_gain_db: Some(-3.0), ..Default::default() };
    player.set_queue(vec![item(1, wav(400_000, 0, 8000)).with_level(by_track)], 0, 0);
    let before = right_gains(&pull(&out, 20_000), 8000.0);
    assert!((before[before.len() - 1] - 10f32.powf(-3.0 / 20.0)).abs() < 1e-6);
    // Another track's gain is nothing to this one.
    player.set_level(2, LevelFacts { track_gain_db: Some(-20.0), ..Default::default() });
    // Its album's, say, which came in late.
    player.set_level(1, LevelFacts { track_gain_db: Some(-9.0), ..Default::default() });
    let after = right_gains(&pull(&out, 150_000), 8000.0);
    assert!((after[after.len() - 1] - 10f32.powf(-9.0 / 20.0)).abs() < 1e-6, "ends at {}", after[after.len() - 1]);
    let largest = after.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(largest < 0.01, "the gain glides: a step of {largest}");
}

#[test]
fn the_equalizer_and_the_limiter_can_be_changed_while_playing() {
    use rustyamp::dsp::EqSettings;
    use rustyamp::leveling::{LevelFacts, LevelMode, Leveling};
    let (output, out) = ManualOutput::new(RATE);
    let options = PlayerOptions { leveling: Leveling { mode: LevelMode::Track, ..Default::default() }, ..Default::default() };
    let player = Player::new(Box::new(output), options).expect("starts");
    // Turned up until it is well past full scale.
    let loud = item(1, wav(1_300_000, 0, 30_000)).with_level(LevelFacts { fixed_gain_db: Some(6.0), ..Default::default() });
    player.set_queue(vec![loud], 0, 0);
    let limited = pull(&out, 60_000);
    assert!(limited.iter().all(|s| s.abs() <= 1.0), "the limiter holds it under full scale");
    player.set_limiter(false);
    let free = pull(&out, 150_000);
    let gain = 10f32.powf(6.0 / 20.0);
    let last = free.len() / CHANNELS - 1;
    assert!((free[last * CHANNELS + 1] - 30_000.0 / 32768.0 * gain).abs() < 1e-4, "without it the audio goes past full scale");
    // Nothing moved in time: the frame count in the left channel is
    // where it would have been.
    let frame = (60_000 + last) as u32;
    assert!((free[last * CHANNELS] - left(frame) * gain).abs() < 1e-4, "frame {frame}: {}", free[last * CHANNELS]);
    player.set_limiter(true);
    let held = pull(&out, 150_000);
    assert!(held[held.len() - 1] <= 1.0, "on again, it holds the track");
    // Back under full scale, where the limiter has nothing to do.
    player.set_leveling(Leveling::default());
    pull(&out, 150_000);
    let gain = 1.0;
    // A preamp and no bands: everything comes out at a quarter.
    player.set_equalizer(EqSettings { enabled: true, preamp_db: -12.0, bands: Vec::new() });
    let turned = pull(&out, 150_000);
    let last = turned.len() / CHANNELS - 1;
    let preamp = 10f32.powf(-12.0 / 20.0);
    let frame = (60_000 + 450_000 + last) as u32;
    assert!((turned[last * CHANNELS] - left(frame) * gain * preamp).abs() < 1e-4, "frame {frame}: {}", turned[last * CHANNELS]);
    let steps = turned.chunks_exact(CHANNELS).map(|f| f[1]).collect::<Vec<_>>();
    let largest = steps.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
    assert!(largest < 0.02, "the equalizer comes in without a step: {largest}");
    player.set_equalizer(EqSettings::default());
    pull(&out, 150_000);
    // Headroom: everything down by so much.
    player.set_headroom(-6.0);
    let lower = pull(&out, 150_000);
    let last = lower.len() / CHANNELS - 1;
    let headroom = 10f32.powf(-6.0 / 20.0);
    assert!((lower[last * CHANNELS + 1] - 30_000.0 / 32768.0 * headroom).abs() < 1e-5, "{}", lower[last * CHANNELS + 1]);
    player.set_headroom(0.0);
    let plain = pull(&out, 150_000);
    let last = plain.len() / CHANNELS - 1;
    assert_eq!(plain[last * CHANNELS], left((60_000 + 900_000 + last) as u32), "off again, the track is exactly as it is");
}

fn analysed(mut item: QueueItem, frames: u64, album: &str, track: u32) -> QueueItem {
    use rustyamp::analysis::TrackProfile;
    use rustyamp::cache::TrackAnalysis;
    let profile = TrackProfile { rate: RATE, frames_total: frames, ..Default::default() };
    item.analysis = Some(Arc::new(TrackAnalysis { profile, edges: Default::default() }));
    item.tag = TrackTag { album: Some(album.into()), disc: Some(1), track: Some(track), long_form: false };
    item
}

fn planned_overlaps(player: &Player) -> Vec<f32> {
    let mut overlaps = Vec::new();
    for event in player.events().try_iter() {
        if let PlayerEvent::JoinPlanned { plan, .. } = event {
            overlaps.push(plan.overlap);
        }
    }
    overlaps
}

#[test]
fn an_album_in_order_plays_gapless_and_a_mix_crossfades() {
    use rustyamp::fades::{FadeMode, FadeSettings};
    let fades = FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 0.5, ..Default::default() };
    let track = |id: u64, album: &str, number: u32| analysed(item(id, wav(96_000, 0, 100 * id as i16)), 96_000, album, number);

    let (output, out) = ManualOutput::new(RATE);
    let player = Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts");
    player.set_queue(vec![track(1, "one", 1), track(2, "one", 2), track(3, "one", 3)], 0, 0);
    let audio = pull(&out, 3 * 96_000 + 2_000);
    assert_eq!(planned_overlaps(&player), [0.0, 0.0]);
    // Each track runs to its last frame before the next begins.
    assert_eq!(audio[(DELAY + 95_999) * 2 + 1], 100.0 / 32768.0);
    assert_eq!(audio[(DELAY + 96_000) * 2 + 1], 200.0 / 32768.0);
    assert_eq!(audio[(DELAY + 191_999) * 2 + 1], 200.0 / 32768.0);
    assert_eq!(audio[(DELAY + 192_000) * 2 + 1], 300.0 / 32768.0);

    let (output, out) = ManualOutput::new(RATE);
    let player = Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts");
    player.set_queue(vec![track(1, "one", 4), track(2, "two", 7), track(3, "three", 2)], 0, 0);
    let audio = pull(&out, 3 * 96_000);
    assert_eq!(planned_overlaps(&player), [0.5, 0.5]);
    // Half a second before the first track's end the second is coming in.
    let mid = audio[(DELAY + 96_000 - 12_000) * 2 + 1] * 32768.0;
    // An equal-power crossfade: both at 0.707 in the middle.
    assert!((mid - 212.13).abs() < 1.0, "both tracks sound: {mid}");
}

#[test]
fn an_album_stays_gapless_with_other_tracks_in_the_queue() {
    use rustyamp::fades::{FadeMode, FadeSettings};
    let fades = FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 0.5, ..Default::default() };
    let track = |id: u64, album: &str, number: u32| analysed(item(id, wav(96_000, 0, 100 * id as i16)), 96_000, album, number);
    let (output, out) = ManualOutput::new(RATE);
    let player = Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts");
    // What an application says of such a queue.
    player.set_albums(Some(false));
    player.set_queue(
        vec![track(1, "one", 1), track(2, "one", 2), track(3, "two", 7), track(4, "one", 3), track(5, "one", 4)],
        0,
        0,
    );
    let audio = pull(&out, 5 * 96_000);
    assert_eq!(planned_overlaps(&player), [0.0, 0.5, 0.5, 0.0]);
    assert_eq!(audio[(DELAY + 95_999) * 2 + 1], 100.0 / 32768.0);
    assert_eq!(audio[(DELAY + 96_000) * 2 + 1], 200.0 / 32768.0);
}
