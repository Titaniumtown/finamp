//! Output to the system's audio device.
//!
//! The device and its stream live on a small thread of their own, which
//! sleeps unless asked to do something; audio is taken by the system's
//! real-time callback straight from the engine's buffer.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, ErrorKind, OutputCallbackInfo, SampleFormat, SizedSample, Stream, StreamConfig, SupportedBufferSize,
    SupportedStreamConfig, SupportedStreamConfigRange,
};

use crate::Held as _;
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

/// Which output to play through, and how.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputChoice {
    /// An output's `id` from [`outputs`]; `None` to follow the system's
    /// choice. One that is not there (unplugged, say) is passed over
    /// for the system's, and taken up when it is back.
    pub device: Option<String>,
    /// The rate to ask the output for: a track's own, so that nothing
    /// converts it. `None` for the rate the output runs at by itself.
    /// An output that cannot be had at this rate is opened at its own.
    pub rate: Option<u32>,
    /// How much audio the device takes at a time, in milliseconds. More
    /// lets the processor sleep longer between times, which saves
    /// power; less makes a change of volume or a pause heard sooner.
    /// `None` for what the system gives. A device that does not take
    /// the size asked for is opened with its own.
    pub period_ms: Option<u32>,
}

/// An output there is to play through.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputInfo {
    /// What [`OutputChoice::device`] takes. It names the system it
    /// belongs to as well ("pipewire:…", "alsa:…").
    pub id: String,
    pub name: String,
    /// Which sound system it is reached through: "PipeWire", "ALSA",
    /// "AAudio", "WASAPI", "CoreAudio".
    pub system: String,
    /// "speaker", "headphones", "headset", …, or "unknown".
    pub kind: String,
    /// How it is connected: "builtin", "usb", "bluetooth", "hdmi", …,
    /// or "unknown".
    pub connection: String,
    /// The one the system would choose.
    pub is_default: bool,
    /// The rate it runs at when nothing is asked of it.
    pub rate: u32,
    /// The rates it can be asked for, as lowest and highest.
    pub rates: (u32, u32),
    /// Reached past the system's mixer: nothing else can play while
    /// this does, and nothing is done to the audio on its way.
    pub exclusive: bool,
    /// For the output in use, when it follows the system's choice: the
    /// output that choice is at the moment, where the system says.
    pub through: Option<Box<OutputInfo>>,
}

/// How much audio is taken at a time where the listener has not said, and
/// the sound system can change it while playing: enough for a change to be
/// heard at once, and while out of sight as much as makes sense.
const SEEN_MS: u32 = 50;
const UNSEEN_MS: u32 = 170;

/// A stream, by whichever way it plays.
enum Playing {
    System(#[allow(dead_code)] Stream),
    #[cfg(target_os = "android")]
    Android(#[allow(dead_code)] crate::aaudio::Mixed),
    #[cfg(target_os = "android")]
    Ahead(crate::offload::Offload),
}

/// A way to change what a [`DeviceOutput`] plays through while it plays.
#[derive(Clone)]
pub struct DeviceControl {
    choice: Arc<Mutex<OutputChoice>>,
    changed: Arc<AtomicBool>,
    now: Arc<Mutex<Option<OutputInfo>>>,
    way: Arc<Mutex<&'static str>>,
    #[cfg(target_os = "android")]
    timing: Arc<Mutex<crate::aaudio::Timing>>,
}

impl DeviceControl {
    /// How the system plays it, where it says so (Android): "offload"
    /// (handed to the hardware seconds ahead), "power_saving", "normal"
    /// or "low_latency". Empty elsewhere and while nothing is open.
    pub fn way(&self) -> &'static str {
        *self.way.held()
    }

    fn plays(&self, way: &'static str) {
        *self.way.held() = way;
    }

    /// Takes effect at the engine's next look at its output: playback
    /// carries on from where the listener was.
    pub fn choose(&self, choice: OutputChoice) {
        let mut now = self.choice.held();
        if *now != choice {
            *now = choice;
            self.changed.store(true, Ordering::Release);
        }
    }

    /// The output in use, at the rate it was opened at.
    pub fn current(&self) -> Option<OutputInfo> {
        self.now.held().clone()
    }

    pub fn choice(&self) -> OutputChoice {
        self.choice.held().clone()
    }
}

enum Request {
    /// Look up again which device it is to be, and what it gives when
    /// asked for this rate.
    /// `true`: say as well which output the system's choice is.
    Probe(Option<u32>, bool, Sender<Result<(DeviceFormat, OutputInfo), String>>),
    Start(SharedDrain, Option<u32>, Sender<Result<(), String>>),
    Stop(Sender<()>),
    InSight(bool),
    /// Open what audio can be handed ahead to, beside what plays.
    ReadyAhead(Option<u32>, Sender<bool>),
    StartAhead(SharedDrain, Sender<Result<(), String>>),
    /// See [`Output::take_back`].
    #[cfg(target_os = "android")]
    TakeBack(Sender<bool>),
    #[cfg(target_os = "android")]
    GoOn,
    /// See [`Output::start_beside`] and [`Output::end_beside`].
    #[cfg(target_os = "android")]
    Beside(SharedDrain, Option<u32>, Sender<bool>),
    #[cfg(target_os = "android")]
    EndBeside(bool, Sender<()>),
    Quit,
}

/// Plays through the system's default output device.
pub struct DeviceOutput {
    format: DeviceFormat,
    /// The rate the engine asks for, to match what it plays.
    asked: Option<u32>,
    /// What the device in use gives for each rate asked of it so far.
    gives: Vec<(Option<u32>, u32)>,
    control: DeviceControl,
    requests: Sender<Request>,
    /// Trouble reported by the running stream.
    trouble: Receiver<(ErrorKind, String)>,
    lost: bool,
    thread: Option<JoinHandle<()>>,
}

impl DeviceOutput {
    pub fn open_default() -> Result<Self, String> {
        Self::open(OutputChoice::default())
    }

    pub fn open(choice: OutputChoice) -> Result<Self, String> {
        let (requests, inbox) = channel::<Request>();
        let (trouble_tx, trouble) = channel();
        let control = DeviceControl {
            choice: Arc::new(Mutex::new(choice)),
            changed: Arc::new(AtomicBool::new(false)),
            now: Arc::default(),
            way: Arc::default(),
            #[cfg(target_os = "android")]
            timing: Arc::default(),
        };
        let for_thread = control.clone();
        let thread = thread::Builder::new()
            .name("rustyamp-device".into())
            .spawn(move || device_thread(inbox, trouble_tx, for_thread))
            .map_err(|e| e.to_string())?;
        let mut output = Self {
            format: DeviceFormat { rate: 0, channels: 0, sample: "" },
            asked: None,
            gives: Vec::new(),
            control,
            requests,
            trouble,
            lost: false,
            thread: Some(thread),
        };
        output.format = output.probe()?;
        Ok(output)
    }

    pub fn format(&self) -> DeviceFormat {
        self.format
    }

    /// The output in use.
    pub fn current(&self) -> Option<OutputInfo> {
        self.control.current()
    }

    /// For changing the output while it plays.
    pub fn control(&self) -> DeviceControl {
        self.control.clone()
    }

    fn ask<T>(&self, make: impl FnOnce(Sender<T>) -> Request) -> Result<T, String> {
        let (tx, rx) = channel();
        self.requests.send(make(tx)).map_err(|_| "the device thread has ended".to_string())?;
        rx.recv().map_err(|_| "the device thread has ended".to_string())
    }

    /// Looks the device up again; what was known of the one before no
    /// longer holds.
    fn probe(&mut self) -> Result<DeviceFormat, String> {
        let asked = self.asked;
        let (format, info) = self.ask(|tx| Request::Probe(asked, true, tx))??;
        *self.control.now.held() = Some(info);
        self.gives.clear();
        self.gives.push((asked, format.rate));
        Ok(format)
    }
}

impl Output for DeviceOutput {
    fn rate(&self) -> u32 {
        self.format.rate
    }

    fn start(&mut self, drain: SharedDrain) -> Result<(), String> {
        let asked = self.asked;
        self.ask(|tx| Request::Start(drain, asked, tx))?
    }

    fn look_again(&mut self) -> u32 {
        match self.probe() {
            Ok(format) => self.format = format,
            // Taken up again when there is one: see [`Output::poll`].
            Err(_) => self.lost = true,
        }
        self.format.rate
    }

    fn in_sight(&mut self, seen: bool) {
        let _ = self.requests.send(Request::InSight(seen));
    }

    /// PipeWire (1.6, any player's stream) drops some audio when the blocks
    /// get shorter.
    fn skips_into_sight(&self) -> bool {
        self.control.choice().period_ms.is_none()
            && self.control.current().is_some_and(|info| info.system == "PipeWire")
    }

    fn ready_far_ahead(&mut self) -> bool {
        let asked = self.asked;
        self.ask(|tx| Request::ReadyAhead(asked, tx)).unwrap_or(false)
    }

    fn start_far_ahead(&mut self, drain: SharedDrain) -> Result<(), String> {
        self.ask(|tx| Request::StartAhead(drain, tx))?
    }

    fn known_as(&self) -> Option<String> {
        let info = self.control.current()?;
        let real = info.through.as_deref().unwrap_or(&info);
        Some(format!("{} {} {} {}", real.system, real.connection, real.name, info.rate))
    }

    #[cfg(target_os = "android")]
    fn start_beside(&mut self, drain: SharedDrain) -> bool {
        let asked = self.asked;
        self.ask(|tx| Request::Beside(drain, asked, tx)).unwrap_or(false)
    }

    #[cfg(target_os = "android")]
    fn end_beside(&mut self, over: bool) {
        let _ = self.ask(|tx| Request::EndBeside(over, tx));
    }

    #[cfg(target_os = "android")]
    fn take_back(&mut self) -> bool {
        self.ask(Request::TakeBack).unwrap_or(false)
    }

    #[cfg(target_os = "android")]
    fn go_on(&mut self) {
        let _ = self.requests.send(Request::GoOn);
    }

    fn rate_if_asked(&mut self, wanted: Option<u32>) -> u32 {
        if let Some((_, rate)) = self.gives.iter().find(|(asked, _)| *asked == wanted) {
            return *rate;
        }
        match self.ask(|tx| Request::Probe(wanted, false, tx)) {
            Ok(Ok((format, _))) => {
                self.gives.push((wanted, format.rate));
                format.rate
            }
            _ => self.format.rate,
        }
    }

    fn ask_rate(&mut self, wanted: Option<u32>) {
        if wanted == self.asked {
            return;
        }
        self.format.rate = self.rate_if_asked(wanted);
        self.asked = wanted;
        if let Ok(mut now) = self.control.now.lock() {
            if let Some(info) = now.as_mut() {
                info.rate = self.format.rate;
            }
        }
    }

    fn stop(&mut self) {
        let _ = self.ask(Request::Stop);
    }

    fn poll(&mut self) -> Option<OutputChange> {
        #[cfg(target_os = "android")]
        self.control.timing.held().look();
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
        if self.control.changed.swap(false, Ordering::AcqRel) && broken.is_none() && !self.lost {
            // Another output was chosen, or another way of playing
            // through this one: the engine starts anew on it.
            if let Ok(format) = self.probe() {
                self.format = format;
                return Some(OutputChange::Chosen(format.rate));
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
                    return Some(OutputChange::Moved);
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

/// Whether PipeWire can be played through here at all.
fn pipewire() -> bool {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        crate::softpw::ready()
    }
    #[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        true
    }
}

/// The system's sound system: on Linux PipeWire where it runs and its
/// library is there, ALSA where not.
fn system() -> cpal::Host {
    #[cfg(target_os = "linux")]
    if !pipewire() {
        if let Ok(alsa) = cpal::host_from_id(cpal::HostId::Alsa) {
            return alsa;
        }
    }
    cpal::default_host()
}

/// The sound system an output's name says it belongs to.
fn system_of(id: &cpal::DeviceId) -> Option<cpal::Host> {
    if id.host().name() == "PipeWire" && !pipewire() {
        return None;
    }
    cpal::host_from_id(id.host()).ok()
}

fn lower(debug: impl std::fmt::Debug) -> String {
    format!("{debug:?}").to_lowercase()
}

/// Whether the device is the sound card itself and not a system's
/// mixer in front of it.
fn is_exclusive(id: &str) -> bool {
    id.starts_with("alsa:hw:")
}

/// What a device said of itself when last it could be asked. A sound
/// card opened directly cannot be asked while it is open, by anyone.
#[derive(Clone)]
struct Seen {
    id: String,
    default: SupportedStreamConfig,
    ranges: Vec<SupportedStreamConfigRange>,
}

fn look(device: &cpal::Device, seen: Option<&Seen>) -> Option<Seen> {
    let id = device.id().ok()?.to_string();
    let seen = seen.filter(|seen| seen.id == id);
    let ranges: Vec<SupportedStreamConfigRange> =
        device.supported_output_configs().map(Iterator::collect).unwrap_or_default();
    match device.default_output_config() {
        Ok(default) if !ranges.is_empty() => Some(Seen { id, default, ranges }),
        Ok(default) => Some(Seen { id, default, ranges: seen.map(|seen| seen.ranges.clone()).unwrap_or_default() }),
        Err(_) => seen.cloned(),
    }
}

/// Whether the device is somewhere to play to, worth showing. PipeWire
/// lists what other programs are playing among its outputs, and its
/// default twice.
fn is_output(device: &cpal::Device) -> bool {
    let Ok(id) = device.id() else { return false };
    let text = id.to_string();
    if id.host().name() == "ALSA" {
        // ALSA names every card many times over, by every way there is
        // of reaching it: the system's choice and the cards themselves
        // are the ones that say something.
        return text == "alsa:default" || text.starts_with("alsa:hw:");
    }
    if id.host().name() != "PipeWire" {
        return true;
    }
    if text == "pipewire:output_default" {
        return true;
    }
    // Its sinks are the ones that can be listened to as well.
    text != "pipewire:sink_default"
        && device.description().is_ok_and(|d| d.direction() == cpal::DeviceDirection::Duplex)
}

fn describe(device: &cpal::Device, is_default: bool, seen: &Seen) -> Option<OutputInfo> {
    let id = device.id().ok()?;
    let description = device.description().ok();
    let own = seen.default.sample_rate();
    let mut rates = (own, own);
    for range in &seen.ranges {
        rates = (rates.0.min(range.min_sample_rate()), rates.1.max(range.max_sample_rate()));
    }
    let text = id.to_string();
    Some(OutputInfo {
        exclusive: is_exclusive(&text),
        id: text,
        name: description.as_ref().map_or_else(String::new, |d| d.name().to_string()),
        system: id.host().name().to_string(),
        kind: description.as_ref().map_or_else(|| "unknown".into(), |d| lower(d.device_type())),
        connection: description.as_ref().map_or_else(|| "unknown".into(), |d| lower(d.interface_type())),
        is_default,
        rate: own,
        rates,
        through: None,
    })
}

/// The output the system's choice is at the moment, where the system
/// says: PipeWire does.
fn through(followed: &cpal::Device) -> Option<Box<OutputInfo>> {
    #[cfg(target_os = "linux")]
    {
        if followed.id().ok()?.host().name() != "PipeWire" {
            return None;
        }
        let id: cpal::DeviceId = format!("pipewire:{}", crate::pwroute::default_sink()?).parse().ok()?;
        let device = system_of(&id)?.device_by_id(&id)?;
        let seen = look(&device, None)?;
        describe(&device, false, &seen).map(Box::new)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = followed;
        None
    }
}

/// The outputs there are, the system's own choice first. On Linux
/// those of PipeWire (or of ALSA where there is no PipeWire) and, marked
/// `exclusive`, the sound cards themselves.
pub fn outputs() -> Vec<OutputInfo> {
    let mut found = Vec::new();
    let host = system();
    let default = host.default_output_device().and_then(|device| device.id().ok());
    for device in host.output_devices().into_iter().flatten() {
        if !is_output(&device) {
            continue;
        }
        let is_default = device.id().ok() == default;
        if let Some(info) = look(&device, None).and_then(|seen| describe(&device, is_default, &seen)) {
            if is_default {
                found.insert(0, info);
            } else {
                found.push(info);
            }
        }
    }
    // The cards themselves, where the system in front of them is not ALSA.
    #[cfg(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd", target_os = "netbsd"))]
    if host.id() != cpal::HostId::Alsa {
        if let Ok(alsa) = cpal::host_from_id(cpal::HostId::Alsa) {
            for device in alsa.output_devices().into_iter().flatten() {
                let info = look(&device, None).and_then(|seen| describe(&device, false, &seen));
                if let Some(info) = info.filter(|info| info.id.starts_with("alsa:hw:")) {
                    found.push(info);
                }
            }
        }
    }
    found
}

fn rank(format: SampleFormat) -> u8 {
    match format {
        SampleFormat::F32 => 3,
        SampleFormat::I32 => 2,
        SampleFormat::I16 => 1,
        _ => 0,
    }
}

/// The device `choice` means, and how to open it.
fn pick(
    choice: &OutputChoice,
    asked: Option<u32>,
    seen: &mut Option<Seen>,
    in_sight: bool,
) -> Result<(cpal::Device, StreamConfig, SampleFormat, OutputInfo), String> {
    let chosen = choice.device.as_ref().and_then(|id| {
        let id: cpal::DeviceId = id.parse().ok()?;
        system_of(&id)?.device_by_id(&id)
    });
    let follows = chosen.is_none();
    let device = match chosen {
        Some(device) => device,
        None => system().default_output_device().ok_or("no audio output device")?,
    };
    *seen = look(&device, seen.as_ref());
    let known = seen.as_ref().ok_or("the output does not say what it takes")?;
    let mut supported = known.default;
    let id = device.id().map(|id| id.to_string()).unwrap_or_default();
    let exclusive = is_exclusive(&id);
    // ALSA's own ways to a card take any rate and convert it themselves,
    // badly: only the card itself is asked to follow a track.
    let asked = asked.filter(|_| exclusive || !id.starts_with("alsa:"));
    // Android takes any rate for its own outputs and converts it too:
    // only a USB device that was chosen is asked.
    #[cfg(target_os = "android")]
    let asked = asked.filter(|_| {
        !follows && device.description().is_ok_and(|d| d.interface_type() == cpal::InterfaceType::Usb)
    });
    // A rate the listener fixed comes before one asked for to match a
    // track.
    let wanted = choice.rate.or(asked).filter(|rate| *rate != supported.sample_rate());
    if wanted.is_some() || exclusive || sample_name(supported.sample_format()).is_none() {
        // The way of opening it that gives the rate asked for, in
        // stereo if it can be, and in the best samples it takes. A card
        // opened directly gives its default in whatever comes first.
        let rate = wanted.unwrap_or(supported.sample_rate());
        let best = known
            .ranges
            .iter()
            .copied()
            .filter(|range| sample_name(range.sample_format()).is_some())
            .filter_map(|range| range.try_with_sample_rate(rate))
            .max_by_key(|config| (config.channels() as usize == CHANNELS, rank(config.sample_format()), config.channels()));
        if let Some(best) = best {
            supported = best;
        }
    }
    let format = supported.sample_format();
    if sample_name(format).is_none() {
        return Err(format!("output sample format {format:?} is not supported"));
    }
    let mut config = supported.config();
    // What PipeWire gives by itself suits games more than music.
    let adjusts = device.id().is_ok_and(|id| id.host().name() == "PipeWire");
    let by_itself = adjusts.then_some(if in_sight { SEEN_MS } else { UNSEEN_MS });
    if let Some(ms) = choice.period_ms.or(by_itself) {
        let frames = (u64::from(config.sample_rate) * u64::from(ms.clamp(1, 2000)) / 1000).max(16) as u32;
        let frames = match *supported.buffer_size() {
            SupportedBufferSize::Range { min, max } => frames.clamp(min, max.max(min)),
            SupportedBufferSize::Unknown => frames,
        };
        config.buffer_size = BufferSize::Fixed(frames);
    }
    let mut info = describe(&device, follows, known).ok_or("the output does not say what it is")?;
    info.rate = config.sample_rate;
    Ok((device, config, format, info))
}

fn device_thread(inbox: Receiver<Request>, trouble: Sender<(ErrorKind, String)>, control: DeviceControl) {
    let mut stream: Option<Playing> = None;
    let mut seen: Option<Seen> = None;
    let mut in_sight = true;
    #[cfg(target_os = "android")]
    let mut ahead: Option<(crate::aaudio::Ahead, u32)> = None;
    #[cfg(target_os = "android")]
    let mut beside: Option<crate::offload::Offload> = None;
    while let Ok(request) = inbox.recv() {
        match request {
            Request::Probe(asked, route, reply) => {
                let found = pick(&control.choice(), asked, &mut seen, in_sight).map(|(device, config, format, mut info)| {
                    if route && info.is_default {
                        info.through = through(&device);
                    }
                    let format = DeviceFormat {
                        rate: config.sample_rate,
                        channels: config.channels as usize,
                        sample: sample_name(format).unwrap_or(""),
                    };
                    (format, info)
                });
                let _ = reply.send(found);
            }
            Request::Start(drain, asked, reply) => {
                #[cfg(target_os = "android")]
                drop(beside.take());
                drop(stream.take());
                control.plays("");
                #[cfg(target_os = "android")]
                {
                    ahead = None;
                }
                let started = pick(&control.choice(), asked, &mut seen, in_sight).and_then(|(device, config, format, _info)| {
                    #[cfg(target_os = "android")]
                    {
                        let period = match config.buffer_size {
                            BufferSize::Fixed(frames) => Some(frames),
                            BufferSize::Default => None,
                        };
                        let number = crate::aaudio::number(&_info.id);
                        let opened = crate::aaudio::Mixed::open(
                            number,
                            config.sample_rate,
                            period,
                            drain.clone(),
                            trouble.clone(),
                        );
                        if let Ok(opened) = opened {
                            control.plays(opened.way());
                            *control.timing.held() = opened.timing();
                            return Ok(Playing::Android(opened));
                        }
                    }
                    let open = |config: StreamConfig| match format {
                        SampleFormat::F32 => build::<f32>(&device, config, drain.clone(), trouble.clone()),
                        SampleFormat::I16 => build::<i16>(&device, config, drain.clone(), trouble.clone()),
                        _ => build::<i32>(&device, config, drain.clone(), trouble.clone()),
                    };
                    let stream = open(config).or_else(|e| {
                        // Not every device takes the size asked for.
                        if config.buffer_size == BufferSize::Default {
                            return Err(e);
                        }
                        open(StreamConfig { buffer_size: BufferSize::Default, ..config })
                    })?;
                    stream.play().map_err(|e| e.to_string())?;
                    Ok(Playing::System(stream))
                });
                let _ = reply.send(started.map(|s| stream = Some(s)));
            }
            Request::Stop(reply) => {
                #[cfg(target_os = "android")]
                drop(beside.take());
                drop(stream.take());
                control.plays("");
                let _ = reply.send(());
            }
            Request::InSight(seen_now) => {
                in_sight = seen_now;
                #[cfg(target_os = "linux")]
                if let (Some(Playing::System(stream)), None) = (&stream, control.choice().period_ms) {
                    adjust(stream, &control, if in_sight { SEEN_MS } else { UNSEEN_MS });
                }
            }
            Request::ReadyAhead(_asked, reply) => {
                #[cfg(target_os = "android")]
                {
                    ahead = pick(&control.choice(), _asked, &mut seen, in_sight).ok().and_then(|(_, config, _, info)| {
                        let opened = crate::aaudio::Ahead::open(crate::aaudio::number(&info.id), config.sample_rate).ok()?;
                        Some((opened, config.sample_rate))
                    });
                    let _ = reply.send(ahead.is_some());
                }
                #[cfg(not(target_os = "android"))]
                let _ = reply.send(false);
            }
            Request::StartAhead(_drain, reply) => {
                #[cfg(target_os = "android")]
                {
                    drop(stream.take());
                    let started = ahead.take().ok_or_else(|| "nothing was made ready".to_string()).and_then(|(track, rate)| {
                        let teller = crate::aaudio::trouble_teller(_drain.clone(), trouble.clone());
                        crate::offload::Offload::start(crate::aaudio::shared(track), _drain, rate, teller)
                    });
                    let _ = reply.send(started.map(|playing| {
                        control.plays("offload");
                        stream = Some(Playing::Ahead(playing));
                    }));
                }
                #[cfg(not(target_os = "android"))]
                let _ = reply.send(Err("not on this system".into()));
            }
            #[cfg(target_os = "android")]
            Request::Beside(drain, asked, reply) => {
                let started = matches!(stream, Some(Playing::Android(_)))
                    .then(|| pick(&control.choice(), asked, &mut seen, in_sight).ok())
                    .flatten()
                    .and_then(|(_, config, _, info)| {
                        let rate = config.sample_rate;
                        let track = crate::aaudio::Ahead::open(crate::aaudio::number(&info.id), rate).ok()?;
                        let behind = crate::aaudio::behind(control.timing.held().clone());
                        let teller = crate::aaudio::trouble_teller(drain.clone(), trouble.clone());
                        let track = crate::aaudio::shared(track);
                        crate::offload::Offload::start_beside(track, drain, rate, behind, teller).ok()
                    });
                beside = started;
                let _ = reply.send(beside.is_some());
            }
            #[cfg(target_os = "android")]
            Request::EndBeside(over, reply) => {
                if let (true, Some(playing)) = (over, beside.take()) {
                    stream = Some(Playing::Ahead(playing));
                    control.plays("offload");
                }
                let _ = reply.send(());
            }
            #[cfg(target_os = "android")]
            Request::TakeBack(reply) => {
                let _ = reply.send(matches!(&stream, Some(Playing::Ahead(playing)) if playing.take_back()));
            }
            #[cfg(target_os = "android")]
            Request::GoOn => {
                if let Some(Playing::Ahead(playing)) = &stream {
                    playing.go_on();
                }
            }
            Request::Quit => break,
        }
    }
}

/// Has a stream that plays through PipeWire take `ms` at a time from now
/// on. Going to more makes no gap; for less see `skips_into_sight`.
#[cfg(target_os = "linux")]
fn adjust(stream: &Stream, control: &DeviceControl, ms: u32) {
    if let cpal::platform::StreamInner::PipeWire(stream) = stream.as_inner() {
        let rate = control.current().map_or(48_000, |info| info.rate);
        stream.set_latency(rate * ms / 1000, rate);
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
