//! The tags the engine itself uses: what album a track belongs to and how
//! loud it is.

use symphonia::core::formats::FormatReader;
use symphonia::core::meta::{RawValue, StandardTag, Tag};

/// Tags read from a file. Anything absent or unreadable is `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    /// ReplayGain: the change in dB that brings the track, or its album, to
    /// the reference loudness, and their highest sample values.
    pub track_gain_db: Option<f32>,
    pub album_gain_db: Option<f32>,
    pub track_peak: Option<f32>,
    pub album_peak: Option<f32>,
}

/// Opus files state their gain against a reference 5 dB quieter than
/// ReplayGain's, as a whole number of 1/256 dB.
fn r128(text: &str) -> Option<f32> {
    text.trim().parse::<i32>().ok().map(|q8| q8 as f32 / 256.0 + 5.0)
}

/// Reads "-6.54 dB" or "0.98".
fn number(text: &str) -> Option<f32> {
    let text = text.trim();
    let end = text
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || (i == 0 && (c == '-' || c == '+'))))
        .map_or(text.len(), |(i, _)| i);
    text[..end].parse().ok()
}

fn text(value: &RawValue) -> Option<String> {
    match value {
        RawValue::String(s) => Some(s.to_string()),
        RawValue::SignedInt(n) => Some(n.to_string()),
        RawValue::Float(x) => Some(x.to_string()),
        _ => None,
    }
}

impl Tags {
    /// What the transition rules need to know: album, disc and track.
    pub fn track_tag(&self) -> crate::sweeter::policy::TrackTag {
        crate::sweeter::policy::TrackTag {
            album: self.album.clone(),
            disc: self.disc,
            track: self.track,
            long_form: false,
        }
    }

    fn take(&mut self, tag: &Tag) {
        fn set<T>(slot: &mut Option<T>, value: Option<T>) {
            if slot.is_none() {
                *slot = value;
            }
        }
        match &tag.std {
            Some(StandardTag::TrackTitle(s)) => set(&mut self.title, Some(s.to_string())),
            Some(StandardTag::Artist(s)) => set(&mut self.artist, Some(s.to_string())),
            Some(StandardTag::Album(s)) => set(&mut self.album, Some(s.to_string())),
            Some(StandardTag::AlbumArtist(s)) => set(&mut self.album_artist, Some(s.to_string())),
            Some(StandardTag::TrackNumber(n)) => set(&mut self.track, u32::try_from(*n).ok()),
            Some(StandardTag::DiscNumber(n)) => set(&mut self.disc, u32::try_from(*n).ok()),
            Some(StandardTag::ReplayGainTrackGain(s)) => set(&mut self.track_gain_db, number(s)),
            Some(StandardTag::ReplayGainAlbumGain(s)) => set(&mut self.album_gain_db, number(s)),
            Some(StandardTag::ReplayGainTrackPeak(s)) => set(&mut self.track_peak, number(s)),
            Some(StandardTag::ReplayGainAlbumPeak(s)) => set(&mut self.album_peak, number(s)),
            _ => {
                let Some(value) = text(&tag.raw.value) else { return };
                match tag.raw.key.to_ascii_uppercase().as_str() {
                    "R128_TRACK_GAIN" => set(&mut self.track_gain_db, r128(&value)),
                    "R128_ALBUM_GAIN" => set(&mut self.album_gain_db, r128(&value)),
                    _ => {}
                }
            }
        }
    }

    pub(crate) fn read(format: &mut dyn FormatReader, track_id: u32) -> Tags {
        let mut tags = Tags::default();
        let mut metadata = format.metadata();
        loop {
            if let Some(revision) = metadata.current() {
                for per_track in &revision.per_track {
                    if per_track.track_id == u64::from(track_id) {
                        per_track.metadata.tags.iter().for_each(|t| tags.take(t));
                    }
                }
                revision.media.tags.iter().for_each(|t| tags.take(t));
            }
            if metadata.is_latest() {
                break;
            }
            metadata.pop();
        }
        tags
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gains_are_read_in_both_notations() {
        assert_eq!(number("-6.54 dB"), Some(-6.54));
        assert_eq!(number("+1.5"), Some(1.5));
        assert_eq!(number("0.988"), Some(0.988));
        assert_eq!(number("dB"), None);
        // -5 dB against the Opus reference is no change against ReplayGain's.
        assert_eq!(r128("-1280"), Some(0.0));
        assert_eq!(r128("256"), Some(6.0));
    }
}
