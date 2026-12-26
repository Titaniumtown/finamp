//! What happens when the audio device goes away, comes back, or is
//! replaced by one running at another rate. Played through an output that
//! stands in for the device and lets the test make these things happen.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analysis::{RampPoint, TrackProfile};
use rustyamp::cache::TrackAnalysis;
use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;
const PATIENCE: Duration = Duration::from_secs(5);
/// The limiter looks ahead, but its leading silence is not passed on: nothing is late.
const DELAY: usize = 0;

/// A 48 kHz WAV file whose left channel counts frames and whose right
/// channel holds `mark`.
fn wav(frames: u32, mark: i16) -> Arc<[u8]> {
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
        v.extend_from_slice(&((i % 30_000) as i16).to_le_bytes());
        v.extend_from_slice(&mark.to_le_bytes());
    }
    v.into()
}

fn left(frame: usize) -> f32 {
    (frame % 30_000) as f32 / 32768.0
}

fn track(id: u64, frames: u32, mark: i16) -> QueueItem {
    let bytes = wav(frames, mark);
    let ramp = vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t: 1.0 }];
    let profile =
        TrackProfile { rate: RATE, frames_total: u64::from(frames), start_ramp: ramp.clone(), end_ramp: ramp, ..Default::default() };
    QueueItem {
        id,
        open: Arc::new(move |rate| {
            let track = TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).map_err(|e| e.to_string())?;
            Ok(Box::new(FileSource::new(track, rate).map_err(|e| e.to_string())?) as Box<dyn PcmSource>)
        }),
        analysis: Some(Arc::new(TrackAnalysis { profile, edges: Default::default() })),
        tag: Default::default(),
        level: Default::default(),
        rate: None,
    }
}

fn player(mode: FadeMode) -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    let fades = FadeSettings { mode, crossfade_secs: 2.0, max_fade_secs: 8.0, ..Default::default() };
    (Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts"), pull)
}

/// Pulls `frames` of audio in device-sized pieces.
fn pull(from: &ManualPull, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for block in out.chunks_mut(480 * CHANNELS) {
        from.pull(block, PATIENCE);
    }
    out
}

/// Waits for an event that `wanted` picks out, collecting all that come.
fn wait_for(player: &Player, seen: &mut Vec<PlayerEvent>, what: &str, wanted: impl Fn(&PlayerEvent) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        seen.extend(player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })));
        if seen.iter().any(&wanted) {
            return;
        }
        assert!(Instant::now() < deadline, "no {what}: {seen:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Plays on until the queue ends and returns how many frames sounded.
fn play_out(player: &Player, out: &ManualPull, seen: &mut Vec<PlayerEvent>) -> usize {
    let mut sounded = 0;
    let mut pulled = 0;
    let mut quiet_since_end = 0;
    let mut block = vec![0.0f32; 480 * CHANNELS];
    while quiet_since_end < 100 {
        let ended = seen.contains(&PlayerEvent::QueueEnded);
        out.pull(&mut block, if ended { Duration::from_millis(10) } else { PATIENCE });
        for frame in block.chunks(CHANNELS) {
            pulled += 1;
            if frame[1] != 0.0 {
                sounded = pulled;
            }
        }
        seen.extend(player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })));
        quiet_since_end += usize::from(ended);
        assert!(pulled < 100 * RATE as usize, "still playing: {seen:?}");
    }
    sounded
}

fn count(seen: &[PlayerEvent], wanted: impl Fn(&PlayerEvent) -> bool) -> usize {
    seen.iter().filter(|e| wanted(e)).count()
}

#[test]
fn a_lost_device_holds_playback_and_its_return_carries_on_without_a_gap() {
    let (player, out) = player(FadeMode::Off);
    player.set_queue(vec![track(1, 400_000, 1000)], 0, 0);
    let before = pull(&out, 48_000);
    let mut seen = Vec::new();

    out.lose_device("unplugged");
    player.resume(); // any command makes the engine look now
    wait_for(&player, &mut seen, "report of the loss", |e| matches!(e, PlayerEvent::OutputLost { .. }));
    assert!(seen.contains(&PlayerEvent::OutputLost { message: "unplugged".into() }));
    assert!(!out.is_running());
    // Nothing is played and the position stays put, however long it lasts.
    let held = player.position().expect("still on the track");
    std::thread::sleep(Duration::from_millis(150));
    let mut nothing = vec![9.0f32; 480 * CHANNELS];
    assert!(!out.fill(&mut nothing));
    assert_eq!(player.position(), Some(held));

    // Lost again before it is back: said once only.
    out.lose_device("still unplugged");
    out.device_at(RATE);
    player.resume();
    wait_for(&player, &mut seen, "report of the return", |e| matches!(e, PlayerEvent::OutputRestored { .. }));
    assert_eq!(count(&seen, |e| matches!(e, PlayerEvent::OutputLost { .. })), 1);
    assert!(seen.contains(&PlayerEvent::OutputRestored { rate: RATE }));
    assert!(!seen.iter().any(|e| matches!(e, PlayerEvent::RateChanged { .. })));

    // The audio goes on from the very frame it stopped at, fading in
    // over 12 ms.
    let after = pull(&out, 48_000);
    let heard: Vec<f32> = before.iter().chain(&after).step_by(CHANNELS).copied().collect();
    for (i, &s) in heard[DELAY..].iter().enumerate() {
        let into_return = (i + DELAY).saturating_sub(48_000);
        if (i + DELAY) >= 48_000 && into_return < 576 {
            let gain = (into_return + 1) as f32 / 576.0;
            assert!((s - left(i) * gain).abs() < 1e-6, "frame {i}: {s} for {} at gain {gain}", left(i));
        } else {
            assert_eq!(s, left(i), "frame {i}");
        }
    }
    let sounded = play_out(&player, &out, &mut seen);
    assert_eq!(sounded + 96_000, 400_000 + DELAY);
    assert_eq!(count(&seen, |e| matches!(e, PlayerEvent::Ended { .. })), 1);
}

#[test]
fn a_device_at_another_rate_carries_on_from_the_same_moment() {
    let (player, out) = player(FadeMode::Off);
    player.set_queue(vec![track(1, 480_000, 1000)], 0, 0);
    pull(&out, 96_000);
    let mut seen = Vec::new();
    let was = player.position().expect("playing").seconds();
    assert!((was - 2.0).abs() < 0.02, "at {was} s");

    out.device_at(44_100);
    player.resume();
    wait_for(&player, &mut seen, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
    assert!(seen.contains(&PlayerEvent::RateChanged { rate: 44_100 }));
    assert_eq!(player.rate(), 44_100);
    // It was not lost, so it is not said to be back.
    assert!(!seen.iter().any(|e| matches!(e, PlayerEvent::OutputLost { .. } | PlayerEvent::OutputRestored { .. })));
    let now = player.position().expect("playing");
    assert_eq!(now.rate, 44_100);
    assert!((now.seconds() - was).abs() < 0.03, "was at {was} s, now at {} s", now.seconds());

    // The rest plays at the new rate: eight seconds of it.
    let sounded = play_out(&player, &out, &mut seen);
    let seconds = sounded as f64 / 44_100.0;
    assert!((seconds - 8.0).abs() < 0.05, "{seconds} s played after the change");
    assert_eq!(count(&seen, |e| matches!(e, PlayerEvent::Ended { .. })), 1);
    assert_eq!(count(&seen, |e| *e == PlayerEvent::QueueEnded), 1);

    // And back at the track's own rate the audio is exact again.
    player.set_queue(vec![track(2, 100_000, 1000)], 0, 0);
    out.device_at(RATE);
    player.resume();
    wait_for(&player, &mut seen, "change of rate", |e| *e == PlayerEvent::RateChanged { rate: RATE });
    let audio = pull(&out, 20_000);
    let first = audio.chunks(CHANNELS).position(|f| f[1] != 0.0).expect("audio");
    let start = (audio[first * CHANNELS] * 32768.0).round() as usize;
    assert!(start < 4_800, "carried on from frame {start}");
    for (i, frame) in audio.chunks(CHANNELS).skip(first).enumerate() {
        assert_eq!(frame[0], left(start + i), "frame {i} after the change");
    }
}

#[test]
fn a_device_that_returns_at_another_rate_is_reported_both_ways() {
    let (player, out) = player(FadeMode::Off);
    player.set_queue(vec![track(1, 480_000, 1000)], 0, 0);
    pull(&out, 48_000);
    let mut seen = Vec::new();
    out.lose_device("gone");
    player.resume();
    wait_for(&player, &mut seen, "report of the loss", |e| matches!(e, PlayerEvent::OutputLost { .. }));
    out.device_at(96_000);
    player.resume();
    wait_for(&player, &mut seen, "report of the return", |e| matches!(e, PlayerEvent::OutputRestored { .. }));
    assert!(seen.contains(&PlayerEvent::RateChanged { rate: 96_000 }));
    assert!(seen.contains(&PlayerEvent::OutputRestored { rate: 96_000 }));
    let now = player.position().expect("playing").seconds();
    assert!((now - 1.0).abs() < 0.03, "at {now} s");
    let sounded = play_out(&player, &out, &mut seen);
    assert!((sounded as f64 / 96_000.0 - 9.0).abs() < 0.05, "{sounded} frames after the return");
}

#[test]
fn commands_given_while_the_device_is_gone_are_carried_out() {
    let (player, out) = player(FadeMode::Off);
    player.set_queue(vec![track(1, 480_000, 1000), track(2, 480_000, 2000), track(3, 96_000, 3000)], 0, 0);
    pull(&out, 48_000);
    let mut seen = Vec::new();
    out.lose_device("gone");
    player.pause();
    wait_for(&player, &mut seen, "report of the loss", |e| matches!(e, PlayerEvent::OutputLost { .. }));
    player.next();
    player.seek_seconds(4.0);
    player.jump(2);
    player.seek(24_000);
    player.resume();
    wait_for(&player, &mut seen, "the last track", |e| matches!(e, PlayerEvent::NowPlaying { id: 3, .. }));
    assert!(player.position().is_some_and(|p| p.id == 3));
    out.device_at(RATE);
    player.resume();
    wait_for(&player, &mut seen, "report of the return", |e| matches!(e, PlayerEvent::OutputRestored { .. }));
    // The last track from half a second in is what plays, fading in.
    let audio = pull(&out, 9_600);
    let first = audio.chunks(CHANNELS).position(|f| f[1] != 0.0).expect("audio");
    let settled = first + 600;
    assert_eq!(audio[settled * CHANNELS + 1], 3000.0 / 32768.0, "the third track's mark");
    let start = (audio[settled * CHANNELS] * 32768.0).round() as usize - 600;
    assert!((24_000..24_000 + 2_400).contains(&start), "from frame {start}");
    let sounded = play_out(&player, &out, &mut seen);
    assert!(sounded + 9_600 <= 72_000 + DELAY + 2_400 && sounded + 9_600 >= 72_000 - 2_400, "{sounded} more frames");
    assert_eq!(count(&seen, |e| *e == PlayerEvent::QueueEnded), 1);
}

#[test]
fn a_change_of_device_in_the_middle_of_a_crossfade_loses_no_track() {
    for new_rate in [44_100, RATE] {
        let (player, out) = player(FadeMode::Crossfade);
        player.set_queue(vec![track(1, 240_000, 1000), track(2, 240_000, 2000), track(3, 240_000, 3000)], 0, 0);
        // Four seconds in, the first is fading into the second.
        pull(&out, 192_000 + 24_000);
        let mut seen = Vec::new();
        if new_rate == RATE {
            out.lose_device("gone");
        }
        out.device_at(new_rate);
        player.resume();
        wait_for(&player, &mut seen, "the output to be back", |e| {
            matches!(e, PlayerEvent::RateChanged { .. } | PlayerEvent::OutputRestored { .. })
        });
        let sounded = play_out(&player, &out, &mut seen);
        let seconds = sounded as f64 / f64::from(new_rate);
        // Fifteen seconds of music less two crossfades, of which four and
        // a half seconds had been played.
        assert!((seconds - 6.5).abs() < 0.6, "{seconds} s played after the change to {new_rate}");
        let ended: Vec<u64> =
            seen.iter().filter_map(|e| if let PlayerEvent::Ended { id, .. } = e { Some(*id) } else { None }).collect();
        assert!(ended.ends_with(&[2, 3]), "ended: {ended:?} of {seen:?}");
        assert_eq!(count(&seen, |e| matches!(e, PlayerEvent::Ended { id: 2, .. })), 1);
        assert_eq!(count(&seen, |e| *e == PlayerEvent::QueueEnded), 1);
        assert!(!seen.iter().any(|e| matches!(e, PlayerEvent::TrackError { .. })));
    }
}

#[test]
fn another_device_chosen_while_playing_carries_on_from_the_same_moment() {
    for new_rate in [RATE, 44_100] {
        let (player, out) = player(FadeMode::Off);
        player.set_queue(vec![track(1, 480_000, 1000)], 0, 0);
        pull(&out, 96_000);
        let mut seen = Vec::new();
        let was = player.position().expect("playing").seconds();
        out.choose_device_at(new_rate);
        player.resume();
        if new_rate != RATE {
            wait_for(&player, &mut seen, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
        } else {
            // Nothing says so when the rate stays: it has happened once
            // the engine has been round again.
            std::thread::sleep(Duration::from_millis(50));
        }
        let now = player.position().expect("playing").seconds();
        assert!((now - was).abs() < 0.03, "was at {was} s, now at {now} s");
        let sounded = play_out(&player, &out, &mut seen);
        let seconds = sounded as f64 / f64::from(new_rate);
        assert!((seconds - 8.0).abs() < 0.05, "{seconds} s played after the change to {new_rate}");
        assert!(!seen.iter().any(|e| matches!(e, PlayerEvent::OutputLost { .. } | PlayerEvent::OutputRestored { .. })));
        assert_eq!(count(&seen, |e| *e == PlayerEvent::QueueEnded), 1);
    }
}
