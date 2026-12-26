//! When the player says things: as the listener gets to them, not as the
//! engine renders them, which is up to a second earlier.

use std::sync::Arc;
use std::thread::sleep;
use std::time::Duration;

use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::sweeter::policy::TrackTag;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;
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


/// Waits until the player has reported `count` things, and returns all
/// it has reported so far.
fn reported(player: &Player, so_far: &mut Vec<PlayerEvent>, count: usize) -> Vec<PlayerEvent> {
    for _ in 0..500 {
        so_far.extend(events(player));
        if so_far.len() >= count {
            break;
        }
        sleep(Duration::from_millis(10));
    }
    so_far.clone()
}

/// Gives the engine time to say whatever it is going to say.
fn settle() {
    sleep(Duration::from_millis(150));
}

#[test]
fn the_next_track_is_reported_when_it_is_heard_and_not_when_it_is_rendered() {
    let (player, out) = player();
    player.set_queue(vec![item(1, wav(24_000, 0, 1)), item(2, wav(96_000, 0, 2))], 0, 0);
    // Half of the first track is heard. The engine is a second ahead by
    // now, well into the second track.
    pull(&out, 12_000);
    settle();
    let mut seen = Vec::new();
    assert_eq!(
        reported(&player, &mut seen, 2),
        vec![PlayerEvent::NowPlaying { id: 1, index: 0 }, PlayerEvent::Started { id: 1, index: 0 }]
    );
    // Up to ten milliseconds before the join: still nothing.
    pull(&out, 11_520);
    settle();
    assert_eq!(reported(&player, &mut seen, 2).len(), 2, "{seen:?}");
    // Across the join.
    pull(&out, 960);
    assert_eq!(
        reported(&player, &mut seen, 5)[2..],
        [
            PlayerEvent::Ended { id: 1, index: 0 },
            PlayerEvent::Started { id: 2, index: 1 },
            PlayerEvent::NowPlaying { id: 2, index: 1 },
        ]
    );
}

#[test]
fn the_end_of_the_queue_is_reported_when_the_last_of_it_has_been_taken() {
    let (player, out) = player();
    player.set_queue(vec![item(1, wav(24_000, 0, 1))], 0, 0);
    pull(&out, 23_520);
    settle();
    let mut seen = Vec::new();
    assert_eq!(reported(&player, &mut seen, 2).len(), 2, "the whole track is rendered, but not heard: {seen:?}");
    pull(&out, 960);
    assert_eq!(
        reported(&player, &mut seen, 4)[2..],
        [PlayerEvent::Ended { id: 1, index: 0 }, PlayerEvent::QueueEnded]
    );
}

#[test]
fn tracks_the_engine_had_rendered_ahead_are_not_reported_after_a_seek_back() {
    let (player, out) = player();
    // Two short tracks: within its second ahead the engine plays both to
    // the end and starts the third.
    player.set_queue(vec![item(1, wav(14_400, 0, 1)), item(2, wav(14_400, 0, 2)), item(3, wav(96_000, 0, 3))], 0, 0);
    pull(&out, 4_800);
    settle();
    player.seek(0);
    // The seek lands before more is pulled.
    settle();
    let audio = pull(&out, 4_800);
    settle();
    let mut seen = Vec::new();
    let said = reported(&player, &mut seen, 5);
    assert!(
        said.iter().all(|e| !matches!(
            e,
            PlayerEvent::Started { index: 1 | 2, .. }
                | PlayerEvent::NowPlaying { index: 1 | 2, .. }
                | PlayerEvent::Ended { index: 1 | 2, .. }
        )),
        "only the first track has been heard: {said:?}"
    );
    assert!(audio.chunks(2).all(|f| f[1] <= 1.0 / 32768.0), "and only the first track is playing");

    // From here the rest is reported as it comes.
    let before = said.len();
    pull(&out, 14_400 - 4_800 + 1_440);
    let said = reported(&player, &mut seen, before + 3);
    assert_eq!(
        said[before..],
        [
            PlayerEvent::Ended { id: 1, index: 0 },
            PlayerEvent::Started { id: 2, index: 1 },
            PlayerEvent::NowPlaying { id: 2, index: 1 },
        ],
        "{said:?}"
    );
}

#[test]
fn a_skip_reports_at_once_what_ends_and_what_to_show_and_the_start_when_it_is_heard() {
    let (player, out) = player();
    player.set_queue(vec![item(1, wav(96_000, 0, 1)), item(2, wav(96_000, 0, 2))], 0, 0);
    pull(&out, 4_800);
    let mut seen = Vec::new();
    reported(&player, &mut seen, 2);
    player.next();
    // Nothing more is pulled: the listener is at the skip.
    settle();
    assert_eq!(
        reported(&player, &mut seen, 4)[2..],
        [PlayerEvent::Ended { id: 1, index: 0 }, PlayerEvent::NowPlaying { id: 2, index: 1 }]
    );
    // The end of the first track fades out, then the second is heard. How
    // soon depends on the engine: what it had rendered ahead fills the
    // buffer, and the new track can only follow once that is dropped.
    let mut pulled = 0;
    while seen.len() < 5 && pulled < 4_800 {
        pull(&out, 480);
        pulled += 480;
        sleep(Duration::from_millis(20));
        seen.extend(events(&player));
    }
    assert_eq!(seen[4..], [PlayerEvent::Started { id: 2, index: 1 }], "after {pulled} frames");
}
