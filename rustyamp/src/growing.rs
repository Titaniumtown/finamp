//! A track that is played while it is still being fetched.
//!
//! [`grow`] starts an entry in the cache and gives back its two ends. The
//! [`Filler`] is for whatever fetches the bytes (the engine does not do
//! the fetching): it writes them as they arrive, in any order. The
//! [`GrowingBytes`] is a [`ByteSource`] for the decoder: a read of bytes
//! that are there returns at once, and a read of bytes that are not waits
//! for them. When everything has arrived the entry is sealed into the
//! cache, and the next time the track is wanted it is simply there.
//!
//! A reader that waits says where. A fetcher that asks [`Filler::next_gap`]
//! what to fetch next is sent there when it is far from where the fetcher
//! is, which is how a seek into a part not yet fetched, or a decoder's
//! look at the end of the file, turns into a request for that range.
//!
//! A reader does not wait for ever. When nothing at all has arrived for
//! the length of its patience, or the fetcher fails or goes away, the read
//! fails; the decoder plays what it has, and the player reports the track
//! as cut short by a read that failed.

use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::decode::ByteSource;
use crate::error::{Error, ErrorKind};
use crate::store::{read_at, write_at, Namespace, Partial, Unsealed};

/// A download broken off with less than this is not worth keeping.
const WORTH_KEEPING: u64 = 512 * 1024;

/// How long a reader waits with nothing arriving before it gives up.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// A waiting reader this close ahead of the fetcher is left to wait for
/// the fetcher to get there; one further off, or behind, is fetched for
/// at once. Jumping costs a new request, so it has to save more than
/// that: a fetcher that knows its speed should say what is near with
/// [`Filler::next_gap_within`]. This is for one that does not, and is
/// about a quarter of a second of lossless audio.
pub const NEAR: u64 = 32 * 1024;

struct State {
    /// The byte ranges that are there: in order, apart, none empty.
    have: Vec<Range<u64>>,
    len: Option<u64>,
    /// Nothing more will come.
    done: bool,
    failed: Option<Error>,
    sealed: bool,
    /// Where each waiting reader waits.
    waiting: Vec<(u64, u64)>,
    /// Counts every arrival, for a waiting reader to tell that the
    /// fetcher is alive.
    arrivals: u64,
    readers: usize,
    /// Readers are not to wait: a read of bytes that are not there fails.
    cut: bool,
    /// Where the last read ended.
    read_end: u64,
    /// The fetcher is to be woken when a reader has come this far.
    wake_at: Option<u64>,
    /// What the server said of the file, for taking the download up
    /// again another time.
    validator: Option<String>,
    /// What is there was taken up from another time, and the server has
    /// not yet said that the file is still the same: nothing is read
    /// until it has.
    unproven: bool,
}

impl State {
    /// How many bytes from `offset` on are there.
    fn ready(&self, offset: u64) -> u64 {
        if self.unproven {
            return 0;
        }
        self.have.iter().find(|r| r.start <= offset && offset < r.end).map_or(0, |r| r.end - offset)
    }

    /// The first stretch that is not there, at or after `from`.
    fn gap(&self, from: u64) -> Option<Range<u64>> {
        let mut start = from;
        for r in &self.have {
            if r.end <= start {
                continue;
            }
            if r.start > start {
                return Some(start..r.start);
            }
            start = r.end;
        }
        let end = self.len.unwrap_or(u64::MAX);
        (start < end).then_some(start..end)
    }

    fn add(&mut self, new: Range<u64>) {
        if new.is_empty() {
            return;
        }
        let mut merged = new;
        self.have.retain(|r| {
            let touches = r.start <= merged.end && merged.start <= r.end;
            if touches {
                merged = merged.start.min(r.start)..merged.end.max(r.end);
            }
            !touches
        });
        let at = self.have.partition_point(|r| r.start < merged.start);
        self.have.insert(at, merged);
    }

    fn complete(&self) -> bool {
        match (self.len, self.have.as_slice()) {
            (Some(0), []) => true,
            (Some(len), [all]) => all.start == 0 && all.end >= len,
            _ => false,
        }
    }
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    entry: Unsealed,
    cache: Arc<Namespace>,
    key: String,
    /// Whether the track goes into the cache once whole.
    keep: bool,
    /// Called when a reader starts to wait.
    on_wait: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    /// Goes after everything else has, what `drop` does included.
    here: Arc<()>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn fail(&self, error: Error) {
        let mut state = self.state();
        if !state.done {
            state.done = true;
            state.failed = Some(error);
        }
        drop(state);
        self.changed.notify_all();
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let state = self.state();
        if state.sealed {
            return;
        }
        // Broken off: what there is of it is kept, if it can be told
        // another time whether the file is still the same.
        let got: u64 = state.have.iter().map(|r| r.end - r.start).sum();
        let partial = match (self.keep && !state.unproven && got >= WORTH_KEEPING, state.len, state.validator.clone()) {
            (true, Some(len), Some(validator)) => Some(Partial { len, have: state.have.clone(), validator }),
            _ => None,
        };
        drop(state);
        match partial {
            Some(partial) => {
                self.cache.set_aside(&self.key, &self.entry, &partial);
            }
            None => {
                let _ = std::fs::remove_file(&self.entry.path);
            }
        }
    }
}

/// Starts a track that will arrive a piece at a time, to be kept in
/// `cache` under `key` once it is whole. `len`: how long it will be, if
/// that is known; it can be told later.
pub fn grow(cache: &Arc<Namespace>, key: &str, len: Option<u64>) -> Result<(Filler, GrowingBytes), Error> {
    grow_with(cache, key, len, true)
}

/// [`grow`], for a track that is only wanted while it plays when `keep`
/// is false: it is read from the cache's directory as it arrives, and
/// removed when the last of its ends goes.
pub fn grow_with(
    cache: &Arc<Namespace>,
    key: &str,
    len: Option<u64>,
    keep: bool,
) -> Result<(Filler, GrowingBytes), Error> {
    start(cache, key, len, keep, None)
}

/// [`grow`], taking up a download of `key` that was broken off another
/// time if there is one. For a fetcher that says what the server calls
/// the file ([`Filler::set_validator`]): one that was taken up
/// ([`Filler::unproven`]) is not read from until the fetcher has said
/// whether the file is still the same, with [`Filler::prove`] or
/// [`Filler::forget`].
pub fn grow_resumable(cache: &Arc<Namespace>, key: &str) -> Result<(Filler, GrowingBytes), Error> {
    start(cache, key, None, true, cache.resume(key))
}

fn start(
    cache: &Arc<Namespace>,
    key: &str,
    len: Option<u64>,
    keep: bool,
    resumed: Option<(Unsealed, Partial)>,
) -> Result<(Filler, GrowingBytes), Error> {
    let (entry, partial) = match resumed {
        Some((entry, partial)) => (entry, Some(partial)),
        None => (cache.begin(key)?, None),
    };
    let unproven = partial.is_some();
    let (have, len, validator) = match partial {
        Some(partial) => (partial.have, Some(partial.len), Some(partial.validator)),
        None => (Vec::new(), len, None),
    };
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            have,
            validator,
            unproven,
            len,
            done: false,
            failed: None,
            sealed: false,
            waiting: Vec::new(),
            arrivals: 0,
            readers: 1,
            cut: false,
            read_end: 0,
            wake_at: None,
        }),
        changed: Condvar::new(),
        entry,
        cache: cache.clone(),
        key: key.to_string(),
        keep,
        on_wait: Mutex::new(None),
        here: Arc::default(),
    });
    Ok((Filler { shared: shared.clone(), over: AtomicBool::new(false) }, GrowingBytes::new(shared, PATIENCE)))
}

/// The writing end: for whatever fetches the track. It can be shared
/// between threads, for a fetcher that has several requests going at
/// once (the start of the track and its end, say).
pub struct Filler {
    shared: Arc<Shared>,
    over: AtomicBool,
}

impl Filler {
    /// Is gone when the track is, and what there was of it put away.
    pub(crate) fn here(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.shared.here)
    }

    /// Says how long the whole track is.
    pub fn set_len(&self, len: u64) {
        self.shared.state().len = Some(len);
        self.shared.changed.notify_all();
    }

    /// What the server said of the file when part of it was fetched
    /// another time.
    pub fn validator(&self) -> Option<String> {
        self.shared.state().validator.clone()
    }

    /// Notes what the server says of the file (its `ETag`, say), so that
    /// a download broken off can be taken up again while it still says so.
    pub fn set_validator(&self, validator: &str) {
        self.shared.state().validator = Some(validator.to_string());
    }

    /// Whether what is there is from another time and not yet known to
    /// be of the same file.
    pub fn unproven(&self) -> bool {
        self.shared.state().unproven
    }

    /// The file is still the one part of which was fetched another time.
    pub fn prove(&self) {
        self.shared.state().unproven = false;
        self.shared.changed.notify_all();
    }

    /// The file is another one now: what was fetched of it is dropped.
    pub fn forget(&self) {
        let mut state = self.shared.state();
        state.have.clear();
        state.len = None;
        state.validator = None;
        state.unproven = false;
        drop(state);
        self.shared.changed.notify_all();
    }

    /// Puts bytes that have arrived at their place. Any order will do,
    /// and bytes that are already there may be written again.
    pub fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        let end = offset + data.len() as u64;
        if self.shared.state().len.is_some_and(|len| end > len) {
            return Err(Error::new(ErrorKind::Other, "more bytes than the track was said to have"));
        }
        if let Err(e) = write_at(&self.shared.entry.file, self.shared.entry.data_start + offset, data) {
            // Most likely the disk is full. What is there stays readable,
            // and the readers are told why no more will come.
            let error = Error::from(e).about("keeping the download");
            self.shared.fail(error.clone());
            self.over.store(true, Ordering::Release);
            return Err(error);
        }
        let mut state = self.shared.state();
        state.add(offset..end);
        state.arrivals += 1;
        drop(state);
        self.shared.changed.notify_all();
        Ok(())
    }

    /// What to fetch next, for a fetcher whose last bytes ended at `at`:
    /// where a reader is waiting, if that is behind `at` or far ahead of
    /// it; otherwise the first stretch missing from `at` on, and failing
    /// that the first missing anywhere. `None` when it is all there. The
    /// end is where the missing stretch ends, which without a known
    /// length may be `u64::MAX`.
    pub fn next_gap(&self, at: u64) -> Option<Range<u64>> {
        self.next_gap_within(at, NEAR)
    }

    /// [`Filler::next_gap`] for a fetcher that knows what a new request
    /// costs it: a reader waiting up to `near` bytes ahead of `at` is
    /// left for the fetcher to reach. About as many bytes as arrive in
    /// the time a new request takes to start is right.
    pub fn next_gap_within(&self, at: u64, near: u64) -> Option<Range<u64>> {
        let state = self.shared.state();
        let urgent = state
            .waiting
            .iter()
            .map(|&(_, offset)| offset)
            .filter(|&offset| offset < at || state.gap(at).is_none_or(|g| offset > g.start + near))
            .min();
        if let Some(gap) = urgent.and_then(|offset| state.gap(offset)) {
            return Some(gap);
        }
        state.gap(at).or_else(|| state.gap(0))
    }

    /// Has `call` called whenever a reader starts to wait for bytes, for
    /// a fetcher that sleeps to be woken by.
    pub fn on_wait(&self, call: impl Fn() + Send + Sync + 'static) {
        *self.shared.on_wait.lock().unwrap_or_else(|p| p.into_inner()) = Some(Box::new(call));
    }

    /// While `cut` is set, a read of bytes that are not there fails at
    /// once, and so does one that is waiting: for when the rest of the
    /// track is to come from somewhere else.
    pub fn cut(&self, cut: bool) {
        self.shared.state().cut = cut;
        self.shared.changed.notify_all();
    }

    /// Where the last read by any reader ended.
    pub fn read_end(&self) -> u64 {
        self.shared.state().read_end
    }

    /// Has what [`Filler::on_wait`] was given called as well when a reader
    /// has read up to `offset`. True if one has already.
    pub fn wake_at(&self, offset: u64) -> bool {
        let mut state = self.shared.state();
        let there = state.read_end >= offset;
        state.wake_at = (!there).then_some(offset);
        there
    }

    /// How many bytes from `offset` on are there.
    pub fn ready(&self, offset: u64) -> u64 {
        self.shared.state().ready(offset)
    }

    /// The track's length, once known.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> Option<u64> {
        self.shared.state().len
    }

    /// Whether every byte is there.
    pub fn is_whole(&self) -> bool {
        self.shared.state().complete()
    }

    /// Why no more will come, if the fetch failed.
    pub fn failure(&self) -> Option<Error> {
        self.shared.state().failed.clone()
    }

    /// Whether a reader is waiting for bytes.
    pub fn awaited(&self) -> bool {
        !self.shared.state().waiting.is_empty()
    }

    /// How many bytes are there in all.
    pub fn have_bytes(&self) -> u64 {
        self.shared.state().have.iter().map(|r| r.end - r.start).sum()
    }

    /// The byte ranges that are there, in order.
    pub fn have(&self) -> Vec<Range<u64>> {
        self.shared.state().have.clone()
    }

    /// How many readers there still are. With none left, fetching the
    /// rest only serves to fill the cache.
    pub fn readers(&self) -> usize {
        self.shared.state().readers
    }

    /// Says that everything has arrived, and puts the track in the cache.
    /// Without a length given, the track is as long as what has arrived.
    /// Returns whether it is in the cache now; if parts are missing it is
    /// not, and the readers are told the download ended early.
    pub fn finish(&self) -> bool {
        self.over.store(true, Ordering::Release);
        let mut state = self.shared.state();
        if state.done {
            return state.sealed;
        }
        if state.len.is_none() {
            if let [all] = state.have.as_slice() {
                if all.start == 0 {
                    state.len = Some(all.end);
                }
            } else if state.have.is_empty() {
                state.len = Some(0);
            }
        }
        if !state.complete() {
            drop(state);
            self.shared.fail(Error::new(ErrorKind::Io, "the download ended before the end of the track"));
            return false;
        }
        let len = state.len.unwrap_or(0);
        if !self.shared.keep {
            state.done = true;
            drop(state);
            self.shared.changed.notify_all();
            return false;
        }
        // The readers need not wait for the disk.
        state.done = true;
        drop(state);
        self.shared.changed.notify_all();
        // Readers keep their hold on the file, whatever its name.
        let sealed = self.shared.cache.seal(&self.shared.key, &self.shared.entry, len);
        // Also if it could not be kept: what the readers have open stays
        // readable, and there is nothing left to put away.
        self.shared.state().sealed = true;
        sealed
    }

    /// Says that the rest will not come, and why.
    pub fn fail(&self, error: Error) {
        self.over.store(true, Ordering::Release);
        self.shared.fail(error);
    }
}

impl Drop for Filler {
    fn drop(&mut self) {
        if !self.over.load(Ordering::Acquire) {
            self.shared.fail(Error::new(ErrorKind::Io, "the download was given up"));
        }
    }
}

/// The reading end: the track's bytes, for the decoder.
pub struct GrowingBytes {
    shared: Arc<Shared>,
    patience: Duration,
    id: u64,
}

static READER: AtomicU64 = AtomicU64::new(0);

impl GrowingBytes {
    fn new(shared: Arc<Shared>, patience: Duration) -> Self {
        Self { shared, patience, id: READER.fetch_add(1, Ordering::Relaxed) }
    }

    /// Another reader of the same track, for another decoder.
    pub fn reader(&self) -> Self {
        self.shared.state().readers += 1;
        Self::new(self.shared.clone(), self.patience)
    }

    /// The same reader, giving up after `patience` with nothing arriving.
    pub fn with_patience(mut self, patience: Duration) -> Self {
        self.patience = patience;
        self
    }

    /// Whether the whole track is there.
    pub fn is_whole(&self) -> bool {
        self.shared.state().complete()
    }

    /// Waits up to `timeout` for there to be something to read at
    /// `offset`: bytes, the end, or a failure. Returns whether there is.
    pub fn wait(&self, offset: u64, timeout: Duration) -> bool {
        let mut state = self.shared.state();
        let settled = |state: &State| {
            state.ready(offset) > 0 || state.done || state.cut || state.len.is_some_and(|len| offset >= len)
        };
        if settled(&state) {
            return true;
        }
        if !state.waiting.iter().any(|w| w.0 == self.id) {
            state.waiting.push((self.id, offset));
            if let Some(call) = self.shared.on_wait.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                call();
            }
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Still waiting: the fetcher is to keep coming here.
                return false;
            }
            state = self.shared.changed.wait_timeout(state, left).unwrap_or_else(|p| p.into_inner()).0;
            if settled(&state) {
                state.waiting.retain(|w| w.0 != self.id);
                return true;
            }
        }
    }

    /// Says that this reader no longer waits anywhere.
    pub fn leave(&self) {
        self.shared.state().waiting.retain(|w| w.0 != self.id);
    }
}

impl Drop for GrowingBytes {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        state.readers -= 1;
        state.waiting.retain(|w| w.0 != self.id);
    }
}

impl ByteSource for GrowingBytes {
    fn len(&self) -> Option<u64> {
        self.shared.state().len
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self.shared.state();
        let mut seen = state.arrivals;
        let mut quiet_since = Instant::now();
        let ready = loop {
            let ready = state.ready(offset);
            if ready > 0 {
                break ready;
            }
            if state.len.is_some_and(|len| offset >= len) {
                break 0;
            }
            if state.done {
                state.waiting.retain(|w| w.0 != self.id);
                return match state.failed.clone() {
                    Some(error) => Err(io::Error::other(error)),
                    // Whole, and this is past its end.
                    None => Ok(0),
                };
            }
            if state.cut {
                state.waiting.retain(|w| w.0 != self.id);
                let error = Error::new(ErrorKind::Io, "the rest is to come from elsewhere");
                return Err(io::Error::new(io::ErrorKind::WouldBlock, error));
            }
            if state.arrivals != seen {
                seen = state.arrivals;
                quiet_since = Instant::now();
            }
            let waited = quiet_since.elapsed();
            if waited >= self.patience {
                state.waiting.retain(|w| w.0 != self.id);
                let error = Error::new(ErrorKind::Io, format!("no data for {:.0} s", waited.as_secs_f32()));
                return Err(io::Error::new(io::ErrorKind::TimedOut, error));
            }
            if !state.waiting.iter().any(|w| w.0 == self.id) {
                state.waiting.push((self.id, offset));
                if let Some(call) = self.shared.on_wait.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                    call();
                }
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, self.patience - waited)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        };
        state.waiting.retain(|w| w.0 != self.id);
        let want = ready.min(buf.len() as u64) as usize;
        state.read_end = offset + want as u64;
        let there = state.wake_at.take_if(|at| *at <= offset + want as u64).is_some();
        drop(state);
        if there {
            if let Some(call) = self.shared.on_wait.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                call();
            }
        }
        if want == 0 {
            return Ok(0);
        }
        read_at(&self.shared.entry.file, self.shared.entry.data_start + offset, &mut buf[..want])
    }

    fn ready(&self, offset: u64) -> u64 {
        self.shared.state().ready(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn temp(name: &str) -> (Store, Arc<Namespace>) {
        let dir = std::env::temp_dir().join(format!("rustyamp-growing-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::new(dir);
        let cache = Arc::new(store.namespace("audio", 1, None));
        (store, cache)
    }

    fn bytes(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn ranges_join_up_and_gaps_are_found() {
        let mut state = State {
            have: Vec::new(),
            len: Some(100),
            done: false,
            failed: None,
            sealed: false,
            waiting: Vec::new(),
            arrivals: 0,
            readers: 0,
            cut: false,
            read_end: 0,
            wake_at: None,
            validator: None,
            unproven: false,
        };
        assert_eq!(state.gap(0), Some(0..100));
        state.add(10..20);
        state.add(40..50);
        state.add(20..30);
        assert_eq!(state.have, vec![10..30, 40..50]);
        assert_eq!(state.ready(10), 20);
        assert_eq!(state.ready(29), 1);
        assert_eq!(state.ready(30), 0);
        assert_eq!(state.gap(0), Some(0..10));
        assert_eq!(state.gap(10), Some(30..40));
        assert_eq!(state.gap(45), Some(50..100));
        state.add(25..45);
        assert_eq!(state.have, vec![10..50]);
        state.add(0..10);
        state.add(50..100);
        assert_eq!(state.have, vec![0..100]);
        assert_eq!(state.gap(0), None);
        assert!(state.complete());
        // Without a length, there is always more to come.
        state.len = None;
        assert_eq!(state.gap(0), Some(100..u64::MAX));
        assert!(!state.complete());
    }

    #[test]
    fn a_read_waits_for_its_bytes_and_a_finished_track_is_in_the_cache() {
        let (store, cache) = temp("basic");
        let data = bytes(100_000);
        let (filler, mut reader) = grow(&cache, "track", Some(data.len() as u64)).expect("starts");
        assert_eq!(reader.len(), Some(100_000));
        assert_eq!(reader.ready(0), 0);
        let feed = data.clone();
        let fetcher = std::thread::spawn(move || {
            for chunk in 0..10 {
                std::thread::sleep(Duration::from_millis(15));
                filler.write(chunk * 10_000, &feed[chunk as usize * 10_000..][..10_000]).expect("written");
            }
            filler.finish()
        });
        // Read it all as a decoder would, in pieces that fit nothing.
        let mut got = Vec::new();
        let mut buf = [0u8; 7_001];
        let started = Instant::now();
        loop {
            let n = reader.read_at(got.len() as u64, &mut buf).expect("reads");
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert!(started.elapsed() >= Duration::from_millis(120), "it waited for the bytes");
        assert_eq!(got, data);
        assert!(fetcher.join().expect("fetched"), "kept");
        assert!(reader.is_whole());
        // It is in the cache now: whole, and readable in the plain way.
        assert_eq!(cache.verify("track"), Some(true));
        assert_eq!(cache.get("track"), Some(data.clone()));
        let entry = cache.open("track").expect("there");
        assert_eq!(entry.len(), 100_000);
        let mut part = [0u8; 100];
        assert_eq!(entry.read_at(99_950, &mut part).expect("reads"), 50);
        assert_eq!(part[..50], data[99_950..]);
        // And the reader that was there before still reads.
        assert_eq!(reader.read_at(500, &mut buf[..10]).expect("reads"), 10);
        assert_eq!(buf[..10], data[500..510]);
        assert_eq!(cache.usage().entries, 1);
        let _ = std::fs::remove_dir_all(store.root());
    }

    #[test]
    fn a_reader_waiting_far_off_is_fetched_for_first() {
        let (store, cache) = temp("jump");
        let len = 4_000_000u64;
        let (filler, reader) = grow(&cache, "track", Some(len)).expect("starts");
        assert_eq!(filler.next_gap(0), Some(0..len));
        filler.write(0, &[1u8; 50_000]).expect("written");
        assert_eq!(filler.next_gap(50_000), Some(50_000..len));
        let wait_at = |offset: u64| {
            let mut another = reader.reader();
            let waiting = std::thread::spawn(move || {
                let mut buf = [0u8; 16];
                another.read_at(offset, &mut buf).map(|n| (n, buf[0]))
            });
            // Until it is seen to wait.
            let deadline = Instant::now() + Duration::from_secs(5);
            while reader.shared.state().waiting.is_empty() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            waiting
        };
        // A look at the end of the file, as a decoder takes when opening.
        let tail = wait_at(len - 1_000);
        assert_eq!(filler.next_gap(50_000), Some(len - 1_000..len));
        filler.write(len - 1_000, &[2u8; 1_000]).expect("written");
        assert_eq!(tail.join().expect("read").expect("ok"), (16, 2));
        // Then on from where the fetcher was.
        assert_eq!(filler.next_gap(len), Some(50_000..len - 1_000));
        // A reader a little ahead is left for the fetcher to reach; how
        // little is for the fetcher to say.
        let near = wait_at(50_000 + 100_000);
        assert_eq!(filler.next_gap(50_000), Some(150_000..len - 1_000));
        assert_eq!(filler.next_gap_within(50_000, 200_000), Some(50_000..len - 1_000));
        assert_eq!(filler.next_gap_within(50_000, 99_999), Some(150_000..len - 1_000));
        filler.write(50_000, &[3u8; 150_000]).expect("written");
        assert_eq!(near.join().expect("read").expect("ok"), (16, 3));
        // One behind the fetcher is gone back for: here the fetcher has
        // skipped ahead to 3,000,000 and a reader wants 1,000,000.
        filler.write(3_000_000, &[4u8; 10_000]).expect("written");
        let behind = wait_at(1_000_000);
        assert_eq!(filler.next_gap(3_010_000), Some(1_000_000..3_000_000));
        filler.write(1_000_000, &[5u8; 16]).expect("written");
        assert_eq!(behind.join().expect("read").expect("ok"), (16, 5));
        assert_eq!(filler.have(), vec![0..200_000, 1_000_000..1_000_016, 3_000_000..3_010_000, len - 1_000..len]);
        // Ending with parts missing: not kept, and gone from the folder.
        assert_eq!(filler.readers(), 1);
        assert!(!filler.finish());
        // The partial file goes when the last hold on it does.
        drop(filler);
        drop(reader);
        assert_eq!(cache.usage().entries, 0);
        assert!(!cache.contains("track"));
        let left: usize = std::fs::read_dir(cache.dir()).expect("folder").flatten().map(|d| std::fs::read_dir(d.path()).map_or(0, |f| f.count())).sum();
        assert_eq!(left, 0, "no partial file left behind");
        let _ = std::fs::remove_dir_all(store.root());
    }

    #[test]
    fn a_fetcher_that_fails_stalls_or_goes_away_ends_the_wait() {
        let (store, cache) = temp("fail");
        // It fails: what is there can be read, the rest says why not.
        let (filler, mut reader) = grow(&cache, "a", Some(1_000)).expect("starts");
        filler.write(0, &[9u8; 400]).expect("written");
        let mut waiting = reader.reader();
        let blocked = std::thread::spawn(move || waiting.read_at(400, &mut [0u8; 10]));
        std::thread::sleep(Duration::from_millis(30));
        filler.fail(Error::new(ErrorKind::Io, "the server went away"));
        let error = blocked.join().expect("joined").expect_err("fails");
        let ours = Error::from(error);
        assert_eq!((ours.kind, ours.message.as_str()), (ErrorKind::Io, "the server went away"));
        let mut buf = [0u8; 500];
        assert_eq!(reader.read_at(0, &mut buf).expect("still there"), 400);
        assert!(reader.read_at(400, &mut buf).is_err());

        // It goes away without a word.
        let (filler, mut reader) = grow(&cache, "b", None).expect("starts");
        drop(filler);
        let error = Error::from(reader.read_at(0, &mut buf).expect_err("fails"));
        assert_eq!(error.kind, ErrorKind::Io);

        // It stalls: the reader's patience runs out.
        let (filler, reader) = grow(&cache, "c", Some(1_000)).expect("starts");
        let mut reader = reader.with_patience(Duration::from_millis(120));
        filler.write(0, &[1u8; 10]).expect("written");
        let started = Instant::now();
        let error = reader.read_at(10, &mut buf).expect_err("gives up");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= Duration::from_millis(120) && started.elapsed() < Duration::from_secs(5));
        assert_eq!(Error::from(error).kind, ErrorKind::Io);
        // But a slow fetcher that keeps going is waited for, however long.
        let (filler, reader) = grow(&cache, "d", Some(1_000)).expect("starts");
        let mut reader = reader.with_patience(Duration::from_millis(150));
        let slow = std::thread::spawn(move || {
            for i in 0..10u64 {
                std::thread::sleep(Duration::from_millis(60));
                // Arriving elsewhere than where the reader waits, until the last.
                filler.write(i * 10, &[7u8; 10]).expect("written");
            }
            filler.write(900, &[8u8; 100]).expect("written");
            filler
        });
        assert_eq!(reader.read_at(900, &mut buf).expect("comes in the end"), 100);
        drop(slow.join().expect("joined"));
        drop(reader);
        assert_eq!(cache.usage().entries, 0);
        let _ = std::fs::remove_dir_all(store.root());
    }

    #[test]
    fn a_track_of_unknown_length_ends_where_the_fetcher_says() {
        let (store, cache) = temp("unknown");
        let data = bytes(30_000);
        let (filler, mut reader) = grow(&cache, "live", None).expect("starts");
        assert_eq!(reader.len(), None);
        let feed = data.clone();
        let fetcher = std::thread::spawn(move || {
            for chunk in feed.chunks(4_000) {
                std::thread::sleep(Duration::from_millis(5));
                let at = filler.have().first().map_or(0, |r| r.end);
                filler.write(at, chunk).expect("written");
            }
            filler.finish()
        });
        let mut got = Vec::new();
        let mut buf = [0u8; 3_000];
        loop {
            let n = reader.read_at(got.len() as u64, &mut buf).expect("reads");
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, data);
        assert!(fetcher.join().expect("joined"));
        assert_eq!(reader.len(), Some(30_000));
        assert_eq!(cache.get("live"), Some(data));
        // More than was promised is refused.
        let (filler, _reader) = grow(&cache, "short", Some(10)).expect("starts");
        assert!(filler.write(5, &[0u8; 6]).is_err());
        let _ = std::fs::remove_dir_all(store.root());
    }
}
