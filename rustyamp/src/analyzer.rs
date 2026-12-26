//! Analysing tracks in the background.
//!
//! Sweet and Sweeter Fades need to know both tracks of a join. An
//! [`Analyzer`] works through the tracks it is given on one thread of the
//! lowest priority, keeps the results in the cache, and reports each as
//! it is done. Tracks about to be played go first; the rest of a queue or
//! a library can wait behind them, and can be held back altogether, on
//! battery for instance.

use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::error::{Error, ErrorKind};
use crate::cache::{keep, stored, TrackAnalysis};
use crate::decode::analyze_source;
use crate::player::Opener;
use crate::store::Namespace;

/// A track to analyse.
#[derive(Clone)]
pub struct AnalysisJob {
    /// The caller's name for the track; it comes back in events.
    pub id: u64,
    /// Opens the track, as for playing it.
    pub open: Opener,
    /// What the result is stored under. It should change when the audio
    /// does. Without one the result is not stored.
    pub key: Option<String>,
    /// For a track that is not all at hand: opens its two ends, which
    /// are analysed in place of the whole ([`crate::decode::analyze_ends`]).
    /// `open` is then not used. A result stored under `key` is used if
    /// there is one; this one is not stored, the analysis of the whole
    /// being the better one to keep.
    pub ends: Option<EndsOpener>,
}

/// Opens the two ends of a track at the rate given.
pub type EndsOpener = Arc<dyn Fn(u32) -> Result<crate::decode::Ends, Error> + Send + Sync>;

/// How soon a result is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Urgency {
    /// The track plays soon. Goes ahead of all background work, taking
    /// over from it if need be, and runs even while background work is
    /// held.
    Soon,
    /// Whenever there is time.
    Background,
}

#[derive(Clone, Debug)]
pub enum AnalyzerEvent {
    Done {
        id: u64,
        analysis: Arc<TrackAnalysis>,
        /// The result was in the cache: nothing was decoded.
        from_cache: bool,
    },
    /// Nothing was learnt about the track. With `error.kind` of
    /// [`ErrorKind::Io`] it is worth asking again later.
    Failed {
        id: u64,
        error: Error,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnalyzerStats {
    /// Tracks waiting, the one being worked on included.
    pub waiting: usize,
    pub analysed: u64,
    pub from_cache: u64,
    pub failed: u64,
    /// Background analyses set aside part-way for a track wanted sooner.
    pub set_aside: u64,
}

#[derive(Default)]
struct State {
    soon: VecDeque<AnalysisJob>,
    background: VecDeque<AnalysisJob>,
    /// The track being worked on, and how soon it is wanted.
    running: Option<(u64, Urgency)>,
    /// The track being worked on is no longer wanted.
    dropped: bool,
    held: bool,
    stop: bool,
    stats: AnalyzerStats,
}

impl State {
    fn runnable(&self) -> bool {
        !self.soon.is_empty() || (!self.held && !self.background.is_empty())
    }

    /// Whether the work in hand should carry on, wait, or be given up.
    fn verdict(&self, urgency: Urgency) -> Verdict {
        if self.stop || self.dropped {
            Verdict::GiveUp
        } else if urgency == Urgency::Background && !self.soon.is_empty() {
            Verdict::SetAside
        } else if urgency == Urgency::Background && self.held {
            Verdict::Wait
        } else {
            Verdict::Go
        }
    }
}

#[derive(PartialEq)]
enum Verdict {
    Go,
    Wait,
    SetAside,
    GiveUp,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let r = f(&mut state);
        drop(state);
        self.changed.notify_all();
        r
    }
}

/// A queue of tracks to analyse and the thread that works through it.
pub struct Analyzer {
    shared: Arc<Shared>,
    events: Receiver<AnalyzerEvent>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Analyzer {
    /// `rate` is the sample rate tracks are opened at, the player's.
    /// Results are kept in `cache` if there is one.
    pub fn new(rate: u32, cache: Option<Arc<Namespace>>) -> Self {
        let shared = Arc::new(Shared { state: Mutex::new(State::default()), changed: Condvar::new() });
        let (tx, events) = channel();
        let worker = {
            let shared = shared.clone();
            thread::Builder::new()
                .name("rustyamp-analysis".into())
                .spawn(move || {
                    crate::threads::work_in_background();
                    work(&shared, rate, cache.as_deref(), &tx);
                })
                .ok()
        };
        Self { shared, events, worker }
    }

    /// Adds a track, or changes how soon a waiting one is wanted. A track
    /// already being worked on is left alone.
    pub fn submit(&self, job: AnalysisJob, urgency: Urgency) {
        self.shared.with(|s| {
            if s.running.is_some_and(|(id, _)| id == job.id) && !s.dropped {
                return;
            }
            s.soon.retain(|j| j.id != job.id);
            s.background.retain(|j| j.id != job.id);
            match urgency {
                Urgency::Soon => s.soon.push_back(job),
                Urgency::Background => s.background.push_back(job),
            }
        });
    }

    /// Forgets a track: one waiting is taken out, one being worked on is
    /// abandoned. Nothing is reported for it.
    pub fn cancel(&self, id: u64) {
        self.shared.with(|s| {
            s.soon.retain(|j| j.id != id);
            s.background.retain(|j| j.id != id);
            if s.running.is_some_and(|(running, _)| running == id) {
                s.dropped = true;
            }
        });
    }

    /// Forgets every track.
    pub fn clear(&self) {
        self.shared.with(|s| {
            s.soon.clear();
            s.background.clear();
            s.dropped = s.running.is_some();
        });
    }

    /// Holds background work back, or lets it go on. One in hand stops
    /// within a fraction of a second and carries on from where it was.
    /// Tracks wanted soon are analysed all the same.
    pub fn hold_background(&self, held: bool) {
        self.shared.with(|s| s.held = held);
    }

    /// Takes the events away to be read elsewhere, on another thread for
    /// instance; [`Analyzer::events`] gives none after this.
    pub fn take_events(&mut self) -> Receiver<AnalyzerEvent> {
        std::mem::replace(&mut self.events, channel().1)
    }

    pub fn events(&self) -> &Receiver<AnalyzerEvent> {
        &self.events
    }

    pub fn stats(&self) -> AnalyzerStats {
        self.shared.with(|s| {
            let mut stats = s.stats;
            stats.waiting = s.soon.len() + s.background.len() + usize::from(s.running.is_some() && !s.dropped);
            stats
        })
    }
}

impl Drop for Analyzer {
    fn drop(&mut self) {
        self.shared.with(|s| s.stop = true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn work(shared: &Shared, rate: u32, cache: Option<&Namespace>, events: &Sender<AnalyzerEvent>) {
    loop {
        // The next track: one wanted soon, else background work.
        let (job, urgency) = {
            let mut state = shared.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if state.stop {
                    return;
                }
                if state.runnable() {
                    break;
                }
                state = shared.changed.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            let next = match state.soon.pop_front() {
                Some(job) => (job, Urgency::Soon),
                None => (state.background.pop_front().expect("runnable"), Urgency::Background),
            };
            state.running = Some((next.0.id, next.1));
            state.dropped = false;
            next
        };

        let outcome = analyse(shared, rate, cache, &job, urgency);
        let event = shared.with(|s| {
            s.running = None;
            let dropped = std::mem::take(&mut s.dropped);
            match outcome {
                Outcome::Stopped if dropped || s.stop => None,
                Outcome::Stopped => {
                    // Set aside for a track wanted sooner: first in line
                    // again afterwards. If it was asked for again
                    // meanwhile, that request stands.
                    let again = s.soon.iter().chain(&s.background).any(|j| j.id == job.id);
                    if !again {
                        s.background.push_front(job.clone());
                    }
                    s.stats.set_aside += 1;
                    None
                }
                _ if dropped => None,
                Outcome::Done(analysis, from_cache) => {
                    s.stats.analysed += 1;
                    s.stats.from_cache += u64::from(from_cache);
                    Some(AnalyzerEvent::Done { id: job.id, analysis: Arc::new(analysis), from_cache })
                }
                Outcome::Failed(error) => {
                    s.stats.failed += 1;
                    Some(AnalyzerEvent::Failed { id: job.id, error })
                }
            }
        });
        if let Some(event) = event {
            if events.send(event).is_err() {
                return;
            }
        }
    }
}

enum Outcome {
    Done(TrackAnalysis, bool),
    Failed(Error),
    Stopped,
}

fn analyse(shared: &Shared, rate: u32, cache: Option<&Namespace>, job: &AnalysisJob, urgency: Urgency) -> Outcome {
    let place = cache.zip(job.key.as_deref());
    if let Some(found) = place.and_then(|(cache, key)| stored(cache, key, rate)) {
        return Outcome::Done(found, true);
    }
    if let Some(open) = job.ends.as_ref() {
        let mut ends = match open(rate) {
            Ok(ends) => ends,
            Err(error) => return Outcome::Failed(error),
        };
        let mut keep_going = || {
            let mut state = shared.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                match state.verdict(urgency) {
                    Verdict::Go => return true,
                    Verdict::Wait => state = shared.changed.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner()),
                    Verdict::SetAside | Verdict::GiveUp => return false,
                }
            }
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::decode::analyze_ends(&mut ends, rate, &mut keep_going)
        }));
        let cut = [ends.head.trouble().cut_short, ends.tail.trouble().cut_short].into_iter().flatten().next();
        return match (result, cut) {
            (Ok(Some(_)), Some(cut)) => Outcome::Failed(cut),
            (Ok(Some((profile, edges))), None) => Outcome::Done(TrackAnalysis { profile, edges }, false),
            (Ok(None), _) => Outcome::Stopped,
            (Err(_), _) => Outcome::Failed(Error::new(ErrorKind::Damaged, "the analysis failed on this file")),
        };
    }
    let mut source = match (job.open)(rate) {
        Ok(source) => source,
        Err(error) => return Outcome::Failed(error),
    };
    // Asked before every block: wait while held, stop when told to.
    let mut keep_going = || {
        let mut state = shared.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            match state.verdict(urgency) {
                Verdict::Go => return true,
                Verdict::Wait => state = shared.changed.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner()),
                Verdict::SetAside | Verdict::GiveUp => return false,
            }
        }
    };
    // A source that breaks must not take the thread with it.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        analyze_source(source.as_mut(), rate, &mut keep_going)
    }));
    match result {
        // Data that stopped coming is not the track's end: what was
        // measured is of part of it, and is neither used nor kept.
        Ok(Some(_)) if source.trouble().cut_short.as_ref().is_some_and(|e| e.kind == ErrorKind::Io) => {
            Outcome::Failed(source.trouble().cut_short.unwrap_or_else(|| "the data stopped coming".into()))
        }
        Ok(Some((profile, edges))) => {
            let fresh = TrackAnalysis { profile, edges };
            Outcome::Done(place.map_or_else(|| fresh.clone(), |(cache, key)| keep(cache, key, fresh.clone())), false)
        }
        Ok(None) => Outcome::Stopped,
        Err(_) => Outcome::Failed(Error::new(ErrorKind::Damaged, "the analysis failed on this file")),
    }
}
