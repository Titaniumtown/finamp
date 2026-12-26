//! Decodes audio to interleaved stereo.
//!
//! [`TrackDecoder`] decodes a track at its own sample rate with exact
//! positions; [`FileSource`] puts it at the engine's output rate as a
//! [`PcmSource`]. Bytes come through a [`ByteSource`].

#[cfg(feature = "aac")]
mod aac;
mod downmix;
#[cfg(feature = "fdk-aac")]
mod fdk;
mod input;
mod mkv;
mod mp3;
mod mp4;
mod ogg;
#[cfg(feature = "opus")]
mod opus;
mod registry;
mod resample;
mod tags;
mod track;

#[cfg(test)]
mod tests;

use std::path::Path;

pub use input::{ByteSource, FileBytes, MemoryBytes};
pub use tags::Tags;
pub use track::{TrackDecoder, TrackInfo};

use crate::analysis::{RampMeter, TrackProfile};
use crate::error::Trouble;
use crate::source::{PcmSource, SourceFormat};
use crate::CHANNELS;
use resample::RateConverter;

#[derive(Debug)]
pub enum DecodeError {
    Io(std::io::Error),
    Unsupported(String),
    /// The file is broken or cut short.
    Damaged(String),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::Io(e) => write!(f, "{e}"),
            DecodeError::Unsupported(m) => write!(f, "unsupported media: {m}"),
            DecodeError::Damaged(m) => write!(f, "damaged: {m}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// The version of the Opus library built in, if any.
pub fn opus_library() -> Option<String> {
    #[cfg(feature = "opus")]
    return Some(opus::library_version());
    #[cfg(not(feature = "opus"))]
    None
}

/// A track at the engine's output rate, as a [`PcmSource`].
pub struct FileSource {
    track: TrackDecoder,
    converter: Option<RateConverter>,
    /// Converted audio not yet read, from `taken` on.
    ready: Vec<f32>,
    taken: usize,
    ended: bool,
}

impl FileSource {
    pub fn open(path: &Path, out_rate: u32) -> Result<Self, DecodeError> {
        Self::new(TrackDecoder::open_file(path)?, out_rate)
    }

    pub fn new(track: TrackDecoder, out_rate: u32) -> Result<Self, DecodeError> {
        let rate = track.info().rate;
        let converter = if rate == out_rate { None } else { Some(RateConverter::new(rate, out_rate)?) };
        Ok(Self { track, converter, ready: Vec::new(), taken: 0, ended: false })
    }

    pub fn source_rate(&self) -> u32 {
        self.track.info().rate
    }

    pub fn info(&self) -> &TrackInfo {
        self.track.info()
    }

    /// The track's length in frames at the output rate, when the file says.
    pub fn frames(&self) -> Option<u64> {
        let frames = self.track.info().frames?;
        Some(self.converter.as_ref().map_or(frames, |c| c.output_len(frames)))
    }

    /// Decodes one more block. Returns false at the end.
    fn pump(&mut self) -> bool {
        let Some(block) = self.track.next_block() else {
            return false;
        };
        match self.converter.as_mut() {
            Some(c) => c.push(block, &mut self.ready),
            None => self.ready.extend_from_slice(block),
        }
        true
    }
}

impl PcmSource for FileSource {
    fn read(&mut self, out: &mut [f32]) -> usize {
        let mut done = 0;
        loop {
            let n = (out.len() - done).min(self.ready.len() - self.taken);
            out[done..done + n].copy_from_slice(&self.ready[self.taken..self.taken + n]);
            done += n;
            self.taken += n;
            if done == out.len() || self.ended {
                break;
            }
            self.ready.clear();
            self.taken = 0;
            if !self.pump() {
                self.ended = true;
                if let Some(c) = self.converter.as_mut() {
                    c.finish(&mut self.ready);
                }
            }
        }
        done / CHANNELS
    }

    fn trouble(&self) -> Trouble {
        self.track.trouble()
    }

    fn format(&self) -> Option<SourceFormat> {
        let info = self.track.info();
        Some(SourceFormat { codec: info.codec.clone(), rate: info.rate, channels: info.channels, bits: info.bits })
    }

    fn seek(&mut self, frame: u64) -> bool {
        let frame = self.frames().map_or(frame, |total| frame.min(total));
        let source_frame = match self.converter.as_mut() {
            Some(c) => c.restart(frame).source_frame,
            None => frame,
        };
        if self.track.seek(source_frame).is_err() {
            return false;
        }
        self.ready.clear();
        self.taken = 0;
        self.ended = false;
        true
    }

    fn skip(&mut self, frames: u64) {
        // Only cheap from the very start, which is where the mixer uses it.
        let mut buf = [0.0f32; 4096];
        let mut left = frames;
        while left > 0 {
            let want = (left as usize).min(buf.len() / CHANNELS);
            let got = self.read(&mut buf[..want * CHANNELS]);
            if got == 0 {
                break;
            }
            left -= got as u64;
        }
    }
}

/// Decodes a whole file to measure its length and loudness ramps.
pub fn analyze(path: &Path, out_rate: u32) -> Result<TrackProfile, DecodeError> {
    Ok(analyze_full(path, out_rate)?.0)
}

/// Decodes a whole file once and returns both its loudness ramps and its
/// edge analysis (tempo, beats, key, structure and level curves).
pub fn analyze_full(
    path: &Path,
    out_rate: u32,
) -> Result<(TrackProfile, crate::sweeter::TrackEdges), DecodeError> {
    let mut src = FileSource::open(path, out_rate)?;
    analyze_source(&mut src, out_rate, &mut || true).ok_or_else(|| DecodeError::Unsupported("stopped".into()))
}

/// The two ends of a track, for analysing it without the middle: see
/// [`analyze_ends`].
pub struct Ends {
    /// The track from its start.
    pub head: Box<dyn PcmSource>,
    /// The track from frame `tail_from` on.
    pub tail: Box<dyn PcmSource>,
    pub tail_from: u64,
}

/// How much of each end [`analyze_ends`] reads: the minute the analysis
/// keeps, and a little for the meters to settle.
pub const ENDS_SECS: u64 = 62;
/// A track shorter than this is analysed whole.
pub const ENDS_LEAST_SECS: f64 = 150.0;

/// Where the tail of a track of `frames` should start: on a whole
/// second, so that it falls on a sample of the analysis rate.
pub fn ends_tail_from(frames: u64, out_rate: u32) -> u64 {
    let rate = u64::from(out_rate);
    frames.saturating_sub(ENDS_SECS * rate) / rate * rate
}

/// [`analyze_source`] from the first and the last minute of a track,
/// which is all of it that the analysis of its edges keeps. The result
/// is the same but for two things: the loudness and peak of the whole
/// are not measured, and a level that a ramp reaches only further than
/// a minute from its end of the track is put at that minute, where the
/// whole would say how far into the middle it was.
pub fn analyze_ends(
    ends: &mut Ends,
    out_rate: u32,
    keep_going: &mut dyn FnMut() -> bool,
) -> Option<(TrackProfile, crate::sweeter::TrackEdges)> {
    use crate::sweeter::analyze::{Downsampler, EdgeCollector};
    let mut meter = RampMeter::new();
    let mut collector = EdgeCollector::new();
    let mut mono: Vec<f32> = Vec::new();
    let mut buf = vec![0.0f32; 8192 * CHANNELS];
    let block = buf.len() / CHANNELS;
    let mut down = Downsampler::new(out_rate);
    let mut left = (ENDS_SECS * u64::from(out_rate)).min(ends.tail_from) as usize;
    let mut head_mono = 0u64;
    while left > 0 {
        if !keep_going() {
            return None;
        }
        let want = left.min(block);
        let got = ends.head.read(&mut buf[..want * CHANNELS]);
        mono.clear();
        down.push(&buf[..got * CHANNELS], &mut mono);
        meter.push(&mono);
        collector.push(&mono);
        head_mono += mono.len() as u64;
        left -= got;
        if got < want {
            break;
        }
    }
    // The middle, which is not looked at.
    let tail_mono_from = ends.tail_from * u64::from(RampMeter::RATE) / u64::from(out_rate);
    let skipped = tail_mono_from.saturating_sub(head_mono);
    meter.skip(skipped);
    collector.skip(skipped);
    let mut down = Downsampler::new(out_rate);
    let mut frames_total = ends.tail_from;
    loop {
        if !keep_going() {
            return None;
        }
        let got = ends.tail.read(&mut buf);
        frames_total += got as u64;
        mono.clear();
        down.push(&buf[..got * CHANNELS], &mut mono);
        meter.push(&mono);
        collector.push(&mono);
        if got < block {
            break;
        }
    }
    mono.clear();
    down.flush(&mut mono);
    meter.push(&mono);
    collector.push(&mono);
    let (start_ramp, end_ramp) = meter.ramps();
    let profile =
        TrackProfile { rate: out_rate, frames_total, start_ramp, end_ramp, gain_db: 0.0, loudness_lufs: None, peak: None };
    Some((profile, collector.finish()))
}

/// Analyses everything `src` gives, which is audio at `out_rate`.
///
/// `keep_going` is asked before each block of a fifth of a second or so.
/// It may wait, to pause the work, or answer false to abandon it; the
/// result is then `None`.
pub fn analyze_source(
    src: &mut dyn PcmSource,
    out_rate: u32,
    keep_going: &mut dyn FnMut() -> bool,
) -> Option<(TrackProfile, crate::sweeter::TrackEdges)> {
    use crate::sweeter::analyze::{Downsampler, EdgeCollector};
    let mut meter = RampMeter::new();
    let mut loudness = crate::leveling::LoudnessMeter::new(out_rate);
    let mut down = Downsampler::new(out_rate);
    let mut collector = EdgeCollector::new();
    let mut mono: Vec<f32> = Vec::new();
    let mut buf = vec![0.0f32; 8192 * CHANNELS];
    let mut frames_total = 0u64;
    loop {
        if !keep_going() {
            return None;
        }
        let got = src.read(&mut buf);
        frames_total += got as u64;
        loudness.push(&buf[..got * CHANNELS]);
        mono.clear();
        down.push(&buf[..got * CHANNELS], &mut mono);
        meter.push(&mono);
        collector.push(&mono);
        if got < buf.len() / CHANNELS {
            break;
        }
    }
    mono.clear();
    down.flush(&mut mono);
    meter.push(&mono);
    collector.push(&mono);
    let (start_ramp, end_ramp) = meter.ramps();
    let (loudness_lufs, peak) = loudness.finish();
    let profile =
        TrackProfile { rate: out_rate, frames_total, start_ramp, end_ramp, gain_db: 0.0, loudness_lufs, peak };
    Some((profile, collector.finish()))
}

#[cfg(test)]
mod ends_tests {
    use super::*;

    /// A track in memory that can be moved about in.
    struct Whole {
        audio: std::sync::Arc<Vec<f32>>,
        at: usize,
    }

    impl PcmSource for Whole {
        fn read(&mut self, out: &mut [f32]) -> usize {
            let n = out.len().min(self.audio.len() - self.at);
            out[..n].copy_from_slice(&self.audio[self.at..self.at + n]);
            self.at += n;
            n / CHANNELS
        }

        fn seek(&mut self, frame: u64) -> bool {
            self.at = (frame as usize * CHANNELS).min(self.audio.len());
            true
        }
    }

    /// Something like music: a beat, a bass note that changes with the
    /// bar, noise, a part in the middle that is louder, a slow start
    /// and a slower end.
    fn music(rate: u32, seconds: f64) -> Vec<f32> {
        let frames = (seconds * f64::from(rate)) as usize;
        let mut seed = 0x2545_f491u32;
        let mut audio = Vec::with_capacity(frames * CHANNELS);
        for i in 0..frames {
            let t = i as f64 / f64::from(rate);
            let beat = t * 2.0;
            let since = beat.fract() / 2.0;
            let kick = (std::f64::consts::TAU * 55.0 * since).sin() * (-since * 18.0).exp();
            let bar = (beat / 4.0) as usize;
            let note = [82.4, 98.0, 110.0, 73.4][bar % 4];
            let bass = (std::f64::consts::TAU * note * t).sin() * 0.25;
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let noise = (f64::from(seed) / f64::from(u32::MAX) - 0.5) * 0.08;
            let lead = (std::f64::consts::TAU * 440.0 * t).sin() * if (60.0..140.0).contains(&t) { 0.3 } else { 0.05 };
            let fade = (t / 6.0).min(1.0).powi(2) * ((seconds - t) / 11.0).clamp(0.0, 1.0).powi(2);
            let sample = ((kick * 0.6 + bass + noise + lead) * fade) as f32;
            audio.push(sample);
            audio.push(sample * 0.9);
        }
        audio
    }

    #[test]
    fn the_two_ends_of_a_track_say_what_the_whole_of_it_does() {
        let rate = 44_100;
        let audio = std::sync::Arc::new(music(rate, 203.4));
        let frames = (audio.len() / CHANNELS) as u64;
        let mut whole = Whole { audio: audio.clone(), at: 0 };
        let (of_whole, edges_of_whole) = analyze_source(&mut whole, rate, &mut || true).unwrap();

        let tail_from = ends_tail_from(frames, rate);
        let mut tail = Whole { audio: audio.clone(), at: 0 };
        assert!(tail.seek(tail_from));
        let head = Whole { audio: audio.clone(), at: 0 };
        let mut ends = Ends { head: Box::new(head), tail: Box::new(tail), tail_from };
        let (of_ends, edges_of_ends) = analyze_ends(&mut ends, rate, &mut || true).unwrap();

        assert_eq!(of_ends.frames_total, of_whole.frames_total);
        assert_eq!((of_ends.loudness_lufs, of_ends.peak), (None, None));
        let close = |a: &crate::analysis::Ramp, b: &crate::analysis::Ramp, what: &str| {
            assert_eq!(a.len(), b.len(), "{what}: {a:?} against {b:?}");
            for (p, q) in a.iter().zip(b) {
                // Further than a minute from the end it is in, a point is
                // where the middle of the track put it, which the ends
                // cannot say: only that it is that far.
                let far = p.t > 60.0 && q.t > 60.0;
                let same = (p.db - q.db).abs() < 0.05 && (p.t - q.t).abs() < 0.11;
                assert!(same || far, "{what}: {p:?} against {q:?}");
            }
        };
        close(&of_ends.start_ramp, &of_whole.start_ramp, "the start");
        close(&of_ends.end_ramp, &of_whole.end_ramp, "the end");
        assert!(!of_whole.start_ramp.is_empty() && !of_whole.end_ramp.is_empty());
        // What the joins are planned from: the same to the last bit.
        assert_eq!(edges_of_ends, edges_of_whole);
    }
}
