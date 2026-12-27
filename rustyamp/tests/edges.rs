//! Transitions in awkward situations: tracks shorter than the fade, empty
//! tracks, lengths that were stated wrong, and commands arriving in the
//! middle of a transition. Nothing may hang, repeat, skip a track or get
//! loud; every track is started and ended exactly once.

use std::sync::Arc;
use std::time::Duration;

use rustyamp::analysis::{RampPoint, TrackProfile};
use rustyamp::cache::TrackAnalysis;
use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;

/// A WAV file holding `frames` of a steady level: `mark` on both channels.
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
    for _ in 0..frames {
        v.extend_from_slice(&mark.to_le_bytes());
        v.extend_from_slice(&mark.to_le_bytes());
    }
    v.into()
}

/// A track of `frames` at level `mark`, analysed as `stated` frames long
/// with one-second ramps at both ends (which Sweet Fades go by).
fn track(id: u64, frames: u32, stated: u64, mark: i16) -> QueueItem {
    let bytes = wav(frames, mark);
    let ramp = vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t: 1.0 }];
    let profile = TrackProfile {
        rate: RATE,
        frames_total: stated,
        start_ramp: ramp.clone(),
        end_ramp: ramp,
        ..Default::default()
    };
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

fn player(mode: FadeMode, crossfade_secs: f32) -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    let fades = FadeSettings { mode, crossfade_secs, max_fade_secs: crossfade_secs.max(1.0), ..Default::default() };
    (Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts"), pull)
}

struct Played {
    audio: Vec<f32>,
    events: Vec<PlayerEvent>,
}

/// Plays until the queue ends, calling `during` after every tenth of a
/// second pulled with the number of frames pulled so far.
fn play_out(player: &Player, out: &ManualPull, limit_secs: f32, mut during: impl FnMut(u64)) -> Played {
    let mut played = Played { audio: Vec::new(), events: Vec::new() };
    let mut block = vec![0.0f32; 4_800 * CHANNELS];
    let limit = (limit_secs * RATE as f32) as usize * CHANNELS;
    loop {
        for piece in block.chunks_mut(480 * CHANNELS) {
            out.pull(piece, Duration::from_secs(5));
        }
        played.audio.extend_from_slice(&block);
        played.events.extend(player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })));
        if played.events.contains(&PlayerEvent::QueueEnded) {
            // What was still buffered when the end was reported.
            for _ in 0..3 {
                out.pull(&mut block, Duration::from_millis(200));
                played.audio.extend_from_slice(&block);
            }
            played.events.extend(player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })));
            return played;
        }
        assert!(played.audio.len() < limit, "still playing after {limit_secs} s: {:?}", played.events);
        during((played.audio.len() / CHANNELS) as u64);
        // A command given there is taken when the engine's thread wakes,
        // and this loop takes audio as fast as memory can be copied, where
        // a device takes it at the pace it plays. Without a pause the two
        // race, and how much plays before the command depends on how
        // deeply the processor was asleep.
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Every track of `ids` started once and ended once, in order, and nothing
/// went wrong.
fn assert_each_once(played: &Played, ids: &[u64]) {
    let started: Vec<u64> =
        played.events.iter().filter_map(|e| if let PlayerEvent::Started { id, .. } = e { Some(*id) } else { None }).collect();
    let ended: Vec<u64> =
        played.events.iter().filter_map(|e| if let PlayerEvent::Ended { id, .. } = e { Some(*id) } else { None }).collect();
    assert_eq!(started, ids, "started: {:?}", played.events);
    assert_eq!(ended, ids, "ended: {:?}", played.events);
    assert!(!played.events.iter().any(|e| matches!(e, PlayerEvent::TrackError { .. })), "{:?}", played.events);
    assert_eq!(played.events.iter().filter(|e| **e == PlayerEvent::QueueEnded).count(), 1);
}

/// The audible length in frames: up to the last frame that is not silent.
fn sounding(audio: &[f32]) -> usize {
    audio.chunks(CHANNELS).rposition(|f| f[0] != 0.0).map_or(0, |i| i + 1)
}

/// The audio in short: the level of every 50th of a second, with runs of
/// the same level written once as "seconds:level".
fn outline(audio: &[f32]) -> String {
    let mut parts: Vec<(usize, String)> = Vec::new();
    for (i, piece) in audio.chunks(960 * CHANNELS).enumerate() {
        let label = format!("{:.2}", peak(piece) / LEVEL);
        if parts.last().map(|p| &p.1) != Some(&label) {
            parts.push((i, label));
        }
    }
    parts.iter().map(|(at, l)| format!("{:.2}:{l}", *at as f32 / 50.0)).collect::<Vec<_>>().join(" ")
}

fn peak(audio: &[f32]) -> f32 {
    audio.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// The most two of these tracks can add up to. A crossfade of two equal
/// steady levels peaks at 1.41 times one of them. Sweet Fades leave tracks
/// at full level where their analysis says they fade by themselves, which
/// these do not, so there the two simply add.
fn loudest(mode: FadeMode) -> f32 {
    match mode {
        FadeMode::Sweet | FadeMode::Sweeter => LEVEL * 2.02,
        _ => LEVEL * 1.5,
    }
}

/// A command takes effect a moment after it is given, and what plays
/// until then adds to the length: up to this many frames.
const LATE: usize = 12_000;

const MARK: i16 = 8000;
const LEVEL: f32 = 8000.0 / 32768.0;

#[test]
fn very_short_tracks_all_play_in_every_mode() {
    for mode in [FadeMode::Off, FadeMode::Crossfade, FadeMode::Sweet, FadeMode::Sweeter] {
        let (player, out) = player(mode, 2.0);
        // A tenth of a second each: far shorter than any fade.
        let queue: Vec<QueueItem> = (0..8).map(|i| track(i, 4_800, 4_800, MARK)).collect();
        player.set_queue(queue, 0, 0);
        let played = play_out(&player, &out, 20.0, |_| {});
        assert_each_once(&played, &[0, 1, 2, 3, 4, 5, 6, 7]);
        let frames = sounding(&played.audio);
        // No overlap may take more than half of either track.
        assert!((8 * 2_400..=8 * 4_800 + 1_000).contains(&frames), "{mode:?}: {frames} frames sounded");
        assert!(peak(&played.audio) <= loudest(mode), "{mode:?}: peak {}", peak(&played.audio));
    }
}

#[test]
fn a_track_shorter_than_the_fade_sits_between_two_long_ones() {
    for mode in [FadeMode::Crossfade, FadeMode::Sweet, FadeMode::Sweeter] {
        let (player, out) = player(mode, 3.0);
        let queue = vec![track(1, 192_000, 192_000, MARK), track(2, 24_000, 24_000, MARK), track(3, 192_000, 192_000, MARK)];
        player.set_queue(queue, 0, 0);
        let played = play_out(&player, &out, 30.0, |_| {});
        assert_each_once(&played, &[1, 2, 3]);
        let frames = sounding(&played.audio);
        assert!((192_000 + 192_000..=192_000 + 24_000 + 192_000 + 1_000).contains(&frames), "{mode:?}: {frames}");
        assert!(peak(&played.audio) <= loudest(mode), "{mode:?}: peak {}", peak(&played.audio));
    }
}

#[test]
fn empty_tracks_are_passed_over() {
    for mode in [FadeMode::Off, FadeMode::Crossfade] {
        let (player, out) = player(mode, 1.0);
        let queue = vec![
            track(1, 0, 0, MARK),
            track(2, 48_000, 48_000, MARK),
            track(3, 0, 0, MARK),
            track(4, 0, 0, MARK),
            track(5, 48_000, 48_000, MARK),
            track(6, 0, 0, MARK),
        ];
        player.set_queue(queue, 0, 0);
        let played = play_out(&player, &out, 20.0, |_| {});
        assert_each_once(&played, &[1, 2, 3, 4, 5, 6]);
        let frames = sounding(&played.audio);
        assert!((48_000 + 24_000..=96_000 + 6_000).contains(&frames), "{mode:?}: {frames}");
    }
}

#[test]
fn a_length_stated_wrong_does_not_break_the_join() {
    for mode in [FadeMode::Off, FadeMode::Crossfade, FadeMode::Sweet] {
        // The first track is a second shorter than its analysis says, the
        // second a second longer.
        let (player, out) = player(mode, 1.0);
        let queue = vec![track(1, 96_000, 144_000, MARK), track(2, 144_000, 96_000, MARK), track(3, 96_000, 96_000, MARK)];
        player.set_queue(queue, 0, 0);
        let played = play_out(&player, &out, 30.0, |_| {});
        assert_each_once(&played, &[1, 2, 3]);
        let frames = sounding(&played.audio);
        assert!((96_000 + 96_000 + 48_000..=96_000 + 144_000 + 96_000 + 2_000).contains(&frames), "{mode:?}: {frames}");
        assert!(peak(&played.audio) <= loudest(mode), "{mode:?}: {}", outline(&played.audio));
    }
}

#[test]
fn the_same_track_twice_crossfades_into_itself() {
    let (player, out) = player(FadeMode::Crossfade, 1.0);
    let one = track(1, 96_000, 96_000, MARK);
    let again = QueueItem { id: 2, ..one.clone() };
    player.set_queue(vec![one, again], 0, 0);
    let played = play_out(&player, &out, 20.0, |_| {});
    assert_each_once(&played, &[1, 2]);
    let frames = sounding(&played.audio);
    assert!((2 * 96_000 - 48_000 - 500..=2 * 96_000 - 48_000 + 1_500).contains(&frames), "{frames}");
}

/// Two three-second tracks with a one-second crossfade between them; the
/// transition runs from 2.0 s to 3.0 s of output.
fn crossfading_pair() -> (Player, ManualPull) {
    let (player, out) = player(FadeMode::Crossfade, 1.0);
    player.set_queue(vec![track(1, 144_000, 144_000, MARK), track(2, 144_000, 144_000, MARK / 2)], 0, 0);
    (player, out)
}

#[test]
fn pausing_in_the_middle_of_a_transition_resumes_it_where_it_was() {
    let (player, out) = crossfading_pair();
    let mut paused = false;
    let played = play_out(&player, &out, 30.0, |frames| {
        if !paused && frames >= 120_000 {
            paused = true;
            player.pause();
            while !player.is_paused() {
                std::thread::yield_now();
            }
            let mut quiet = vec![0.0f32; 24_000 * CHANNELS];
            // The output fades out over a few milliseconds first.
            out.fill(&mut quiet);
            let held = player.position();
            out.fill(&mut quiet);
            assert!(quiet.iter().all(|&s| s == 0.0), "silent while paused");
            assert_eq!(player.position(), held, "the position stays put");
            player.resume();
            while player.is_paused() {
                std::thread::yield_now();
            }
        }
    });
    assert!(paused);
    assert_each_once(&played, &[1, 2]);
    // The pause adds nothing and takes nothing away.
    let frames = sounding(&played.audio);
    assert!((240_000 - 1_500..=240_000 + 1_500).contains(&frames), "{frames} frames sounded");
}

#[test]
fn skipping_in_the_middle_of_a_transition_goes_to_the_incoming_track() {
    let (player, out) = crossfading_pair();
    let mut skipped = false;
    let played = play_out(&player, &out, 30.0, |frames| {
        // 2.3 s in: the first track is still the one shown.
        if !skipped && frames >= 110_400 {
            skipped = true;
            player.next();
        }
    });
    assert!(skipped);
    assert_each_once(&played, &[1, 2]);
    // The second track carries on from where it was, not from its start.
    let frames = sounding(&played.audio);
    assert!((240_000 - 3_000..=240_000 + LATE).contains(&frames), "{frames} frames sounded");
    let tail = &played.audio[(frames - 24_000) * 2..(frames - 12_000) * 2];
    assert!(tail.iter().all(|&s| (s - LEVEL / 2.0).abs() < 1e-4), "the second track alone at the end");
}

#[test]
fn seeking_during_and_around_a_transition() {
    // Back to before the transition, while it runs: it is called off and
    // planned again, and happens a second time.
    let (player, out) = crossfading_pair();
    let mut sought = false;
    let played = play_out(&player, &out, 30.0, |frames| {
        if !sought && frames >= 105_600 {
            sought = true;
            assert_eq!(player.position().map(|p| p.id), Some(1));
            player.seek(48_000);
        }
    });
    assert!(sought);
    let ended: Vec<u64> =
        played.events.iter().filter_map(|e| if let PlayerEvent::Ended { id, .. } = e { Some(*id) } else { None }).collect();
    assert_eq!(ended.last(), Some(&2), "{:?}", played.events);
    assert_eq!(played.events.iter().filter(|e| **e == PlayerEvent::QueueEnded).count(), 1, "{:?}", played.events);
    let frames = sounding(&played.audio);
    // 2.2 s played, then from 1 s of the first track to the end of both.
    assert!((105_600 + 192_000 - 3_000..=105_600 + 192_000 + LATE).contains(&frames), "{frames} frames sounded: {} {:?}", outline(&played.audio), played.events);
    assert!(peak(&played.audio) <= LEVEL * 1.5);

    // Late in the transition the second track is the one shown, and the
    // seek is in it.
    let (player, out) = crossfading_pair();
    let mut sought = false;
    let played = play_out(&player, &out, 30.0, |frames| {
        if !sought && frames >= 139_200 {
            sought = true;
            assert_eq!(player.position().map(|p| p.id), Some(2));
            player.seek(48_000);
        }
    });
    assert!(sought);
    let frames = sounding(&played.audio);
    assert!((139_200 + 96_000 - 3_000..=139_200 + 96_000 + LATE).contains(&frames), "{frames} frames sounded");

    // Forwards into the transition from before it.
    let (player, out) = crossfading_pair();
    let mut sought = false;
    let played = play_out(&player, &out, 30.0, |frames| {
        if !sought && frames >= 24_000 {
            sought = true;
            player.seek(120_000);
        }
    });
    assert_each_once(&played, &[1, 2]);
    let frames = sounding(&played.audio);
    assert!((24_000 + 120_000 - 3_000..=24_000 + 120_000 + LATE).contains(&frames), "{frames} frames sounded");

    // To the very end of the track, and far past it.
    for target in [144_000u64, 10_000_000] {
        let (player, out) = crossfading_pair();
        let mut sought = false;
        let played = play_out(&player, &out, 30.0, |frames| {
            if !sought && frames >= 24_000 {
                sought = true;
                player.seek(target);
            }
        });
        assert_each_once(&played, &[1, 2]);
        let frames = sounding(&played.audio);
        assert!((24_000 + 96_000..=24_000 + 144_000 + LATE).contains(&frames), "seek to {target}: {frames} frames");
    }
}

#[test]
fn commands_in_a_hurry_leave_the_player_in_order() {
    let (player, out) = player(FadeMode::Crossfade, 1.0);
    let queue: Vec<QueueItem> = (0..6).map(|i| track(i, 96_000, 96_000, MARK)).collect();
    player.set_queue(queue, 0, 0);
    let mut step = 0;
    let played = play_out(&player, &out, 60.0, |_| {
        step += 1;
        match step {
            2 => {
                player.next();
                player.next();
            }
            4 => {
                player.seek(90_000);
                player.pause();
                player.resume();
            }
            6 => {
                player.jump(1);
                player.seek(80_000);
                player.next();
            }
            8 => {
                player.pause();
                player.seek(1_000);
                player.next();
                player.resume();
            }
            _ => {}
        }
    });
    // Whatever order things happened in, it ends on the last track, once.
    assert_eq!(played.events.iter().filter(|e| **e == PlayerEvent::QueueEnded).count(), 1, "{:?}", played.events);
    let last_ended = played.events.iter().rev().find_map(|e| if let PlayerEvent::Ended { id, .. } = e { Some(*id) } else { None });
    assert_eq!(last_ended, Some(5), "{:?}", played.events);
    assert!(peak(&played.audio) <= LEVEL * 1.5, "peak {}: {}", peak(&played.audio), outline(&played.audio));
    assert!(!played.events.iter().any(|e| matches!(e, PlayerEvent::TrackError { .. })));
}

fn ended(played: &Played) -> Vec<u64> {
    played.events.iter().filter_map(|e| if let PlayerEvent::Ended { id, .. } = e { Some(*id) } else { None }).collect()
}

#[test]
fn a_seek_back_in_a_transition_does_not_show_the_track_it_calls_off() {
    let (player, out) = crossfading_pair();
    let mut block = vec![0.0f32; 480 * CHANNELS];
    // 2.2 s in: the second track sounds, and is shown from 2.5 s on.
    for _ in 0..220 {
        out.pull(&mut block, Duration::from_secs(5));
    }
    // The engine is past that.
    while player.stats().blocks * 1_024 < 125_000 {
        std::thread::sleep(Duration::from_millis(1));
    }
    player.seek(48_000);
    player.signal();
    let said: Vec<PlayerEvent> = player.events().try_iter().collect();
    assert!(!said.iter().any(|e| matches!(e, PlayerEvent::NowPlaying { id: 2, .. })), "{said:?}");
    assert_eq!(player.position().map(|p| p.id), Some(1));
}

#[test]
fn a_seek_to_the_end_and_back_while_paused_stays_in_the_track() {
    let (player, out) = player(FadeMode::Off, 1.0);
    let both = || (1..=2).map(|id| track(id, 144_000, 144_000, MARK)).collect();
    player.set_queue(both(), 0, 0);
    let mut block = vec![0.0f32; 480 * CHANNELS];
    for _ in 0..50 {
        out.pull(&mut block, Duration::from_secs(5));
    }
    player.pause();
    let mut place = |frame| {
        let blocks = player.stats().blocks;
        player.seek(frame);
        // Nothing is taken but what the jump drops, and the engine goes on.
        while player.stats().blocks == blocks {
            out.fill(&mut block);
            std::thread::sleep(Duration::from_millis(1));
        }
        player.signal();
        player.position().map(|place| (place.id, place.frame))
    };
    assert_eq!(place(144_000), Some((1, 144_000)));
    assert_eq!(place(48_000), Some((1, 48_000)));
}

#[test]
fn starting_the_playing_track_again_keeps_the_queue_in_order() {
    // Asked for while the next track is already coming in: both are cut,
    // the first starts over, and the three then play in order.
    let (player, out) = player(FadeMode::Crossfade, 1.0);
    let queue = vec![track(1, 144_000, 144_000, MARK), track(2, 144_000, 144_000, MARK), track(3, 144_000, 144_000, MARK)];
    player.set_queue(queue, 0, 0);
    let mut again = false;
    let played = play_out(&player, &out, 30.0, |frames| {
        if !again && frames >= 110_400 {
            again = true;
            player.jump(0);
        }
    });
    assert!(again);
    let ended = ended(&played);
    assert_eq!(ended[ended.len() - 3..], [1, 2, 3], "{:?}", played.events);
    assert!(ended.len() <= 5 && ended.iter().filter(|id| **id == 3).count() == 1, "{:?}", played.events);
    let frames = sounding(&played.audio);
    let whole = 110_400 + 3 * 144_000 - 2 * 48_000;
    assert!((whole - 3_000..=whole + LATE).contains(&frames), "{frames} frames sounded");
}

#[test]
fn skipping_while_the_last_track_fades_in_ends_the_queue() {
    let (player, out) = crossfading_pair();
    let mut skipped = false;
    let played = play_out(&player, &out, 30.0, |frames| {
        // 2.9 s in: the second, last track is the one shown.
        if !skipped && frames >= 139_200 {
            skipped = true;
            assert_eq!(player.position().map(|p| p.id), Some(2));
            player.next();
        }
    });
    assert!(skipped);
    // Both were sounding and both are reported as over, once.
    let mut ended = ended(&played);
    ended.sort_unstable();
    assert_eq!(ended, [1, 2], "{:?}", played.events);
    assert_eq!(played.events.iter().filter(|e| **e == PlayerEvent::QueueEnded).count(), 1);
    let frames = sounding(&played.audio);
    assert!((139_200..=139_200 + LATE).contains(&frames), "{frames} frames sounded");
}
