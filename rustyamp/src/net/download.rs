//! Tracks and covers the listener wants to have on the device: each goes
//! into a file of the application's own.
//!
//! * What has been streamed already is copied from the cache, and what is
//!   being streamed now is fetched only once for both.
//! * They wait for what is being played, over the same connection.
//! * One that is stopped is taken up where it was, after a restart as well.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::sleep;

use super::fetch::Feed;
use super::{Net, Request};
use crate::error::{Error, ErrorKind};
use crate::store::{free_space, Namespace};
use crate::Held as _;

/// How often what the server makes on request is asked for before it is
/// given up: it cannot be gone on with from the middle.
const TRIES: u32 = 3;

#[derive(Clone, Debug)]
pub struct Download {
    /// Whatever the application knows it by.
    pub id: String,
    pub request: Request,
    /// The file it goes into. It is there only when it is whole.
    pub to: PathBuf,
    /// The server has it as a file, any part of which can be asked for.
    pub ranged: bool,
    /// What the player keeps the same file under in its cache.
    pub cached_as: Option<String>,
    /// So many bytes have to be left on the disk.
    pub leave_free: u64,
}

impl Download {
    /// What it is under while it is on its way.
    fn key(&self) -> String {
        format!("{}\n{}", self.id, self.request.url)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Downloaded {
    pub bytes: u64,
    /// The `Content-Type`, if the server was asked.
    pub mime: Option<String>,
    /// Nothing was fetched for it.
    pub from_cache: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Failure {
    /// The file could not be written, or there is no room for it.
    Disk(String),
    Fetch(Error),
}

type Told = Arc<dyn Fn(&str, Result<Downloaded, Failure>) + Send + Sync>;

struct Going {
    stop: Arc<AtomicBool>,
    forget: Arc<AtomicBool>,
    serial: u64,
}

/// Over what they are fetched.
#[derive(Default)]
struct Over {
    own: Option<Net>,
    /// The player's, while there is one: over that they take turns with
    /// what it plays.
    players: Option<Net>,
    /// How often that has changed.
    times: u64,
}

struct Shared {
    over: Mutex<Over>,
    /// What tracks are played from.
    audio: Arc<Namespace>,
    /// What is on its way.
    parts: Arc<Namespace>,
    going: Mutex<HashMap<String, Going>>,
    /// Not on a network that is paid for by the byte.
    only_free: AtomicBool,
    /// Something of the above has changed.
    changed: Notify,
    told: Told,
}

impl Over {
    fn net(&self) -> Option<Net> {
        self.players.clone().or_else(|| self.own.clone())
    }
}

pub struct Downloads(Arc<Shared>);

impl Downloads {
    /// `audio`: the player's cache; `parts`: where downloads are until they
    /// are whole. `told` is called on the network's thread with how each
    /// one ended, unless it was stopped.
    pub fn new(
        audio: Arc<Namespace>,
        parts: Arc<Namespace>,
        told: impl Fn(&str, Result<Downloaded, Failure>) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Shared {
            over: Mutex::default(),
            audio,
            parts,
            going: Mutex::default(),
            only_free: AtomicBool::new(false),
            changed: Notify::new(),
            told: Arc::new(told),
        }))
    }

    /// Fetches go over `net` from now, those under way as well, unless
    /// there is a player.
    pub fn use_net(&self, net: &Net) {
        self.change(|over| over.own = Some(net.clone()));
    }

    /// Over what the player fetches now, or that it has ended.
    pub fn use_players(&self, net: Option<&Net>) {
        self.change(|over| over.players = net.cloned());
    }

    fn change(&self, make: impl FnOnce(&mut Over)) {
        {
            let mut over = self.0.over.held();
            let before = over.net();
            make(&mut over);
            let same = match (&before, &over.net()) {
                (Some(before), Some(now)) => before.is(now),
                (None, None) => true,
                _ => false,
            };
            if same {
                return;
            }
            over.times += 1;
        }
        self.look_again();
    }

    /// Whether to wait while the network is paid for by the byte.
    pub fn set_only_free(&self, only: bool) {
        self.0.only_free.store(only, Ordering::Release);
        self.look_again();
    }

    /// The network is another, or gone, or back.
    pub fn look_again(&self) {
        self.0.changed.notify_waiters();
    }

    /// Fetches `download`. Fails if no server has been named yet.
    pub fn start(&self, download: Download) -> Result<(), String> {
        let net = self.0.over.held().net().ok_or("a download, and no server configured")?;
        let stop = Arc::new(AtomicBool::new(false));
        let serial = net.next_serial();
        let forget = Arc::new(AtomicBool::new(false));
        let going = Going { stop: stop.clone(), forget: forget.clone(), serial };
        let before = self.0.going.held().insert(download.id.clone(), going);
        if let Some(before) = before {
            before.stop.store(true, Ordering::Release);
            self.look_again();
        }
        let shared = self.0.clone();
        net.handle().spawn(async move {
            let outcome = shared.fetch(&download, &stop).await;
            if forget.load(Ordering::Acquire) {
                shared.parts.remove_part(&download.key());
            }
            {
                let mut going = shared.going.held();
                if going.get(&download.id).is_none_or(|now| now.serial != serial) {
                    return;
                }
                going.remove(&download.id);
            }
            if let Some(outcome) = outcome {
                (shared.told)(&download.id, outcome);
            }
        });
        Ok(())
    }

    /// Stops one. Nobody is told; unless it is to `forget` it, what there
    /// is of it is kept, for if it is wanted after all.
    pub fn stop(&self, id: &str, forget: bool) {
        if let Some(going) = self.0.going.held().remove(id) {
            going.forget.store(forget, Ordering::Release);
            going.stop.store(true, Ordering::Release);
            self.look_again();
        }
    }

    pub fn going(&self) -> usize {
        self.0.going.held().len()
    }
}

impl Drop for Downloads {
    fn drop(&mut self) {
        for (_, going) in self.0.going.held().drain() {
            going.stop.store(true, Ordering::Release);
        }
        self.look_again();
    }
}

/// How one attempt went.
enum Attempt {
    Whole(Option<String>),
    /// Something changed: it is begun anew, from where it was.
    Again,
    Failed(Failure),
}

impl Shared {
    fn may(&self, net: &Net) -> bool {
        !(self.only_free.load(Ordering::Acquire) && net.metered())
    }

    /// `None` if it was stopped.
    async fn fetch(&self, download: &Download, stop: &AtomicBool) -> Option<Result<Downloaded, Failure>> {
        let key = download.key();
        let mut failures = 0;
        loop {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            if let Some(cached) = download.cached_as.clone() {
                // This one stays for good: it is looked at more closely
                // than for playing it once.
                let copied = self.copy(&self.audio, &cached, download, true).await;
                if let Some(copied) = copied {
                    return Some(copied.map(|bytes| Downloaded { bytes, mime: None, from_cache: true }));
                }
            }
            let left = free_space(download.to.ancestors().find(|p| p.exists()).unwrap_or(Path::new(".")));
            if left.is_some_and(|left| left < download.leave_free) {
                return Some(Err(Failure::Disk("No space left on device".into())));
            }
            match self.attempt(download, &key, stop).await {
                Attempt::Again => {}
                Attempt::Whole(mime) => {
                    // Fetched for the player as well: it is in its cache.
                    let shared = download.cached_as.as_ref().filter(|key| self.audio.contains(key));
                    let (from, name) = shared.map_or((&self.parts, &key), |cached| (&self.audio, cached));
                    match self.copy(from, name, download, false).await {
                        Some(copied) => {
                            return Some(copied.map(|bytes| Downloaded { bytes, mime, from_cache: false }));
                        }
                        // Gone in between.
                        None => failures += 1,
                    }
                }
                Attempt::Failed(failure) => {
                    failures += 1;
                    // A file has been tried for long enough by then.
                    let lasting = !matches!(&failure, Failure::Fetch(e) if e.kind == ErrorKind::Io);
                    if download.ranged || lasting || failures >= TRIES {
                        return Some(Err(failure));
                    }
                    sleep(Duration::from_secs(2 * u64::from(failures))).await;
                }
            }
            if failures >= 2 * TRIES {
                return Some(Err(Failure::Disk("it does not stay on the disk".into())));
            }
        }
    }

    async fn attempt(&self, download: &Download, key: &str, stop: &AtomicBool) -> Attempt {
        // The fetch, and whether it is for this alone: one of the player's
        // is left as it is.
        let mut feed: Option<(Arc<Feed>, bool)> = None;
        let mut over = 0;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (net, times) = {
                let now = self.over.held();
                (now.net(), now.times)
            };
            let Some(net) = net else { return Attempt::Again };
            let stopped = stop.load(Ordering::Acquire);
            if stopped || (feed.is_some() && times != over) {
                if let Some((feed, true)) = feed.take() {
                    feed.control.stop();
                    feed.control.ended().await;
                    // What there is of it is put aside, to be taken up.
                    let here = feed.filler.here();
                    drop(feed);
                    for _ in 0..400 {
                        if here.strong_count() == 0 {
                            break;
                        }
                        sleep(Duration::from_millis(5)).await;
                    }
                }
                return Attempt::Again;
            }
            let may = self.may(&net);
            // What the server makes on request takes no turns by itself.
            let turn = download.ranged || feed.is_some() || net.link_free();
            if feed.is_none() && !(may && turn && net.online()) {
                tokio::select! {
                    () = changed => {}
                    () = net.wait_online(), if may && turn => {}
                    () = sleep(Duration::from_secs(2)), if may && !turn => {}
                }
                continue;
            }
            let (going, ours) = match feed.as_ref() {
                Some(feed) => feed.clone(),
                None => match self.open(&net, download, key) {
                    Ok(new) => {
                        over = times;
                        feed.insert(new).clone()
                    }
                    Err(e) => return Attempt::Failed(Failure::Disk(e.message)),
                },
            };
            if ours {
                going.control.hold.store(!may, Ordering::Release);
                going.control.wake();
            }
            tokio::select! {
                () = changed => {}
                () = going.control.ended() => {
                    let mime = going.control.mime.held().clone();
                    if going.control.is_kept() {
                        return Attempt::Whole(mime);
                    }
                    if let Some(failure) = going.filler.failure() {
                        return Attempt::Failed(Failure::Fetch(failure));
                    }
                    if going.filler.is_whole() {
                        return Attempt::Failed(Failure::Disk("it could not be written".into()));
                    }
                    // Another reader's fetch that ended with it.
                    return Attempt::Again;
                }
            }
        }
    }

    /// The fetch: the player's own, if it is fetching that file now.
    fn open(&self, net: &Net, download: &Download, key: &str) -> Result<(Arc<Feed>, bool), Error> {
        if !download.ranged {
            let feed = Feed::timed(net, &self.parts, key, true, download.request.clone())?;
            // The task has not run yet: it is on this very thread.
            feed.control.background.store(true, Ordering::Release);
            return Ok((Arc::new(feed), true));
        }
        if let Some(feed) = download.cached_as.as_ref().and_then(|key| net.feed_there(&self.audio, key)) {
            return Ok((feed, false));
        }
        let feed = net.feed(&self.parts, key, || {
            let feed = Feed::ranged(net, &self.parts, key, true, download.request.clone())?;
            feed.control.background.store(true, Ordering::Release);
            Ok(feed)
        })?;
        Ok((feed, true))
    }

    /// Makes the file from an entry in `from`. `None` if there is none.
    async fn copy(
        &self,
        from: &Arc<Namespace>,
        key: &str,
        download: &Download,
        check: bool,
    ) -> Option<Result<u64, Failure>> {
        let (from, key, to) = (from.clone(), key.to_string(), download.to.clone());
        let (parts, leave) = (self.parts.clone(), download.leave_free);
        let copied = tokio::task::spawn_blocking(move || {
            if check && (!from.contains(&key) || from.verify(&key) != Some(true)) {
                return None;
            }
            let entry = from.open(&key)?;
            let copied = write_file(&entry, &to, leave).map_err(|e| Failure::Disk(e.to_string()));
            if copied.is_ok() && Arc::ptr_eq(&from, &parts) {
                from.remove(&key);
            }
            Some(copied)
        });
        copied.await.unwrap_or(None)
    }
}

/// Copies an entry into a file that is there whole or not at all.
fn write_file(entry: &crate::store::EntryFile, to: &Path, leave: u64) -> std::io::Result<u64> {
    if let Some(folder) = to.parent() {
        fs::create_dir_all(folder)?;
        if free_space(folder).is_some_and(|free| free < leave.saturating_add(entry.len())) {
            return Err(std::io::Error::other("No space left on device"));
        }
    }
    let mut name = to.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    let part = to.with_file_name(name);
    let write = || -> std::io::Result<u64> {
        let mut file = File::create(&part)?;
        let mut block = vec![0; 1 << 20];
        let mut at = 0;
        loop {
            let n = entry.read_at(at, &mut block)?;
            if n == 0 {
                break;
            }
            file.write_all(&block[..n])?;
            at += n as u64;
        }
        if at != entry.len() {
            return Err(std::io::Error::other("the copy came out short"));
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&part, to)?;
        Ok(at)
    };
    write().inspect_err(|_| drop(fs::remove_file(&part)))
}
