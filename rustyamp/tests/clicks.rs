//! No clicks. Pure tones are played through everything that starts, stops
//! or moves the audio: starting part-way into a track, seeks, skips,
//! pauses, stops, new queues, every kind of join, a lost device, a change
//! of rate, and a track whose data stops coming. In a tone, a click is
//! unmistakable: a step from one sample to the next larger than the tone
//! itself can make.

use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustyamp::analysis::{RampPoint, TrackProfile};
use rustyamp::cache::TrackAnalysis;
use rustyamp::fades::{FadeMode, FadeSettings};
use rustyamp::output::{ManualOutput, ManualPull};
use rustyamp::player::{Player, PlayerEvent, PlayerOptions, QueueItem};
use rustyamp::source::PcmSource;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;
const AMP: f32 = 0.4;
/// Both tones complete whole cycles every 400 frames at 48 kHz, so a
/// track of a multiple of that ends, and the next begins, at zero.
const LOW: f32 = 240.0;
const HIGH: f32 = 360.0;

/// A tone, at whatever rate it is opened at.
struct Tone {
    at: u64,
    frames: u64,
    freq: f32,
    rate: u32,
    /// Where in the tone frame 0 is, in frames at 48 kHz: lets one tone be
    /// cut into tracks that follow on from each other.
    offset: u64,
    gate: Option<Arc<AtomicBool>>,
}

impl PcmSource for Tone {
    fn read(&mut self, out: &mut [f32]) -> usize {
        while self.gate.as_ref().is_some_and(|g| !g.load(Ordering::Acquire)) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let n = ((out.len() / CHANNELS) as u64).min(self.frames - self.at.min(self.frames)) as usize;
        for (i, frame) in out[..n * CHANNELS].chunks_exact_mut(CHANNELS).enumerate() {
            let t = (self.at + i as u64) as f64 / f64::from(self.rate) + self.offset as f64 / f64::from(RATE);
            frame.fill(AMP * ((f64::from(TAU) * f64::from(self.freq) * t).sin() as f32));
        }
        self.at += n as u64;
        n
    }

    fn seek(&mut self, frame: u64) -> bool {
        self.at = frame.min(self.frames);
        true
    }
}

fn tone_from(id: u64, freq: f32, frames_48k: u64, offset: u64, gate: Option<Arc<AtomicBool>>) -> QueueItem {
    let ramp = vec![RampPoint { db: -51.0, t: 0.0 }, RampPoint { db: 0.0, t: 1.0 }];
    let profile = TrackProfile { rate: RATE, frames_total: frames_48k, start_ramp: ramp.clone(), end_ramp: ramp, ..Default::default() };
    QueueItem {
        id,
        open: Arc::new(move |rate| {
            let frames = (u128::from(frames_48k) * u128::from(rate) / u128::from(RATE)) as u64;
            Ok(Box::new(Tone { at: 0, frames, freq, rate, offset, gate: gate.clone() }) as Box<dyn PcmSource>)
        }),
        analysis: Some(Arc::new(TrackAnalysis { profile, edges: Default::default() })),
        tag: Default::default(),
        level: Default::default(),
        rate: None,
    }
}

fn tone(id: u64, freq: f32, seconds: f32) -> QueueItem {
    tone_from(id, freq, (seconds * RATE as f32) as u64 / 400 * 400, 0, None)
}

fn player_with(mode: FadeMode, paced: bool) -> (Player, ManualPull) {
    let (output, pull) = ManualOutput::new(RATE);
    let output = if paced { output.paced() } else { output };
    let fades = FadeSettings { mode, crossfade_secs: 1.0, max_fade_secs: 4.0, ..Default::default() };
    (Player::new(Box::new(output), PlayerOptions { fades, ..Default::default() }).expect("starts"), pull)
}

fn player(mode: FadeMode) -> (Player, ManualPull) {
    player_with(mode, false)
}

/// Everything played, left channel, and what happened.
#[derive(Default)]
struct Heard {
    audio: Vec<f32>,
    events: Vec<PlayerEvent>,
    rate: u32,
}

impl Heard {
    /// Takes `seconds` of audio.
    fn take(&mut self, player: &Player, out: &ManualPull, seconds: f32) {
        let mut block = vec![0.0f32; 480 * CHANNELS];
        let mut left = (seconds * self.rate as f32) as usize;
        while left > 0 {
            let n = left.min(480);
            out.pull(&mut block[..n * CHANNELS], Duration::from_millis(500));
            for frame in block[..n * CHANNELS].chunks(CHANNELS) {
                assert_eq!(frame[0], frame[1], "both channels carry the tone");
                self.audio.push(frame[0]);
            }
            left -= n;
            self.note(player);
        }
    }

    fn note(&mut self, player: &Player) {
        for event in player.events().try_iter() {
            if let PlayerEvent::RateChanged { rate } = event {
                self.rate = rate;
            }
            if !matches!(event, PlayerEvent::JoinPlanned { .. }) {
                self.events.push(event);
            }
        }
    }

    fn wait(&mut self, player: &Player, what: &str, wanted: impl Fn(&PlayerEvent) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.events.iter().any(&wanted) {
            assert!(Instant::now() < deadline, "no {what}: {:?}", self.events);
            std::thread::sleep(Duration::from_millis(1));
            self.note(player);
        }
    }

    /// Plays on to the end of the queue, and until all of it is out.
    fn finish(&mut self, player: &Player, out: &ManualPull) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.events.contains(&PlayerEvent::QueueEnded) {
            assert!(Instant::now() < deadline, "the queue never ended: {:?}", self.events);
            self.take(player, out, 0.1);
        }
        // The engine says so up to a second before the listener hears it.
        let mut quiet = 0;
        while quiet < 3 {
            let before = self.audio.len();
            self.take(player, out, 0.1);
            quiet = if self.audio[before..].iter().all(|&s| s == 0.0) { quiet + 1 } else { 0 };
        }
    }

    /// Gives the engine time to carry out a command, then takes the fade
    /// to silence that follows it.
    fn land(&mut self, player: &Player, out: &ManualPull) {
        std::thread::sleep(Duration::from_millis(60));
        self.take(player, out, 0.05);
    }

    /// Gives a command and waits until the engine has carried it out: a
    /// test takes audio many times faster than it plays, and would
    /// otherwise be seconds of music past the command before it lands.
    fn pause(&mut self, player: &Player, out: &ManualPull) {
        player.pause();
        self.land(player, out);
    }

    /// The largest step between neighbouring samples, and where it is.
    fn largest_step(&self) -> (f32, usize) {
        self.audio.windows(2).enumerate().fold((0.0, 0), |m, (i, w)| if (w[1] - w[0]).abs() > m.0 { ((w[1] - w[0]).abs(), i) } else { m })
    }

    /// Checks that no step is larger than tones of these frequencies
    /// sounding together can make, with a little room for fades.
    fn assert_no_click(&self, sounding_together: &[f32], lowest_rate: u32, what: &str) {
        assert!(self.audio.iter().any(|&s| s.abs() > 0.3), "{what}: nothing was heard");
        let natural: f32 = sounding_together.iter().map(|f| AMP * TAU * f / lowest_rate as f32).sum();
        let (step, at) = self.largest_step();
        let around = &self.audio[at.saturating_sub(4)..(at + 6).min(self.audio.len())];
        assert!(
            step <= natural * 1.2 + 0.002,
            "{what}: a step of {step:.4} at frame {at} ({:.3} s), where the tones make {natural:.4} at most: {around:?}",
            at as f32 / self.rate as f32
        );
    }
}

fn heard() -> Heard {
    Heard { rate: RATE, ..Default::default() }
}

#[test]
fn starting_part_way_into_a_track_fades_in() {
    // As when a player comes back to where it was. Frame 12_345 is not a
    // zero of the tone.
    let (player, out) = player(FadeMode::Off);
    let mut h = heard();
    player.set_queue(vec![tone(1, LOW, 3.0)], 0, 12_345);
    h.finish(&player, &out);
    h.assert_no_click(&[LOW], RATE, "starting part-way");
}

#[test]
fn seeks_skips_and_jumps_do_not_click() {
    for mode in [FadeMode::Off, FadeMode::Crossfade, FadeMode::Sweet] {
        let (player, out) = player(mode);
        let mut h = heard();
        player.set_queue(vec![tone(1, LOW, 6.0), tone(2, HIGH, 6.0), tone(3, LOW, 6.0), tone(4, HIGH, 2.0)], 0, 0);
        h.take(&player, &out, 0.7);
        player.seek(100_001);
        h.take(&player, &out, 0.4);
        player.seek(7);
        h.take(&player, &out, 0.33);
        player.next();
        h.take(&player, &out, 0.5);
        player.seek_seconds(1.2345);
        h.take(&player, &out, 0.2);
        // Twice in a hurry.
        player.next();
        player.seek(31_111);
        h.take(&player, &out, 0.6);
        player.jump(0);
        h.take(&player, &out, 0.25);
        player.jump(3);
        h.finish(&player, &out);
        h.assert_no_click(&[LOW, HIGH], RATE, &format!("seeks and skips, {mode:?}"));
    }
}

#[test]
fn pausing_stopping_and_a_new_queue_do_not_click() {
    let (player, out) = player(FadeMode::Off);
    let mut h = heard();
    player.set_queue(vec![tone(1, LOW, 8.0), tone(2, HIGH, 3.0)], 0, 0);
    h.take(&player, &out, 0.613);
    h.pause(&player, &out);
    h.take(&player, &out, 0.2);
    assert!(h.audio[h.audio.len() - 4_800..].iter().all(|&s| s == 0.0), "silent while paused");
    player.resume();
    h.take(&player, &out, 0.4);
    // Paused, moved, resumed.
    h.pause(&player, &out);
    h.take(&player, &out, 0.1);
    player.seek(200_003);
    h.take(&player, &out, 0.1);
    player.resume();
    h.take(&player, &out, 0.3);
    // A new queue in the middle of a track.
    player.set_queue(vec![tone(3, HIGH, 5.0), tone(4, LOW, 2.0)], 0, 33_333);
    h.take(&player, &out, 0.45);
    player.stop();
    h.land(&player, &out);
    h.take(&player, &out, 0.3);
    assert!(h.audio[h.audio.len() - 4_800..].iter().all(|&s| s == 0.0), "silent after stopping");
    player.set_queue(vec![tone(5, LOW, 2.0)], 0, 4_321);
    h.finish(&player, &out);
    h.assert_no_click(&[HIGH], RATE, "pause, stop and new queue");
}

#[test]
fn joins_of_every_kind_do_not_click() {
    for mode in [FadeMode::Off, FadeMode::Crossfade, FadeMode::Sweet, FadeMode::Sweeter] {
        let (player, out) = player(mode);
        let mut h = heard();
        player.set_queue(vec![tone(1, LOW, 4.0), tone(2, HIGH, 4.0), tone(3, LOW, 0.5), tone(4, HIGH, 4.0)], 0, 0);
        h.finish(&player, &out);
        h.assert_no_click(&[LOW, HIGH], RATE, &format!("joins, {mode:?}"));
        let ended = h.events.iter().filter(|e| matches!(e, PlayerEvent::Ended { .. })).count();
        assert_eq!(ended, 4, "{mode:?}: {:?}", h.events);
    }
}

#[test]
fn one_tone_cut_into_tracks_plays_as_one_tone() {
    // An album whose tracks run into each other. The cuts are not at
    // zeros of the tone, so any gap, overlap or fade would show.
    let (player, out) = player(FadeMode::Off);
    let mut h = heard();
    let cuts = [0u64, 50_123, 50_124, 91_001, 140_000];
    let items: Vec<QueueItem> =
        cuts.windows(2).enumerate().map(|(i, w)| tone_from(i as u64, LOW, w[1] - w[0], w[0], None)).collect();
    player.set_queue(items, 0, 0);
    h.finish(&player, &out);
    h.assert_no_click(&[LOW], RATE, "a tone cut into tracks");
    // And it is the tone, exactly, from start to end.
    let first = h.audio.iter().position(|&s| s != 0.0).expect("audio").saturating_sub(1);
    for (i, &s) in h.audio[first..first + 140_000].iter().enumerate() {
        let want = AMP * ((f64::from(TAU) * f64::from(LOW) * i as f64 / f64::from(RATE)).sin() as f32);
        assert!((s - want).abs() < 1e-6, "frame {i}: {s} for {want}");
    }
}

#[test]
fn skipping_in_the_middle_of_a_fade_does_not_click() {
    for (mode, command) in [(FadeMode::Crossfade, 0), (FadeMode::Sweet, 0), (FadeMode::Crossfade, 1), (FadeMode::Crossfade, 2)] {
        let (player, out) = player(mode);
        let mut h = heard();
        player.set_queue(vec![tone(1, LOW, 3.0), tone(2, HIGH, 3.0), tone(3, LOW, 3.0)], 0, 0);
        // The first is fading into the second from 2 s on.
        h.take(&player, &out, 2.4);
        match command {
            0 => player.next(),
            1 => player.seek(48_011),
            _ => {
                h.pause(&player, &out);
                h.take(&player, &out, 0.2);
                player.resume();
            }
        }
        h.finish(&player, &out);
        h.assert_no_click(&[LOW, HIGH], RATE, &format!("command {command} in a fade, {mode:?}"));
    }
}

#[test]
fn a_lost_device_and_a_change_of_rate_do_not_click() {
    let (player, out) = player(FadeMode::Crossfade);
    let mut h = heard();
    player.set_queue(vec![tone(1, LOW, 6.0), tone(2, HIGH, 4.0)], 0, 0);
    h.take(&player, &out, 0.777);
    h.assert_no_click(&[LOW], RATE, "before the loss");
    out.lose_device("gone");
    player.resume();
    h.wait(&player, "loss", |e| matches!(e, PlayerEvent::OutputLost { .. }));
    // How a device that is pulled out stops is not ours to shape. What
    // matters is how playback comes back: counted from here.
    let back = h.audio.len();
    out.device_at(RATE);
    player.resume();
    h.wait(&player, "return", |e| matches!(e, PlayerEvent::OutputRestored { .. }));
    h.take(&player, &out, 0.5);
    Heard { audio: h.audio[back..].to_vec(), events: Vec::new(), rate: RATE }.assert_no_click(&[LOW], RATE, "back");
    // Lost again, a seek in the dark, back.
    out.lose_device("gone");
    player.seek(150_017);
    h.events.clear();
    h.wait(&player, "loss", |e| matches!(e, PlayerEvent::OutputLost { .. }));
    let back = h.audio.len();
    out.device_at(RATE);
    player.resume();
    h.wait(&player, "return", |e| matches!(e, PlayerEvent::OutputRestored { .. }));
    h.take(&player, &out, 0.5);
    Heard { audio: h.audio[back..].to_vec(), events: Vec::new(), rate: RATE }
        .assert_no_click(&[LOW], RATE, "back after a seek in the dark");

    // Another rate: the old stream's end aside, the new one starts clean.
    let before = h.audio.len();
    out.device_at(44_100);
    player.resume();
    h.wait(&player, "change of rate", |e| matches!(e, PlayerEvent::RateChanged { .. }));
    h.finish(&player, &out);
    let after = Heard { audio: h.audio[before..].to_vec(), events: Vec::new(), rate: 44_100 };
    after.assert_no_click(&[LOW, HIGH], 44_100, "after a change of rate");
}

#[test]
fn a_track_whose_data_stops_coming_fades_out_and_back_in() {
    let gate = Arc::new(AtomicBool::new(true));
    let (player, out) = player_with(FadeMode::Off, true);
    let mut h = heard();
    player.set_queue(vec![tone_from(1, LOW, 30 * 48_000, 0, Some(gate.clone()))], 0, 0);
    h.take(&player, &out, 0.5);
    gate.store(false, Ordering::Release);
    // What was decoded ahead plays out, then playback waits.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !h.events.contains(&PlayerEvent::Buffering { waiting: true }) {
        assert!(Instant::now() < deadline, "never waited: {:?}", h.events);
        h.take(&player, &out, 0.05);
    }
    h.take(&player, &out, 0.3);
    assert!(h.audio[h.audio.len() - 4_800..].iter().all(|&s| s == 0.0), "silent while waiting");
    gate.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !h.events.contains(&PlayerEvent::Buffering { waiting: false }) {
        assert!(Instant::now() < deadline, "never carried on: {:?}", h.events);
        h.take(&player, &out, 0.05);
    }
    h.take(&player, &out, 0.5);
    h.assert_no_click(&[LOW], RATE, "waiting for data");
}
