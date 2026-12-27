//! The application's own line to its server: its requests, its reports of
//! what is listened to, and the connection other devices control it over.
//! All of it goes over the connection the tracks come through, from the
//! same thread. It is there from the application's start, whether or not
//! anything plays.
//!
//! ```text
//! link = rustyamp_link_new(config, fn)            or NULL
//! rustyamp_link_command(link, command)            0, or -1
//! rustyamp_link_send(link, request, body, len)    a number, or 0
//! rustyamp_link_cancel(link, number)
//! rustyamp_link_free(link)
//! ```
//!
//! `config` is the engine's; give both the same `user_agent` and
//! `trusted_certificates`, or they will not share a connection.
//!
//! `fn(number, status, text, body, len)` is called once for every request
//! that is not cancelled, from a thread of this library's: `text` is
//! `{"headers": [["name", "value"], …], "remembered": false}`, or the
//! message if `status` is 0 because it failed. Number 0 is no request but
//! an event: `{"event": "changed", "url", "tags"}` (a remembered answer that
//! was given to the requests with these tags no longer holds; asking again
//! gives the new one; every link is told), `{"event":
//! "remote", "connected"}`, `{"event": "remote_message", "text"}`,
//! `{"event": "report_refused", "path", "status", "body"}`. Free `text` with
//! `rustyamp_free_string` and `body` with `rustyamp_free_bytes`.
//!
//! A request: `{"method": "GET", "url": "https://…", "headers": {…},
//! "follow": false, "remember": false, "fresh": false, "tag": "…",
//! "along": 0}`. With `along`, it can wait that many seconds for something
//! else to be fetched and goes with it, while the radio is on. With
//! `remember`, the answer is kept: the next time it is given at once, while
//! the server is asked behind the scenes whether it still holds. `fresh`
//! asks the server first all the same. With `"keep": "a name"` the answer
//! never changes, as a cover does not, and is fetched only once under that
//! name. After a request that changes something, older answers are not
//! given any more.
//!
//! Commands: `{"op": "configure", "server": "https://…", "headers": {…},
//! "account": "…"}` (where reports and the remote connection go, and whose
//! they are), `{"op": "network", …}` as for the engine (say
//! it at every change, with an `id` never used before: connections are made
//! anew), `{"op": "cancel", "tag": "…"}` (requests with this tag, sent
//! over any link, fail at once unless others wait for the same), `{"op":
//! "nudge"}` (whatever waits before trying again tries now), `{"op": "report",
//! "path": "/Sessions/Playing", "body": {…}, "counts": true, "repeat":
//! {"path", "body", "seconds": 150}}` (one that `counts` is kept until the
//! server has it, on the disk too; `repeat` is sent again and again until
//! the next report, with the engine's place and pause as `PositionTicks`
//! and `IsPaused`), `{"op": "remote", "path": "/socket", "greeting":
//! {"path", "body"}, "again_after": 5}` (keeps a WebSocket open; without
//! `path` it is closed), `{"op": "forget"}` (something was changed in
//! another way: remembered answers are not given any more), `{"op":
//! "hurry"}` (requests that wait to go along with something go now), `{"op":
//! "download", "id": "…", "url": "https://…", "headers": {…}, "to":
//! "/a/file", "ranged": true, "jellyfin": {"id", "revision"}, "leave_free":
//! 0}` (fetches it into that file; `ranged` if the server has it as a file,
//! and `jellyfin` if it is the track itself, which may be in the engine's
//! cache), `{"op": "download_stop", "id": "…",
//! "forget": false}` (with `forget`, what there is of it is removed), `{"op": "downloads",
//! "unmetered": true}` (whether they wait while the network is metered).
//! How each one ends is an event: `{"event": "downloaded", "id", "bytes",
//! "mime", "from_cache"}` or `{"event": "download_failed", "id", "kind":
//! "disk" or as the engine's errors, "message"}`.

use std::ffi::{c_char, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use rustyamp::Held as _;
use rustyamp::net::calls::{Call, Calls};
use rustyamp::net::download::{Download, Downloaded, Downloads, Failure};
use rustyamp::net::jellyfin::Jellyfin;
use rustyamp::net::remote::{Remote, RemoteConnection, RemoteEvent};
use rustyamp::net::reports::{Kind, Place, Report, Reports};
use rustyamp::net::{Net, NetOptions, Network, Request};
use rustyamp::store::Store;
use serde_json::{json, Value};

use crate::{fail, guarded, headers, parse, text};

/// See the module's description.
pub type Answered = extern "C" fn(u64, i32, *mut c_char, *mut u8, usize);

/// Every link there is.
static VOICES: Mutex<Vec<Weak<Voice>>> = Mutex::new(Vec::new());
/// Where the engine that plays is.
static PLAYING: Mutex<(u64, Option<Place>)> = Mutex::new((0, None));
/// What is left of downloads that were never finished is kept up to this.
const DOWNLOADS_KEEP: u64 = 2 << 30;
/// What it fetches the tracks over.
static FETCHING: Mutex<(u64, Option<Net>)> = Mutex::new((0, None));
/// The downloads of every link, to be told of that.
static DOWNLOADS: Mutex<Vec<Weak<Downloads>>> = Mutex::new(Vec::new());
/// Those who want to know when it pauses or goes on.
static REPORTS: Mutex<Vec<Weak<Reports>>> = Mutex::new(Vec::new());

/// `place` says where playback is from now on.
pub fn playing_at(place: Place) -> u64 {
    let mut playing = PLAYING.held();
    *playing = (playing.0 + 1, Some(place));
    playing.0
}

pub fn not_playing(token: u64) {
    let mut playing = PLAYING.held();
    if playing.0 == token {
        playing.1 = None;
    }
}

/// The player fetches over `net` for as long as this is kept: downloads go
/// along with it, after what it plays.
pub struct Fetching(u64);

impl Fetching {
    pub fn over(net: &Net) -> Self {
        let mut fetching = FETCHING.held();
        *fetching = (fetching.0 + 1, Some(net.clone()));
        tell_downloads(Some(net));
        Self(fetching.0)
    }
}

impl Drop for Fetching {
    fn drop(&mut self) {
        let mut fetching = FETCHING.held();
        // Unless another has taken over.
        if fetching.0 == self.0 {
            fetching.1 = None;
            tell_downloads(None);
        }
    }
}

fn tell_downloads(net: Option<&Net>) {
    let mut downloads = DOWNLOADS.held();
    downloads.retain(|downloads| downloads.strong_count() > 0);
    downloads.iter().filter_map(Weak::upgrade).for_each(|downloads| downloads.use_players(net));
}

pub fn playback_changed() {
    let mut reports = REPORTS.held();
    reports.retain(|reports| reports.strong_count() > 0);
    reports.iter().filter_map(Weak::upgrade).for_each(|reports| reports.look_again());
}

/// The function that is told, until the link is freed: it is held while it
/// is called, so that it is not called after that.
struct Voice(Mutex<Option<Answered>>);

impl Voice {
    fn say(&self, id: u64, status: i32, text: String, body: Vec<u8>) {
        let told = self.0.held();
        let Some(told) = *told else { return };
        let text = CString::new(text.replace('\0', " ")).unwrap_or_default();
        let len = body.len();
        let body = if len == 0 { std::ptr::null_mut() } else { Box::into_raw(body.into_boxed_slice()).cast() };
        told(id, status, text.into_raw(), body, len);
    }

    fn event(&self, event: Value) {
        self.say(0, 0, event.to_string(), Vec::new());
    }
}

pub struct Link {
    voice: Arc<Voice>,
    calls: Calls,
    reports: Arc<Reports>,
    downloads: Arc<Downloads>,
    options: NetOptions,
    network: Network,
    net: Option<Net>,
    base: String,
    configured: Value,
    remote: Option<(Remote, RemoteConnection)>,
}

impl Link {
    fn new(config: &Value, told: Answered) -> Result<Self, String> {
        let mut options = NetOptions::default();
        for pem in config["trusted_certificates"].as_array().into_iter().flatten() {
            options.trusted_pem.push(pem.as_str().ok_or("a certificate that is not text")?.as_bytes().to_vec());
        }
        if let Some(agent) = text(&config["user_agent"]) {
            options.user_agent = agent;
        }
        let dir = text(&config["cache_dir"]).map_or_else(|| std::env::temp_dir().join("rustyamp"), PathBuf::from);
        let store = Store::new(dir);
        let voice = Arc::new(Voice(Mutex::new(Some(told))));
        let answers = Arc::new(store.namespace("answers", 1, Some(64 << 20)));
        let covers = Arc::new(store.namespace("covers", 1, Some(256 << 20)));
        let calls = Calls::new(&options, Some(answers), Some(covers)).map_err(|e| e.to_string())?;
        let mut voices = VOICES.held();
        voices.retain(|voice| voice.strong_count() > 0);
        voices.push(Arc::downgrade(&voice));
        drop(voices);
        calls.on_change(|url, tags| {
            // Whoever wants to know may be waiting at another link: one
            // that a helper of the application's asked through.
            let voices = VOICES.held().clone();
            for voice in voices.iter().filter_map(Weak::upgrade) {
                voice.event(json!({"event": "changed", "url": url, "tags": tags}));
            }
        });
        let place: Place = Arc::new(|| {
            let place = PLAYING.held().1.clone();
            place.and_then(|place| place())
        });
        let telling = voice.clone();
        // One link reports: the others, in helpers of the application's,
        // have nothing to do with what was left waiting.
        let kept = config["reports"].as_bool().unwrap_or(false).then(|| Arc::new(store.namespace("reports", 1, None)));
        let reports = Arc::new(Reports::new(place, kept, move |report, status| {
            telling.event(json!({
                "event": "report_refused", "path": report.path, "status": status, "body": report.body,
            }));
        }));
        REPORTS.held().push(Arc::downgrade(&reports));
        let telling = voice.clone();
        let audio = Arc::new(store.namespace("audio", 1, None));
        let parts = Arc::new(store.namespace("downloads", 1, Some(DOWNLOADS_KEEP)));
        let downloads = Arc::new(Downloads::new(audio, parts, move |id, outcome| {
            telling.event(match outcome {
                Ok(Downloaded { bytes, mime, from_cache }) => json!({
                    "event": "downloaded", "id": id, "bytes": bytes, "mime": mime, "from_cache": from_cache,
                }),
                Err(Failure::Disk(message)) => json!({
                    "event": "download_failed", "id": id, "kind": "disk", "message": message,
                }),
                Err(Failure::Fetch(error)) => json!({
                    "event": "download_failed", "id": id,
                    "kind": format!("{:?}", error.kind).to_lowercase(), "message": error.message,
                }),
            });
        }));
        {
            let fetching = FETCHING.held();
            downloads.use_players(fetching.1.as_ref());
            DOWNLOADS.held().push(Arc::downgrade(&downloads));
        }
        Ok(Self {
            voice,
            calls,
            reports,
            downloads,
            options,
            network: Network::default(),
            net: None,
            base: String::new(),
            configured: Value::Null,
            remote: None,
        })
    }

    fn open_remote(&mut self, remote: Remote) {
        self.remote = None;
        let Some(net) = self.net.as_ref() else { return };
        let telling = self.voice.clone();
        let connection = RemoteConnection::open(net, remote.clone(), move |event| {
            telling.event(match event {
                RemoteEvent::Connected => json!({"event": "remote", "connected": true}),
                RemoteEvent::Lost => json!({"event": "remote", "connected": false}),
                RemoteEvent::Message(text) => json!({"event": "remote_message", "text": text}),
            });
        });
        self.remote = Some((remote, connection));
    }

    fn command(&mut self, command: &Value) -> Result<(), String> {
        let path = |of: &Value| text(&of["path"]).ok_or("no path");
        match command["op"].as_str().ok_or("a command without an op")? {
            "configure" => {
                if *command == self.configured {
                    return Ok(());
                }
                let options = NetOptions { headers: headers(&command["headers"]), ..self.options.clone() };
                let net = Net::new(options).map_err(|e| e.to_string())?;
                net.set_network(self.network.clone());
                let before = std::mem::take(&mut self.base);
                self.base = text(&command["server"]).unwrap_or_default().trim_end_matches('/').to_string();
                self.reports.use_net(&net, &self.base, &text(&command["account"]).unwrap_or_default());
                self.downloads.use_net(&net);
                self.net = Some(net);
                self.configured = command.clone();
                if let Some((mut remote, connection)) = self.remote.take() {
                    drop(connection);
                    let moved = |url: &str| url.strip_prefix(before.as_str()).map(|path| format!("{}{path}", self.base));
                    remote.url = moved(&remote.url).unwrap_or(remote.url);
                    remote.greeting = remote.greeting.map(|(url, body)| (moved(&url).unwrap_or(url), body));
                    self.open_remote(remote);
                }
            }
            "network" => {
                self.network = Network {
                    id: text(&command["id"]),
                    online: command["online"].as_bool().unwrap_or(true),
                    metered: command["metered"].as_bool().unwrap_or(false),
                    told_bits_per_second: None,
                };
                if self.network.online {
                    self.calls.moved();
                }
                if let Some(net) = self.net.as_ref() {
                    net.set_network(self.network.clone());
                }
                self.reports.nudge();
                self.downloads.look_again();
            }
            "report" => {
                let account = text(&self.configured["account"]).unwrap_or_default();
                let report = |of: &Value, kind| -> Result<Report, String> {
                    Ok(Report { kind, path: path(of)?, body: of["body"].clone(), account: account.clone() })
                };
                let kind = if command["counts"].as_bool().unwrap_or(false) { Kind::Counts } else { Kind::State };
                let repeat = command.get("repeat").filter(|repeat| repeat.is_object());
                let beat = match repeat {
                    Some(repeat) => {
                        let every = repeat["seconds"].as_f64().filter(|s| s.is_finite()).unwrap_or(150.0);
                        Some((report(repeat, Kind::State)?, Duration::from_secs_f64(every.clamp(5.0, 3600.0))))
                    }
                    None => None,
                };
                self.reports.send(report(command, kind)?, beat);
            }
            "remote" => {
                let Some(path) = text(&command["path"]) else {
                    self.remote = None;
                    return Ok(());
                };
                if self.net.is_none() {
                    return Err("a remote connection, and no server configured".into());
                }
                let greeting = command.get("greeting").filter(|g| g.is_object());
                let greeting = greeting.and_then(|g| Some((format!("{}{}", self.base, text(&g["path"])?), g["body"].clone())));
                let again = command["again_after"].as_f64().filter(|s| s.is_finite()).unwrap_or(5.0);
                let again_after = Duration::from_secs_f64(again.clamp(1.0, 600.0));
                let remote = Remote { url: format!("{}{path}", self.base), greeting, again_after };
                if self.remote.as_ref().is_none_or(|(open, _)| *open != remote) {
                    self.open_remote(remote);
                }
            }
            // Whatever waits before trying again tries now.
            "nudge" => {
                if let Some(net) = self.net.as_ref() {
                    net.nudge();
                }
                self.reports.nudge();
            }
            "cancel" => Calls::cancel_tag(&text(&command["tag"]).ok_or("cancel what?")?),
            "forget" => self.calls.forget(),
            "hurry" => Calls::hurry(),
            "download" => {
                let track = command.get("jellyfin").filter(|track| track.is_object());
                self.downloads.start(Download {
                    id: text(&command["id"]).ok_or("a download without an id")?,
                    request: Request {
                        url: text(&command["url"]).ok_or("a download from nowhere")?,
                        headers: headers(&command["headers"]),
                    },
                    to: text(&command["to"]).ok_or("a download to nowhere")?.into(),
                    ranged: command["ranged"].as_bool().unwrap_or(false),
                    cached_as: track.and_then(|track| {
                        Some(Jellyfin::original_key(&text(&track["id"])?, &text(&track["revision"])?))
                    }),
                    leave_free: command["leave_free"].as_u64().unwrap_or(0),
                })?;
            }
            "download_stop" => self.downloads.stop(
                &text(&command["id"]).ok_or("stop which?")?,
                command["forget"].as_bool().unwrap_or(false),
            ),
            "downloads" => self.downloads.set_only_free(command["unmetered"].as_bool().unwrap_or(false)),
            other => return Err(format!("no command called {other}")),
        }
        Ok(())
    }
}

/// Opens a link. Null if it could not be: see `rustyamp_last_error`.
///
/// # Safety
/// `config` is null or a string that ends in a zero byte; `told` may be
/// called from any thread until the link is freed.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_link_new(config: *const c_char, told: Option<Answered>) -> *mut Link {
    let made = guarded("the link could not be opened", || {
        let told = told.ok_or("nobody to answer to")?;
        parse(config).and_then(|config| Link::new(&config, told))
    });
    made.map_or(std::ptr::null_mut(), |link| Box::into_raw(Box::new(link)))
}

/// Gives the link a command. 0 if it was taken, -1 if not.
///
/// # Safety
/// `link` came from [`rustyamp_link_new`]; `command` ends in a zero byte.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_link_command(link: *mut Link, command: *const c_char) -> i32 {
    // SAFETY: as the caller promises.
    let Some(link) = (unsafe { link.as_mut() }) else {
        fail("no link");
        return -1;
    };
    let done = guarded("the command failed", || parse(command).and_then(|command| link.command(&command)));
    if done.is_some() { 0 } else { -1 }
}

/// Sends a request, and gives its number; 0 if it makes no sense. `body`
/// is copied.
///
/// # Safety
/// `link` came from [`rustyamp_link_new`]; `request` ends in a zero byte;
/// `body` is null or points at `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_link_send(link: *const Link, request: *const c_char, body: *const u8, len: usize) -> u64 {
    // SAFETY: as the caller promises.
    let Some(link) = (unsafe { link.as_ref() }) else {
        fail("no link");
        return 0;
    };
    // SAFETY: as the caller promises.
    let body = if body.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(body, len) }.to_vec() };
    let sent = guarded("the request failed", || {
        let request = parse(request)?;
        let flag = |name: &str| request[name].as_bool().unwrap_or(false);
        let call = Call {
            method: text(&request["method"]).unwrap_or_default(),
            url: text(&request["url"]).ok_or("a request to nowhere")?,
            headers: headers(&request["headers"]),
            body,
            follow: flag("follow"),
            remember: flag("remember"),
            fresh: flag("fresh"),
            tag: text(&request["tag"]).unwrap_or_default(),
            keep: text(&request["keep"]).unwrap_or_default(),
            along: Duration::from_secs_f64(
                request["along"].as_f64().filter(|s| s.is_finite()).unwrap_or(0.0).clamp(0.0, 3600.0),
            ),
        };
        // The answer names the request by a number that is only known when
        // it has been sent: it waits for that.
        let (voice, number) = (link.voice.clone(), Arc::new(Mutex::new(0u64)));
        let known = number.clone();
        let mut number = number.held();
        *number = link.calls.send(call, move |outcome| {
            let id = *known.held();
            match outcome {
                Ok(answer) => {
                    let head = json!({"headers": answer.headers, "remembered": answer.remembered});
                    let body = Arc::try_unwrap(answer.body).unwrap_or_else(|shared| shared.to_vec());
                    voice.say(id, i32::from(answer.status), head.to_string(), body);
                }
                Err(e) => voice.say(id, 0, e.message, Vec::new()),
            }
        });
        Ok(*number)
    });
    sent.unwrap_or(0)
}

/// The answer to this request is not wanted any more, and does not come
/// unless it is on its way already.
///
/// # Safety
/// `link` came from [`rustyamp_link_new`].
#[no_mangle]
pub unsafe extern "C" fn rustyamp_link_cancel(link: *const Link, number: u64) {
    // SAFETY: as the caller promises.
    if let Some(link) = unsafe { link.as_ref() } {
        let _ = catch_unwind(AssertUnwindSafe(|| link.calls.cancel(number)));
    }
}

/// Closes the link. Nobody is told anything after this returns.
///
/// # Safety
/// `link` came from [`rustyamp_link_new`] and is not used again.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_link_free(link: *mut Link) {
    if link.is_null() {
        return;
    }
    // SAFETY: as the caller promises.
    let link = unsafe { Box::from_raw(link) };
    *link.voice.0.held() = None;
    let _ = catch_unwind(AssertUnwindSafe(move || drop(link)));
}

/// Gives back a body that was handed over with an answer.
///
/// # Safety
/// `bytes` and `len` are as they were given, and not used again.
#[no_mangle]
pub unsafe extern "C" fn rustyamp_free_bytes(bytes: *mut u8, len: usize) {
    if !bytes.is_null() {
        // SAFETY: as the caller promises.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes, len)) });
    }
}
