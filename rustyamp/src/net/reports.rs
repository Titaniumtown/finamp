//! Telling the server what is being listened to.
//!
//! The application says when a track begins and ends; the engine carries
//! the word, in order, and in between tells the server how far playback
//! has come, by itself. That can wait a little, so it goes along with
//! audio that is being fetched, when the radio is on anyway.
//!
//! What a track's beginning and end count for on the server is not lost:
//! without a connection they wait, on the disk as well, and are sent when
//! there is one again.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use super::{Net, Request};
use crate::store::Namespace;

const KEY: &str = "waiting";
/// A server that has been told nothing for longer than this while playback
/// is paused has forgotten it; it is not reminded for ever.
const PAUSED_FOR: Duration = Duration::from_secs(600);
const ANSWER_WITHIN: Duration = Duration::from_secs(30);
const MOST_WAITING: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A track begins or ends: it is kept until the server has it.
    Counts,
    /// How things are: only the newest is worth sending.
    State,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub kind: Kind,
    /// On the server: "/Sessions/Playing". The server's own address may
    /// change until the report is sent.
    pub path: String,
    pub body: Value,
    /// Whose it is: one that has waited is only sent for the same user.
    pub account: String,
}

/// Where playback is, in seconds, and whether it is paused.
pub type Place = Arc<dyn Fn() -> Option<(f64, bool)> + Send + Sync>;

/// What is repeated in between: a body to which the place is added.
struct Beat {
    report: Report,
    every: Duration,
    last: Instant,
    paused_since: Option<Instant>,
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Report>,
    beat: Option<Beat>,
    net: Option<Net>,
    base: String,
    account: String,
    running: bool,
    /// When to try again, and how often it has failed.
    again: Option<Instant>,
    failures: u32,
    /// What is on the disk is not what is waiting.
    unsaved: bool,
}

struct Shared {
    state: Mutex<State>,
    wake: Arc<Notify>,
    place: Place,
    kept: Option<Arc<Namespace>>,
    /// Held while writing, so that the newest list is what is there after.
    saving: Mutex<()>,
    #[allow(clippy::type_complexity)]
    on_refused: Box<dyn Fn(&Report, u16) + Send + Sync>,
}

pub struct Reports(Arc<Shared>);

/// What to do next.
enum Step {
    /// Over this, to the server at this address.
    Send(Net, String, Report, bool),
    /// What waits is not on the disk yet.
    Save,
    /// Until the first moment it had better not be sooner than; from
    /// there with the next audio, and at the second in any case.
    Wait(Option<(Duration, Duration)>),
}

impl Reports {
    /// `on_refused` is told of a report the server would not have.
    pub fn new(
        place: Place,
        kept: Option<Arc<Namespace>>,
        on_refused: impl Fn(&Report, u16) + Send + Sync + 'static,
    ) -> Self {
        let mut state = State::default();
        let stored = kept.as_ref().and_then(|kept| kept.get(KEY));
        let stored: Option<Value> = stored.and_then(|bytes| serde_json::from_slice(&bytes).ok());
        for report in stored.as_ref().and_then(Value::as_array).into_iter().flatten() {
            let text = |name: &str| report[name].as_str().map(str::to_string);
            if let (Some(path), Some(account)) = (text("path"), text("account")) {
                state.waiting.push_back(Report { kind: Kind::Counts, path, body: report["body"].clone(), account });
            }
        }
        Self(Arc::new(Shared {
            state: Mutex::new(state),
            wake: Arc::default(),
            place,
            kept,
            saving: Mutex::default(),
            on_refused: Box::new(on_refused),
        }))
    }

    /// The server reports go to from now, at `base`, and who the user is
    /// there.
    pub fn use_net(&self, net: &Net, base: &str, account: &str) {
        let start = {
            let mut state = self.0.lock();
            state.net = Some(net.clone());
            state.account = account.to_string();
            state.base = base.trim_end_matches('/').to_string();
            state.again = None;
            !std::mem::replace(&mut state.running, true)
        };
        if start {
            net.handle().spawn(run(Arc::downgrade(&self.0), self.0.wake.clone()));
        }
        self.0.wake.notify_one();
    }

    /// Sends `report` after those before it. With `every`, it is what is
    /// repeated from now on: `body` with the place and the pause filled in.
    pub fn send(&self, report: Report, beat: Option<(Report, Duration)>) {
        {
            let mut state = self.0.lock();
            if report.kind == Kind::State {
                state.waiting.retain(|r| r.kind != Kind::State);
            }
            state.unsaved |= report.kind == Kind::Counts;
            state.waiting.push_back(report);
            while state.waiting.len() > MOST_WAITING {
                state.waiting.pop_front();
            }
            state.beat = beat.map(|(report, every)| Beat { report, every, last: Instant::now(), paused_since: None });
        }
        self.0.wake.notify_one();
    }

    /// Playback was paused or goes on: what is repeated is timed anew.
    pub fn look_again(&self) {
        self.0.wake.notify_one();
    }

    /// There is a connection again.
    pub fn nudge(&self) {
        {
            let mut state = self.0.lock();
            (state.again, state.failures) = (None, 0);
        }
        self.0.wake.notify_one();
    }

    /// How many are waiting to be sent.
    pub fn waiting(&self) -> usize {
        self.0.lock().waiting.len()
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        self.0.lock().net = None;
        self.0.save();
        self.0.wake.notify_one();
    }
}

impl State {
    /// How things were will not do when it can be sent at last: how they
    /// are then goes out in its place.
    fn freshen(&mut self) {
        let Some(beat) = self.beat.as_mut() else { return };
        let before = self.waiting.len();
        self.waiting.retain(|r| r.kind != Kind::State);
        if self.waiting.len() < before {
            beat.last = Instant::now().checked_sub(beat.every).unwrap_or(beat.last);
        }
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Writes what counts to the disk, if that has changed, and waits for it.
    fn save(&self) {
        let _saving = self.saving.lock().unwrap_or_else(|p| p.into_inner());
        let list: Vec<Value> = {
            let mut state = self.lock();
            if !std::mem::take(&mut state.unsaved) {
                return;
            }
            let counts = state.waiting.iter().filter(|r| r.kind == Kind::Counts);
            counts.map(|r| json!({"path": r.path, "body": r.body, "account": r.account})).collect()
        };
        let Some(kept) = self.kept.as_ref() else { return };
        if list.is_empty() {
            kept.remove(KEY);
        } else {
            kept.put(KEY, Value::Array(list).to_string().as_bytes());
        }
    }

    fn next(&self) -> Step {
        let mut state = self.lock();
        let Some(net) = state.net.clone() else { return Step::Wait(None) };
        if !net.online() {
            state.freshen();
            return if state.unsaved { Step::Save } else { Step::Wait(None) };
        }
        let now = Instant::now();
        if let Some(wait) = state.again.map(|at| at.saturating_duration_since(now)).filter(|w| !w.is_zero()) {
            return if state.unsaved { Step::Save } else { Step::Wait(Some((wait, wait))) };
        }
        let base = state.base.clone();
        let account = state.account.clone();
        if let Some(report) = state.waiting.iter().find(|r| r.account == account) {
            return Step::Send(net, base, report.clone(), false);
        }
        if state.unsaved {
            return Step::Save;
        }
        let Some(beat) = state.beat.as_mut() else { return Step::Wait(None) };
        let Some((seconds, paused)) = (self.place)() else { return Step::Wait(None) };
        if paused {
            let since = *beat.paused_since.get_or_insert(now);
            if now.duration_since(since) > PAUSED_FOR {
                return Step::Wait(None);
            }
        } else {
            beat.paused_since = None;
        }
        let since = now.duration_since(beat.last);
        let (early, late) = (beat.every.mul_f64(0.8), beat.every.mul_f64(1.2));
        if since < early {
            return Step::Wait(Some((early - since, late - since)));
        }
        beat.last = now;
        let mut report = beat.report.clone();
        report.body["PositionTicks"] = json!((seconds * 1e7) as i64);
        report.body["IsPaused"] = json!(paused);
        Step::Send(net, base, report, true)
    }

    /// `status`: what the server answered, if it did.
    fn done(&self, report: &Report, beat: bool, status: Option<u16>) {
        let taken = status.is_some_and(|s| (200..300).contains(&s));
        let refused = status.filter(|s| (400..500).contains(s) && !matches!(s, 408 | 429));
        let mut state = self.lock();
        if taken || refused.is_some() {
            (state.again, state.failures) = (None, 0);
        } else {
            let wait = Duration::from_secs((5u64 << (2 * state.failures).min(6)).min(300));
            state.failures += 1;
            state.again = Some(Instant::now() + wait);
            state.freshen();
        }
        if !beat && (taken || refused.is_some()) {
            // It may have been overtaken by a newer one meanwhile.
            let same = |r: &Report| r.kind == report.kind && r.path == report.path && r.body == report.body;
            if let Some(at) = state.waiting.iter().position(same) {
                state.waiting.remove(at);
                state.unsaved |= report.kind == Kind::Counts;
            }
            if let Some(beat) = state.beat.as_mut() {
                beat.last = Instant::now();
            }
        }
        drop(state);
        if let Some(status) = refused {
            (self.on_refused)(&report, status);
        }
    }
}

async fn run(shared: Weak<Shared>, wake: Arc<Notify>) {
    loop {
        let Some(there) = shared.upgrade() else { return };
        let step = there.next();
        let line = there.lock().net.as_ref().map(|net| net.0.line.clone());
        match step {
            Step::Save => {
                let _ = tokio::task::spawn_blocking(move || there.save()).await;
            }
            Step::Send(net, base, report, beat) => {
                let status = post(&net, &format!("{base}{}", report.path), &report.body).await;
                there.done(&report, beat, status);
            }
            Step::Wait(None) => {
                drop(there);
                drop(line);
                wake.notified().await;
            }
            Step::Wait(Some((early, late))) => {
                drop(there);
                tokio::select! {
                    () = wake.notified() => {}
                    () = async {
                        sleep(early).await;
                        if let (Some(line), true) = (&line, late > early) {
                            let _ = timeout(late - early, line.stirred.notified()).await;
                        }
                    } => {}
                }
            }
        }
    }
}

/// Sends `body` to `url`, and gives the status that comes back, if any.
pub(crate) async fn post(net: &Net, url: &str, body: &Value) -> Option<u16> {
    let ask = net.ask(reqwest::Method::POST, &Request::get(url)).ok()?;
    let ask = ask.header(reqwest::header::CONTENT_TYPE, "application/json").body(body.to_string());
    let answer = timeout(ANSWER_WITHIN, net.0.line.send(ask.build().ok()?, true)).await.ok()?.ok()?;
    Some(answer.status().as_u16())
}
