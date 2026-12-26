//! Android's own audio interface, asked to save power.
//!
//! Two ways of playing: through the system's mixer that wakes least often
//! (Android 8 on), and, where the hardware and Android 16 give it, with
//! finished audio handed to the sound hardware seconds ahead (see
//! [`crate::offload`]).

use std::ffi::c_void;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioError, AudioFormat, AudioPerformanceMode, AudioSharingMode, AudioStream,
    AudioStreamBuilder, Clockid,
};

use crate::offload::Track;
use crate::output::{Delay, SharedDrain};
use crate::{Held as _, CHANNELS};

/// `AAUDIO_PERFORMANCE_MODE_POWER_SAVING_OFFLOADED`, of Android 16. Older
/// systems refuse to open a stream that asks for it.
const OFFLOADED: i32 = 13;
/// `AAUDIO_FORMAT_PCM_I32`, of Android 12.
const PCM_I32: i32 = 4;

type Trouble = Sender<(cpal::ErrorKind, String)>;

/// How a stream really plays, which need not be how it was asked to.
fn way(stream: &AudioStream) -> &'static str {
    match i32::from(stream.performance_mode()) {
        OFFLOADED => "offload",
        m if m == i32::from(AudioPerformanceMode::PowerSaving) => "power_saving",
        m if m == i32::from(AudioPerformanceMode::LowLatency) => "low_latency",
        _ => "normal",
    }
}

fn builder(device: Option<i32>, rate: u32) -> Result<AudioStreamBuilder, String> {
    let builder = AudioStreamBuilder::new()
        .map_err(|e| e.to_string())?
        .direction(AudioDirection::Output)
        .sharing_mode(AudioSharingMode::Shared)
        .channel_count(CHANNELS as i32)
        .sample_rate(rate as i32);
    Ok(match device {
        Some(id) => builder.device_id(id),
        None => builder,
    })
}

fn tell(drain: &SharedDrain, trouble: &Trouble, error: impl std::fmt::Display) {
    let _ = trouble.send((cpal::ErrorKind::StreamInvalidated, error.to_string()));
    if let Ok(drain) = drain.lock() {
        drain.wake_engine();
    }
}

/// How many frames are heard by now of those the stream was given.
fn heard(stream: &AudioStream, rate: u32) -> Option<u64> {
    let stamp = stream.timestamp(Clockid::Monotonic).ok()?;
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a clock there always is, and a place for the time.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    #[allow(clippy::unnecessary_cast)] // Narrower on 32-bit systems.
    let since = now.tv_sec as i64 * 1_000_000_000 + now.tv_nsec as i64 - stamp.time_nanoseconds;
    let moved = (since as i128 * i128::from(rate) / 1_000_000_000) as i64;
    let written = stream.frames_written();
    Some(stamp.frame_position.saturating_add(moved).clamp(0, written.max(0)) as u64)
}

/// Android's version, as its API level.
fn api_level() -> u32 {
    let mut value = [0 as libc::c_char; libc::PROP_VALUE_MAX as usize + 1];
    // SAFETY: both strings end in a zero, and the value has the room asked for.
    unsafe { libc::__system_property_get(c"ro.build.version.sdk".as_ptr(), value.as_mut_ptr()) };
    unsafe { std::ffi::CStr::from_ptr(value.as_ptr()) }.to_str().ok().and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// How long the last callbacks are given to end before a stream is closed.
/// Some still come after it has stopped, and would find it gone (Oboe
/// waits as long, on every version).
const BEFORE_CLOSING: Duration = Duration::from_millis(10);

struct Open {
    stream: AudioStream,
    delay: Delay,
    rate: u32,
}

// SAFETY: AAudio's functions may be called from any thread; the callback's
// own state is only touched by the callback.
unsafe impl Send for Open {}

/// Asks a stream how far what is heard is behind what it has taken. Not
/// something for its callback: before Android 14 asking there can crash
/// when the sound moves to another device meanwhile.
#[derive(Clone, Default)]
pub struct Timing(Arc<Mutex<Option<Open>>>);

impl Timing {
    pub fn look(&self) {
        let open = self.0.held();
        let Some(Open { stream, delay, rate }) = open.as_ref() else { return };
        if let Some(heard) = heard(stream, *rate) {
            delay.set((stream.frames_written().max(0) as u64).saturating_sub(heard));
        }
    }
}

/// A stream that takes audio from the drain as it needs it.
pub struct Mixed {
    open: Timing,
    way: &'static str,
}

impl Mixed {
    pub fn open(
        device: Option<i32>,
        rate: u32,
        period: Option<u32>,
        drain: SharedDrain,
        trouble: Trouble,
    ) -> Result<Self, String> {
        let mut builder = builder(device, rate)?
            .format(AudioFormat::PCM_Float)
            .performance_mode(AudioPerformanceMode::PowerSaving);
        if let Some(frames) = period {
            builder = builder.buffer_capacity_in_frames(2 * frames as i32);
            // Up to Android 11 a stream told how much to ask for at a time
            // could still be running when it was closed.
            if api_level() > 30 {
                builder = builder.frames_per_data_callback(frames as i32);
            }
        }
        let delay = drain.held().delay();
        delay.set(0);
        let (for_data, for_errors) = (drain.clone(), drain);
        let mut late = 0;
        let stream = builder
            .data_callback(Box::new(move |stream: &AudioStream, data: *mut c_void, frames: i32| {
                // SAFETY: AAudio gives room for so many frames of the
                // format and the channels asked for, checked below.
                let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), frames.max(0) as usize * CHANNELS) };
                match for_data.try_lock() {
                    Ok(mut drain) => drain.fill(out),
                    Err(_) => out.fill(0.0),
                }
                // Audio that came late asks for more of a buffer.
                let count = stream.x_run_count();
                if count > late {
                    late = count;
                    let more = stream.buffer_size_in_frames() + stream.frames_per_burst().max(256);
                    let _ = stream.set_buffer_size_in_frames(more.min(stream.buffer_capacity_in_frames()));
                }
                AudioCallbackResult::Continue
            }))
            .error_callback(Box::new(move |_, error: AudioError| tell(&for_errors, &trouble, error)))
            .open_stream()
            .map_err(|e| e.to_string())?;
        if stream.format() != AudioFormat::PCM_Float || stream.channel_count() != CHANNELS as i32 {
            return Err("the stream is not in stereo float".into());
        }
        stream.request_start().map_err(|e| e.to_string())?;
        let way = way(&stream);
        Ok(Self { open: Timing(Arc::new(Mutex::new(Some(Open { stream, delay, rate })))), way })
    }

    pub fn way(&self) -> &'static str {
        self.way
    }

    pub fn timing(&self) -> Timing {
        self.open.clone()
    }
}

impl Drop for Mixed {
    fn drop(&mut self) {
        if let Some(open) = self.open.0.held().take() {
            let _ = open.stream.request_stop();
            std::thread::sleep(BEFORE_CLOSING);
        }
    }
}

/// A stream that takes finished audio seconds ahead.
pub struct Ahead {
    stream: AudioStream,
    rate: u32,
}

// SAFETY: as above. A write may be under way on one thread while another
// stops the stream, which is how a waiting write is ended.
unsafe impl Send for Ahead {}
unsafe impl Sync for Ahead {}

impl Ahead {
    /// Opens it without playing yet. Fails where the system or the
    /// hardware does not have it, for this output at this rate.
    pub fn open(device: Option<i32>, rate: u32) -> Result<Self, String> {
        let mut why = String::from("no format is taken");
        for format in [AudioFormat::PCM_Float, AudioFormat::from(PCM_I32), AudioFormat::PCM_I16] {
            let opened = builder(device, rate)?
                .format(format)
                .performance_mode(AudioPerformanceMode::from(OFFLOADED))
                .open_stream();
            match opened {
                Ok(stream)
                    if way(&stream) == "offload"
                        && stream.format() == format
                        && stream.channel_count() == CHANNELS as i32
                        && stream.sample_rate() == rate as i32 =>
                {
                    return Ok(Self { stream, rate })
                }
                Ok(stream) => why = format!("got {} instead", way(&stream)),
                Err(e) => why = e.to_string(),
            }
        }
        Err(why)
    }

    fn put<T>(&self, audio: &[T], wait: bool) -> Result<usize, String> {
        let timeout = if wait { Duration::from_secs(60) } else { Duration::ZERO };
        // SAFETY: the samples are of the stream's format, and this many
        // frames of them are there.
        let n = unsafe {
            self.stream.write(audio.as_ptr().cast(), (audio.len() / CHANNELS) as i32, timeout.as_nanos() as i64)
        };
        n.map(|n| n as usize).map_err(|e| e.to_string())
    }
}

impl Track for Ahead {
    fn write(&self, audio: &[f32], wait: bool) -> Result<usize, String> {
        match self.stream.format() {
            AudioFormat::PCM_Float => self.put(audio, wait),
            AudioFormat::PCM_I16 => {
                let mut out = vec![0i16; audio.len()];
                crate::kernels::to_i16(audio, &mut out);
                self.put(&out, wait)
            }
            _ => {
                let mut out = vec![0i32; audio.len()];
                crate::kernels::to_i32(audio, &mut out);
                self.put(&out, wait)
            }
        }
    }

    fn start(&self) -> Result<(), String> {
        self.stream.request_start().map_err(|e| e.to_string())
    }

    fn heard(&self) -> Option<u64> {
        // Before the hardware has a time to give it may have a count.
        heard(&self.stream, self.rate).or_else(|| Some(self.stream.frames_read()).filter(|n| *n > 0).map(|n| n as u64))
    }

    fn heard_for_sure(&self) -> Option<u64> {
        heard(&self.stream, self.rate)
    }

    fn halt(&self) {
        // Pausing ends a waiting write; flushing drops what is left.
        let _ = self.stream.request_pause();
        let _ = self.stream.request_flush();
    }
}

/// Offload with the stream it needs, told of the same way as the other.
pub fn trouble_teller(drain: SharedDrain, trouble: Trouble) -> impl Fn(String) + Send + 'static {
    move |message| tell(&drain, &trouble, message)
}

/// The number Android knows a device by, from the name it is given here
/// ("aaudio:12"); `None` for the system's choice.
pub fn number(id: &str) -> Option<i32> {
    id.rsplit(':').next()?.parse().ok().filter(|n| *n >= 0)
}

/// A handle that can be shared with the writer.
pub fn shared(track: Ahead) -> Arc<dyn Track> {
    Arc::new(track)
}

/// Run on a device or an emulator: tools/test-android.sh.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::offload::Offload;
    use crate::output;
    use std::sync::mpsc::channel;

    /// A buffer that is kept filled with a tone, and how much was fed.
    fn tone(secs: usize) -> (output::Feed, SharedDrain) {
        let (mut feed, drain) = output::buffer(48_000, secs as f32, 0.5, std::thread::current());
        let audio: Vec<f32> = (0..48_000 * secs).flat_map(|i| [(i as f32 * 0.05).sin() * 0.2; 2]).collect();
        feed.set_finished(false);
        feed.push(&audio);
        (feed, Arc::new(Mutex::new(drain)))
    }

    #[test]
    fn the_power_saving_stream_plays_at_the_pace_of_time() {
        let (feed, drain) = tone(8);
        let (trouble, troubles) = channel();
        let stream = Mixed::open(None, 48_000, None, drain, trouble).expect("opens");
        println!(
            "Android {}, plays by way of: {}; {:?}",
            api_level(),
            stream.way(),
            stream.open.0.held().as_ref().map(|o| (o.stream.frames_per_burst(), o.stream.buffer_size_in_frames()))
        );
        std::thread::sleep(Duration::from_secs(1));
        let (before, pulls) = (feed.taken_frames(), feed.stats().pulls);
        std::thread::sleep(Duration::from_secs(4));
        stream.timing().look();
        let (moved, stats) = (feed.taken_frames() - before, feed.stats());
        println!("took {moved} frames in 4 s, {} times; {stats:?}", stats.pulls - pulls);
        assert!((170_000..215_000).contains(&moved), "{moved}");
        assert!((1..48_000).contains(&stats.latency_frames), "{stats:?}");
        assert_eq!(stats.underrun_frames, 0);
        assert!(troubles.try_recv().is_err());
        // Whoever still has it finds nothing to ask, and nothing breaks.
        let timing = stream.timing();
        drop(stream);
        timing.look();
    }

    #[test]
    fn offload_plays_ahead_and_gives_back_or_says_it_is_not_there() {
        let track = match Ahead::open(None, 48_000) {
            Ok(track) => track,
            Err(why) => return println!("no offload here: {why}"),
        };
        println!("offload: {:?}, room for {} frames", track.stream.format(), track.stream.buffer_capacity_in_frames());
        let (feed, drain) = tone(10);
        let (trouble, troubles) = channel();
        let offload =
            Offload::start(shared(track), drain.clone(), 48_000, trouble_teller(drain.clone(), trouble)).expect("starts");
        std::thread::sleep(Duration::from_secs(4));
        let stats = feed.stats();
        let heard = feed.taken_frames() - stats.latency_frames;
        println!("took {}, heard {heard}; {stats:?}", feed.taken_frames());
        assert!((120_000..200_000).contains(&heard), "{heard}");
        let begun = std::time::Instant::now();
        drop(offload);
        println!("stopped in {:?} at {}", begun.elapsed(), feed.taken_frames());
        assert!(feed.taken_frames().abs_diff(heard) < 9_600);
        assert!(troubles.try_recv().is_err());
    }
}
