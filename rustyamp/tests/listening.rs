//! What a listener sets while playing: speed with fades, pauses that
//! fade, falling asleep, spoken tracks, and what the signal path says.

use std::sync::Arc;
use std::time::Duration;

use rustyamp::analysis::TrackProfile;
use rustyamp::cache::TrackAnalysis;
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::leveling::{LevelFacts, LevelMode, Leveling};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::sparkle::SparkleSettings;
use rustyamp::speech::{SpeechControl, Spoken};
use rustyamp::speed::{SpeedControl, Speeded};
use rustyamp::sweeter::policy::TrackTag;
use rustyamp::sweeter::TrackEdges;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;

/// A tone on one channel and silence on the other, so that two tracks can
/// be told apart where they overlap.
struct Tone {
    channel: usize,
    at: u64,
    frames: u64,
}

impl PcmSource for Tone {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let n = ((out.len() / CHANNELS) as u64).min(self.frames - self.at) as usize;
        out[..n * CHANNELS].fill(0.0);
        for i in 0..n {
            let t = (self.at + i as u64) as f64 / f64::from(RATE);
            out[i * CHANNELS + self.channel] = ((std::f64::consts::TAU * 440.0 * t).sin() * 0.25) as f32;
        }
        self.at += n as u64;
        n
    }

    fn seek(&mut self, frame: u64) -> bool {
        self.at = frame.min(self.frames);
        true
    }
}

fn tone(id: u64, channel: usize, secs: u64, speed: &SpeedControl) -> QueueItem {
    let (frames, speed) = (secs * u64::from(RATE), speed.clone());
    let mut item = QueueItem::source(
        id,
        Arc::new(move |rate| {
            let (source, _) = Speeded::new(Box::new(Tone { channel, at: 0, frames }), rate, speed.clone());
            Ok(Box::new(source) as Box<dyn PcmSource>)
        }),
    );
    let profile = TrackProfile { rate: RATE, frames_total: frames, ..Default::default() };
    item.analysis = Some(Arc::new(TrackAnalysis { profile, edges: TrackEdges::default() }));
    item
}

/// A player that lets go of its output after a moment of silence, and
/// waits for it to do so, or not to.
fn resting_player() -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    let options = PlayerOptions { rest_after: Some(Duration::from_millis(150)), ..Default::default() };
    (Player::new(Box::new(output.paced()), options).expect("starts"), pull)
}

fn becomes(out: &ManualPull, open: bool) -> bool {
    let mut block = vec![0.0f32; 480 * CHANNELS];
    (0..200).any(|_| {
        out.fill(&mut block);
        std::thread::sleep(Duration::from_millis(5));
        out.is_open() == open
    })
}

fn player() -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    (Player::new(Box::new(output), PlayerOptions::default()).expect("starts"), pull)
}

fn pull(from: &ManualPull, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for block in out.chunks_mut(480 * CHANNELS) {
        from.pull(block, Duration::from_secs(5));
    }
    out
}

/// The loudest sample of a channel in each hundredth of a second.
fn levels(audio: &[f32], channel: usize) -> Vec<f32> {
    audio
        .chunks(480 * CHANNELS)
        .map(|c| c.chunks_exact(CHANNELS).fold(0.0f32, |p, f| p.max(f[channel].abs())))
        .collect()
}

/// When, in seconds, a channel is first and last heard.
fn heard(audio: &[f32], channel: usize) -> (f64, f64) {
    let levels = levels(audio, channel);
    let first = levels.iter().position(|l| *l > 0.004).expect("heard") as f64 / 100.0;
    let last = levels.iter().rposition(|l| *l > 0.004).expect("heard") as f64 / 100.0;
    (first, last)
}

#[test]
fn a_fade_falls_in_the_same_place_in_the_music_at_any_speed() {
    let fades = FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 4.0, ..Default::default() };
    let (mut starts, mut ends) = (Vec::new(), Vec::new());
    for speed in [1.0, 0.8, 1.25, 2.0] {
        let control = SpeedControl::new();
        control.set(speed);
        let (player, out) = player();
        player.set_fades(fades);
        player.set_speed(speed, None);
        player.set_queue(vec![tone(1, 0, 20, &control), tone(2, 1, 20, &control)], 0, 0);
        let audio = pull(&out, (36.2 / speed * f64::from(RATE)) as usize);
        let (first, second) = (heard(&audio, 0), heard(&audio, 1));
        println!("at {speed}: {first:?} {second:?}");
        // In the music's own time.
        starts.push(second.0 * speed);
        ends.push(first.1 * speed);
        assert!((second.1 * speed - 36.0).abs() < 0.2, "both tracks are played to their ends: {second:?}");
    }
    for (start, end) in starts.iter().zip(&ends) {
        assert!((start - starts[0]).abs() < 0.12, "the second comes in at {starts:?}");
        assert!((end - ends[0]).abs() < 0.12, "the first goes out at {ends:?}");
    }
    assert!((starts[0] - 16.0).abs() < 0.3 && (ends[0] - 20.0).abs() < 0.3, "{starts:?} {ends:?}");
}

#[test]
fn a_speed_changed_while_playing_plans_the_fade_anew() {
    let control = SpeedControl::new();
    let (player, out) = player();
    player.set_fades(FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 4.0, ..Default::default() });
    player.set_queue(vec![tone(1, 0, 20, &control), tone(2, 1, 20, &control)], 0, 0);
    pull(&out, 10 * RATE as usize);
    control.set(2.0);
    // 10 seconds in, which is 5 at the new speed.
    player.set_speed(2.0, Some(5 * u64::from(RATE)));
    // Answered once the engine has done that: a pull here takes no time,
    // and would run ahead of it.
    player.signal().expect("plays");
    let audio = pull(&out, 13 * RATE as usize);
    let (first, second) = (heard(&audio, 0), heard(&audio, 1));
    // What was rendered ahead is dropped, so it follows at once: six
    // seconds of music to the fade are three.
    assert!((second.0 - 3.0).abs() < 0.2, "the next comes in after {second:?}");
    assert!((first.1 - 5.0).abs() < 0.2, "and this one ends after {first:?}");
    let overlaps: Vec<f32> = player
        .events()
        .try_iter()
        .filter_map(|e| if let PlayerEvent::JoinPlanned { plan, .. } = e { Some(plan.overlap) } else { None })
        .collect();
    assert_eq!(overlaps.last().copied(), Some(2.0), "{overlaps:?}");
}

#[test]
fn a_pause_fades_out_and_nothing_is_lost_or_heard_twice() {
    let control = SpeedControl::new();
    let (player, out) = player();
    player.set_pause_fades(0.3, 0.2);
    player.set_queue(vec![tone(1, 0, 60, &control)], 0, 0);
    pull(&out, 24_000);
    let before = player.position().expect("plays").frame;
    player.pause();
    while !player.is_paused() {
        std::thread::yield_now();
    }
    // Pulled in one piece longer than the fade.
    let mut block = vec![0.0f32; 48_000 * CHANNELS];
    out.pull(&mut block, Duration::from_secs(5));
    let fading = levels(&block, 0);
    assert!(fading[0] > 0.2 && fading[10] < 0.2 && fading[25] < 0.02, "it fades over 300 ms: {:?}", &fading[..32]);
    assert!(fading[31..].iter().all(|l| *l == 0.0));
    assert!(fading.windows(2).all(|w| w[1] <= w[0] + 0.002));
    let held = player.position().expect("paused").frame;
    assert!((held - before).abs_diff(14_400) <= 2, "what faded was played, and no more: {}", held - before);
    pull(&out, 9_600);
    assert_eq!(player.position().expect("paused").frame, held);
    player.resume();
    while player.is_paused() {
        std::thread::yield_now();
    }
    let back = levels(&pull(&out, 24_000), 0);
    assert!(back[2] < 0.05 && back[10] < 0.2 && back[22] > 0.24, "and back in over 200 ms: {:?}", &back[..24]);
}

#[test]
fn the_start_of_a_track_is_not_faded_in_by_a_resume() {
    let control = SpeedControl::new();
    let (player, out) = player();
    player.set_pause_fades(0.3, 0.5);
    player.pause();
    while !player.is_paused() {
        std::thread::yield_now();
    }
    player.set_queue(vec![tone(1, 0, 20, &control)], 0, 0);
    let mut block = vec![0.0f32; 4_800 * CHANNELS];
    out.fill(&mut block);
    assert!(block.iter().all(|s| *s == 0.0), "nothing sounds while paused");
    player.resume();
    while player.is_paused() {
        std::thread::yield_now();
    }
    let audio = levels(&pull(&out, 9_600), 0);
    assert!(audio[3] > 0.24, "full at once: {audio:?}");
}

#[test]
fn falling_asleep_fades_while_playback_goes_on() {
    let control = SpeedControl::new();
    let (player, out) = player();
    player.set_queue(vec![tone(1, 0, 60, &control)], 0, 0);
    pull(&out, 24_000);
    player.fade(0.0, 4.0);
    std::thread::sleep(Duration::from_millis(50));
    let audio = levels(&pull(&out, 5 * RATE as usize), 0);
    assert!(audio[100] < 0.16 && audio[100] > 0.1, "a quarter of the way: {}", audio[100]);
    assert!(audio[405..].iter().all(|l| *l == 0.0));
    assert_eq!(player.position().expect("plays").frame, 24_000 + 5 * u64::from(RATE));
    player.fade(1.0, 0.0);
    std::thread::sleep(Duration::from_millis(50));
    assert!(levels(&pull(&out, 4_800), 0)[5] > 0.24);
}

#[test]
fn a_spoken_track_without_its_pauses_leads_straight_into_the_next() {
    struct Talk(u64, u64);
    impl PcmSource for Talk {
        // Half a second of voice, half a second of none.
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = ((out.len() / CHANNELS) as u64).min(self.1 - self.0);
            for i in 0..n {
                let on = (self.0 + i) / 24_000 % 2 == 0;
                let s = if on { 0.25 } else { 0.0 };
                out[i as usize * CHANNELS..][..CHANNELS].copy_from_slice(&[s, 0.0]);
            }
            self.0 += n;
            n as usize
        }
        fn seek(&mut self, frame: u64) -> bool {
            self.0 = frame.min(self.1);
            true
        }
    }
    let speech = SpeechControl::default();
    speech.set(true, false);
    let speed = SpeedControl::new();
    let mut talk = tone(1, 0, 10, &speed);
    talk.open = Arc::new(move |rate| {
        let (spoken, _) = Spoken::new(Box::new(Talk(0, 480_000)), rate, speech.clone());
        Ok(Box::new(spoken) as Box<dyn PcmSource>)
    });
    talk.tag = TrackTag { long_form: true, ..Default::default() };
    let (player, out) = player();
    player.set_fades(FadeSettings { mode: FadeMode::Crossfade, crossfade_secs: 4.0, ..Default::default() });
    player.set_queue(vec![talk, tone(2, 1, 10, &speed)], 0, 0);
    let audio = pull(&out, 8 * RATE as usize);
    let (first, second) = (heard(&audio, 0), heard(&audio, 1));
    assert!(first.1 < 5.1, "ten seconds have become five: {first:?}");
    assert!((second.0 - first.1).abs() < 0.05, "and the next begins there: {first:?} {second:?}");
}

#[test]
fn the_signal_path_says_what_is_done() {
    let control = SpeedControl::new();
    let (output, out) = ManualOutput::new(RATE);
    let player = Player::new(Box::new(output), PlayerOptions::default()).expect("starts");
    assert_eq!(player.signal(), None, "nothing plays");
    player.set_queue(vec![tone(7, 0, 20, &control)], 0, 0);
    pull(&out, 9_600);
    let signal = player.signal().expect("plays");
    assert_eq!((signal.id, signal.rate, signal.gain_db), (7, RATE, 0.0));
    assert!(signal.untouched && signal.equalizer.is_none() && signal.join.is_none());
    player.set_level(7, LevelFacts { track_gain_db: Some(-6.0), ..Default::default() });
    player.set_leveling(Leveling { mode: LevelMode::Track, ..Default::default() });
    let signal = player.signal().expect("plays");
    assert!((signal.gain_db + 6.0).abs() < 1e-4 && !signal.untouched);
}

#[test]
fn the_enhancer_is_switched_on_and_off_while_playing() {
    let control = SpeedControl::new();
    let (player, out) = player();
    player.set_queue(vec![tone(1, 0, 20, &control)], 0, 0);
    let before = pull(&out, 9_600);
    let on = SparkleSettings { on: true, depth: 127, stage: 127, ..Default::default() };
    player.set_sparkle(on);
    pull(&out, 3 * RATE as usize);
    let signal = player.signal().expect("plays");
    assert!(signal.sparkle && !signal.untouched);
    let loudest = |audio: &[f32], ch: usize| audio.iter().skip(ch).step_by(CHANNELS).fold(0.0f32, |m, s| m.max(s.abs()));
    let during = pull(&out, 9_600);
    assert_eq!(loudest(&before, 1), 0.0);
    assert!(loudest(&during, 1) > 0.02, "the stage reaches the other channel: {}", loudest(&during, 1));
    // A jump while it is on, then off again: the audio is as it was.
    player.seek(5 * u64::from(RATE));
    pull(&out, 9_600);
    player.set_sparkle(SparkleSettings { on: false, ..on });
    pull(&out, 3 * RATE as usize);
    let after = pull(&out, 9_600);
    assert_eq!(loudest(&after, 1), 0.0);
    assert!(player.signal().expect("plays").untouched);
}

#[test]
fn with_the_enhancer_on_the_last_of_the_queue_is_still_heard() {
    let control = SpeedControl::new();
    let (player, out) = player();
    player.set_sparkle(SparkleSettings { on: true, shimmer: 0, room: 0, stage: 0, depth: 0, energy: 0 });
    player.set_queue(vec![tone(1, 0, 2, &control)], 0, 0);
    let audio = pull(&out, 2 * RATE as usize + 480);
    let last = audio.chunks(CHANNELS).rposition(|f| f[0].abs() > 1e-4).expect("sounds");
    // 0.75 ms late, and nothing cut off for that.
    assert!(last + 1 >= 2 * RATE as usize + 30, "ends at {last}");
}

#[test]
fn a_paused_player_lets_go_of_the_output_and_plays_on_from_there() {
    let control = SpeedControl::new();
    let (player, out) = resting_player();
    player.set_pause_fades(0.02, 0.02);
    player.set_queue(vec![tone(1, 0, 60, &control), tone(2, 1, 60, &control)], 0, 0);
    assert!(becomes(&out, true));
    pull(&out, 24_000);
    player.pause();
    assert!(becomes(&out, false), "closed while paused");
    let paused_at = player.position().expect("plays").frame;
    player.resume();
    assert!(becomes(&out, true), "open again");
    let audio = pull(&out, 9_600);
    let first = audio.chunks(CHANNELS).position(|f| f[0].abs() > 1e-3).expect("sounds");
    let now = player.position().expect("plays").frame;
    assert!(first < 4_800 && now > paused_at && now < paused_at + 14_400, "from {paused_at} to {now}, after {first}");
}

#[test]
fn a_skip_while_the_output_is_closed_is_reported_and_heard() {
    let control = SpeedControl::new();
    let (player, out) = resting_player();
    player.set_queue(vec![tone(1, 0, 60, &control), tone(2, 1, 60, &control)], 0, 0);
    pull(&out, 24_000);
    player.pause();
    assert!(becomes(&out, false));
    player.set_queue(vec![tone(3, 1, 60, &control)], 0, 10 * u64::from(RATE));
    let shown = (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(5));
        player.position().is_some_and(|at| at.id == 3 && at.frame == 10 * u64::from(RATE))
    });
    assert!(shown, "the new track shows while paused: {:?}", player.position());
    assert!(!out.is_open(), "and nothing is opened for that");
    player.resume();
    assert!(becomes(&out, true));
    let audio = pull(&out, 9_600);
    assert!(heard(&audio, 1).1 > 0.1 && audio.chunks(CHANNELS).all(|f| f[0] == 0.0), "only the new track is heard");
}

#[test]
fn the_output_is_closed_after_the_queue_and_open_for_the_next() {
    let control = SpeedControl::new();
    let (player, out) = resting_player();
    assert!(becomes(&out, false), "closed before anything plays");
    player.set_queue(vec![tone(1, 0, 1, &control)], 0, 0);
    assert!(becomes(&out, true));
    pull(&out, RATE as usize + 4_800);
    assert!(player.events().try_iter().count() > 0);
    assert!(becomes(&out, false), "closed after the last track");
    player.set_queue(vec![tone(2, 1, 5, &control)], 0, 0);
    assert!(becomes(&out, true));
    let audio = pull(&out, 24_000);
    assert!(heard(&audio, 1).1 > 0.3);
}

#[test]
fn the_output_follows_a_device_of_another_rate_while_closed() {
    let control = SpeedControl::new();
    let (player, out) = resting_player();
    player.set_queue(vec![tone(1, 0, 60, &control)], 0, 0);
    pull(&out, 24_000);
    player.pause();
    assert!(becomes(&out, false));
    out.device_at(44_100);
    player.resume();
    assert!(becomes(&out, true));
    pull(&out, 4_800);
    assert_eq!(player.signal().expect("plays").rate, 44_100);
}
