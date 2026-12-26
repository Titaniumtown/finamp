//! The decoder of the Fraunhofer FDK AAC library, built from the source in
//! `fdk/`, and the declarations of it that RustyAmp uses. They follow
//! `fdk/libAACdec/include/aacdecoder_lib.h` and
//! `fdk/libSYS/include/FDK_audio.h`, which say what each is for.

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

use std::os::raw::{c_char, c_int, c_schar, c_short, c_uchar, c_uint};

pub type INT = c_int;
pub type UINT = c_uint;
pub type UCHAR = c_uchar;
pub type SCHAR = c_schar;
/// The library is built for 16-bit output.
pub type INT_PCM = c_short;

#[repr(C)]
pub struct AAC_DECODER_INSTANCE {
    _private: [u8; 0],
}
pub type HANDLE_AACDECODER = *mut AAC_DECODER_INSTANCE;

pub type TRANSPORT_TYPE = c_int;
/// Packets as a container holds them, with the configuration given apart.
pub const TT_MP4_RAW: TRANSPORT_TYPE = 0;

pub type AUDIO_OBJECT_TYPE = c_int;

pub type AUDIO_CHANNEL_TYPE = c_uint;
pub const ACT_NONE: AUDIO_CHANNEL_TYPE = 0x00;
pub const ACT_FRONT: AUDIO_CHANNEL_TYPE = 0x01;
pub const ACT_SIDE: AUDIO_CHANNEL_TYPE = 0x02;
pub const ACT_BACK: AUDIO_CHANNEL_TYPE = 0x03;
pub const ACT_LFE: AUDIO_CHANNEL_TYPE = 0x04;

pub type AAC_DECODER_ERROR = c_uint;
pub const AAC_DEC_OK: AAC_DECODER_ERROR = 0x0000;

pub type AACDEC_PARAM = c_uint;
pub const AAC_PCM_LIMITER_ENABLE: AACDEC_PARAM = 0x0004;
pub const AAC_PCM_MIN_OUTPUT_CHANNELS: AACDEC_PARAM = 0x0011;
pub const AAC_PCM_MAX_OUTPUT_CHANNELS: AACDEC_PARAM = 0x0012;
pub const AAC_CONCEAL_METHOD: AACDEC_PARAM = 0x0100;
pub const AAC_TPDEC_CLEAR_BUFFER: AACDEC_PARAM = 0x0603;

/// Flags for `aacDecoder_DecodeFrame`.
pub const AACDEC_INTR: UINT = 4;
pub const AACDEC_CLRHIST: UINT = 8;

#[repr(C)]
pub struct CStreamInfo {
    pub sampleRate: INT,
    pub frameSize: INT,
    pub numChannels: INT,
    pub pChannelType: *mut AUDIO_CHANNEL_TYPE,
    pub pChannelIndices: *mut UCHAR,
    pub aacSampleRate: INT,
    pub profile: INT,
    pub aot: AUDIO_OBJECT_TYPE,
    pub channelConfig: INT,
    pub bitRate: INT,
    pub aacSamplesPerFrame: INT,
    pub aacNumChannels: INT,
    pub extAot: AUDIO_OBJECT_TYPE,
    pub extSamplingRate: INT,
    pub outputDelay: UINT,
    pub flags: UINT,
    pub epConfig: SCHAR,
    pub numLostAccessUnits: INT,
    pub numTotalBytes: i64,
    pub numBadBytes: i64,
    pub numTotalAccessUnits: i64,
    pub numBadAccessUnits: i64,
    pub drcProgRefLev: SCHAR,
    pub drcPresMode: SCHAR,
    pub outputLoudness: INT,
}

pub type FDK_MODULE_ID = c_uint;
pub const FDK_AACDEC: FDK_MODULE_ID = 3;
pub const FDK_MODULE_LAST: FDK_MODULE_ID = 39;

#[repr(C)]
pub struct LIB_INFO {
    pub title: *const c_char,
    pub build_date: *const c_char,
    pub build_time: *const c_char,
    pub module_id: FDK_MODULE_ID,
    pub version: INT,
    pub flags: UINT,
    pub versionStr: [c_char; 32],
}

extern "C" {
    pub fn aacDecoder_Open(transportFmt: TRANSPORT_TYPE, nrOfLayers: UINT) -> HANDLE_AACDECODER;
    pub fn aacDecoder_Close(self_: HANDLE_AACDECODER);
    pub fn aacDecoder_ConfigRaw(self_: HANDLE_AACDECODER, conf: *mut *mut UCHAR, length: *const UINT) -> AAC_DECODER_ERROR;
    pub fn aacDecoder_SetParam(self_: HANDLE_AACDECODER, param: AACDEC_PARAM, value: INT) -> AAC_DECODER_ERROR;
    pub fn aacDecoder_Fill(
        self_: HANDLE_AACDECODER,
        pBuffer: *mut *mut UCHAR,
        bufferSize: *const UINT,
        bytesValid: *mut UINT,
    ) -> AAC_DECODER_ERROR;
    pub fn aacDecoder_DecodeFrame(
        self_: HANDLE_AACDECODER,
        pTimeData: *mut INT_PCM,
        timeDataSize: INT,
        flags: UINT,
    ) -> AAC_DECODER_ERROR;
    pub fn aacDecoder_GetStreamInfo(self_: HANDLE_AACDECODER) -> *mut CStreamInfo;
    pub fn aacDecoder_GetLibInfo(info: *mut LIB_INFO) -> INT;
}
