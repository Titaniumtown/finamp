//! Volume leveling: how much to turn each track up or down so that tracks
//! play at the same loudness.
//!
//! The gain comes from the best information there is: a gain the caller
//! already has (a media server's, say), then ReplayGain or R128 tags in the
//! file, then the engine's own loudness measurement from analysis.

/// What leveling aims for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum LevelMode {
    #[default]
    Off,
    /// Every track at the same loudness.
    Track,
    /// Every album at the same loudness, its tracks keeping their
    /// differences.
    Album,
}

/// The loudness ReplayGain tags aim for, in LUFS.
pub const REPLAYGAIN_LUFS: f32 = -18.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Leveling {
    pub mode: LevelMode,
    /// The loudness to play at, in LUFS.
    pub target_lufs: f32,
    /// Added to every track's gain, in dB.
    pub preamp_db: f32,
    /// Hold a gain back so that the track's peak stays under full scale.
    /// Without it, a track turned up past full scale is caught by the
    /// limiter instead.
    pub prevent_clipping: bool,
    /// Never turn a track up: a gain above 0 dB, preamp included, is 0.
    /// With a preamp of a few dB this is how the reference player
    /// levels: quiet tracks stay as they are, loud ones come down to
    /// them, and nothing is pushed into the limiter.
    pub never_boost: bool,
}

impl Default for Leveling {
    fn default() -> Self {
        Self {
            mode: LevelMode::Off,
            target_lufs: REPLAYGAIN_LUFS,
            preamp_db: 0.0,
            prevent_clipping: true,
            never_boost: false,
        }
    }
}

/// What is known about one track's loudness.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LevelFacts {
    /// A gain the caller has already worked out, in dB. Used as it is, in
    /// either mode, without the target or the preamp.
    pub fixed_gain_db: Option<f32>,
    /// ReplayGain-style gains, relative to [`REPLAYGAIN_LUFS`].
    pub track_gain_db: Option<f32>,
    pub album_gain_db: Option<f32>,
    /// Peaks as a fraction of full scale.
    pub track_peak: Option<f32>,
    pub album_peak: Option<f32>,
    /// The engine's own measurement of the track.
    pub measured_lufs: Option<f32>,
    pub measured_peak: Option<f32>,
}

/// Where a gain came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GainSource {
    Off,
    Fixed,
    TrackTag,
    AlbumTag,
    Measured,
    /// Nothing was known, so the track plays as it is.
    Unknown,
}

impl Leveling {
    /// The gain for a track in dB, and where it came from. `in_album` says
    /// the track is being played as part of its album in order, which keeps
    /// the album's tracks at their relative levels even in track mode.
    pub fn gain_db(&self, facts: &LevelFacts, in_album: bool) -> (f32, GainSource) {
        if self.mode == LevelMode::Off {
            return (0.0, GainSource::Off);
        }
        let usable = |v: Option<f32>| v.filter(|v| v.is_finite());
        if let Some(gain) = usable(facts.fixed_gain_db) {
            return (gain.clamp(-60.0, 30.0), GainSource::Fixed);
        }
        let shift = self.target_lufs - REPLAYGAIN_LUFS;
        let by_album = self.mode == LevelMode::Album || in_album;
        let album = usable(facts.album_gain_db).map(|g| (g + shift, usable(facts.album_peak), GainSource::AlbumTag));
        let track = usable(facts.track_gain_db).map(|g| (g + shift, usable(facts.track_peak), GainSource::TrackTag));
        let measured = usable(facts.measured_lufs)
            .map(|lufs| (self.target_lufs - lufs, usable(facts.measured_peak), GainSource::Measured));
        // An album gain is only right for album play; without one, a
        // track's own gain is still better than none.
        let chosen = if by_album { album.or(track).or(measured) } else { track.or(measured) };
        let Some((gain, peak, source)) = chosen else {
            return (0.0, GainSource::Unknown);
        };
        let mut gain = gain + self.preamp_db;
        if let (true, Some(peak)) = (self.prevent_clipping, peak.filter(|p| *p > 0.0)) {
            // No further up than brings the peak to full scale.
            gain = gain.min(-20.0 * peak.log10());
        }
        if self.never_boost {
            gain = gain.min(0.0);
        }
        (gain.clamp(-60.0, 30.0), source)
    }
}

impl LevelFacts {
    /// What a file's ReplayGain or R128 tags say.
    pub fn from_tags(tags: &crate::decode::Tags) -> Self {
        Self {
            track_gain_db: tags.track_gain_db,
            album_gain_db: tags.album_gain_db,
            track_peak: tags.track_peak,
            album_peak: tags.album_peak,
            ..Default::default()
        }
    }
}

/// Measures the loudness (EBU R128, integrated) and the largest sample of
/// interleaved stereo audio.
pub struct LoudnessMeter {
    meter: Option<ebur128::EbuR128>,
    /// The largest sample so far. Kept here, a block at a time, which is
    /// several times quicker than having the meter look at each sample.
    peak: f32,
}

impl LoudnessMeter {
    pub fn new(rate: u32) -> Self {
        Self { meter: ebur128::EbuR128::new(crate::CHANNELS as u32, rate, ebur128::Mode::I).ok(), peak: 0.0 }
    }

    pub fn push(&mut self, stereo: &[f32]) {
        if let Some(meter) = self.meter.as_mut() {
            let _ = meter.add_frames_f32(stereo);
            self.peak = self.peak.max(crate::kernels::peak(stereo));
        }
    }

    /// The loudness in LUFS and the peak as a fraction of full scale.
    /// The loudness is `None` for audio too quiet or too short to measure.
    pub fn finish(&self) -> (Option<f32>, Option<f32>) {
        let Some(meter) = self.meter.as_ref() else { return (None, None) };
        let loudness = meter.loudness_global().ok().map(|l| l as f32).filter(|l| l.is_finite());
        let peak = Some(self.peak).filter(|p| p.is_finite());
        (loudness, peak)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn told_never_to_boost_a_quiet_track_stays_as_it_is() {
        // As the reference player levels: the gain and a preamp of 4 dB, and never above nothing.
        let leveling = Leveling { mode: LevelMode::Track, preamp_db: 4.0, never_boost: true, ..Default::default() };
        let gain = |db: f32| leveling.gain_db(&LevelFacts { track_gain_db: Some(db), ..Default::default() }, false).0;
        assert_eq!(gain(-9.0), -5.0);
        assert_eq!(gain(-4.0), 0.0);
        assert_eq!(gain(3.0), 0.0);
        assert_eq!(leveling.gain_db(&LevelFacts::default(), false).0, 0.0);
    }

    fn on(mode: LevelMode) -> Leveling {
        Leveling { mode, ..Default::default() }
    }

    #[test]
    fn off_means_no_gain() {
        let facts = LevelFacts { track_gain_db: Some(-7.0), ..Default::default() };
        assert_eq!(on(LevelMode::Off).gain_db(&facts, false), (0.0, GainSource::Off));
    }

    #[test]
    fn tags_come_before_measurement_and_the_callers_gain_before_both() {
        let mut facts = LevelFacts { measured_lufs: Some(-9.0), ..Default::default() };
        assert_eq!(on(LevelMode::Track).gain_db(&facts, false), (-9.0, GainSource::Measured));
        facts.track_gain_db = Some(-7.5);
        assert_eq!(on(LevelMode::Track).gain_db(&facts, false), (-7.5, GainSource::TrackTag));
        facts.fixed_gain_db = Some(-3.0);
        assert_eq!(on(LevelMode::Track).gain_db(&facts, false), (-3.0, GainSource::Fixed));
    }

    #[test]
    fn album_play_uses_the_album_gain() {
        let facts = LevelFacts { track_gain_db: Some(-4.0), album_gain_db: Some(-8.0), ..Default::default() };
        assert_eq!(on(LevelMode::Track).gain_db(&facts, false), (-4.0, GainSource::TrackTag));
        assert_eq!(on(LevelMode::Track).gain_db(&facts, true), (-8.0, GainSource::AlbumTag));
        assert_eq!(on(LevelMode::Album).gain_db(&facts, false), (-8.0, GainSource::AlbumTag));
        // Without an album gain the track's own is used.
        let facts = LevelFacts { track_gain_db: Some(-4.0), ..Default::default() };
        assert_eq!(on(LevelMode::Album).gain_db(&facts, false), (-4.0, GainSource::TrackTag));
    }

    #[test]
    fn another_target_shifts_tag_gains() {
        let leveling = Leveling { mode: LevelMode::Track, target_lufs: -14.0, prevent_clipping: false, ..Default::default() };
        let facts = LevelFacts { track_gain_db: Some(-7.0), ..Default::default() };
        assert_eq!(leveling.gain_db(&facts, false).0, -3.0);
        let facts = LevelFacts { measured_lufs: Some(-20.0), ..Default::default() };
        assert_eq!(leveling.gain_db(&facts, false).0, 6.0);
    }

    #[test]
    fn a_quiet_track_is_not_turned_up_into_clipping() {
        let facts = LevelFacts { track_gain_db: Some(9.0), track_peak: Some(0.5), ..Default::default() };
        let (gain, _) = on(LevelMode::Track).gain_db(&facts, false);
        assert!((gain - 6.0206).abs() < 1e-3);
        let free = Leveling { mode: LevelMode::Track, prevent_clipping: false, ..Default::default() };
        assert_eq!(free.gain_db(&facts, false).0, 9.0);
    }

    #[test]
    fn nothing_known_means_no_gain() {
        assert_eq!(on(LevelMode::Track).gain_db(&LevelFacts::default(), false), (0.0, GainSource::Unknown));
        let odd = LevelFacts { track_gain_db: Some(f32::NAN), ..Default::default() };
        assert_eq!(on(LevelMode::Track).gain_db(&odd, false), (0.0, GainSource::Unknown));
    }
}
