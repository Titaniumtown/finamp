//! Android's own audio interface, asked to save power.
//!
//! Two ways of playing: through the system's mixer that wakes least often
//! (Android 8 on), and, where the hardware and Android 16 give it, with
//! finished audio handed to the sound hardware seconds ahead (see
//! [`crate::offload`]).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ndk_sys as sys;

use ndk::audio::{
    AudioCallbackResult, AudioDirection, AudioError, AudioFormat, AudioPerformanceMode, AudioSharingMode, AudioStream,
    AudioStreamBuilder, Clockid,
};

use crate::offload::{clock, Dropped, Timeline, Track, MOST_AHEAD_SECS};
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

/// How many frames are heard by now of those the stream was given. The
/// processor does not sleep while such a stream plays.
fn heard(stream: &AudioStream, rate: u32) -> Option<u64> {
    let stamp = stream.timestamp(Clockid::Monotonic).ok()?;
    let since = clock(libc::CLOCK_MONOTONIC).as_nanos() as i128 - i128::from(stamp.time_nanoseconds);
    let moved = (since * i128::from(rate) / 1_000_000_000) as i64;
    Some(stamp.frame_position.saturating_add(moved).clamp(0, stream.frames_written().max(0)) as u64)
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
    /// Frames of the drain given to it, counted with the drain in hand.
    given: Arc<AtomicU64>,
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
    /// See [`crate::offload::Behind`].
    fn behind(&self) -> Option<f64> {
        let open = self.0.held();
        let Open { stream, rate, given, .. } = open.as_ref()?;
        let stamp = stream.timestamp(Clockid::Monotonic).ok()?;
        let since = clock(libc::CLOCK_MONOTONIC).as_nanos() as i128 - i128::from(stamp.time_nanoseconds);
        let heard = stamp.frame_position as f64 + since as f64 * f64::from(*rate) / 1e9;
        Some(given.load(Ordering::Acquire) as f64 - heard)
    }

    pub fn look(&self) {
        let open = self.0.held();
        let Some(Open { stream, delay, rate, .. }) = open.as_ref() else { return };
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
        let given = Arc::new(AtomicU64::new(0));
        let count = given.clone();
        let stream = builder
            .data_callback(Box::new(move |stream: &AudioStream, data: *mut c_void, frames: i32| {
                // SAFETY: AAudio gives room for so many frames of the
                // format and the channels asked for, checked below.
                let out = unsafe { std::slice::from_raw_parts_mut(data.cast::<f32>(), frames.max(0) as usize * CHANNELS) };
                // Waited for: whoever else has it lets go of it at once,
                // and this stream has tens of milliseconds in hand.
                let mut drain = for_data.held();
                drain.fill(out);
                count.fetch_add(frames.max(0) as u64, Ordering::AcqRel);
                drop(drain);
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
        Ok(Self { open: Timing(Arc::new(Mutex::new(Some(Open { stream, delay, rate, given })))), way })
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
        // Let go of at once: the last callbacks may wait for the drain, and
        // who has that for this.
        let open = self.open.0.held().take();
        if let Some(open) = open {
            let _ = open.stream.request_stop();
            std::thread::sleep(BEFORE_CLOSING);
        }
    }
}

/// What Android 17 added: whether audio a stream was given can be dropped
/// from some frame on while it plays, and the function that does it.
/// Looked up while running, as older systems do not have them.
#[derive(Clone, Copy)]
struct FlushFrom {
    support: unsafe extern "C" fn(*const sys::AAudioStreamBuilder) -> i32,
    flush: unsafe extern "C" fn(*mut sys::AAudioStream, i32, *mut i64) -> i32,
}

impl FlushFrom {
    fn find() -> Option<Self> {
        // SAFETY: the names end in a zero; the library is the system's and
        // stays loaded; the types are those of Android 17's AAudio.h.
        unsafe {
            let library = libc::dlopen(c"libaaudio.so".as_ptr(), libc::RTLD_NOW);
            if library.is_null() {
                return None;
            }
            let support = libc::dlsym(library, c"AAudio_getFlushFromFrameSupport".as_ptr());
            let flush = libc::dlsym(library, c"AAudioStream_flushFromFrame".as_ptr());
            if support.is_null() || flush.is_null() {
                return None;
            }
            Some(Self {
                support: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const sys::AAudioStreamBuilder) -> i32>(
                    support,
                ),
                flush: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut sys::AAudioStream, i32, *mut i64) -> i32>(
                    flush,
                ),
            })
        }
    }
}

/// `AAUDIO_FLUSH_FROM_FRAME_SUPPORTED`.
const FLUSH_SUPPORTED: i32 = 1;
/// `AAUDIO_FLUSH_FROM_FRAME_ACCURATE`: from the very frame or not at all.
const ACCURATE: i32 = 1;

fn check(result: i32) -> Result<i32, String> {
    if result >= 0 {
        return Ok(result);
    }
    // SAFETY: gives a text that is always there.
    Err(unsafe { std::ffi::CStr::from_ptr(sys::AAudio_convertResultToText(result)) }.to_string_lossy().into_owned())
}

/// A stream that takes finished audio seconds ahead. By way of the
/// system's own functions, as `ndk` does not have all it takes.
pub struct Ahead {
    stream: *mut sys::AAudioStream,
    format: i32,
    rate: u32,
    /// Frames the stream has taken, less those dropped again.
    sent: AtomicU64,
    flush: Option<FlushFrom>,
    timeline: Mutex<Timeline>,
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
        for format in [sys::AAUDIO_FORMAT_PCM_FLOAT as i32, PCM_I32, sys::AAUDIO_FORMAT_PCM_I16 as i32] {
            match Self::open_as(device, rate, format, OFFLOADED) {
                Ok(ahead) => return Ok(ahead),
                Err(e) => why = e,
            }
        }
        Err(why)
    }

    fn open_as(device: Option<i32>, rate: u32, format: i32, mode: i32) -> Result<Self, String> {
        let mut builder = std::ptr::null_mut();
        let mut stream = std::ptr::null_mut();
        // SAFETY: the builder is used between being made and deleted.
        let (opened, flush) = unsafe {
            check(sys::AAudio_createStreamBuilder(&mut builder))?;
            sys::AAudioStreamBuilder_setDirection(builder, sys::AAUDIO_DIRECTION_OUTPUT as _);
            sys::AAudioStreamBuilder_setSharingMode(builder, sys::AAUDIO_SHARING_MODE_SHARED as _);
            sys::AAudioStreamBuilder_setChannelCount(builder, CHANNELS as i32);
            sys::AAudioStreamBuilder_setSampleRate(builder, rate as i32);
            sys::AAudioStreamBuilder_setFormat(builder, format as _);
            sys::AAudioStreamBuilder_setPerformanceMode(builder, mode as _);
            if let Some(id) = device {
                sys::AAudioStreamBuilder_setDeviceId(builder, id);
            }
            let flush = FlushFrom::find().filter(|f| (f.support)(builder) & FLUSH_SUPPORTED != 0);
            let opened = check(sys::AAudioStreamBuilder_openStream(builder, &mut stream));
            sys::AAudioStreamBuilder_delete(builder);
            (opened, flush)
        };
        opened?;
        let ahead = Self { stream, format, rate, sent: AtomicU64::new(0), flush, timeline: Mutex::default() };
        // SAFETY: the stream is open, until `ahead` is dropped.
        let got = unsafe {
            (
                sys::AAudioStream_getPerformanceMode(stream) as i32,
                sys::AAudioStream_getFormat(stream) as i32,
                sys::AAudioStream_getChannelCount(stream),
                sys::AAudioStream_getSampleRate(stream),
            )
        };
        if got != (mode, format, CHANNELS as i32, rate as i32) {
            return Err(format!("got {got:?} instead"));
        }
        // No more room than is made use of, so that it is the system that
        // is waited for: it wakes the processor, and a timer does not.
        let most = (MOST_AHEAD_SECS * 0.95 * rate as f32) as i32;
        // SAFETY: as above.
        unsafe {
            if sys::AAudioStream_getBufferSizeInFrames(stream) > most {
                sys::AAudioStream_setBufferSizeInFrames(stream, most);
            }
        }
        Ok(ahead)
    }

    fn put<T>(&self, audio: &[T], wait: bool) -> Result<usize, String> {
        let timeout = if wait { Duration::from_secs(60) } else { Duration::ZERO };
        // SAFETY: the samples are of the stream's format, and this many
        // frames of them are there.
        let n = check(unsafe {
            let frames = (audio.len() / CHANNELS) as i32;
            sys::AAudioStream_write(self.stream, audio.as_ptr().cast(), frames, timeout.as_nanos() as i64)
        })?;
        self.sent.fetch_add(n as u64, Ordering::AcqRel);
        Ok(n as usize)
    }

    fn written(&self) -> i64 {
        // SAFETY: the stream is open.
        unsafe { sys::AAudioStream_getFramesWritten(self.stream) }
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        // SAFETY: nothing uses it any more, and it has no callbacks.
        unsafe { sys::AAudioStream_close(self.stream) };
    }
}

impl Track for Ahead {
    fn write(&self, audio: &[f32], wait: bool) -> Result<usize, String> {
        if self.format == sys::AAUDIO_FORMAT_PCM_FLOAT as i32 {
            self.put(audio, wait)
        } else if self.format == sys::AAUDIO_FORMAT_PCM_I16 as i32 {
            let mut out = vec![0i16; audio.len()];
            crate::kernels::to_i16(audio, &mut out);
            self.put(&out, wait)
        } else {
            let mut out = vec![0i32; audio.len()];
            crate::kernels::to_i32(audio, &mut out);
            self.put(&out, wait)
        }
    }

    fn start(&self) -> Result<(), String> {
        // SAFETY: the stream is open.
        check(unsafe { sys::AAudioStream_requestStart(self.stream) }).map(|_| ())
    }

    fn heard(&self) -> Option<u64> {
        // Before the hardware has a time to give it may have a count.
        // SAFETY: the stream is open.
        self.heard_for_sure()
            .or_else(|| Some(unsafe { sys::AAudioStream_getFramesRead(self.stream) }).filter(|n| *n > 0).map(|n| n as u64))
    }

    fn heard_for_sure(&self) -> Option<u64> {
        let (mut position, mut time) = (0, 0);
        // The clock that does not stand still in sleep; not every kind of
        // stream heeds that. SAFETY: the stream is open, and there is a
        // place for both.
        let got = check(unsafe {
            sys::AAudioStream_getTimestamp(self.stream, libc::CLOCK_BOOTTIME as _, &mut position, &mut time)
        });
        let stamp = got.is_ok().then_some((position, time));
        let (awake, up) = (clock(libc::CLOCK_MONOTONIC), clock(libc::CLOCK_BOOTTIME));
        self.timeline.held().heard(stamp, awake, up, self.rate, self.written())
    }

    fn can_drop(&self) -> bool {
        self.flush.is_some()
    }

    fn drop_from(&self, frame: u64) -> Dropped {
        let Some(flush) = self.flush else { return Dropped::No };
        if self.written() != self.sent.load(Ordering::Acquire) as i64 {
            // It counts in another way than is thought here.
            return Dropped::No;
        }
        let mut position = frame as i64;
        // SAFETY: the stream is open and is of the kind this is for, and
        // no write is under way.
        match unsafe { (flush.flush)(self.stream, ACCURATE, &mut position) } {
            0.. => {
                self.sent.store(frame, Ordering::Release);
                Dropped::Yes
            }
            sys::AAUDIO_ERROR_OUT_OF_RANGE if position > frame as i64 => Dropped::NotBefore(position as u64),
            _ => Dropped::No,
        }
    }

    fn halt(&self) {
        // Pausing ends a waiting write; flushing drops what is left.
        // SAFETY: the stream is open.
        unsafe {
            sys::AAudioStream_requestPause(self.stream);
            sys::AAudioStream_requestFlush(self.stream);
        }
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

/// How far behind the drain a stream is, for one that is to take over.
pub fn behind(timing: Timing) -> crate::offload::Behind {
    Arc::new(move || timing.behind())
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

    /// The same stream without the hardware for it, which emulators lack:
    /// it is written to, timed, stopped and closed all the same.
    #[test]
    fn a_stream_written_to_keeps_time_and_gives_back() {
        const NO_MODE: i32 = 10;
        for format in [sys::AAUDIO_FORMAT_PCM_FLOAT as i32, sys::AAUDIO_FORMAT_PCM_I16 as i32] {
            let track = Ahead::open_as(None, 48_000, format, NO_MODE).expect("opens");
            let (feed, drain) = tone(5);
            let (trouble, troubles) = channel();
            let playing =
                Offload::start(shared(track), drain.clone(), 48_000, trouble_teller(drain.clone(), trouble)).expect("starts");
            std::thread::sleep(Duration::from_secs(2));
            let heard = feed.taken_frames() - feed.stats().latency_frames;
            println!("format {format}: heard {heard} in 2 s; {:?}", feed.stats());
            assert!((60_000..100_000).contains(&heard), "{heard}");
            assert!(!playing.take_back(), "only offload can");
            drop(playing);
            assert!(feed.taken_frames().abs_diff(heard) < 9_600);
            assert!(troubles.try_recv().is_err());
        }
    }

    /// Two real streams at once, the second without the hardware as well:
    /// the times Android gives have to agree on where the music is.
    #[test]
    fn one_stream_takes_over_from_another_by_their_times() {
        use crate::output::Handing;
        const NO_MODE: i32 = 10;
        let (feed, drain) = tone(12);
        let (trouble, troubles) = channel();
        let ordinary = Mixed::open(None, 48_000, None, drain.clone(), trouble.clone()).expect("opens");
        std::thread::sleep(Duration::from_millis(700));
        let behind = behind(ordinary.timing());
        // How much the two differ from one time to the next.
        let known: Vec<f64> = (0..12)
            .filter_map(|_| {
                std::thread::sleep(Duration::from_millis(60));
                let drain = drain.held();
                let at = drain.taken_frames() as f64 - behind()?;
                Some(at - clock(libc::CLOCK_MONOTONIC).as_secs_f64() * 48_000.0)
            })
            .collect();
        let (least, most) = known.iter().fold((f64::MAX, f64::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
        println!("{} times known, within {:.2} ms", known.len(), (most - least) / 48.0);
        let track = Ahead::open_as(None, 48_000, sys::AAUDIO_FORMAT_PCM_FLOAT as i32, NO_MODE).expect("opens");
        let since = std::time::Instant::now();
        let teller = trouble_teller(drain.clone(), trouble);
        let next = Offload::start_beside(shared(track), drain.clone(), 48_000, behind, teller).expect("starts");
        let mut over = None;
        while since.elapsed() < Duration::from_secs(7) {
            let shared = feed.shared();
            match shared.handing() {
                Handing::Over if over.is_none() => over = Some(since.elapsed()),
                Handing::Done | Handing::Failed => break,
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("over after {over:?}, {:?} after {:?}; {:?}", feed.shared().handing(), since.elapsed(), feed.stats());
        assert_eq!(feed.shared().handing(), Handing::Done);
        drop(ordinary);
        drain.held().all_handed_over();
        let before = feed.taken_frames();
        std::thread::sleep(Duration::from_secs(1));
        let moved = feed.taken_frames() - before;
        assert!((38_000..60_000).contains(&moved), "{moved}");
        assert_eq!(feed.stats().underrun_frames, 0);
        drop(next);
        assert!(troubles.try_recv().is_err());
    }

    #[test]
    fn offload_plays_ahead_and_gives_back_or_says_it_is_not_there() {
        let track = match Ahead::open(None, 48_000) {
            Ok(track) => track,
            Err(why) => return println!("no offload here: {why}; can drop: {}", FlushFrom::find().is_some()),
        };
        println!("offload: format {}, can drop: {}", track.format, track.can_drop());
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
