//! The application's own requests: what its screens show, covers, changes
//! to the library. They share the connection the tracks come over.
//!
//! * The same thing asked for twice at once is asked of the server once.
//! * An answer can be remembered. Asked for again, it is there at once,
//!   and the server is asked behind the scenes whether it still holds;
//!   word comes only if it does not.
//! * What never changes, a cover, can be kept: it is fetched once.
//! * A request nobody waits for any more is broken off.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::Method;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::timeout;

use crate::Held as _;
use super::fetch::said;
use super::line::{header_map, Line};
use super::NetOptions;
use crate::error::{Error, ErrorKind};
use crate::store::Namespace;

/// How long the server may take to begin to answer, and then be quiet for.
/// A large library makes for slow answers.
const ANSWER_WITHIN: Duration = Duration::from_secs(90);
const QUIET_WITHIN: Duration = Duration::from_secs(45);
/// An answer this new is not asked for again behind the scenes.
const NEW: Duration = Duration::from_secs(20);
/// One older than this is not shown any more.
const OLD: Duration = Duration::from_secs(60 * 24 * 3600);
/// One that still holds is written down again after this long.
const WRITTEN_AGAIN: Duration = Duration::from_secs(24 * 3600);
/// Nothing larger is remembered.
const MOST_REMEMBERED: usize = 8 << 20;
const CHANGED: &str = "changed";

#[derive(Clone, Debug, Default)]
pub struct Call {
    /// "GET" when empty.
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Go where the server says it has moved to.
    pub follow: bool,
    /// Give the remembered answer if there is one, and remember this one.
    pub remember: bool,
    /// Ask the server first even so, and remember what it says.
    pub fresh: bool,
    /// Whatever the application knows it by: said again when the
    /// remembered answer it was given turns out not to hold.
    pub tag: String,
    /// The answer never changes, and is kept under this name: whatever
    /// address it is asked for at, it is fetched only once.
    pub keep: String,
    /// It can wait this long for something else to be fetched, a track
    /// above all, and goes along with that: the radio is on then anyway.
    pub along: Duration,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Arc<Vec<u8>>,
    /// It is one from before.
    pub remembered: bool,
}

type Done = Box<dyn FnOnce(Result<Answer, Error>) + Send>;

/// One request on its way, and who waits for it.
struct Going {
    waiting: Vec<(u64, String, Done)>,
    task: Option<AbortHandle>,
    /// It goes on though nobody waits: for the next time.
    behind: bool,
    /// The tags of those who were given what is remembered.
    given: Vec<String>,
    /// When it was sent: what is changed after that may not be in it.
    begun: u64,
    /// The answer, while it is still being written to the disk.
    answer: Option<Answer>,
    /// It is not to wait any longer: see [`Call::along`].
    hurry: Arc<Notify>,
}

impl Going {
    fn new(waiting: Vec<(u64, String, Done)>) -> Self {
        Self {
            waiting,
            task: None,
            behind: false,
            given: Vec::new(),
            begun: now(),
            answer: None,
            hurry: Arc::default(),
        }
    }
}

struct Shared {
    line: Arc<Line>,
    saved: Option<Arc<Namespace>>,
    kept: Option<Arc<Namespace>>,
    going: Mutex<HashMap<String, Going>>,
    /// When a remembered answer was last found to hold still, by its key,
    /// so that it need not be written again to say so.
    confirmed: Mutex<HashMap<String, u64>>,
    /// Called with the address of a remembered answer that no longer held,
    /// and the tags of those who were given it.
    #[allow(clippy::type_complexity)]
    on_change: Mutex<Option<Arc<dyn Fn(&str, &[String]) + Send + Sync>>>,
}

static SERIAL: AtomicU64 = AtomicU64::new(1);
/// All that send requests in this process.
static ALL: Mutex<Vec<Weak<Shared>>> = Mutex::new(Vec::new());
/// When something was last changed on each server ("host:port"; "" for all
/// of them), in milliseconds since 1970: answers from before are not shown
/// any more. For the whole process, as the application may send requests
/// from more than one place.
static CHANGED_AT: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());

fn changes() -> MutexGuard<'static, BTreeMap<String, u64>> {
    CHANGED_AT.held()
}

fn changed_at(url: &str) -> u64 {
    let changes = changes();
    let at = |server: &str| changes.get(server).copied().unwrap_or(0);
    at("").max(at(&server_of(url)))
}

fn server_of(url: &str) -> String {
    let url = reqwest::Url::parse(url).ok();
    url.map(|u| format!("{}:{}", u.host_str().unwrap_or("-"), u.port_or_known_default().unwrap_or(0))).unwrap_or_default()
}

/// Sends the application's requests.
pub struct Calls(Arc<Shared>);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Calls {
    /// `saved`: where answers are remembered, if they are to be; `kept`:
    /// where those are that never change.
    pub fn new(
        options: &NetOptions,
        saved: Option<Arc<Namespace>>,
        kept: Option<Arc<Namespace>>,
    ) -> Result<Self, Error> {
        let before = saved.as_ref().and_then(|saved| saved.get(CHANGED));
        let before: BTreeMap<String, u64> = before.and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        for (server, at) in before {
            let mut changes = changes();
            let known = changes.entry(server).or_default();
            *known = at.max(*known);
        }
        let shared = Arc::new(Shared {
            line: Line::open(options)?,
            saved,
            kept,
            going: Mutex::default(),
            confirmed: Mutex::default(),
            on_change: Mutex::default(),
        });
        let mut all = ALL.held();
        all.retain(|one| one.strong_count() > 0);
        all.push(Arc::downgrade(&shared));
        Ok(Self(shared))
    }

    /// Has `call` called, on the network's thread, when a remembered
    /// answer that was given turns out not to hold any more. Asking again
    /// gives the new one.
    pub fn on_change(&self, call: impl Fn(&str, &[String]) + Send + Sync + 'static) {
        *self.0.on_change.held() = Some(Arc::new(call));
    }

    /// How many requests have really been sent, for tests and figures.
    pub fn sent(&self) -> u64 {
        self.0.line.sent.load(Ordering::Relaxed)
    }

    /// Sends `call`. `done` is called once, on the network's thread,
    /// unless the call is broken off with the number given back.
    pub fn send(&self, call: Call, done: impl FnOnce(Result<Answer, Error>) + Send + 'static) -> u64 {
        let id = SERIAL.fetch_add(1, Ordering::Relaxed);
        let shared = self.0.clone();
        let key = call.key();
        let reads = call.reads();
        let alike = if !call.keep.is_empty() {
            format!("kept {}", call.keep)
        } else if reads { key.clone() } else { format!("{id} {key}") };
        {
            let mut going = shared.going.held();
            // One sent before something was changed will not do.
            // Nor, for one who wants it fresh, one that is answered already.
            let outdated = |there: &Going| {
                let old = there.begun <= changed_at(&call.url) || (call.fresh && there.answer.is_some());
                call.keep.is_empty() && reads && old
            };
            match going.get_mut(&alike) {
                None => return start(&shared, &mut going, alike, key, call, id, Box::new(done)),
                Some(there) if outdated(there) => {
                    return start(&shared, &mut going, format!("{id} {key}"), key, call, id, Box::new(done));
                }
                Some(there) => {
                    if call.along.is_zero() {
                        there.hurry.notify_one();
                    }
                    if let Some(answer) = there.answer.clone() {
                        self.0.line.handle.spawn(async move { done(Ok(answer)) });
                        return id;
                    }
                    if !(there.behind && call.remember && !call.fresh) {
                        there.waiting.push((id, call.tag, Box::new(done)));
                        return id;
                    }
                    // Asked again while it is being looked at behind the
                    // scenes: what is remembered will do.
                    there.given.push(call.tag.clone());
                }
            }
        }
        let shared = shared.clone();
        self.0.line.handle.spawn(async move {
            match recall(&shared, &key, &call.url).await {
                Some((answer, _)) => done(Ok(answer)),
                // Gone meanwhile: the server is asked after all.
                None => {
                    let mut going = shared.going.held();
                    start(&shared, &mut going, format!("{id} {key}"), key, call, id, Box::new(done));
                }
            }
        });
        id
    }

    /// Whatever waits for something to go along with goes now.
    /// Whoever sent it.
    pub fn hurry() {
        let all = ALL.held().clone();
        for shared in all.iter().filter_map(Weak::upgrade) {
            shared.going.held().values().for_each(|there| there.hurry.notify_one());
        }
    }

    /// The device is on another network now: what was being asked over
    /// the old one is asked again.
    pub fn moved(&self) {
        self.0.line.moved_for_all();
    }

    /// Nobody waits for the call with this number any more.
    pub fn cancel(&self, id: u64) {
        self.0.let_go(|waiting, _| waiting == id);
    }

    /// Nobody waits for the calls with this tag any more, whoever sent
    /// them: they fail at once.
    pub fn cancel_tag(tag: &str) {
        let all = ALL.held().clone();
        for shared in all.iter().filter_map(Weak::upgrade) {
            for (_, _, done) in shared.let_go(|_, waiting| waiting == tag) {
                done(Err(Error::new(ErrorKind::Other, "broken off")));
            }
        }
    }

    /// Something was changed on the server in another way than through
    /// here: what is remembered is not shown any more.
    pub fn forget(&self) {
        changed(&self.0, String::new());
    }
}

/// Sets `call` going, under the name `alike`.
fn start(
    shared: &Arc<Shared>,
    going: &mut HashMap<String, Going>,
    alike: String,
    key: String,
    call: Call,
    id: u64,
    done: Done,
) -> u64 {
    let mut one = Going::new(vec![(id, call.tag.clone(), done)]);
    // It looks itself up in `going`, which is locked until it is there.
    one.task = Some(shared.line.handle.spawn(run(shared.clone(), call, key, alike.clone())).abort_handle());
    going.insert(alike, one);
    id
}

impl Shared {
    /// Takes out those who wait and that `which` picks. What nobody waits
    /// for then is broken off.
    fn let_go(&self, which: impl Fn(u64, &str) -> bool) -> Vec<(u64, String, Done)> {
        let mut gone = Vec::new();
        let mut going = self.going.held();
        going.retain(|_, there| {
            let before = gone.len();
            gone.extend(there.waiting.extract_if(.., |(id, tag, _)| which(*id, tag)));
            let left = gone.len() > before && there.waiting.is_empty() && !there.behind;
            if let (true, Some(task)) = (left, &there.task) {
                task.abort();
            }
            !left
        });
        gone
    }

    /// Everybody who waits for `alike` is given `outcome`, the last of them
    /// the thing itself.
    fn give(&self, alike: &str, outcome: Result<Answer, Error>) {
        let there = self.going.held().remove(alike);
        hand_out(there.map(|there| there.waiting).unwrap_or_default(), outcome);
    }

    /// See [`Call::along`].
    async fn wait_along(&self, alike: &str, call: &Call) {
        if call.along.is_zero() {
            return;
        }
        let Some(hurry) = self.going.held().get(alike).map(|there| there.hurry.clone()) else { return };
        tokio::select! {
            () = self.line.while_stirred() => {}
            () = hurry.notified() => {}
            () = tokio::time::sleep(call.along) => {}
        }
    }

    fn confirmed_at(&self, key: &str) -> u64 {
        self.confirmed.held().get(key).copied().unwrap_or(0)
    }

    /// Gives `answer` to those who wait for `alike` now, and to those who
    /// come until it is written down.
    fn give_early(&self, alike: &str, answer: &Answer) {
        let waiting = {
            let mut going = self.going.held();
            let Some(there) = going.get_mut(alike) else { return };
            there.behind = true;
            there.answer = Some(Answer { remembered: true, ..answer.clone() });
            std::mem::take(&mut there.waiting)
        };
        hand_out(waiting, Ok(answer.clone()));
    }
}

fn hand_out(mut waiting: Vec<(u64, String, Done)>, outcome: Result<Answer, Error>) {
    let last = waiting.pop();
    for (_, _, done) in waiting {
        done(outcome.clone());
    }
    if let Some((_, _, done)) = last {
        done(outcome);
    }
}

impl Drop for Calls {
    fn drop(&mut self) {
        let mut going = self.0.going.held();
        for there in going.values() {
            if let Some(task) = &there.task {
                task.abort();
            }
        }
        going.clear();
    }
}

impl Call {
    fn reads(&self) -> bool {
        self.method.is_empty() || self.method == "GET" || self.method == "HEAD"
    }

    /// What tells it from other requests: who asks matters too.
    fn key(&self) -> String {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut headers: Vec<_> = self.headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v)).collect();
        headers.sort();
        // Not the headers themselves: keys are written to the disk, and
        // the user's token is among them.
        let mut hash = DefaultHasher::new();
        headers.hash(&mut hash);
        format!("{} {}\n{}\n{:016x}", self.method, self.url, self.follow, hash.finish())
    }
}

fn changed(shared: &Shared, server: String) {
    changes().insert(server, now());
    if let Some(saved) = shared.saved.clone() {
        shared.line.handle.spawn_blocking(move || {
            let all = serde_json::to_vec(&*changes()).unwrap_or_default();
            saved.put(CHANGED, &all)
        });
    }
}

async fn run(shared: Arc<Shared>, call: Call, key: String, alike: String) {
    if let (Some(kept), false) = (&shared.kept, call.keep.is_empty()) {
        let there = read_saved(&shared, kept, &call.keep).await;
        let outcome = match there {
            Some((answer, _)) => Ok(answer),
            None => {
                shared.wait_along(&alike, &call).await;
                let outcome = ask(&shared.line, &call).await;
                if let Some(answer) = outcome.as_ref().ok().filter(|answer| answer.status == 200) {
                    shared.give_early(&alike, answer);
                    save(&shared, kept, &call.keep, answer).await;
                }
                outcome
            }
        };
        return shared.give(&alike, outcome);
    }
    // With when it was written down.
    let mut given: Option<(Answer, u64)> = None;
    if call.remember && !call.fresh {
        if let Some((answer, written)) = recall(&shared, &key, &call.url).await {
            let at = written.max(shared.confirmed_at(&key));
            let new = now().saturating_sub(at) < NEW.as_millis() as u64;
            let waiting = {
                let mut going = shared.going.held();
                if new {
                    going.remove(&alike).map(|there| there.waiting)
                } else {
                    going.get_mut(&alike).map(|there| {
                        there.behind = true;
                        there.given.push(call.tag.clone());
                        std::mem::take(&mut there.waiting)
                    })
                }
            };
            hand_out(waiting.unwrap_or_default(), Ok(answer.clone()));
            if new {
                return;
            }
            given = Some((answer, written));
        }
    }
    shared.wait_along(&alike, &call).await;
    let begun = now();
    if let Some(there) = shared.going.held().get_mut(&alike) {
        there.begun = begun;
    }
    let outcome = ask(&shared.line, &call).await;
    // An answer that got lost says nothing of whether it was done.
    if !call.reads() && outcome.as_ref().map_or(true, |answer| (200..300).contains(&answer.status)) {
        changed(&shared, server_of(&call.url));
    }
    if let Ok(answer) = &outcome {
        let good = (200..300).contains(&answer.status);
        // Not if something was changed while it was on its way.
        if call.remember && good && begun > changed_at(&call.url) {
            shared.give_early(&alike, answer);
            let differs = given.as_ref().is_some_and(|(given, _)| given.body != answer.body);
            // The same as is written down, not long ago: said in memory.
            let holds = given.as_ref().is_some_and(|(given, at)| {
                given.body == answer.body && now().saturating_sub(*at) < WRITTEN_AGAIN.as_millis() as u64
            });
            if holds {
                let mut confirmed = shared.confirmed.held();
                if confirmed.len() >= 4096 {
                    confirmed.clear();
                }
                confirmed.insert(key.clone(), begun);
            } else if let Some(saved) = &shared.saved {
                save(&shared, saved, &key, answer).await;
            }
            if differs {
                let told = shared.on_change.held().clone();
                if let Some(told) = told {
                    let mut tags = shared.going.held().get(&alike).map(|there| there.given.clone()).unwrap_or_default();
                    tags.retain(|tag| !tag.is_empty());
                    told(&call.url, &tags);
                }
            }
        }
    }
    shared.give(&alike, outcome);
}

async fn ask(line: &Line, call: &Call) -> Result<Answer, Error> {
    let method = if call.method.is_empty() { Method::GET } else { call.method.parse().unwrap_or(Method::GET) };
    let make = || -> Result<reqwest::Request, Error> {
        let mut ask = line.client().request(method.clone(), &call.url).headers(header_map(&call.headers)?);
        if !call.body.is_empty() {
            ask = ask.body(call.body.clone());
        }
        ask.build().map_err(said)
    };
    let slow = || Error::new(ErrorKind::Io, "the server did not answer in time");
    #[cfg(feature = "http3")]
    if call.reads() {
        // The way the tracks come, where that is over HTTP/3.
        let server = super::fetch::quic::server_of(&call.url);
        let works = |server: &str| {
            line.quic.held().get(server) == Some(&super::Quic::Works)
        };
        if server.as_deref().is_some_and(works) {
            let mut quick = make()?;
            *quick.version_mut() = reqwest::Version::HTTP_3;
            if let Ok(Ok(answer)) = timeout(super::fetch::quic::ANSWER_WITHIN, line.send(quick, call.follow)).await {
                if let Ok(answer) = read(answer).await {
                    return Ok(answer);
                }
            }
            // It may only be slow: the other way is asked, and the
            // tracks find out for themselves.
        }
    }
    loop {
        let moved = line.renewed.notified();
        let one = async {
            let answer = timeout(ANSWER_WITHIN, line.send(make()?, call.follow)).await;
            read(answer.map_err(|_| slow())?.map_err(said)?).await
        };
        tokio::select! {
            answer = one => return answer,
            // Not what changes something: that may have been done.
            () = moved, if call.reads() => {}
        }
    }
}

async fn read(mut answer: reqwest::Response) -> Result<Answer, Error> {
    let status = answer.status().as_u16();
    let text = |v: &reqwest::header::HeaderValue| String::from_utf8_lossy(v.as_bytes()).into_owned();
    let headers = answer.headers().iter().map(|(name, value)| (name.to_string(), text(value))).collect();
    let mut body = Vec::with_capacity(answer.content_length().unwrap_or(0).min(16 << 20) as usize);
    loop {
        let more = timeout(QUIET_WITHIN, answer.chunk()).await;
        match more.map_err(|_| Error::new(ErrorKind::Io, "the server went quiet"))?.map_err(said)? {
            Some(chunk) => body.extend_from_slice(&chunk),
            None => break,
        }
    }
    Ok(Answer { status, headers, body: Arc::new(body), remembered: false })
}

/// The remembered answer and when it was written down, unless it is too old or
/// something has been changed since.
async fn recall(shared: &Shared, key: &str, url: &str) -> Option<(Answer, u64)> {
    let (answer, at) = read_saved(shared, shared.saved.as_ref()?, key).await?;
    let holds = at.max(shared.confirmed_at(key));
    let old = holds <= changed_at(url) || now().saturating_sub(holds) > OLD.as_millis() as u64;
    (!old).then_some((answer, at))
}

async fn read_saved(shared: &Shared, saved: &Arc<Namespace>, key: &str) -> Option<(Answer, u64)> {
    let (saved, key) = (saved.clone(), key.to_string());
    let bytes = shared.line.handle.spawn_blocking(move || saved.get(&key)).await.ok()??;
    let end = bytes.iter().position(|b| *b == b'\n')?;
    let head: serde_json::Value = serde_json::from_slice(&bytes[..end]).ok()?;
    let at = head["at"].as_u64()?;
    let headers = head["headers"].as_array()?.iter();
    let headers = headers.filter_map(|h| Some((h[0].as_str()?.to_string(), h[1].as_str()?.to_string()))).collect();
    let body = Arc::new(bytes[end + 1..].to_vec());
    Some((Answer { status: head["status"].as_u64()? as u16, headers, body, remembered: true }, at))
}

async fn save(shared: &Shared, saved: &Arc<Namespace>, key: &str, answer: &Answer) {
    if answer.body.len() > MOST_REMEMBERED {
        return;
    }
    let saved = saved.clone();
    // Without what lets one in somewhere.
    let headers: Vec<_> = answer.headers.iter().filter(|(name, _)| !name.eq_ignore_ascii_case("set-cookie")).collect();
    let head = serde_json::json!({"at": now(), "status": answer.status, "headers": headers});
    let mut bytes = head.to_string().into_bytes();
    bytes.push(b'\n');
    bytes.extend_from_slice(&answer.body);
    let key = key.to_string();
    let _ = shared.line.handle.spawn_blocking(move || saved.put(&key, &bytes)).await;
}
