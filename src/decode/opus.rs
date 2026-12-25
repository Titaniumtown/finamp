//! Opus decoding with the reference library (libopus).

use std::ffi::c_int;

use opusic_sys as sys;

use crate::CHANNELS;

/// The longest packet Opus allows, in frames at 48 kHz (120 ms).
const MAX_PACKET_FRAMES: usize = 5760;

/// Opus always decodes at this rate.
pub const RATE: u32 = 48_000;

/// The identification header of an Opus stream ("OpusHead").
#[derive(Debug, Clone)]
pub struct Head {
    pub channels: u8,
    /// Frames at the start of the stream that are not audio.
    pub pre_skip: u16,
    /// Gain to apply to the decoded audio, in 1/256 dB.
    pub gain_q8: i16,
    streams: u8,
    coupled: u8,
    mapping: Vec<u8>,
}

impl Head {
    pub fn parse(data: &[u8]) -> Option<Head> {
        if data.len() < 19 || &data[..8] != b"OpusHead" {
            return None;
        }
        let channels = data[9];
        let pre_skip = u16::from_le_bytes([data[10], data[11]]);
        let gain_q8 = i16::from_le_bytes([data[16], data[17]]);
        let family = data[18];
        if channels == 0 {
            return None;
        }
        let (streams, coupled, mapping) = if family == 0 {
            if channels > 2 {
                return None;
            }
            (1, channels - 1, (0..channels).collect())
        } else {
            let table = data.get(21..21 + channels as usize)?;
            (data[19], data[20], table.to_vec())
        };
        Some(Head { channels, pre_skip, gain_q8, streams, coupled, mapping })
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_q8 as f32 / 256.0
    }
}

/// One Opus stream being decoded to interleaved stereo.
pub struct Decoder {
    state: *mut sys::OpusMSDecoder,
    /// Channels the library writes: one or two.
    width: usize,
    mono: Vec<f32>,
}

// The decoder state is only ever touched through `&mut self`.
unsafe impl Send for Decoder {}
unsafe impl Sync for Decoder {}

impl Decoder {
    pub fn new(head: &Head) -> Result<Self, String> {
        // Wider layouts keep their front left and right, which the library
        // can pick out itself. Their position follows the Vorbis channel
        // order: right is second for two and four channels, third otherwise.
        let width = (head.channels as usize).min(CHANNELS);
        let right = if matches!(head.channels, 2 | 4) { 1 } else { 2 };
        let picked: Vec<u8> = match head.channels {
            1 => vec![head.mapping[0]],
            2 => head.mapping.clone(),
            _ => vec![head.mapping[0], head.mapping[right]],
        };
        let mut error: c_int = 0;
        // Safety: `picked` has one entry per output channel, as required.
        let state = unsafe {
            sys::opus_multistream_decoder_create(
                RATE as i32,
                width as c_int,
                head.streams as c_int,
                head.coupled as c_int,
                picked.as_ptr(),
                &mut error,
            )
        };
        if state.is_null() || error != sys::OPUS_OK {
            return Err(format!("opus decoder: error {error}"));
        }
        let decoder = Self { state, width, mono: Vec::new() };
        if head.gain_q8 != 0 {
            // Safety: the state is valid and the request takes one integer.
            unsafe {
                sys::opus_multistream_decoder_ctl(
                    decoder.state,
                    sys::OPUS_SET_GAIN_REQUEST,
                    head.gain_q8 as c_int,
                );
            }
        }
        Ok(decoder)
    }

    /// Forgets everything decoded so far, for use after a jump.
    pub fn reset(&mut self) {
        // Safety: the state is valid and the request takes no argument.
        unsafe {
            sys::opus_multistream_decoder_ctl(self.state, sys::OPUS_RESET_STATE);
        }
    }

    /// Decodes one packet to interleaved stereo in `out`, replacing its
    /// contents. Returns the number of frames, or `None` for a bad packet.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Option<usize> {
        if packet.is_empty() {
            // The library would take this as a lost packet and invent audio.
            out.clear();
            return None;
        }
        let target = if self.width == CHANNELS { &mut *out } else { &mut self.mono };
        target.clear();
        target.resize(MAX_PACKET_FRAMES * self.width, 0.0);
        // Safety: the buffer holds the longest packet for this many channels.
        let frames = unsafe {
            sys::opus_multistream_decode_float(
                self.state,
                packet.as_ptr(),
                packet.len() as i32,
                target.as_mut_ptr(),
                MAX_PACKET_FRAMES as c_int,
                0,
            )
        };
        if frames < 0 {
            out.clear();
            return None;
        }
        let frames = frames as usize;
        target.truncate(frames * self.width);
        if self.width == 1 {
            out.clear();
            out.extend(self.mono.iter().flat_map(|&s| [s, s]));
        }
        Some(frames)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // Safety: created by the library and destroyed once.
        unsafe { sys::opus_multistream_decoder_destroy(self.state) }
    }
}

/// The version of the Opus library in use.
pub fn library_version() -> String {
    // Safety: the library returns a static, terminated string.
    unsafe { std::ffi::CStr::from_ptr(sys::opus_get_version_string()) }.to_string_lossy().into_owned()
}
