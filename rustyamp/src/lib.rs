//! RustyAmp, an audio engine: decoding, a queue mixer with planned transitions,
//! signal processing, and output.

#[cfg(all(feature = "device", target_os = "android"))]
mod aaudio;
pub mod ahead;
pub mod analysis;
pub mod analyzer;
pub mod cache;
pub mod decode;
#[cfg(feature = "device")]
pub mod device;
#[cfg(all(feature = "device", target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod softpw;
#[cfg(all(feature = "device", target_os = "linux"))]
mod pwroute;
pub mod error;
pub mod dsp;
pub mod fades;
pub mod growing;
pub mod kernels;
pub mod leveling;
#[cfg(feature = "net")]
pub mod net;
pub mod offload;
pub mod output;
pub mod player;
pub mod sparkle;
pub mod speech;
pub mod speed;
pub mod store;
pub mod source;
pub mod sweeter;
pub mod threads;

/// Taking a lock whatever became of who had it before: nothing in here is
/// left half changed by a thread that gives up.
#[doc(hidden)]
pub trait Held<T> {
    fn held(&self) -> std::sync::MutexGuard<'_, T>;
}

impl<T> Held<T> for std::sync::Mutex<T> {
    fn held(&self) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The engine mixes in interleaved stereo throughout.
pub const CHANNELS: usize = 2;
