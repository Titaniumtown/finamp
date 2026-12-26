//! Decodes one track at its own sample rate, with exact positions.

use std::path::Path;

#[cfg(feature = "aac")]
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::well_known::CODEC_ID_OPUS;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::{Error as SymError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::packet::Packet;
use symphonia::core::units::Timestamp;

use super::downmix::Downmix;
#[cfg(feature = "fdk-aac")]
use super::fdk;
use super::input::{ByteSource, Cursor, FileBytes, SharedBytes, Skim};
use std::sync::Arc;
#[cfg(feature = "opus")]
use super::opus;
use super::tags::Tags;
use super::DecodeError;
use crate::error::{Error, ErrorKind, Trouble};
use crate::CHANNELS;

/// What is known about a track once it is open.
#[derive(Debug, Clone)]
pub struct TrackInfo {
    /// The rate the track decodes at.
    pub rate: u32,
    /// Channels in the file. The decoder always gives stereo.
    pub channels: usize,
    /// Bits to a sample, where the format has such a thing.
    pub bits: Option<u32>,
    /// Frames of audio, leaving out what the encoder added at either end.
    pub frames: Option<u64>,
    pub codec: String,
    /// Gain the decoder applies because the file's header asks for it.
    pub header_gain_db: f32,
    pub tags: Tags,
}

enum Codec {
    Symphonia(Box<dyn AudioDecoder>),
    #[cfg(feature = "opus")]
    Opus(opus::Decoder),
    /// AAC of the kinds the Rust decoder does not do.
    #[cfg(feature = "fdk-aac")]
    Fdk(fdk::Decoder),
}

/// A track being decoded to interleaved stereo at its own rate.
///
/// Frame 0 is the first frame of audio: what encoders add before it and
/// after the last one is left out, so tracks join without gaps.
pub struct TrackDecoder {
    format: Box<dyn FormatReader>,
    codec: Codec,
    track_id: u32,
    info: TrackInfo,
    /// Units of the container's clock per second.
    ticks_per_second: (u64, u64),
    /// The container's time for the first frame decoded.
    first: Option<i64>,
    /// Frames between the first one decoded and frame 0.
    lead: u64,
    /// Whether audio past the stated length is padding to drop.
    cut_end: bool,
    /// Frames still to drop, counted from the first one decoded.
    skip: u64,
    /// Whether the container's clock counts frames. If it is coarser, a
    /// seek cannot be placed by the clock.
    exact_clock: bool,
    /// The file's own timing cannot be trusted (see `ogg.rs`): the reader
    /// cannot seek in it, and positions are found by counting frames from
    /// the start with a fresh reader.
    loose: bool,
    /// The stated length is the reader's estimate (an MP3 file without a
    /// header that says, see `mp3.rs`, or AAC in its own framing): it is
    /// not used to cut anything off or to refuse a seek.
    length_guessed: bool,
    /// Prints every packet to the error output: for finding out what is
    /// odd about a file. Turned on by setting RUSTYAMP_DECODE_TRACE.
    trace: bool,
    bytes: SharedBytes,
    extension: Option<String>,
    /// How far before a seek target decoding restarts. Lossy codecs carry
    /// state from one packet to the next, and need a while before their
    /// output is what playing through would have given.
    run_up: u64,
    /// The last decoded packet as stereo.
    block: Vec<f32>,
    scratch: Vec<f32>,
    /// Folds the codec's channels down to stereo, once their layout is seen.
    downmix: Option<Downmix>,
    /// The frame the next block starts at.
    pos: u64,
    /// A block decoded while opening that has not been handed out.
    held: bool,
    /// Set by a seek: the next blocks are cut to start exactly at `pos`.
    landing: bool,
    ended: bool,
    /// A codec or container reader failed in a way it should not have;
    /// nothing more is asked of it.
    broken: bool,
    /// The reader was started without a look at the end of the file (see
    /// `ogg::end_not_there`): the length is not known and it cannot seek.
    unscanned: bool,
    /// The end of the last packet, which the container called padding.
    /// Padding is only ever at the end of a track: if another packet
    /// follows, this was audio and is played; if none does, it is dropped.
    /// Only used while `unscanned`, when where the track ends is not known.
    doubted: Vec<f32>,
    /// A packet read to find that out, for the next turn.
    stashed: Option<Packet>,
    /// Packets since the last look for the end of an `unscanned` file.
    since_look: u32,
    /// The file marks padding at the end of its last block where the
    /// reader does not see it (Opus in Matroska): the packet after the
    /// one in hand is read first, to know the last one when it comes.
    marks_end_apart: bool,
    /// Packets that would not decode and were played as silence.
    gaps: u64,
    /// Why the track ended before its end, if it did.
    failure: Option<Error>,
}

/// Sample rates outside this range are taken for damage.
const MIN_RATE: u32 = 2_000;
const MAX_RATE: u32 = 768_000;
/// The rate Opus decodes at.
const OPUS_RATE: u32 = 48_000;

impl TrackDecoder {
    pub fn open_file(path: &Path) -> Result<Self, DecodeError> {
        let bytes = FileBytes::open(path).map_err(DecodeError::Io)?;
        Self::open(Box::new(bytes), path.extension().and_then(|e| e.to_str()))
    }

    /// Opens a track. `extension` is a hint for telling the format.
    pub fn open(source: Box<dyn ByteSource>, extension: Option<&str>) -> Result<Self, DecodeError> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Self::open_inner(source, extension)))
            .unwrap_or_else(|_| Err(DecodeError::Unsupported("the file could not be read".into())))
    }

    /// The file's tags, those at its very end (ID3v1, APE) included.
    ///
    /// Opening a file that is still arriving leaves the end alone, so
    /// as to start playing sooner, and [`TrackInfo::tags`] is then
    /// without what is kept there: ReplayGain written by some tools into
    /// MP3 files, most of all. This reads them whatever it takes: for a
    /// file still arriving that is a request for its last few kilobytes.
    pub fn tags_of(source: Box<dyn ByteSource>, extension: Option<&str>) -> Result<Tags, DecodeError> {
        let read = move || {
            let stream = MediaSourceStream::new(Box::new(Cursor::plain(source)), Default::default());
            let mut hint = Hint::new();
            if let Some(ext) = extension {
                hint.with_extension(ext);
            }
            let mut format = super::registry::probe()
                .probe(&hint, stream, FormatOptions::default(), MetadataOptions::default())
                .map_err(|e| match e {
                    SymError::IoError(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => DecodeError::Io(e),
                    e => DecodeError::Unsupported(e.to_string()),
                })?;
            let track = format
                .default_track(TrackType::Audio)
                .map(|t| t.id)
                .ok_or_else(|| DecodeError::Unsupported("no audio track".into()))?;
            Ok(Tags::read(format.as_mut(), track))
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
            .unwrap_or_else(|_| Err(DecodeError::Unsupported("the file could not be read".into())))
    }

    /// For an Ogg file that was started on before its end had arrived:
    /// once the end is there, learns how long the track is. The reader
    /// in use is left as it is.
    fn learn_length(&mut self) {
        if super::ogg::end_not_there(&mut self.bytes.clone()) {
            return;
        }
        let Ok(format) = Self::reader(&self.bytes, self.extension.as_deref(), true) else { return };
        let track = format.default_track(TrackType::Audio).filter(|t| t.id == self.track_id);
        // The Ogg reader counts an Opus encoder's lead-in as audio.
        self.info.frames =
            track.and_then(|t| t.num_frames).filter(|n| *n > 0).map(|n| n.saturating_sub(self.lead));
    }

    /// A container reader at the start of the file. `to_the_end`: whether
    /// it may go to the end of the file to see how long the track is;
    /// without that it starts sooner on a file that is still arriving,
    /// and cannot seek.
    fn reader(
        bytes: &SharedBytes,
        extension: Option<&str>,
        to_the_end: bool,
    ) -> Result<Box<dyn FormatReader>, DecodeError> {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        // The audio of an MP4 file with its index at the end is only
        // passed over while the file is opened (see `Skim`).
        let skim = if to_the_end { super::mp4::audio_before_index(&mut bytes.clone()) } else { None };
        let (over, used) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let probe = |skim: Option<(u64, u64)>| {
            let source = Box::new(bytes.clone());
            let mut cursor = if to_the_end { Cursor::for_probing(source) } else { Cursor::without_length(source) };
            if let Some((from, to)) = skim {
                cursor = cursor.skimming(Skim { from, to, over: over.clone(), used: used.clone() });
            }
            let stream = MediaSourceStream::new(Box::new(cursor), Default::default());
            let mut hint = Hint::new();
            if let Some(ext) = extension {
                hint.with_extension(ext);
            }
            super::registry::probe()
                .probe(&hint, stream, FormatOptions::default(), MetadataOptions::default())
                .map_err(|e| match e {
                    // Bytes that could not be fetched say nothing about the format.
                    SymError::IoError(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => DecodeError::Io(e),
                    e => DecodeError::Unsupported(e.to_string()),
                })
        };
        let format = probe(skim);
        over.store(true, Relaxed);
        // The MP4 reader starts over from the top once it has the index,
        // and keeps nothing of what it passed over. Nothing else is
        // expected to open such a file; if something did, or the reader
        // gave up, it is done again the plain way.
        let plain = !used.load(Relaxed) || format.as_ref().is_ok_and(|f| f.format_info().short_name == "isomp4");
        if plain { format } else { probe(None) }
    }

    fn open_inner(mut source: Box<dyn ByteSource>, extension: Option<&str>) -> Result<Self, DecodeError> {
        let mp4 = super::mp4::gapless(source.as_mut());
        // An Ogg file still arriving is started on without its end, and
        // without the look through its first pages for positions that
        // cannot be trusted: both are seconds of music to wait for. The
        // end is looked at when a seek first needs it, and untrustworthy
        // positions are dealt with as they come (see `fill`).
        let unscanned = super::ogg::end_not_there(source.as_mut());
        let loose = !unscanned && super::ogg::loose_positions(source.as_mut());
        let mp3_guess = super::mp3::length_is_a_guess(source.as_mut());
        let bytes = SharedBytes::new(source);
        let mut format = Self::reader(&bytes, extension, !unscanned)?;
        let unsupported = |m: &str| DecodeError::Unsupported(m.into());
        let track = format.default_track(TrackType::Audio).ok_or_else(|| unsupported("no audio track"))?;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| unsupported("no audio parameters"))?
            .clone();
        let params = &params;
        // Opus always decodes at its own rate, whatever the container says.
        #[allow(unused_mut)]
        let mut rate = if params.codec == CODEC_ID_OPUS {
            OPUS_RATE
        } else {
            params.sample_rate.ok_or_else(|| unsupported("unknown sample rate"))?
        };
        // A damaged header can claim anything; what follows sizes buffers
        // by the rate.
        if !(MIN_RATE..=MAX_RATE).contains(&rate) {
            return Err(unsupported("sample rate out of range"));
        }
        let track_id = track.id;
        #[allow(unused_mut)]
        // A file stored in fragments gives its tracks a length of zero.
        let mut frames = track.num_frames.filter(|n| *n > 0);
        #[cfg(feature = "opus")]
        let delay = track.delay.map(u64::from);
        #[allow(unused_mut)]
        let mut channels = params.channels.as_ref().map_or(0, |c| c.count());
        let ticks_per_second = match track.time_base {
            Some(tb) if tb.numer.get() > 0 => (u64::from(tb.denom.get()), u64::from(tb.numer.get())),
            _ => (u64::from(rate), 1),
        };
        #[allow(unused_mut)]
        let mut header_gain_db = 0.0;
        // Frames at the start that the container leaves for us to drop.
        #[allow(unused_mut)]
        let mut lead = 0;
        // A packet read to find out what the stream is, to be decoded first.
        #[allow(unused_mut)]
        let mut stashed = None;
        let (codec, name) = if params.codec == CODEC_ID_OPUS {
            #[cfg(feature = "opus")]
            {
                let head = params
                    .extra_data
                    .as_deref()
                    .and_then(opus::Head::parse)
                    .ok_or_else(|| unsupported("bad Opus header"))?;
                header_gain_db = head.gain_db();
                match delay {
                    // The Ogg reader counts the encoder's lead-in as audio.
                    Some(delay) => {
                        lead = delay;
                        frames = frames.map(|n| n.saturating_sub(delay));
                    }
                    // WebM says nothing usable about either end. The start
                    // is in the Opus header; the padding at the end stays.
                    None => {
                        lead = u64::from(head.pre_skip);
                        frames = None;
                    }
                }
                let decoder = opus::Decoder::new(&head).map_err(DecodeError::Unsupported)?;
                (Codec::Opus(decoder), "opus".to_string())
            }
            #[cfg(not(feature = "opus"))]
            return Err(unsupported("built without Opus"));
        } else {
            let made = super::registry::codecs().make_audio_decoder(params, &AudioDecoderOptions::default());
            #[cfg(feature = "fdk-aac")]
            let wider = if params.codec == CODEC_ID_AAC {
                let (found, packet) = Self::wider_aac(params, made.is_ok(), format.as_mut(), track_id);
                stashed = packet;
                found
            } else {
                None
            };
            #[cfg(not(feature = "fdk-aac"))]
            let wider: Option<(Codec, u32, usize)> = None;
            match (wider, made) {
                (Some((codec, its_rate, its_channels)), _) => {
                    if !(MIN_RATE..=MAX_RATE).contains(&its_rate) {
                        return Err(unsupported("sample rate out of range"));
                    }
                    // The container counts in its own clock, which for
                    // these is often that of the coded band: half this.
                    let (per_second, per_tick) = ticks_per_second;
                    let scale = |n: u64| {
                        (u128::from(n) * u128::from(its_rate) * u128::from(per_tick) / u128::from(per_second.max(1)))
                            as u64
                    };
                    frames = frames.map(scale);
                    rate = its_rate;
                    channels = its_channels;
                    (codec, "aac".to_string())
                }
                (None, Ok(decoder)) => {
                    let name = decoder.codec_info().short_name.to_string();
                    // HE-AAC without the decoder for it: only the coded
                    // band is decoded, at its own rate, which is half
                    // the one such a file usually states.
                    #[cfg(feature = "aac")]
                    if let Some(coded) = params
                        .extra_data
                        .as_deref()
                        .filter(|_| params.codec == CODEC_ID_AAC)
                        .and_then(super::aac::Config::parse)
                        .map(|config| config.rate)
                        .filter(|coded| *coded != rate && (MIN_RATE..=MAX_RATE).contains(coded))
                    {
                        let (per_second, per_tick) = ticks_per_second;
                        frames = frames.map(|n| {
                            (u128::from(n) * u128::from(coded) * u128::from(per_tick) / u128::from(per_second.max(1)))
                                as u64
                        });
                        rate = coded;
                    }
                    (Codec::Symphonia(decoder), name)
                }
                (None, Err(e)) => return Err(DecodeError::Unsupported(e.to_string())),
            }
        };
        // A second costs a few milliseconds to decode and leaves nothing of
        // the restart: for Opus the output is then the same to the last bit,
        // where the 80 ms its specification asks for leaves it 25 dB off.
        // An MP4 file's own account of where the track starts and ends.
        let mut cut_end = false;
        #[cfg(feature = "opus")]
        let mp4 = mp4.filter(|_| !matches!(codec, Codec::Opus(_)));
        if let Some(g) = mp4 {
            // The file's clock can be half the output rate (HE-AAC).
            let scale = |n: u64| (u128::from(n) * u128::from(rate) / u128::from(g.timescale)) as u64;
            lead = scale(g.lead);
            let decoded = frames.map(|n| n.saturating_sub(lead));
            frames = match (g.frames.map(scale), decoded) {
                (Some(stated), Some(decoded)) => Some(stated.min(decoded)),
                (stated, decoded) => stated.or(decoded),
            };
            cut_end = g.frames.is_some() && g.exact;
        }
        let is_mp3 = name == "mp3";
        let marks_end_apart = name == "opus" && format.format_info().short_name == "matroska";
        // AAC in its own framing has no index and states no length: the
        // reader works one out from the size of a few hundred packets.
        let adts_guess = format.format_info().short_name == "aac";
        let lossless = name.starts_with("pcm") || matches!(name.as_str(), "flac" | "alac" | "wavpack");
        let run_up = if lossless { 0 } else { u64::from(rate) };
        let tags = Tags::read(format.as_mut(), track_id);
        let bits = format
            .tracks()
            .iter()
            .find(|t| t.id == track_id)
            .and_then(|t| t.codec_params.as_ref()?.audio()?.bits_per_sample)
            .filter(|_| lossless);
        let info = TrackInfo { rate, channels, bits, frames, codec: name, header_gain_db, tags };
        let mut decoder = Self {
            format,
            codec,
            track_id,
            info,
            ticks_per_second,
            first: None,
            lead,
            cut_end,
            skip: lead,
            exact_clock: ticks_per_second == (u64::from(rate), 1),
            loose,
            length_guessed: (mp3_guess && is_mp3) || adts_guess,
            trace: std::env::var_os("RUSTYAMP_DECODE_TRACE").is_some(),
            bytes,
            extension: extension.map(str::to_string),
            run_up,
            block: Vec::new(),
            scratch: Vec::new(),
            downmix: None,
            pos: 0,
            held: false,
            landing: false,
            ended: false,
            broken: false,
            unscanned,
            doubted: Vec::new(),
            stashed,
            since_look: 0,
            marks_end_apart,
            gaps: 0,
            failure: None,
        };
        // The first packet says where on the container's clock the audio
        // starts, which every later position is counted from.
        decoder.held = decoder.fill_guarded();
        decoder.ended = !decoder.held;
        Ok(decoder)
    }

    pub fn info(&self) -> &TrackInfo {
        &self.info
    }

    /// The frame the next block starts at.
    pub fn position(&self) -> u64 {
        if self.held {
            self.pos - (self.block.len() / CHANNELS) as u64
        } else {
            self.pos
        }
    }

    /// The next stretch of audio, or `None` at the end.
    pub fn next_block(&mut self) -> Option<&[f32]> {
        if self.held {
            self.held = false;
            return Some(&self.block);
        }
        if self.ended || !self.fill_guarded() {
            self.ended = true;
            return None;
        }
        Some(&self.block)
    }

    /// [`TrackDecoder::fill`], with a failure inside a codec or container
    /// reader (which a damaged file can provoke) taken as the end of the
    /// track instead of taking the program down.
    fn fill_guarded(&mut self) -> bool {
        if self.unscanned && self.info.frames.is_none() {
            // Looked at now and then: the end arrives when the download
            // is done, or sooner if something asks for it.
            self.since_look += 1;
            if self.since_look >= 25 {
                self.since_look = 0;
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.learn_length()));
            }
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.fill())) {
            Ok(more) => more,
            Err(_) => {
                self.block.clear();
                self.broken = true;
                self.failure = Some(Error::new(ErrorKind::Damaged, "the decoder failed on this file"));
                false
            }
        }
    }

    /// What has gone wrong while decoding, so far.
    pub fn trouble(&self) -> Trouble {
        Trouble { gaps: self.gaps, cut_short: self.failure.clone() }
    }

    /// Notes that the track has stopped at `self.pos`, if that is short
    /// of where the file said it would end. `why`: what the reader said.
    fn note_early_end(&mut self, why: Option<&SymError>) {
        let rate = u64::from(self.info.rate);
        let short_by = match self.info.frames {
            Some(total) if !self.length_guessed => total.saturating_sub(self.pos),
            _ => 0,
        };
        let failed_read = match why {
            Some(SymError::IoError(e)) => e.kind() != std::io::ErrorKind::UnexpectedEof,
            _ => false,
        };
        // Lengths in files are often a little out; reading that fails is
        // always worth saying.
        if short_by <= rate && !failed_read {
            return;
        }
        let at = self.pos as f64 / rate as f64;
        let mut message = match self.info.frames {
            Some(total) if short_by > 0 => {
                format!("the track stops at {at:.1} s of {:.1} s", total as f64 / rate as f64)
            }
            _ => format!("the track stops at {at:.1} s"),
        };
        if let Some(e) = why {
            message = format!("{message}: {e}");
        }
        let kind = match why {
            // A byte source's own account of what went wrong, if it gave one.
            Some(SymError::IoError(e)) if failed_read => {
                e.get_ref().and_then(|inner| inner.downcast_ref::<Error>()).map_or(ErrorKind::Io, |ours| ours.kind)
            }
            _ => ErrorKind::Damaged,
        };
        self.failure = Some(Error::new(kind, message));
    }

    /// Continues from `frame`. The audio that follows is what decoding from
    /// the start would have given at that frame.
    pub fn seek(&mut self, frame: u64) -> Result<(), DecodeError> {
        if self.broken {
            return Err(DecodeError::Unsupported("the decoder failed earlier".into()));
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.seek_inner(frame))) {
            Ok(result) => result,
            Err(_) => {
                self.block.clear();
                self.held = false;
                self.ended = true;
                self.broken = true;
                Err(DecodeError::Unsupported("the decoder failed while seeking".into()))
            }
        }
    }

    fn seek_inner(&mut self, frame: u64) -> Result<(), DecodeError> {
        // Reading that failed may work this time.
        self.failure = None;
        self.stashed = None;
        let Some(first) = self.first else {
            return Ok(());
        };
        if self.unscanned {
            // Now the end is needed: a reader that has seen it takes over.
            let format = Self::reader(&self.bytes, self.extension.as_deref(), true)?;
            let track = format.default_track(TrackType::Audio).filter(|t| t.id == self.track_id);
            let Some(track) = track else {
                return Err(DecodeError::Unsupported("the file changed".into()));
            };
            if self.info.frames.is_none() {
                // The Ogg reader counts an Opus encoder's lead-in as audio.
                self.info.frames = track.num_frames.filter(|n| *n > 0).map(|n| n.saturating_sub(self.lead));
            }
            self.format = format;
            self.unscanned = false;
            self.doubted.clear();
            self.stashed = None;
            // The look through the first pages that was put off at the start.
            self.loose |= super::ogg::loose_positions(&mut self.bytes.clone());
        }
        if !self.length_guessed && self.info.frames.is_some_and(|total| frame >= total) {
            // At or past the end there is nothing to decode.
            self.pos = self.info.frames.unwrap_or(frame);
            self.block.clear();
            self.held = false;
            self.landing = false;
            self.ended = true;
            return Ok(());
        }
        // Near the start, go back to the first packet and count frames.
        // That is also the only exact way when the container's clock is
        // coarser than a frame (WebM counts milliseconds, and its reader
        // does not always land before the target). For Opus the packets on
        // the way are counted without being decoded (see `fill`), which
        // is some hundred times quicker; for anything else it costs
        // decoding everything up to the target.
        if self.loose {
            // Start over and count.
            let format = Self::reader(&self.bytes, self.extension.as_deref(), true)?;
            if format.default_track(TrackType::Audio).map(|t| t.id) != Some(self.track_id) {
                return Err(DecodeError::Unsupported("the file changed".into()));
            }
            self.format = format;
            match &mut self.codec {
                Codec::Symphonia(d) => d.reset(),
                #[cfg(feature = "opus")]
                Codec::Opus(d) => d.reset(),
                #[cfg(feature = "fdk-aac")]
                Codec::Fdk(d) => d.reset(),
            }
            self.pos = frame;
            self.block.clear();
            self.held = false;
            self.landing = false;
            self.skip = self.lead + frame;
            self.ended = false;
            return Ok(());
        }
        let from_start = frame <= self.run_up || !self.exact_clock;
        let origin = first.saturating_add(self.ticks(self.lead));
        let ts = if from_start { first } else { origin + self.ticks(frame - self.run_up) };
        let seek = |format: &mut dyn FormatReader, ts: i64, track_id: u32| {
            format.seek(SeekMode::Accurate, SeekTo::Timestamp { ts: Timestamp::new(ts), track_id })
        };
        let mut result = seek(self.format.as_mut(), ts, self.track_id);
        if from_start && result.is_err() && first < 0 {
            // Some readers will not seek to before their zero.
            result = seek(self.format.as_mut(), 0, self.track_id);
        }
        match result {
            Ok(_) => {}
            Err(SymError::SeekError(SeekErrorKind::OutOfRange)) => {
                // Past the end of a track whose length was not known.
                self.block.clear();
                self.held = false;
                self.landing = false;
                self.ended = true;
                return Ok(());
            }
            Err(e) => return Err(DecodeError::Unsupported(format!("seek: {e}"))),
        }
        match &mut self.codec {
            Codec::Symphonia(d) => d.reset(),
            #[cfg(feature = "opus")]
            Codec::Opus(d) => d.reset(),
            #[cfg(feature = "fdk-aac")]
            Codec::Fdk(d) => d.reset(),
        }
        self.pos = frame;
        self.block.clear();
        self.held = false;
        self.landing = !from_start;
        self.skip = if from_start { self.lead + frame } else { 0 };
        self.ended = false;
        Ok(())
    }

    /// Frames to the container's clock.
    fn ticks(&self, frames: u64) -> i64 {
        let (per_second, seconds) = self.ticks_per_second;
        (u128::from(frames) * u128::from(per_second) / (u128::from(seconds) * u128::from(self.info.rate))) as i64
    }

    /// The container's clock to frames, to the nearest.
    fn frames_of(&self, ticks: i64) -> i64 {
        let (per_second, seconds) = self.ticks_per_second;
        let scale = i128::from(seconds) * i128::from(self.info.rate);
        ((i128::from(ticks) * scale * 2 + i128::from(per_second)).div_euclid(2 * i128::from(per_second))) as i64
    }

    /// Undoes an end trim on a packet that lies wholly before the stated
    /// end of the track. Padding is only ever at the end; a reader that
    /// reports it earlier has been misled by the file. Ogg files exist
    /// whose pages are marked as finishing no packet when they finish
    /// several, and each such page would otherwise be dropped whole.
    fn distrust_early_end_trim(&mut self, packet: &mut Packet) {
        let trim = packet.trim_end.get();
        let (Some(total), Some(first)) = (self.info.frames, self.first) else { return };
        if trim == 0 {
            return;
        }
        let whole_end = packet
            .pts
            .get()
            .saturating_add(packet.trim_start.get() as i64)
            .saturating_add(packet.dur.get() as i64)
            .saturating_add(trim as i64);
        let origin = first.saturating_add(self.ticks(self.lead));
        if self.length_guessed {
            packet.dur = (packet.dur.get().saturating_add(trim)).into();
            packet.trim_end = 0u64.into();
        } else if self.frames_of(whole_end.saturating_sub(origin)) <= total as i64 {
            packet.dur = (packet.dur.get().saturating_add(trim)).into();
            packet.trim_end = 0u64.into();
            // Its timing is not to be relied on for seeking either.
            self.loose = true;
        }
    }

    /// A decoder for an AAC stream that has more in it than the Rust
    /// decoder gives (or that it refuses), with the rate and channel count
    /// the stream turns out to have. Finding out takes decoding a packet,
    /// which is handed back to be decoded again as the first.
    #[cfg(feature = "fdk-aac")]
    fn wider_aac(
        params: &symphonia::core::codecs::audio::AudioCodecParameters,
        rust_can: bool,
        format: &mut dyn FormatReader,
        track_id: u32,
    ) -> (Option<(Codec, u32, usize)>, Option<Packet>) {
        let channels = params.channels.as_ref().map_or(0, |c| c.count());
        // AAC in its own framing comes without a configuration.
        let config = match (&params.extra_data, params.sample_rate) {
            (Some(config), _) => config.to_vec(),
            (None, Some(rate)) => match fdk::Decoder::plain_config(rate, channels) {
                Some(config) => config,
                None => return (None, None),
            },
            (None, None) => return (None, None),
        };
        let wanted = match super::aac::Config::parse(&config) {
            Some(config) => !rust_can || config.may_be_more_than_plain(),
            None => !rust_can,
        };
        if !wanted {
            return (None, None);
        }
        let Ok(mut decoder) = fdk::Decoder::new(&config) else { return (None, None) };
        let packet = loop {
            match format.next_packet() {
                Ok(Some(packet)) if packet.track_id == track_id => break packet,
                Ok(Some(_)) => continue,
                _ => return (None, None),
            }
        };
        let mut block = Vec::new();
        let stream = decoder.decode(&packet.data, &mut block).and_then(|_| decoder.stream());
        decoder.reset();
        match stream {
            // Plain after all, and the Rust decoder is four times as fast.
            Some(stream) if stream.plain && rust_can => (None, Some(packet)),
            Some(stream) => (Some((Codec::Fdk(decoder), stream.rate, stream.channels)), Some(packet)),
            None => (None, Some(packet)),
        }
    }

    /// Decodes packets until one gives audio. Returns false at the end.
    fn fill(&mut self) -> bool {
        loop {
            let next = match self.stashed.take() {
                Some(packet) => Ok(Some(packet)),
                None => self.format.next_packet(),
            };
            let packet = match next {
                Ok(Some(p)) => p,
                Ok(None) => {
                    // What the last packet called padding was padding.
                    self.doubted.clear();
                    self.note_early_end(None);
                    return false;
                }
                Err(e) => {
                    if self.trace {
                        eprintln!("reader: {e}");
                    }
                    self.doubted.clear();
                    self.note_early_end(Some(&e));
                    return false;
                }
            };
            if packet.track_id != self.track_id {
                continue;
            }
            if !self.doubted.is_empty() {
                // A packet after one that claimed to end in padding: that
                // was audio, then, and the file's positions are not to
                // be relied on.
                self.loose = true;
                self.stashed = Some(packet);
                self.block.clear();
                self.block.append(&mut self.doubted);
                let frames = self.block.len() / CHANNELS;
                let early = (self.skip as usize).min(frames);
                self.block.drain(..early * CHANNELS);
                self.skip -= early as u64;
                if self.block.is_empty() {
                    continue;
                }
                self.pos += (self.block.len() / CHANNELS) as u64;
                return true;
            }
            // Far before the target of a seek that counts its way from
            // the start of the file, a packet only has to be counted,
            // not decoded: decoding starts a second before the target,
            // which leaves nothing of the jump in the output.
            #[cfg(feature = "opus")]
            if matches!(self.codec, Codec::Opus(_)) && packet.trim_start.get() == 0 && packet.trim_end.get() == 0 {
                if let Some(frames) = opus::packet_frames(&packet.data) {
                    if self.skip >= self.run_up + frames {
                        self.skip -= frames;
                        continue;
                    }
                }
            }
            let mut packet = packet;
            let mut doubtful = 0;
            if self.unscanned {
                // Where the track ends is not known, so whether this is
                // the last packet is not either: its padding is decoded
                // and set aside until the next packet, or the end, tells.
                let trim = packet.trim_end.get();
                if trim > 0 {
                    packet.dur = (packet.dur.get().saturating_add(trim)).into();
                    packet.trim_end = 0u64.into();
                    doubtful = self.frames_of(trim as i64).max(0) as usize;
                }
            } else {
                self.distrust_early_end_trim(&mut packet);
            }
            // Frames at the end of this packet that the file calls padding.
            let mut padding = 0;
            if self.marks_end_apart && self.stashed.is_none() {
                let last = loop {
                    match self.format.next_packet() {
                        Ok(Some(next)) if next.track_id != self.track_id => continue,
                        Ok(Some(next)) => {
                            self.stashed = Some(next);
                            break false;
                        }
                        Ok(None) => break true,
                        // Not a clean end: nothing is known about it.
                        Err(_) => break false,
                    }
                };
                if last {
                    let ns = super::mkv::end_padding(&mut self.bytes.clone(), self.track_id).unwrap_or(0);
                    padding = (u128::from(ns) * u128::from(self.info.rate) / 1_000_000_000) as usize;
                }
            }
            self.decode(&packet);
            if padding > 0 {
                let keep = (self.block.len() / CHANNELS).saturating_sub(padding);
                self.block.truncate(keep * CHANNELS);
            }
            if doubtful > 0 {
                let keep = (self.block.len() / CHANNELS).saturating_sub(doubtful);
                self.doubted.extend_from_slice(&self.block[keep * CHANNELS..]);
                self.block.truncate(keep * CHANNELS);
            }
            let frames = self.block.len() / CHANNELS;
            if self.trace {
                eprintln!(
                    "packet: time {} length {} trim {}+{} bytes {} gave {} frames",
                    packet.pts.get(),
                    packet.dur.get(),
                    packet.trim_start.get(),
                    packet.trim_end.get(),
                    packet.data.len(),
                    frames
                );
            }
            // Where the first frame that survived trimming sits.
            let start_ticks = packet.pts.get().saturating_add(packet.trim_start.get() as i64);
            let first = *self.first.get_or_insert(start_ticks);
            if self.skip > 0 {
                let early = (self.skip as usize).min(frames);
                self.block.drain(..early * CHANNELS);
                self.skip -= early as u64;
            } else if self.landing {
                let origin = first.saturating_add(self.ticks(self.lead));
                let start = self.frames_of(start_ticks - origin);
                let early = (self.pos as i64 - start).clamp(0, frames as i64) as usize;
                self.block.drain(..early * CHANNELS);
                if early == frames && start + (frames as i64) <= self.pos as i64 {
                    // Wholly before the target: part of the run-up.
                    continue;
                }
                self.landing = false;
                self.pos = self.pos.max(start.max(0) as u64);
            }
            if let (true, Some(total)) = (self.cut_end, self.info.frames) {
                // What lies past the stated end is the encoder's padding.
                let room = total.saturating_sub(self.pos) as usize;
                if room == 0 {
                    self.block.clear();
                    return false;
                }
                self.block.truncate(room.min(self.block.len() / CHANNELS) * CHANNELS);
            }
            if self.block.is_empty() {
                continue;
            }
            self.pos += (self.block.len() / CHANNELS) as u64;
            return true;
        }
    }

    /// Decodes `packet` into `block`. A packet that cannot be decoded gives
    /// silence of its length, so positions stay true.
    fn decode(&mut self, packet: &Packet) {
        self.block.clear();
        let decoded = match &mut self.codec {
            #[cfg(feature = "fdk-aac")]
            Codec::Fdk(decoder) => decoder.decode(&packet.data, &mut self.block).is_some(),
            Codec::Symphonia(decoder) => match decoder.decode(packet) {
                Ok(audio) => {
                    let layout = audio.spec().channels();
                    let channels = layout.count();
                    if channels == CHANNELS {
                        audio.copy_to_vec_interleaved(&mut self.block);
                    } else if channels > 0 {
                        self.scratch.clear();
                        audio.copy_to_vec_interleaved(&mut self.scratch);
                        if self.downmix.as_ref().is_none_or(|d| d.channels() != channels) {
                            // AAC gives its channels in the stream's own
                            // order, not the layout's.
                            let aac = Some(()).filter(|_| self.info.codec == "aac");
                            self.downmix = Some(match aac.and_then(|_| super::downmix::aac_order(channels)) {
                                Some(places) => Downmix::from_places(places),
                                None => Downmix::for_layout(layout),
                            });
                        }
                        if let Some(downmix) = &self.downmix {
                            downmix.apply(&self.scratch, &mut self.block);
                        }
                    }
                    channels > 0
                }
                Err(_) => false,
            },
            #[cfg(feature = "opus")]
            Codec::Opus(decoder) => match decoder.decode(&packet.data, &mut self.block) {
                Some(frames) => {
                    // The container says how much of the packet is not audio.
                    let end = (packet.trim_end.get() as usize).min(frames);
                    self.block.truncate((frames - end) * CHANNELS);
                    let start = (packet.trim_start.get() as usize).min(frames - end);
                    self.block.drain(..start * CHANNELS);
                    true
                }
                None => false,
            },
        };
        if !decoded {
            // Not counted in the run-up to a seek target, where a codec
            // may rightly refuse its first packets.
            if self.skip == 0 && !self.landing {
                self.gaps += 1;
            }
            // A damaged packet can claim any length; no real one is longer
            // than a couple of seconds.
            let longest = self.info.rate as usize * 2;
            let frames = (self.frames_of(packet.dur.get() as i64).max(0) as usize).min(longest);
            self.block.clear();
            self.block.resize(frames * CHANNELS, 0.0);
        }
    }
}
