//! The output asked to run at the rate of what is played.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analysis::{RampPoint, TrackProfile};
use rustyamp::cache::TrackAnalysis;
use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem, RateMatching};
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;

/// The rate the output runs at when nothing is asked of it.
const OWN: u32 = 48_000;
const PATIENCE: Duration = Duration::from_secs(5);

/// A WAV file at `rate` whose left channel counts frames and whose right
/// channel holds `mark`.
fn wav(rate: u32, frames: u32, mark: i16) -> Arc<[u8]> {
    let data_len = frames * 4;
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
    for i in 0..frames {
        v.extend_from_slice(&((i % 30_000) as i16).to_le_bytes());
        v.extend_from_slice(&mark.to_le_bytes());
    }
    v.into()
}

fn left(frame: usize) -> f32 {
    (frame % 30_000) as f32 / 32768.0
}

/// A track of `seconds` at `rate`, which it says it has if `says`.
fn track(id: u64, rate: u32, seconds: u32, mark: i16, says: bool) -> QueueItem {
    let frames = rate * seconds;
    let bytes = wav(rate, frames, mark);
    let ramp = vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t: 1.0 }];
    let profile =
        TrackProfile { rate, frames_total: u64::from(frames), start_ramp: ramp.clone(), end_ramp: ramp, ..Default::default() };
    QueueItem {
        id,
        open: Arc::new(move |rate| {
            let track = TrackDecoder::open(Box::new(MemoryBytes(bytes.clone())), Some("wav")).map_err(|e| e.to_string())?;
            Ok(Box::new(FileSource::new(track, rate).map_err(|e| e.to_string())?) as Box<dyn PcmSource>)
        }),
        analysis: Some(Arc::new(TrackAnalysis { profile, edges: Default::default() })),
        tag: Default::default(),
        level: Default::default(),
        rate: says.then_some(rate),
    }
}

/// A player on an output that can be asked for 44.1 and 96 kHz.
fn player(mode: FadeMode, matching: RateMatching) -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(OWN);
    let output = output.with_rates(&[44_100, 96_000]);
    let fades = FadeSettings { mode, crossfade_secs: 1.0, max_fade_secs: 8.0, ..Default::default() };
    let options = PlayerOptions { fades, rate_matching: matching, ..Default::default() };
    (Player::new(Box::new(output), options).expect("starts"), pull)
}

fn gather(player: &Player, seen: &mut Vec<PlayerEvent>) {
    seen.extend(player.events().try_iter().filter(|e| !matches!(e, PlayerEvent::JoinPlanned { .. })));
}

fn wait_for(player: &Player, seen: &mut Vec<PlayerEvent>, what: &str, wanted: impl Fn(&PlayerEvent) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        gather(player, seen);
        if seen.iter().any(&wanted) {
            return;
        }
        assert!(Instant::now() < deadline, "no {what}: {seen:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Plays until the queue ends and returns every frame that sounded.
fn play_out(player: &Player, out: &ManualPull, seen: &mut Vec<PlayerEvent>) -> Vec<[f32; 2]> {
    let mut heard = Vec::new();
    let mut quiet_since_end = 0;
    let mut pulled = 0usize;
    let mut block = vec![0.0f32; 480 * CHANNELS];
    while quiet_since_end < 100 {
        let ended = seen.contains(&PlayerEvent::QueueEnded);
        out.pull(&mut block, if ended { Duration::from_millis(10) } else { Duration::from_millis(200) });
        // A block taken across a change of rate holds nothing: the
        // output was stopped for it.
        heard.extend(block.chunks(CHANNELS).filter(|f| f[1] != 0.0).map(|f| [f[0], f[1]]));
        pulled += 480;
        gather(player, seen);
        quiet_since_end += usize::from(ended);
        assert!(pulled < 200 * OWN as usize, "still playing: {seen:?}");
    }
    heard
}

fn mark(value: i16) -> f32 {
    f32::from(value) / 32768.0
}

/// The frames of the track marked `value`, checked to be all of its
/// `frames`, in order and untouched: nothing converted it, then.
fn exact(heard: &[[f32; 2]], value: i16, frames: usize) {
    let of: Vec<&[f32; 2]> = heard.iter().filter(|f| f[1] == mark(value)).collect();
    assert_eq!(of.len(), frames, "frames of the track marked {value}");
    for (i, frame) in of.iter().enumerate() {
        assert_eq!(frame[0], left(i), "frame {i} of the track marked {value}");
    }
}

fn rates(seen: &[PlayerEvent]) -> Vec<u32> {
    seen.iter().filter_map(|e| if let PlayerEvent::RateChanged { rate } = e { Some(*rate) } else { None }).collect()
}

fn order(seen: &[PlayerEvent]) -> Vec<String> {
    seen.iter()
        .filter_map(|e| match e {
            PlayerEvent::Started { id, .. } => Some(format!("start {id}")),
            PlayerEvent::Ended { id, .. } => Some(format!("end {id}")),
            PlayerEvent::RateChanged { rate } => Some(format!("rate {rate}")),
            PlayerEvent::QueueEnded => Some("done".into()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_track_begun_by_itself_plays_at_its_own_rate_untouched() {
    let (player, out) = player(FadeMode::Off, RateMatching::OnStart);
    let mut seen = Vec::new();
    player.set_queue(vec![track(1, 44_100, 2, 1000, true)], 0, 0);
    wait_for(&player, &mut seen, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
    assert_eq!(player.rate(), 44_100);
    let heard = play_out(&player, &out, &mut seen);
    exact(&heard, 1000, 88_200);
    assert_eq!(order(&seen), ["rate 44100", "start 1", "end 1", "done"]);
}

#[test]
fn off_the_output_keeps_its_own_rate() {
    let (player, out) = player(FadeMode::Off, RateMatching::Off);
    let mut seen = Vec::new();
    player.set_queue(vec![track(1, 44_100, 2, 1000, true)], 0, 0);
    let heard = play_out(&player, &out, &mut seen);
    assert!(rates(&seen).is_empty(), "{seen:?}");
    assert_eq!(player.rate(), OWN);
    let seconds = heard.len() as f64 / f64::from(OWN);
    assert!((seconds - 2.0).abs() < 0.01, "{seconds} s");
}

#[test]
fn a_rate_the_output_has_not_and_a_track_that_does_not_say_change_nothing() {
    let (player, out) = player(FadeMode::Off, RateMatching::EachTrack);
    let mut seen = Vec::new();
    // 88.2 kHz is not among the output's rates; the second does not say.
    player.set_queue(vec![track(1, 88_200, 1, 1000, true), track(2, 44_100, 1, 2000, false)], 0, 0);
    let heard = play_out(&player, &out, &mut seen);
    assert!(rates(&seen).is_empty(), "{seen:?}");
    assert_eq!(player.rate(), OWN);
    let seconds = heard.len() as f64 / f64::from(OWN);
    assert!((seconds - 2.0).abs() < 0.01, "{seconds} s");
    assert_eq!(order(&seen), ["start 1", "end 1", "start 2", "end 2", "done"]);
}

#[test]
fn each_track_that_follows_without_overlap_gets_its_rate_and_one_rate_joins_without_a_gap() {
    let (player, out) = player(FadeMode::Off, RateMatching::EachTrack);
    let mut seen = Vec::new();
    player.set_queue(
        vec![
            track(1, 44_100, 2, 1000, true),
            track(2, 96_000, 2, 2000, true),
            track(3, 96_000, 2, 3000, true),
            track(4, 48_000, 1, 4000, true),
        ],
        0,
        0,
    );
    let heard = play_out(&player, &out, &mut seen);
    // Every track whole and untouched at its own rate.
    exact(&heard, 1000, 88_200);
    exact(&heard, 2000, 192_000);
    exact(&heard, 3000, 192_000);
    exact(&heard, 4000, 48_000);
    // The two of one rate join frame to frame.
    let second_ends = heard.iter().rposition(|f| f[1] == mark(2000)).expect("second");
    assert_eq!(heard[second_ends + 1][1], mark(3000));
    assert_eq!(
        order(&seen),
        [
            "rate 44100", "start 1", "end 1", "rate 96000", "start 2", "end 2", "start 3", "end 3", "rate 48000",
            "start 4", "end 4", "done"
        ]
    );
}

#[test]
fn on_start_only_the_first_rate_is_taken_and_a_chosen_track_gets_its_own() {
    let (player, out) = player(FadeMode::Off, RateMatching::OnStart);
    let mut seen = Vec::new();
    player.set_queue(vec![track(1, 44_100, 1, 1000, true), track(2, 96_000, 1, 2000, true)], 0, 0);
    let heard = play_out(&player, &out, &mut seen);
    assert_eq!(rates(&seen), [44_100]);
    exact(&heard, 1000, 44_100);
    // The second is converted to the rate there is.
    let second = heard.iter().filter(|f| (f[1] - mark(2000)).abs() < 1e-3).count();
    assert!((second as f64 / 44_100.0 - 1.0).abs() < 0.01, "{second} frames of the second");

    // Chosen by hand, the second begins by itself.
    seen.clear();
    player.jump(1);
    wait_for(&player, &mut seen, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
    let heard = play_out(&player, &out, &mut seen);
    assert_eq!(rates(&seen), [96_000]);
    exact(&heard, 2000, 96_000);
}

#[test]
fn a_track_that_comes_in_under_the_one_before_keeps_the_rate_there_is() {
    let (player, out) = player(FadeMode::Crossfade, RateMatching::EachTrack);
    let mut seen = Vec::new();
    player.set_queue(vec![track(1, 44_100, 4, 1000, true), track(2, 96_000, 4, 2000, true)], 0, 0);
    let heard = play_out(&player, &out, &mut seen);
    assert_eq!(rates(&seen), [44_100]);
    assert_eq!(player.rate(), 44_100);
    // Eight seconds of music less the second they share.
    let seconds = heard.len() as f64 / 44_100.0;
    assert!((seconds - 7.0).abs() < 0.3, "{seconds} s");
    assert_eq!(order(&seen), ["rate 44100", "start 1", "start 2", "end 1", "end 2", "done"]);
}

#[test]
fn a_track_chosen_while_the_change_is_waited_for_is_the_one_that_plays() {
    let (player, out) = player(FadeMode::Off, RateMatching::EachTrack);
    let mut seen = Vec::new();
    player.set_queue(
        vec![track(1, 44_100, 1, 1000, true), track(2, 96_000, 1, 2000, true), track(3, 44_100, 1, 3000, true)],
        0,
        0,
    );
    wait_for(&player, &mut seen, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
    // Half of the first is taken; by then the engine has it rendered to
    // its end and waits for the listener to get there.
    let mut block = vec![0.0f32; 480 * CHANNELS];
    for _ in 0..46 {
        out.pull(&mut block, PATIENCE);
    }
    std::thread::sleep(Duration::from_millis(50));
    player.jump(2);
    let heard = play_out(&player, &out, &mut seen);
    exact(&heard, 3000, 44_100);
    assert!(!heard.iter().any(|f| f[1] == mark(2000)), "the second was heard");
    assert_eq!(rates(&seen), [44_100], "{seen:?}");
    assert!(!seen.iter().any(|e| matches!(e, PlayerEvent::Started { id: 2, .. })));
}

#[test]
fn turned_off_the_output_goes_back_to_its_own_rate_from_the_same_moment() {
    let (player, out) = player(FadeMode::Off, RateMatching::OnStart);
    let mut seen = Vec::new();
    player.set_queue(vec![track(1, 44_100, 4, 1000, true)], 0, 0);
    wait_for(&player, &mut seen, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
    let mut block = vec![0.0f32; 441 * CHANNELS];
    for _ in 0..200 {
        out.pull(&mut block, PATIENCE);
    }
    let was = player.position().expect("playing").seconds();
    assert!((was - 2.0).abs() < 0.02, "at {was} s");
    player.set_rate_matching(RateMatching::Off);
    wait_for(&player, &mut seen, "the output's own rate", |e| *e == PlayerEvent::RateChanged { rate: OWN });
    let now = player.position().expect("playing");
    assert_eq!(now.rate, OWN);
    assert!((now.seconds() - was).abs() < 0.03, "was at {was} s, now at {} s", now.seconds());
    let heard = play_out(&player, &out, &mut seen);
    let seconds = heard.len() as f64 / f64::from(OWN);
    assert!((seconds - 2.0).abs() < 0.05, "{seconds} s played after the change");
}

#[test]
fn the_queue_ends_when_the_track_waiting_for_its_rate_is_taken_out() {
    let (player, out) = player(FadeMode::Off, RateMatching::EachTrack);
    let mut seen = Vec::new();
    player.set_queue(vec![track(1, 44_100, 1, 1000, true), track(2, 96_000, 1, 2000, true)], 0, 0);
    wait_for(&player, &mut seen, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
    let mut block = vec![0.0f32; 480 * CHANNELS];
    for _ in 0..46 {
        out.pull(&mut block, PATIENCE);
    }
    player.signal();
    player.set_upcoming(Some(1), Vec::new());
    let heard = play_out(&player, &out, &mut seen);
    let rest = heard.iter().filter(|f| f[1] == mark(1000)).count();
    assert_eq!(rest, 44_100 - 46 * 480, "all of it is heard");
    assert_eq!(order(&seen), ["rate 44100", "start 1", "end 1", "done"]);
}
