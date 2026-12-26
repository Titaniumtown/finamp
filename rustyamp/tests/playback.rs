//! Playback through the whole chain: file decoder, decode-ahead buffer and
//! queue mixer.

use std::sync::Arc;

use rustyamp::ahead::{AheadOptions, DecodeAhead};
use rustyamp::decode::{FileSource, MemoryBytes, TrackDecoder};
use rustyamp::source::PcmSource;
use rustyamp::sweeter::queue::{QueueEvent, QueueMixer};
use rustyamp::sweeter::Plan;
use rustyamp::CHANNELS;

const RATE: u32 = 48_000;

/// A 16-bit stereo WAV file: the left channel counts frames from `base`,
/// the right channel holds `mark`.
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

/// The track as the player opens it: decoded ahead on its own thread.
fn deck(bytes: &Arc<[u8]>) -> Box<dyn PcmSource> {
    let bytes = bytes.clone();
    Box::new(DecodeAhead::start(RATE, AheadOptions::default(), move || {
        let track = TrackDecoder::open(Box::new(MemoryBytes(bytes)), Some("wav")).map_err(|e| e.to_string())?;
        let source = FileSource::new(track, RATE).map_err(|e| e.to_string())?;
        Ok(Box::new(source) as Box<dyn PcmSource>)
    }))
}

fn render(mixer: &mut QueueMixer, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * CHANNELS];
    for block in out.chunks_mut(1024 * CHANNELS) {
        mixer.render(block);
    }
    mixer.drop_retired();
    out
}

#[test]
fn tracks_join_without_a_gap_or_a_repeat() {
    let (a, b) = (wav(50_000, 0, 1000), wav(40_000, 7, 2000));
    let mut mixer = QueueMixer::new(RATE);
    mixer.play_now(1, deck(&a), 50_000);
    assert!(mixer.set_next(2, deck(&b), 40_000, Plan::default()));
    let out = render(&mut mixer, 95_000);
    for i in 0..50_000u32 {
        assert_eq!(out[i as usize * 2], left(i), "first track, frame {i}");
        assert_eq!(out[i as usize * 2 + 1], 1000.0 / 32768.0);
    }
    for i in 0..40_000u32 {
        let at = (50_000 + i) as usize * 2;
        assert_eq!(out[at], left(7 + i), "second track, frame {i}");
        assert_eq!(out[at + 1], 2000.0 / 32768.0);
    }
    assert!(out[90_000 * 2..].iter().all(|&s| s == 0.0));
    let events: Vec<QueueEvent> = mixer.drain_events().collect();
    assert!(events.contains(&QueueEvent::Ended { id: 2 }));
    assert!(mixer.is_idle());
}

#[test]
fn a_seek_continues_from_the_exact_frame() {
    let a = wav(400_000, 0, 500);
    let mut mixer = QueueMixer::new(RATE);
    mixer.play_now(1, deck(&a), 400_000);
    render(&mut mixer, 5_000);
    for target in [300_000u32, 20, 399_000] {
        assert!(mixer.seek_current(u64::from(target)));
        let out = render(&mut mixer, 4_096);
        // The track that was cut fades out under the first few milliseconds.
        for i in 1_024..4_096u32 {
            if target + i < 400_000 {
                assert_eq!(out[i as usize * 2], left(target + i), "frame {i} after seeking to {target}");
            }
        }
        if target + 4_096 < 400_000 {
            assert_eq!(mixer.current_position(), Some((1, u64::from(target + 4_096))));
        }
    }
}

#[test]
fn a_seek_into_the_next_track_after_a_join_works() {
    let (a, b) = (wav(30_000, 0, 1000), wav(200_000, 0, 2000));
    let mut mixer = QueueMixer::new(RATE);
    mixer.play_now(1, deck(&a), 30_000);
    assert!(mixer.set_next(2, deck(&b), 200_000, Plan::default()));
    render(&mut mixer, 40_000);
    assert_eq!(mixer.current_position().map(|p| p.0), Some(2));
    assert!(mixer.seek_current(150_000));
    let out = render(&mut mixer, 4_096);
    for i in 1_024..4_096u32 {
        assert_eq!(out[i as usize * 2], left(150_000 + i));
        assert_eq!(out[i as usize * 2 + 1], 2000.0 / 32768.0);
    }
}
