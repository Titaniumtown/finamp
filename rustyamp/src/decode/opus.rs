//! Opus decoding with the reference library (libopus).

use std::ffi::c_int;

use opusic_sys as sys;

use super::downmix::{vorbis_order, Downmix};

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
    /// Whether the channels are in the standard order for their count.
    placed: bool,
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
        Some(Head { channels, pre_skip, gain_q8, placed: family == 1, streams, coupled, mapping })
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_q8 as f32 / 256.0
    }
}

/// One Opus stream being decoded to interleaved stereo.
pub struct Decoder {
    state: *mut sys::OpusMSDecoder,
    /// Channels the library writes.
    width: usize,
    /// What the library wrote, when that is not stereo.
    wide: Vec<f32>,
    /// Folds it down to stereo.
    downmix: Option<Downmix>,
}

// The decoder state is only ever touched through `&mut self`.
unsafe impl Send for Decoder {}
unsafe impl Sync for Decoder {}

impl Decoder {
    pub fn new(head: &Head) -> Result<Self, String> {
        // Surround in the standard order is decoded whole and folded down.
        // Other wide layouts keep their first two channels, which the
        // library can pick out itself.
        let places = if head.placed { vorbis_order(head.channels as usize) } else { None };
        let (picked, downmix): (Vec<u8>, Option<Downmix>) = match (head.channels, places) {
            (1, _) => (vec![head.mapping[0]], Some(Downmix::unplaced(1))),
            (2, _) => (head.mapping.clone(), None),
            (_, Some(places)) => (head.mapping.clone(), Some(Downmix::from_places(places))),
            _ => (head.mapping[..2].to_vec(), None),
        };
        let width = picked.len();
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
        let decoder = Self { state, width, wide: Vec::new(), downmix };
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
        // What the packet says it holds, where that can be right: the library
        // refuses one that holds more than there is room for.
        let room = packet_frames(packet).map_or(MAX_PACKET_FRAMES, |frames| frames as usize);
        let target = if self.downmix.is_none() { &mut *out } else { &mut self.wide };
        target.clear();
        target.resize(room * self.width, 0.0);
        // Safety: the buffer holds `room` frames for this many channels.
        let frames = unsafe {
            sys::opus_multistream_decode_float(
                self.state,
                packet.as_ptr(),
                packet.len() as i32,
                target.as_mut_ptr(),
                room as c_int,
                0,
            )
        };
        if frames < 0 {
            out.clear();
            return None;
        }
        let frames = frames as usize;
        target.truncate(frames * self.width);
        if let Some(downmix) = &self.downmix {
            out.clear();
            downmix.apply(&self.wide, out);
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

/// How many frames (at 48 kHz) a packet holds, from its first bytes,
/// without decoding it. `None` for a packet that cannot be right.
pub fn packet_frames(packet: &[u8]) -> Option<u64> {
    let toc = *packet.first()?;
    // Frames of 2.5 ms are 120 samples.
    let each = match toc >> 3 {
        config @ 0..=11 => [480, 960, 1920, 2880][usize::from(config & 3)],
        config @ 12..=15 => [480, 960][usize::from(config & 1)],
        config => [120, 240, 480, 960][usize::from(config & 3)],
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(*packet.get(1)? & 0x3f),
    };
    let frames = each * count;
    // No packet is longer than 120 ms.
    (count > 0 && frames <= 5760).then_some(frames)
}

/// The version of the Opus library in use.
pub fn library_version() -> String {
    // Safety: the library returns a static, terminated string.
    unsafe { std::ffi::CStr::from_ptr(sys::opus_get_version_string()) }.to_string_lossy().into_owned()
}
