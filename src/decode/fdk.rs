//! AAC through Fraunhofer's FDK library, for what the Rust decoder does
//! not do: HE-AAC (the upper half of the spectrum rebuilt from the lower,
//! "SBR"), HE-AAC v2 (stereo rebuilt from mono, "PS"), and layouts past
//! 5.1.
//!
//! Plain AAC stays with the Rust decoder, which is some four times as
//! fast and gives floating-point samples; this library works in fixed
//! point and gives 16 bits.

use std::os::raw::c_int;

use rustyamp_fdk_aac as sys;

use super::downmix::{Downmix, Place};
use crate::CHANNELS;

/// The longest frame (2048 with SBR) on the most channels the library
/// gives (eight), with room to spare.
const MAX_SAMPLES: usize = 2048 * 8 * 2;

/// What the library says about the stream, once it has decoded a frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Stream {
    /// The rate of the output, which with SBR is twice the rate the
    /// file's own header names.
    pub rate: u32,
    pub channels: usize,
    /// Frames each packet gives.
    pub frame: usize,
    /// Nothing is rebuilt: the output is the coded band and channels, as
    /// the Rust decoder would give them.
    pub plain: bool,
}

pub struct Decoder {
    handle: sys::HANDLE_AACDECODER,
    config: Vec<u8>,
    pcm: Vec<i16>,
    wide: Vec<f32>,
    downmix: Option<Downmix>,
    /// The next frame starts afresh, as after a seek.
    fresh: bool,
}

// Safety: the handle is owned by this value alone and only used through
// `&mut self`; the library keeps no thread-local state.
unsafe impl Send for Decoder {}

impl Decoder {
    /// A decoder for raw AAC packets described by `config`, the "audio
    /// specific config" from the file.
    pub fn new(config: &[u8]) -> Result<Self, String> {
        // Safety: plain calls into the library; the handle is checked, and
        // closed again if the configuration is refused.
        unsafe {
            let handle = sys::aacDecoder_Open(sys::TT_MP4_RAW, 1);
            if handle.is_null() {
                return Err("the AAC library could not start".into());
            }
            let mut decoder = Self {
                handle,
                config: config.to_vec(),
                pcm: vec![0; MAX_SAMPLES],
                wide: Vec::new(),
                downmix: None,
                fresh: true,
            };
            // A lost packet is covered with noise shaped like its
            // neighbours. The library's own choice, fading between the
            // packets either side, holds every packet back by one to do
            // it, which would put the whole track a packet late.
            sys::aacDecoder_SetParam(handle, sys::AAC_CONCEAL_METHOD, 1);
            let mut conf = decoder.config.as_mut_ptr();
            let len = decoder.config.len() as sys::UINT;
            if sys::aacDecoder_ConfigRaw(handle, &mut conf, &len) != sys::AAC_DEC_OK {
                return Err("AAC of a kind the library does not decode".into());
            }
            // Every channel as it is: folding down is done here, in
            // floating point. No limiter: the engine has its own, and
            // this one would put the output some 60 ms behind. Without
            // it the output lines up with other decoders', the delay of
            // rebuilding the upper half included, which is also what
            // files count in the lead-in they state.
            for (param, value) in [
                (sys::AAC_PCM_MAX_OUTPUT_CHANNELS, 0),
                (sys::AAC_PCM_MIN_OUTPUT_CHANNELS, -1),
                (sys::AAC_PCM_LIMITER_ENABLE, 0),
            ] {
                sys::aacDecoder_SetParam(handle, param, value);
            }
            Ok(decoder)
        }
    }

    /// The configuration for a stream that comes without one (AAC in its
    /// own framing): plain AAC of this rate and channel count. The
    /// library finds SBR in such a stream by itself.
    pub fn plain_config(rate: u32, channels: usize) -> Option<Vec<u8>> {
        let index = super::aac::RATES.iter().position(|r| *r == rate)? as u8;
        let layout = match channels {
            1..=6 => channels as u8,
            8 => 7,
            _ => return None,
        };
        // Object type 2 (low complexity), the rate, the layout.
        Some(vec![2 << 3 | index >> 1, (index & 1) << 7 | layout << 3])
    }

    /// Forgets what came before, as for a seek.
    pub fn reset(&mut self) {
        // Safety: a plain call on a live handle.
        unsafe {
            sys::aacDecoder_SetParam(self.handle, sys::AAC_TPDEC_CLEAR_BUFFER, 1);
        }
        self.fresh = true;
    }

    /// What the library has found the stream to be. `None` before the
    /// first frame.
    pub fn stream(&self) -> Option<Stream> {
        // Safety: the library returns a pointer into the handle's own
        // state, valid while the handle is.
        let info = unsafe { sys::aacDecoder_GetStreamInfo(self.handle).as_ref()? };
        (info.sampleRate > 0 && info.numChannels > 0 && info.frameSize > 0).then(|| Stream {
            rate: info.sampleRate as u32,
            channels: info.numChannels as usize,
            frame: info.frameSize as usize,
            plain: info.sampleRate == info.aacSampleRate && info.numChannels == info.aacNumChannels,
        })
    }

    /// Where each output channel sits, from what the library says of them.
    fn places(&self) -> Option<Vec<Place>> {
        // Safety: as in `stream`; the two arrays are `numChannels` long.
        let (kinds, indices) = unsafe {
            let info = sys::aacDecoder_GetStreamInfo(self.handle).as_ref()?;
            let n = usize::try_from(info.numChannels).ok()?;
            if info.pChannelType.is_null() || info.pChannelIndices.is_null() {
                return None;
            }
            (std::slice::from_raw_parts(info.pChannelType, n), std::slice::from_raw_parts(info.pChannelIndices, n))
        };
        let count = |kind: sys::AUDIO_CHANNEL_TYPE| kinds.iter().filter(|k| **k == kind).count();
        // Within the front, and within the rear, the library numbers the
        // channels in the stream's order: of an odd number in front the
        // centre comes first, of an odd number behind it comes last, and
        // the rest are pairs, left then right.
        Some(
            kinds
                .iter()
                .zip(indices)
                .map(|(kind, index)| {
                    let (index, of) = (usize::from(*index), count(*kind));
                    match *kind {
                        sys::ACT_FRONT if of % 2 == 1 => match index {
                            0 => Place::Centre,
                            i if i % 2 == 1 => Place::Left,
                            _ => Place::Right,
                        },
                        sys::ACT_FRONT if index % 2 == 0 => Place::Left,
                        sys::ACT_FRONT => Place::Right,
                        sys::ACT_SIDE | sys::ACT_BACK => {
                            if of % 2 == 1 && index + 1 == of {
                                Place::RearCentre
                            } else if index % 2 == 0 {
                                Place::SurroundLeft
                            } else {
                                Place::SurroundRight
                            }
                        }
                        // The bass channel, and any above or below.
                        _ => Place::Unused,
                    }
                })
                .collect(),
        )
    }

    /// Decodes one packet to interleaved stereo in `out`, replacing its
    /// contents. Returns the number of frames, or `None` for a bad packet.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Option<usize> {
        out.clear();
        if packet.is_empty() {
            return None;
        }
        // Safety: the library copies from the packet into its own buffer
        // and does not keep the pointer; it only reads through it.
        unsafe {
            let mut data = packet.as_ptr() as *mut sys::UCHAR;
            let size = packet.len() as sys::UINT;
            let mut left = size;
            if sys::aacDecoder_Fill(self.handle, &mut data, &size, &mut left) != sys::AAC_DEC_OK
                || left != 0
            {
                self.reset();
                return None;
            }
        }
        let flags = if std::mem::take(&mut self.fresh) { sys::AACDEC_CLRHIST | sys::AACDEC_INTR } else { 0 };
        // Safety: the buffer is as long as the library is told it is.
        let result =
            unsafe { sys::aacDecoder_DecodeFrame(self.handle, self.pcm.as_mut_ptr(), self.pcm.len() as c_int, flags) };
        if result != sys::AAC_DEC_OK {
            // Whatever is left of the packet must not be taken for the
            // start of the next one.
            self.reset();
            return None;
        }
        let stream = self.stream()?;
        let samples = self.pcm.get(..stream.frame * stream.channels)?;
        const SCALE: f32 = 1.0 / 32768.0;
        if stream.channels == CHANNELS {
            out.extend(samples.iter().map(|s| f32::from(*s) * SCALE));
        } else {
            if self.downmix.as_ref().is_none_or(|d| d.channels() != stream.channels) {
                // Mono goes to both sides as it is.
                self.downmix = Some(match self.places().filter(|_| stream.channels > 1) {
                    Some(places) => Downmix::from_places(&places),
                    None => Downmix::unplaced(stream.channels),
                });
            }
            self.wide.clear();
            self.wide.extend(samples.iter().map(|s| f32::from(*s) * SCALE));
            if let Some(downmix) = &self.downmix {
                downmix.apply(&self.wide, out);
            }
        }
        Some(stream.frame)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Safety: the handle is live and not used again.
        unsafe { sys::aacDecoder_Close(self.handle) }
    }
}

/// The library's version, for reports.
#[allow(dead_code)]
pub fn library_version() -> String {
    // Safety: the library fills in an array of this many entries.
    unsafe {
        let mut info: [sys::LIB_INFO; sys::FDK_MODULE_LAST as usize] = std::mem::zeroed();
        sys::aacDecoder_GetLibInfo(info.as_mut_ptr());
        info.iter()
            .find(|i| i.module_id == sys::FDK_AACDEC)
            .map(|i| std::ffi::CStr::from_ptr(i.versionStr.as_ptr()).to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_configuration_names_the_rate_and_layout() {
        // 44.1 kHz stereo is the well-known 0x12 0x10.
        assert_eq!(Decoder::plain_config(44_100, 2), Some(vec![0x12, 0x10]));
        assert_eq!(Decoder::plain_config(22_050, 1), Some(vec![0x13, 0x88]));
        assert_eq!(Decoder::plain_config(48_000, 8), Some(vec![0x11, 0xb8]));
        assert_eq!(Decoder::plain_config(44_000, 2), None);
        assert_eq!(Decoder::plain_config(44_100, 7), None);
    }

    #[test]
    fn the_library_starts_and_refuses_nonsense() {
        let mut decoder = Decoder::new(&[0x12, 0x10]).expect("plain AAC");
        assert_eq!(decoder.stream(), None, "nothing is known before the first frame");
        let mut out = Vec::new();
        assert_eq!(decoder.decode(&[], &mut out), None);
        for junk in [&[0xffu8; 40][..], &[0x00; 3], &[0x5a; 700]] {
            // Whatever it makes of it, it comes back, and goes on working.
            let _ = decoder.decode(junk, &mut out);
        }
        assert!(Decoder::new(&[0xff, 0xff, 0xff]).is_err());
        assert!(!library_version().is_empty());
    }
}
