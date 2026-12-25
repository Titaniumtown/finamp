//! The engine's on-disk cache.
//!
//! A [`Store`] is a directory holding named [`Namespace`]s (analysis, audio,
//! and so on). Each namespace keeps one file per key, has an optional size
//! budget, and evicts the entries that were used longest ago when it goes
//! over. Writes go to a temporary file first and are renamed into place, so
//! a reader never sees half an entry and a crash leaves at worst a stray
//! temporary file, which the next sweep removes.
//!
//! Every entry starts with a short header naming the namespace's format
//! version and the full key. A lookup checks both, so stale entries from an
//! older version and (unlikely) file-name collisions read as "not there".
//! The header also holds the length of the data and a checksum of it: an
//! entry that a failing disk or a crash has shortened or altered reads as
//! "not there" too, and is removed so that it gets written afresh.
//!
//! Nothing here fails loudly. A cache that cannot be read or written
//! (no permission, a full disk, a folder that went away) stays cold and
//! the engine does its work again; [`Namespace::health`] says how often
//! that happened.
//!
//! Several namespaces on the same folder, in one program or in several at
//! once, are safe: an entry is either the whole of what one of them wrote
//! or absent. Only files this module made are ever removed.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

const MAGIC: &[u8; 4] = b"RAC2";
/// Length and checksum of the data, after the key.
const SEAL: usize = 16;
const ENTRY_EXT: &str = "rac";
const TMP_EXT: &str = "tmp";

/// Root of the cache.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Opens a namespace. `name` becomes a directory name and must be plain
    /// (letters, digits, `-`, `_`); anything else is replaced. `version` is
    /// the format of the entries: raising it makes existing entries read as
    /// missing, and they are then overwritten or evicted.
    pub fn namespace(&self, name: &str, version: u32, budget_bytes: Option<u64>) -> Namespace {
        let clean: String =
            name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        let clean = if clean.is_empty() { "_".to_string() } else { clean };
        Namespace {
            dir: self.root.join(clean),
            version,
            budget: budget_bytes,
            written: AtomicU64::new(0),
            damaged: AtomicU64::new(0),
            write_failures: AtomicU64::new(0),
        }
    }
}

/// Usage of a namespace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub entries: u64,
    pub bytes: u64,
}

/// One kind of cached thing.
#[derive(Debug)]
pub struct Namespace {
    dir: PathBuf,
    version: u32,
    budget: Option<u64>,
    /// Bytes written since the last sweep, to decide when to sweep again.
    written: AtomicU64,
    damaged: AtomicU64,
    write_failures: AtomicU64,
}

/// What has gone wrong in a namespace since it was opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Health {
    /// Entries found shortened or altered, and removed.
    pub damaged: u64,
    /// Entries that could not be written.
    pub write_failures: u64,
}

/// A checksum of `data`: for catching damage, not tampering.
fn checksum(data: &[u8]) -> u64 {
    // Eight bytes at a time, each mixed in by a multiply and a fold.
    const K: u64 = 0x9e37_79b9_7f4a_7c15;
    let mix = |h: u64, v: u64| {
        let m = u128::from(h ^ v) * u128::from(K);
        (m as u64) ^ ((m >> 64) as u64)
    };
    let mut h = mix(K, data.len() as u64);
    let mut words = data.chunks_exact(8);
    for w in &mut words {
        h = mix(h, u64::from_le_bytes(w.try_into().unwrap_or([0; 8])));
    }
    let rest = words.remainder();
    if !rest.is_empty() {
        let mut last = [0u8; 8];
        last[..rest.len()].copy_from_slice(rest);
        h = mix(h, u64::from_le_bytes(last));
    }
    mix(h, K)
}

fn hash(key: &str, seed: u64) -> u64 {
    // FNV-1a.
    let mut h = seed;
    for b in key.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    h
}

fn header(version: u32, key: &str) -> Vec<u8> {
    let mut h = Vec::with_capacity(12 + key.len());
    h.extend_from_slice(MAGIC);
    h.extend_from_slice(&version.to_le_bytes());
    h.extend_from_slice(&(key.len() as u32).to_le_bytes());
    h.extend_from_slice(key.as_bytes());
    h
}

impl Namespace {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn budget(&self) -> Option<u64> {
        self.budget
    }

    fn path(&self, key: &str) -> PathBuf {
        let (a, b) = (hash(key, 0xcbf29ce484222325), hash(key, 0x84222325cbf29ce4));
        // Two levels keep directories small with many entries.
        self.dir.join(format!("{:02x}", a & 0xff)).join(format!("{a:016x}{b:016x}.{ENTRY_EXT}"))
    }

    /// Reads an entry and marks it as just used.
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let path = self.path(key);
        let mut file = File::open(&path).ok()?;
        let mut data = Vec::new();
        file.read_to_end(&mut data).ok()?;
        let head = header(self.version, key);
        if !data.starts_with(&head) {
            return None;
        }
        let body = head.len() + SEAL;
        let whole = data.len() >= body && {
            let word = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap_or([0; 8]));
            word(head.len()) == (data.len() - body) as u64 && word(head.len() + 8) == checksum(&data[body..])
        };
        if !whole {
            // Shortened or altered: out with it, so it is made afresh.
            drop(file);
            let _ = fs::remove_file(&path);
            self.damaged.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        // Last-used time drives eviction. Failing to set it only makes the
        // entry look older than it is.
        let _ = file.set_modified(SystemTime::now());
        data.drain(..body);
        Some(data)
    }

    /// What has gone wrong since the namespace was opened.
    pub fn health(&self) -> Health {
        Health {
            damaged: self.damaged.load(Ordering::Relaxed),
            write_failures: self.write_failures.load(Ordering::Relaxed),
        }
    }

    /// Whether there is an entry for `key`. Quick: the data itself is not
    /// checked, so a damaged entry counts until it is read.
    pub fn contains(&self, key: &str) -> bool {
        let head = header(self.version, key);
        let mut buf = vec![0u8; head.len()];
        File::open(self.path(key)).and_then(|mut f| f.read_exact(&mut buf)).is_ok() && buf == head
    }

    /// Stores an entry, replacing any previous one. Returns false if it
    /// could not be written; a cache that cannot be written just stays cold.
    pub fn put(&self, key: &str, data: &[u8]) -> bool {
        let path = self.path(key);
        let Some(parent) = path.parent() else { return false };
        if fs::create_dir_all(parent).is_err() {
            self.write_failures.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let tmp = path.with_extension(format!(
            "{}-{}.{TMP_EXT}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let written = (|| -> std::io::Result<()> {
            let mut f = File::create(&tmp)?;
            f.write_all(&header(self.version, key))?;
            f.write_all(&(data.len() as u64).to_le_bytes())?;
            f.write_all(&checksum(data).to_le_bytes())?;
            f.write_all(data)?;
            f.sync_data()?;
            fs::rename(&tmp, &path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
            self.write_failures.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if let Some(budget) = self.budget {
            // Sweeping scans the directory, so do it only after a fair
            // amount has been written, not on every put.
            let since = self.written.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
            if since >= (budget / 16).max(1) {
                self.sweep();
            }
        }
        true
    }

    pub fn remove(&self, key: &str) -> bool {
        self.contains(key) && fs::remove_file(self.path(key)).is_ok()
    }

    /// Every file of ours in the namespace: path, size, last use, and
    /// whether it is an entry (as opposed to a leftover temporary file).
    /// Anything else that has found its way into the folder is not ours
    /// to count or remove.
    fn files(&self) -> Vec<(PathBuf, u64, SystemTime, bool)> {
        let mut out = Vec::new();
        let Ok(top) = fs::read_dir(&self.dir) else { return out };
        for sub in top.flatten() {
            let Ok(inner) = fs::read_dir(sub.path()) else { continue };
            for f in inner.flatten() {
                let Ok(meta) = f.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let path = f.path();
                let is_entry = path.extension().is_some_and(|e| e == ENTRY_EXT);
                if !is_entry && path.extension().is_none_or(|e| e != TMP_EXT) {
                    continue;
                }
                out.push((path, meta.len(), meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), is_entry));
            }
        }
        out
    }

    pub fn usage(&self) -> Usage {
        let mut u = Usage::default();
        for (_, len, _, is_entry) in self.files() {
            if is_entry {
                u.entries += 1;
                u.bytes += len;
            }
        }
        u
    }

    /// Removes leftover temporary files, entries of other versions, and,
    /// if over budget, the entries used longest ago. Returns bytes freed.
    pub fn sweep(&self) -> u64 {
        self.written.store(0, Ordering::Relaxed);
        let mut freed = 0;
        let mut live: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let now = SystemTime::now();
        for (path, len, used, is_entry) in self.files() {
            let stale = if is_entry {
                let mut head = [0u8; 8];
                let ok = File::open(&path).and_then(|mut f| f.read_exact(&mut head)).is_ok();
                !(ok && &head[..4] == MAGIC && head[4..] == self.version.to_le_bytes())
            } else {
                // A temporary file still being written is recent; leave it.
                now.duration_since(used).is_ok_and(|age| age.as_secs() > 3600)
            };
            if stale {
                if fs::remove_file(&path).is_ok() {
                    freed += len;
                }
            } else if is_entry {
                live.push((path, len, used));
            }
        }
        if let Some(budget) = self.budget {
            let mut total: u64 = live.iter().map(|e| e.1).sum();
            // A clock that was set back leaves times in the future; those
            // would otherwise never be evicted.
            live.sort_by_key(|e| e.2.min(now));
            for (path, len, _) in live {
                if total <= budget {
                    break;
                }
                if fs::remove_file(&path).is_ok() {
                    total -= len;
                    freed += len;
                }
            }
        }
        freed
    }

    /// Removes every entry and temporary file in the namespace, and its
    /// folders if that leaves them empty.
    pub fn clear(&self) {
        for (path, ..) in self.files() {
            let _ = fs::remove_file(path);
        }
        if let Ok(top) = fs::read_dir(&self.dir) {
            for sub in top.flatten() {
                // Fails, rightly, on one that still holds something.
                let _ = fs::remove_dir(sub.path());
            }
        }
        let _ = fs::remove_dir(&self.dir);
        self.written.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("rustyamp-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Store::new(dir)
    }

    #[test]
    fn put_get_remove() {
        let store = temp("basic");
        let ns = store.namespace("analysis", 1, None);
        assert!(ns.get("k").is_none());
        assert!(ns.put("k", b"hello"));
        assert!(ns.contains("k"));
        assert_eq!(ns.get("k").as_deref(), Some(&b"hello"[..]));
        assert!(ns.put("k", b"again"));
        assert_eq!(ns.get("k").as_deref(), Some(&b"again"[..]));
        assert_eq!(ns.usage().entries, 1);
        assert!(ns.remove("k"));
        assert!(!ns.contains("k"));
        // Awkward keys are fine: they never reach the file name.
        assert!(ns.put("../../etc/x\n:*?", b""));
        assert_eq!(ns.get("../../etc/x\n:*?").as_deref(), Some(&b""[..]));
        assert!(ns.dir().starts_with(store.root()));
        store.namespace("analysis", 1, None).clear();
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn namespaces_and_versions_are_separate() {
        let store = temp("versions");
        let a1 = store.namespace("a", 1, None);
        let a2 = store.namespace("a", 2, None);
        let b1 = store.namespace("b", 1, None);
        assert!(a1.put("k", b"one"));
        assert!(a2.get("k").is_none());
        assert!(b1.get("k").is_none());
        // The newer version sweeps the older entry away.
        assert!(a2.sweep() > 0);
        assert!(a1.get("k").is_none());
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn eviction_drops_the_least_recently_used() {
        let store = temp("evict");
        // Fill without a budget so nothing is evicted while setting up.
        let ns = store.namespace("audio", 1, None);
        let blob = [7u8; 1000];
        let old = SystemTime::now() - Duration::from_secs(1000);
        for (i, key) in ["a", "b", "c"].iter().enumerate() {
            assert!(ns.put(key, &blob));
            let f = File::options().write(true).open(ns.path(key)).unwrap();
            f.set_modified(old + Duration::from_secs(i as u64 * 10)).unwrap();
        }
        // Reading "a" makes it the most recently used.
        assert!(ns.get("a").is_some());
        let ns = store.namespace("audio", 1, Some(2500));
        ns.sweep();
        assert!(ns.contains("a"));
        assert!(!ns.contains("b"));
        assert!(ns.contains("c"));
        assert!(ns.usage().bytes <= 2500);
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn puts_trigger_a_sweep_once_enough_is_written() {
        let store = temp("auto");
        let ns = store.namespace("audio", 1, Some(4000));
        for i in 0..40 {
            assert!(ns.put(&format!("k{i}"), &[0u8; 500]));
        }
        assert!(ns.usage().bytes <= 4000 + 600, "{:?}", ns.usage());
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn a_shortened_or_altered_entry_reads_as_missing_and_is_removed() {
        let store = temp("damage");
        let ns = store.namespace("a", 1, None);
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let path = ns.path("k");
        // Cut anywhere: in the header, in the seal, in the data.
        for keep in [0, 3, 9, 13, 14, 20, 28, 29, 30, 2000, 5028] {
            assert!(ns.put("k", &data));
            let whole = fs::read(&path).unwrap();
            assert_eq!(whole.len(), 13 + SEAL + 5000, "the layout this test cuts up");
            fs::write(&path, &whole[..keep]).unwrap();
            assert!(ns.get("k").is_none(), "cut to {keep} bytes");
        }
        // One bit anywhere in the data or its seal.
        for at in [13, 21, 28, 29, 2500, 5028] {
            assert!(ns.put("k", &data));
            let mut whole = fs::read(&path).unwrap();
            whole[at] ^= 0x10;
            fs::write(&path, &whole).unwrap();
            assert!(ns.get("k").is_none(), "bit changed at {at}");
            assert!(!path.exists(), "removed, to be written afresh");
        }
        // Something added at the end.
        assert!(ns.put("k", &data));
        let mut whole = fs::read(&path).unwrap();
        whole.push(0);
        fs::write(&path, &whole).unwrap();
        assert!(ns.get("k").is_none());
        assert!(ns.health().damaged >= 7, "{:?}", ns.health());
        // And it works again afterwards.
        assert!(ns.put("k", &data));
        assert_eq!(ns.get("k"), Some(data));
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn the_checksum_notices_small_changes() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 31 + 7) as u8).collect();
        let sum = checksum(&data);
        for at in 0..data.len() {
            for bit in [0x01u8, 0x80] {
                let mut other = data.clone();
                other[at] ^= bit;
                assert_ne!(checksum(&other), sum, "byte {at}");
            }
        }
        // Length matters, even when the bytes added are zeros.
        assert_ne!(checksum(&[]), checksum(&[0]));
        assert_ne!(checksum(&[0; 8]), checksum(&[0; 9]));
        assert_ne!(checksum(&[0; 8]), checksum(&[0; 16]));
        // Two neighbours swapped.
        let mut swapped = data.clone();
        swapped.swap(100, 108);
        assert_ne!(checksum(&swapped), sum);
    }

    #[test]
    fn a_cache_that_cannot_be_written_stays_cold_without_complaint() {
        let store = temp("unwritable");
        // The place the namespace would be is a file.
        fs::create_dir_all(store.root()).unwrap();
        fs::write(store.root().join("a"), b"in the way").unwrap();
        let ns = store.namespace("a", 1, Some(1000));
        assert!(!ns.put("k", b"x"));
        assert!(ns.get("k").is_none());
        assert!(!ns.contains("k"));
        assert!(!ns.remove("k"));
        assert_eq!(ns.usage(), Usage::default());
        assert_eq!(ns.sweep(), 0);
        ns.clear();
        assert_eq!(ns.health(), Health { damaged: 0, write_failures: 1 });
        assert_eq!(fs::read(store.root().join("a")).unwrap(), b"in the way", "and what was in the way is untouched");
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn files_that_are_not_ours_are_left_alone() {
        let store = temp("foreign");
        let ns = store.namespace("a", 1, Some(200));
        assert!(ns.put("k", &[1u8; 90]));
        let sub = ns.path("k").parent().unwrap().to_path_buf();
        let theirs = [sub.join("notes.txt"), sub.join("no-extension"), ns.dir().join("top.txt")];
        let long_ago = SystemTime::now() - Duration::from_secs(1_000_000);
        for path in &theirs {
            fs::write(path, [0u8; 500]).unwrap();
            File::options().write(true).open(path).unwrap().set_modified(long_ago).unwrap();
        }
        assert_eq!(ns.usage(), Usage { entries: 1, bytes: 13 + SEAL as u64 + 90 }, "not counted against the budget");
        // Over budget, and swept.
        assert!(ns.put("l", &[2u8; 90]));
        ns.sweep();
        assert_eq!(ns.usage().entries, 1);
        ns.clear();
        assert_eq!(ns.usage().entries, 0);
        for path in &theirs {
            assert!(path.exists(), "{}", path.display());
        }
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn many_writers_and_readers_at_once_never_see_half_an_entry() {
        let store = temp("crowd");
        let value = |writer: u8, round: u32| -> Vec<u8> {
            // Each whole value says who wrote it, all the way through.
            let len = 2_000 + (round as usize % 7) * 3_000;
            std::iter::repeat_n(writer, len).collect()
        };
        std::thread::scope(|scope| {
            for writer in 0..6u8 {
                let store = store.clone();
                scope.spawn(move || {
                    // Each thread has its own handle, as separate programs would.
                    let ns = store.namespace("shared", 1, Some(60_000));
                    for round in 0..150u32 {
                        let key = format!("k{}", round % 5);
                        if round % 3 == 0 {
                            assert!(ns.put(&key, &value(writer, round)));
                        } else if let Some(got) = ns.get(&key) {
                            let who = got[0];
                            assert!(got.iter().all(|&b| b == who), "a mixed entry");
                            assert!(got.len() >= 2_000 && (got.len() - 2_000).is_multiple_of(3_000), "{}", got.len());
                        }
                        if round % 40 == 39 {
                            ns.sweep();
                        }
                    }
                    assert_eq!(ns.health().damaged, 0);
                });
            }
        });
        let ns = store.namespace("shared", 1, Some(60_000));
        ns.sweep();
        assert!(ns.usage().bytes <= 60_000);
        let strays = ns.files().iter().filter(|f| !f.3).count();
        assert_eq!(strays, 0, "no temporary files left behind");
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn entries_dated_in_the_future_are_still_evicted() {
        let store = temp("future");
        let ns = store.namespace("a", 1, None);
        for key in ["a", "b", "c"] {
            assert!(ns.put(key, &[0u8; 1000]));
        }
        let ahead = SystemTime::now() + Duration::from_secs(10 * 365 * 86_400);
        for key in ["a", "b"] {
            File::options().write(true).open(ns.path(key)).unwrap().set_modified(ahead).unwrap();
        }
        let ns = store.namespace("a", 1, Some(1_500));
        ns.sweep();
        assert_eq!(ns.usage().entries, 1);
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn entries_from_the_layout_before_checksums_are_swept() {
        let store = temp("old-layout");
        let ns = store.namespace("a", 1, None);
        assert!(ns.put("k", b"new"));
        let old = ns.path("older");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        let mut bytes = b"RAC1".to_vec();
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"olderdata");
        fs::write(&old, &bytes).unwrap();
        assert!(ns.get("older").is_none());
        assert_eq!(ns.sweep(), bytes.len() as u64);
        assert!(!old.exists());
        assert_eq!(ns.get("k").as_deref(), Some(&b"new"[..]));
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn old_temporary_files_are_swept() {
        let store = temp("tmp");
        let ns = store.namespace("a", 1, None);
        assert!(ns.put("k", b"x"));
        let stray = ns.path("k").with_extension("1-1.tmp");
        fs::write(&stray, b"partial").unwrap();
        ns.sweep();
        assert!(stray.exists(), "recent temporary files are left alone");
        File::options().write(true).open(&stray).unwrap().set_modified(SystemTime::now() - Duration::from_secs(7200)).unwrap();
        ns.sweep();
        assert!(!stray.exists());
        assert!(ns.contains("k"));
        let _ = fs::remove_dir_all(store.root());
    }
}
