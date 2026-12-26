//! The classic ways of joining tracks, checked sample by sample through
//! the player: end to end with nothing changed, a plain crossfade, and
//! Sweet Fades (the tracks simply overlap).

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
/// The limiter looks ahead, but its leading silence is not passed on: nothing is late.
const DELAY: usize = 0;

/// What a track holds at `frame`: a count, so that any frame lost, repeated
/// or out of place shows.
fn counted(base: u32, frame: u32) -> i16 {
    ((base + frame) % 20_000) as i16 - 10_000
}

fn wav(samples: impl Iterator<Item = i16>) -> Arc<[u8]> {
    let pcm: Vec<i16> = samples.collect();
    let data_len = pcm.len() as u32 * 4;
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
    for s in pcm {
        v.extend_from_slice(&s.to_le_bytes());
        v.extend_from_slice(&s.to_le_bytes());
    }
    v.into()
}

/// A queue entry for `bytes`, analysed as `frames` long, dying away over
/// `fade_out` seconds and arriving over `fade_in`.
fn track(id: u64, bytes: Arc<[u8]>, frames: u64, fade_out: f32, fade_in: f32) -> QueueItem {
    let ramp = |t: f32| vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t }];
    let profile =
        TrackProfile { rate: RATE, frames_total: frames, start_ramp: ramp(fade_in), end_ramp: ramp(fade_out), ..Default::default() };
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

fn steady(id: u64, frames: u32, level: i16) -> QueueItem {
    track(id, wav((0..frames).map(|_| level)), u64::from(frames), 1.0, 1.0)
}

fn player(mode: FadeMode, crossfade_secs: f32) -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    let fades = FadeSettings { mode, crossfade_secs, max_fade_secs: 8.0, ..Default::default() };
    (Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts"), pull)
}

/// Plays the queue out. Returns the left channel with the limiter's delay
/// taken off, and the overlaps that were planned, in seconds.
fn play_out(player: &Player, out: &ManualPull) -> (Vec<f32>, Vec<f32>) {
    play_out_from(player, out, DELAY)
}

/// The same, taking `delay` frames off the start.
fn play_out_from(player: &Player, out: &ManualPull, delay: usize) -> (Vec<f32>, Vec<f32>) {
    let mut audio = Vec::new();
    let mut overlaps = Vec::new();
    let mut block = vec![0.0f32; 480 * CHANNELS];
    let mut ended = false;
    let mut after = 0;
    while after < 150 {
        out.pull(&mut block, if ended { Duration::from_millis(20) } else { Duration::from_secs(5) });
        audio.extend(block.chunks(CHANNELS).map(|f| {
            assert_eq!(f[0], f[1], "both channels carry the same");
            f[0]
        }));
        for event in player.events().try_iter() {
            match event {
                PlayerEvent::JoinPlanned { plan, .. } => overlaps.push(plan.overlap),
                PlayerEvent::QueueEnded => ended = true,
                PlayerEvent::TrackError { error, .. } => panic!("{error}"),
                _ => {}
            }
        }
        after += usize::from(ended);
        assert!(audio.len() < 60 * RATE as usize, "still playing after a minute");
    }
    assert!(audio[..delay].iter().all(|&s| s == 0.0));
    (audio.split_off(delay), overlaps)
}

fn sounding(audio: &[f32]) -> usize {
    audio.iter().rposition(|&s| s != 0.0).map_or(0, |i| i + 1)
}

fn as_float(sample: i16) -> f32 {
    f32::from(sample) / 32768.0
}

#[test]
fn off_joins_tracks_end_to_end_without_touching_a_sample() {
    let lengths = [50_000u32, 1, 30_001, 2_047, 70_000];
    let mut queue = Vec::new();
    let mut expected = Vec::new();
    for (i, &frames) in lengths.iter().enumerate() {
        let base = i as u32 * 3_001;
        queue.push(track(i as u64, wav((0..frames).map(|f| counted(base, f))), u64::from(frames), 2.0, 2.0));
        expected.extend((0..frames).map(|f| as_float(counted(base, f))));
    }
    let (player, out) = player(FadeMode::Off, 4.0);
    player.set_queue(queue, 0, 0);
    let (audio, overlaps) = play_out(&player, &out);
    assert!(overlaps.iter().all(|&o| o == 0.0), "{overlaps:?}");
    let differs = audio.iter().zip(&expected).position(|(a, b)| a != b);
    assert_eq!(differs, None, "every frame once, in order, unchanged: {:?}", differs.map(|i| (&audio[i.saturating_sub(3)..i + 4], &expected[i.saturating_sub(3)..i + 4])));
    assert!(audio[expected.len()..].iter().all(|&s| s == 0.0));
}

#[test]
fn a_crossfade_of_no_length_is_the_same_as_off() {
    let (a, b) = (wav((0..40_000).map(|f| counted(0, f))), wav((0..40_000).map(|f| counted(7, f))));
    let (player, out) = player(FadeMode::Crossfade, 0.0);
    player.set_queue(vec![track(1, a, 40_000, 1.0, 1.0), track(2, b, 40_000, 1.0, 1.0)], 0, 0);
    let (audio, _) = play_out(&player, &out);
    let expected: Vec<f32> =
        (0..40_000).map(|f| as_float(counted(0, f))).chain((0..40_000).map(|f| as_float(counted(7, f)))).collect();
    assert_eq!(&audio[..80_000], &expected[..]);
}

#[test]
fn a_crossfade_follows_the_equal_power_curves_frame_by_frame() {
    let (la, lb) = (9_000i16, 5_000i16);
    let (frames, fade) = (240_000u32, 96_000usize);
    let (player, out) = player(FadeMode::Crossfade, 2.0);
    player.set_queue(vec![steady(1, frames, la), steady(2, frames, lb)], 0, 0);
    let (audio, overlaps) = play_out(&player, &out);
    assert_eq!(overlaps, vec![2.0]);
    let start = frames as usize - fade;
    // Untouched up to the fade and after it.
    assert!(audio[..start].iter().all(|&s| s == as_float(la)), "first track alone, unchanged");
    assert!(audio[frames as usize..2 * frames as usize - fade].iter().all(|&s| s == as_float(lb)), "second alone");
    assert_eq!(sounding(&audio), 2 * frames as usize - fade, "the fade takes its length off the total");
    // Inside it: one falls as a cosine while the other rises as a sine, so
    // that the power of the two always adds up to that of one.
    let mut worst = 0.0f32;
    for (k, &got) in audio[start..frames as usize].iter().enumerate() {
        let turn = std::f32::consts::FRAC_PI_2 * k as f32 / fade as f32;
        let want = as_float(la) * turn.cos() + as_float(lb) * turn.sin();
        worst = worst.max((got - want).abs());
    }
    assert!(worst < 2e-5, "furthest from the curve: {worst}");
}

#[test]
fn a_crossfade_never_takes_more_than_half_a_track() {
    // A ten-second fade asked for between a one-second and a long track.
    let (player, out) = player(FadeMode::Crossfade, 10.0);
    player.set_queue(vec![steady(1, 240_000, 6_000), steady(2, 48_000, 6_000), steady(3, 240_000, 6_000)], 0, 0);
    let (audio, overlaps) = play_out(&player, &out);
    assert_eq!(overlaps, vec![0.5, 0.5]);
    assert_eq!(sounding(&audio), 240_000 + 48_000 + 240_000 - 2 * 24_000);
    // The middle of the short track is reached by neither fade.
    assert_eq!(audio[240_000], as_float(6_000));
}

#[test]
fn sweet_fades_lay_the_tracks_over_each_other_unchanged() {
    // The first dies away over two seconds and the second arrives over
    // one, by their analysis. The overlap is as long as the two take to
    // pass the crossing level, and neither track is turned down.
    let (la, lb) = (6_000i16, 3_000i16);
    let frames = 240_000u32;
    let (a, b) = (
        track(1, wav((0..frames).map(|_| la)), u64::from(frames), 2.0, 1.0),
        track(2, wav((0..frames).map(|_| lb)), u64::from(frames), 2.0, 1.0),
    );
    let (player, out) = player(FadeMode::Sweet, 4.0);
    player.set_queue(vec![a, b], 0, 0);
    let (audio, overlaps) = play_out(&player, &out);
    assert_eq!(overlaps.len(), 1);
    let overlap = (overlaps[0] * RATE as f32).round() as usize;
    assert!(overlap > 24_000 && overlap < 144_000, "overlap of {} s", overlaps[0]);
    let start = frames as usize - overlap;
    assert!(audio[..start].iter().all(|&s| s == as_float(la)));
    let both = as_float(la) + as_float(lb);
    assert!(audio[start..frames as usize].iter().all(|&s| (s - both).abs() < 1e-6), "the two simply add");
    assert!(audio[frames as usize..2 * frames as usize - overlap].iter().all(|&s| s == as_float(lb)));
    assert_eq!(sounding(&audio), 2 * frames as usize - overlap);
}

#[test]
fn changing_the_mode_before_a_join_plans_it_again() {
    let (player, out) = player(FadeMode::Crossfade, 1.0);
    player.set_queue(vec![steady(1, 144_000, 6_000), steady(2, 144_000, 6_000), steady(3, 144_000, 6_000)], 0, 0);
    // Off before the first join is reached, back to a crossfade for the
    // second.
    player.set_fades(FadeSettings { mode: FadeMode::Off, crossfade_secs: 1.0, max_fade_secs: 8.0, ..Default::default() });
    // The engine is up to a second ahead of what is pulled: past the first
    // join here, and well short of the second.
    let mut first = vec![0.0f32; 170_000 * CHANNELS];
    for piece in first.chunks_mut(480 * CHANNELS) {
        out.pull(piece, Duration::from_secs(5));
    }
    player.set_fades(FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 1.0, max_fade_secs: 8.0, ..Default::default() });
    let (rest, _) = play_out_from(&player, &out, 0);
    let audio: Vec<f32> = first.chunks(CHANNELS).map(|f| f[0]).chain(rest).skip(DELAY).collect();
    let audio = &audio[..];
    // Three three-second tracks, one join end to end, one one-second fade.
    assert_eq!(sounding(audio), 3 * 144_000 - 48_000);
    assert!(audio[..2 * 144_000 - 48_000].iter().all(|&s| s == as_float(6_000)), "nothing changes at the first join");
    let middle = audio[2 * 144_000 - 24_000];
    assert!((middle - as_float(6_000) * std::f32::consts::SQRT_2).abs() < 1e-4, "half way through the fade: {middle}");
}

#[test]
fn an_analysis_that_arrives_after_queueing_is_used_for_the_coming_join() {
    let frames = 240_000u32;
    let queue = || {
        let (mut a, mut b) = (steady(1, frames, 9_000), steady(2, frames, 5_000));
        let known = (a.analysis.take().unwrap(), b.analysis.take().unwrap());
        (vec![a, b], known)
    };
    // Without it the tracks join end to end.
    {
        let (player, out) = player(FadeMode::Crossfade, 2.0);
        let (items, _) = queue();
        player.set_queue(items, 0, 0);
        let (audio, overlaps) = play_out(&player, &out);
        assert_eq!(overlaps, vec![0.0]);
        assert_eq!(sounding(&audio), 2 * frames as usize);
    }

    // Given once the first is playing, the join is planned again.
    let (player, out) = player(FadeMode::Crossfade, 2.0);
    let (items, (a, b)) = queue();
    player.set_queue(items, 0, 0);
    let mut block = vec![0.0f32; 4_800 * CHANNELS];
    out.pull(&mut block, Duration::from_secs(5));
    player.set_analysis(1, a);
    player.set_analysis(2, b);
    player.set_analysis(77, Arc::new(TrackAnalysis { profile: Default::default(), edges: Default::default() }));
    let (audio, overlaps) = play_out_from(&player, &out, 0);
    assert_eq!(overlaps.last(), Some(&2.0), "planned: {overlaps:?}");
    // What was pulled before: the limiter's delay, then this much music.
    let before = 4_800 - DELAY;
    assert_eq!(sounding(&audio), 2 * frames as usize - 96_000 - before, "the fade takes its length off the total");
    assert_eq!(audio[frames as usize - 96_000 - before - 1], as_float(9_000));
    assert_eq!(audio[frames as usize - before], as_float(5_000));
}
