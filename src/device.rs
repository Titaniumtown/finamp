//! Output to the system's audio device.
//!
//! The device and its stream live on a small thread of their own, which
//! sleeps unless asked to do something; audio is taken by the system's
//! real-time callback straight from the engine's buffer.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::{self, JoinHandle};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, OutputCallbackInfo, SampleFormat, SizedSample, Stream, StreamConfig};

use crate::output::{Output, OutputChange, SharedDrain};
use crate::CHANNELS;

/// Frames converted at a time when the device does not take stereo float.
const SCRATCH_FRAMES: usize = 4096;

/// What the device takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceFormat {
    pub rate: u32,
    pub channels: usize,
    /// "f32", "i16" or "i32".
    pub sample: &'static str,
}

enum Request {
    /// Look the default device up again.
    Probe(Sender<Result<DeviceFormat, String>>),
    Start(SharedDrain, Sender<Result<(), String>>),
    Stop(Sender<()>),
    Quit,
}

/// Plays through the system's default output device.
pub struct DeviceOutput {
    format: DeviceFormat,
    requests: Sender<Request>,
    /// Trouble reported by the running stream.
    trouble: Receiver<(ErrorKind, String)>,
    lost: bool,
    thread: Option<JoinHandle<()>>,
}

impl DeviceOutput {
    pub fn open_default() -> Result<Self, String> {
        let (requests, inbox) = channel::<Request>();
        let (trouble_tx, trouble) = channel();
        let thread = thread::Builder::new()
            .name("rustyamp-device".into())
            .spawn(move || device_thread(inbox, trouble_tx))
            .map_err(|e| e.to_string())?;
        let mut output =
            Self { format: DeviceFormat { rate: 0, channels: 0, sample: "" }, requests, trouble, lost: false, thread: Some(thread) };
        output.format = output.probe()?;
        Ok(output)
    }

    pub fn format(&self) -> DeviceFormat {
        self.format
    }

    fn ask<T>(&self, make: impl FnOnce(Sender<T>) -> Request) -> Result<T, String> {
        let (tx, rx) = channel();
        self.requests.send(make(tx)).map_err(|_| "the device thread has ended".to_string())?;
        rx.recv().map_err(|_| "the device thread has ended".to_string())
    }

    fn probe(&self) -> Result<DeviceFormat, String> {
        self.ask(Request::Probe)?
    }
}

impl Output for DeviceOutput {
    fn rate(&self) -> u32 {
        self.format.rate
    }

    fn start(&mut self, drain: SharedDrain) -> Result<(), String> {
        self.ask(|tx| Request::Start(drain, tx))?
    }

    fn stop(&mut self) {
        let _ = self.ask(Request::Stop);
    }

    fn poll(&mut self) -> Option<OutputChange> {
        let mut broken = None;
        let mut moved = false;
        while let Ok((kind, message)) = self.trouble.try_recv() {
            match kind {
                // The system moved the stream to another device by itself.
                ErrorKind::DeviceChanged => moved = true,
                // A buffer came late: playback carries on.
                ErrorKind::Xrun => {}
                _ => broken = Some(message),
            }
        }
        if broken.is_none() && !self.lost {
            // Playback carries on by itself on the new device. If that one
            // runs at another rate, though, the system is converting what
            // it is given: better to give it its own rate.
            if moved {
                if let Ok(format) = self.probe() {
                    if format.rate != self.format.rate {
                        self.format = format;
                        return Some(OutputChange::Rate(format.rate));
                    }
                    self.format = format;
                }
            }
            return None;
        }
        // The stream is gone. See what the default device is now; the
        // engine starts a new stream on it.
        match self.probe() {
            Ok(format) => {
                self.lost = false;
                self.format = format;
                Some(OutputChange::Rate(format.rate))
            }
            Err(e) => {
                let first = !self.lost;
                self.lost = true;
                let _ = self.ask(Request::Stop);
                first.then(|| OutputChange::Lost(broken.map_or(e.clone(), |b| format!("{b}; {e}"))))
            }
        }
    }
}

impl Drop for DeviceOutput {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn sample_name(format: SampleFormat) -> Option<&'static str> {
    match format {
        SampleFormat::F32 => Some("f32"),
        SampleFormat::I16 => Some("i16"),
        SampleFormat::I32 => Some("i32"),
        _ => None,
    }
}

fn default_device() -> Result<(cpal::Device, StreamConfig, SampleFormat), String> {
    let device = cpal::default_host().default_output_device().ok_or("no audio output device")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    if sample_name(format).is_none() {
        return Err(format!("output sample format {format:?} is not supported"));
    }
    Ok((device, supported.config(), format))
}

fn device_thread(inbox: Receiver<Request>, trouble: Sender<(ErrorKind, String)>) {
    let mut stream: Option<Stream> = None;
    while let Ok(request) = inbox.recv() {
        match request {
            Request::Probe(reply) => {
                let found = default_device().map(|(_, config, format)| DeviceFormat {
                    rate: config.sample_rate,
                    channels: config.channels as usize,
                    sample: sample_name(format).unwrap_or(""),
                });
                let _ = reply.send(found);
            }
            Request::Start(drain, reply) => {
                drop(stream.take());
                let started = default_device().and_then(|(device, config, format)| {
                    let stream = match format {
                        SampleFormat::F32 => build::<f32>(&device, config, drain, trouble.clone()),
                        SampleFormat::I16 => build::<i16>(&device, config, drain, trouble.clone()),
                        _ => build::<i32>(&device, config, drain, trouble.clone()),
                    }?;
                    stream.play().map_err(|e| e.to_string())?;
                    Ok(stream)
                });
                let _ = reply.send(started.map(|s| stream = Some(s)));
            }
            Request::Stop(reply) => {
                drop(stream.take());
                let _ = reply.send(());
            }
            Request::Quit => break,
        }
    }
}

/// A device sample made from the engine's float samples.
trait FromFloat: SizedSample + Send + 'static {
    const SILENCE: Self;
    /// Whether the type is the engine's own, so nothing needs converting.
    const IS_FLOAT: bool = false;
    fn from_float(s: f32) -> Self;
    /// A whole run of samples at once.
    fn from_floats(from: &[f32], to: &mut [Self]);
}

impl FromFloat for f32 {
    const SILENCE: Self = 0.0;
    const IS_FLOAT: bool = true;
    fn from_float(s: f32) -> Self {
        s
    }
    fn from_floats(from: &[f32], to: &mut [Self]) {
        to.copy_from_slice(from);
    }
}

impl FromFloat for i16 {
    const SILENCE: Self = 0;
    fn from_float(s: f32) -> Self {
        // Exact for audio that came from 16 bits.
        crate::kernels::plain::sample_i16(s)
    }
    fn from_floats(from: &[f32], to: &mut [Self]) {
        crate::kernels::to_i16(from, to);
    }
}

impl FromFloat for i32 {
    const SILENCE: Self = 0;
    fn from_float(s: f32) -> Self {
        // Exact for audio that came from up to 24 bits.
        crate::kernels::plain::sample_i32(s)
    }
    fn from_floats(from: &[f32], to: &mut [Self]) {
        crate::kernels::to_i32(from, to);
    }
}

fn build<T: FromFloat>(
    device: &cpal::Device,
    config: StreamConfig,
    drain: SharedDrain,
    trouble: Sender<(ErrorKind, String)>,
) -> Result<Stream, String> {
    let channels = config.channels as usize;
    let rate = config.sample_rate;
    let direct = T::IS_FLOAT && channels == CHANNELS;
    let mut scratch = vec![0.0f32; if direct { 0 } else { SCRATCH_FRAMES * CHANNELS }];
    let for_errors = drain.clone();
    let on_data = move |out: &mut [T], info: &OutputCallbackInfo| {
        let Ok(mut drain) = drain.try_lock() else {
            out.fill(T::SILENCE);
            return;
        };
        let stamp = info.timestamp();
        let ahead = stamp.playback.saturating_duration_since(stamp.callback);
        drain.set_latency_frames((ahead.as_secs_f64() * f64::from(rate)) as u64);
        if direct {
            // Stereo float goes to the device exactly as the engine made it.
            if let Some(out) = as_float(out) {
                drain.fill(out);
                return;
            }
        }
        for piece in out.chunks_mut(SCRATCH_FRAMES * channels) {
            let frames = piece.len() / channels;
            let stereo = &mut scratch[..frames * CHANNELS];
            drain.fill(stereo);
            if channels == CHANNELS {
                T::from_floats(stereo, piece);
                continue;
            }
            for (to, from) in piece.chunks_exact_mut(channels).zip(stereo.chunks_exact(CHANNELS)) {
                if channels == 1 {
                    to[0] = T::from_float(0.5 * (from[0] + from[1]));
                } else {
                    to[0] = T::from_float(from[0]);
                    to[1] = T::from_float(from[1]);
                    to[2..].fill(T::SILENCE);
                }
            }
        }
    };
    let on_error = move |e: cpal::Error| {
        let _ = trouble.send((e.kind(), e.to_string()));
        // Let the engine hear of it now, not at its next refill.
        if let Ok(drain) = for_errors.lock() {
            drain.wake_engine();
        }
    };
    device.build_output_stream(config, on_data, on_error, None).map_err(|e| e.to_string())
}

/// `out` as float samples, when that is what it holds.
fn as_float<T: FromFloat>(out: &mut [T]) -> Option<&mut [f32]> {
    if !T::IS_FLOAT {
        return None;
    }
    // SAFETY: `IS_FLOAT` is true for `f32` alone, so this is the same
    // slice under its own type.
    Some(unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<f32>(), out.len()) })
}
