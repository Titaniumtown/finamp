//! A stand-in for a download: feeds bytes it already has into a growing
//! track at a chosen speed, going where the readers need it to, as a
//! fetcher making range requests would.

#![allow(dead_code)] // not every user needs all of it

use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustyamp::error::{Error, ErrorKind};
use rustyamp::growing::Filler;

#[derive(Clone, Copy)]
pub struct Speed {
    pub bytes_per_second: u64,
    /// What starting anew somewhere else in the file costs: a new request.
    pub per_request: Duration,
    /// The connection drops for good once this many bytes have come.
    pub dies_after: Option<u64>,
    /// The connection goes quiet for this long once this many bytes have come.
    pub stalls: Option<(u64, Duration)>,
}

impl Speed {
    pub fn of(bytes_per_second: u64) -> Self {
        Self { bytes_per_second, per_request: Duration::from_millis(30), dies_after: None, stalls: None }
    }
}

/// What the download did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fetched {
    /// How many times it started somewhere new, the first included.
    pub requests: u32,
    pub bytes: u64,
    /// Whether the track ended up in the cache.
    pub kept: bool,
}

/// How a download is getting on, for looking at while it runs.
#[derive(Default)]
pub struct Progress {
    pub requests: std::sync::atomic::AtomicU32,
    pub bytes: std::sync::atomic::AtomicU64,
}

/// Feeds `data` into `filler` on a thread of its own.
pub fn download(data: Arc<[u8]>, filler: Filler, speed: Speed) -> JoinHandle<Fetched> {
    download_watched(data, filler, speed, Arc::new(Progress::default()))
}

/// [`download`], keeping `progress` up to date.
pub fn download_watched(
    data: Arc<[u8]>,
    filler: Filler,
    speed: Speed,
    progress: Arc<Progress>,
) -> JoinHandle<Fetched> {
    use std::sync::atomic::Ordering::Relaxed;
    thread::spawn(move || {
        let len = data.len() as u64;
        // Twenty pieces a second, as a network delivers: in dribbles.
        let piece = (speed.bytes_per_second / 20).clamp(1, 1 << 20);
        let started = Instant::now();
        let mut fetched = Fetched { requests: 0, bytes: 0, kept: false };
        let mut at = u64::MAX;
        let mut stalled = false;
        // When the bytes sent so far should have arrived by.
        let mut due = Duration::ZERO;
        // Going elsewhere pays when waiting would take longer than asking anew.
        let near = (speed.bytes_per_second as f64 * speed.per_request.as_secs_f64()) as u64;
        let trace = std::env::var_os("RUSTYAMP_DOWNLOAD_TRACE").is_some();
        while let Some(gap) = filler.next_gap_within(if at == u64::MAX { 0 } else { at }, near) {
            if gap.start != at {
                if trace {
                    eprintln!(
                        "  {:6.2} s: request {} from byte {} (was at {})",
                        started.elapsed().as_secs_f32(),
                        fetched.requests + 1,
                        gap.start,
                        if at == u64::MAX { 0 } else { at }
                    );
                }
                at = gap.start;
                fetched.requests += 1;
                progress.requests.store(fetched.requests, Relaxed);
                due += speed.per_request;
            }
            if speed.dies_after.is_some_and(|limit| fetched.bytes >= limit) {
                filler.fail(Error::new(ErrorKind::Io, "the connection dropped"));
                return fetched;
            }
            if let Some((after, pause)) = speed.stalls {
                if !stalled && fetched.bytes >= after {
                    stalled = true;
                    due += pause;
                }
            }
            let n = piece.min(gap.end.min(len) - at);
            due += Duration::from_secs_f64(n as f64 / speed.bytes_per_second as f64);
            thread::sleep(due.saturating_sub(started.elapsed()));
            if filler.write(at, &data[at as usize..(at + n) as usize]).is_err() {
                return fetched;
            }
            at += n;
            fetched.bytes += n;
            progress.bytes.store(fetched.bytes, Relaxed);
        }
        fetched.kept = filler.finish();
        fetched
    })
}
