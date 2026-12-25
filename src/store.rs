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

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

const MAGIC: &[u8; 4] = b"RAC1";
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
        Namespace { dir: self.root.join(clean), version, budget: budget_bytes, written: AtomicU64::new(0) }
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
        // Last-used time drives eviction. Failing to set it only makes the
        // entry look older than it is.
        let _ = file.set_modified(SystemTime::now());
        data.drain(..head.len());
        Some(data)
    }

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
            f.write_all(data)?;
            f.sync_data()?;
            fs::rename(&tmp, &path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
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

    /// Every file in the namespace: path, size, last use, and whether it is
    /// an entry (as opposed to a leftover temporary file).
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
            live.sort_by_key(|e| e.2);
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

    /// Removes everything in the namespace.
    pub fn clear(&self) {
        let _ = fs::remove_dir_all(&self.dir);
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
