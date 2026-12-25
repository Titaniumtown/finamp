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
use crate::source::PcmSource;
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
