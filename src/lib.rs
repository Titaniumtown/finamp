//! RustyAmp, an audio engine: decoding, a queue mixer with planned transitions,
//! signal processing, and output.

pub mod ahead;
pub mod analysis;
pub mod cache;
pub mod decode;
pub mod dsp;
pub mod fades;
pub mod store;
pub mod source;
pub mod sweeter;

/// The engine mixes in interleaved stereo throughout.
pub const CHANNELS: usize = 2;
