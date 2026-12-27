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
//! How much is kept can be left to the engine ([`Keep::Fitting`]): a share
//! of the room there is, and less when the disk is nearly full. No system
//! looks after such a folder for us. Android removes from it when space
//! runs out, first from applications that keep more than the quota it gives
//! them ([`set_quota`]), and asks them to keep it in order themselves.
//!
//! Several namespaces on the same folder, in one program or in several at
//! once, are safe: an entry is either the whole of what one of them wrote
//! or absent. Only files this module made are ever removed.

use crate::Held as _;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

const MAGIC: &[u8; 4] = b"RAC2";
/// Length and checksum of the data, after the key.
const SEAL: usize = 16;
const ENTRY_EXT: &str = "rac";
const TMP_EXT: &str = "tmp";
/// A download that was broken off, kept to be taken up again.
const PART_EXT: &str = "part";
const PART_MAGIC: &[u8; 4] = b"RAP1";
/// One that is not taken up again within this long is removed.
const PART_KEPT_FOR: u64 = 7 * 24 * 3600;

/// Marks the folder as a cache, so that backups can leave it out:
/// <https://bford.info/cachedir/>.
const TAG_NAME: &str = "CACHEDIR.TAG";
const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by RustyAmp.\n# For information about cache directory tags, see https://bford.info/cachedir/\n";

/// How much a namespace keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    Everything,
    /// At most this many bytes.
    Bytes(u64),
    /// What suits the disk: a tenth of the room there is, within reason.
    Fitting,
}

/// The next few tracks have to fit, or they would be gone before their turn.
const FITTING_LEAST: u64 = 256 << 20;
const FITTING_MOST: u64 = 2 << 30;
/// With less than this free the disk is nearly full.
const TIGHT: u64 = 1 << 30;
/// After how many bytes written [`Keep::Fitting`] is looked at again.
const FITTING_STEP: u64 = 64 << 20;
/// More than anything counts to: the first write of all sweeps.
const NEVER_SWEPT: u64 = 1 << 62;

/// What the system lets this application keep in caches. 0: not known.
static QUOTA: AtomicU64 = AtomicU64::new(0);

/// Says what the system lets the application keep in caches, where it has
/// a say in that (Android's `StorageManager.getCacheQuotaBytes`).
pub fn set_quota(bytes: u64) {
    QUOTA.store(bytes, Ordering::Relaxed);
}

/// [`Keep::Fitting`] in bytes, for a namespace that holds `held` on a disk
/// with `free` bytes left.
fn fitting(held: u64, free: Option<u64>, quota: u64) -> u64 {
    let Some(free) = free else { return FITTING_LEAST };
    if free < TIGHT {
        return quota.clamp(FITTING_LEAST, FITTING_MOST);
    }
    (free.saturating_add(held) / 10).clamp(FITTING_LEAST, FITTING_MOST)
}

/// How much more can be written to the disk `path` is on.
pub(crate) fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: all zeros is a valid `statvfs`, and `path` ends in a zero.
        let mut found: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(path.as_ptr(), &mut found) } != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)] // Their widths differ by system.
        Some((found.f_bavail as u64).saturating_mul(found.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(dir: *const u16, free: *mut u64, total: *mut u64, all_free: *mut u64) -> i32;
        }
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0;
        // SAFETY: `path` ends in a zero, and null is allowed for the others.
        let ok = unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
        (ok != 0).then_some(free)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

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
            keep: Mutex::new(budget_bytes.map_or(Keep::Everything, Keep::Bytes)),
            written: AtomicU64::new(NEVER_SWEPT),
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
    keep: Mutex<Keep>,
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
    let mut sum = Summer::new(data.len() as u64);
    sum.add(data);
    sum.finish()
}

/// [`checksum`] of data that comes a piece at a time. Every piece but the
/// last must be a multiple of eight bytes long.
struct Summer(u64);

impl Summer {
    const K: u64 = 0x9e37_79b9_7f4a_7c15;

    fn mix(h: u64, v: u64) -> u64 {
        let m = u128::from(h ^ v) * u128::from(Self::K);
        (m as u64) ^ ((m >> 64) as u64)
    }

    /// `len`: how long all the data is.
    fn new(len: u64) -> Self {
        Self(Self::mix(Self::K, len))
    }

    fn add(&mut self, piece: &[u8]) {
        // Eight bytes at a time, each mixed in by a multiply and a fold.
        let mut words = piece.chunks_exact(8);
        for w in &mut words {
            self.0 = Self::mix(self.0, u64::from_le_bytes(w.try_into().unwrap_or([0; 8])));
        }
        let rest = words.remainder();
        if !rest.is_empty() {
            let mut last = [0u8; 8];
            last[..rest.len()].copy_from_slice(rest);
            self.0 = Self::mix(self.0, u64::from_le_bytes(last));
        }
    }

    fn finish(self) -> u64 {
        Self::mix(self.0, Self::K)
    }
}

/// Reads at a place in a file without moving anything shared.
pub(crate) fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buf, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Seek, SeekFrom};
        let mut file = file;
        file.seek(SeekFrom::Start(offset))?;
        file.read(buf)
    }
}

/// Writes all of `data` at a place in a file.
pub(crate) fn write_at(file: &File, mut offset: u64, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, data, offset)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, data, offset)?;
        #[cfg(not(any(unix, windows)))]
        let n = {
            use std::io::{Seek, SeekFrom};
            let mut file = file;
            file.seek(SeekFrom::Start(offset))?;
            file.write(data)?
        };
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        offset += n as u64;
        data = &data[n..];
    }
    Ok(())
}

/// An entry being written a piece at a time, in any order: a download.
/// It is not in the cache until [`Namespace::seal`] puts it there.
pub(crate) struct Unsealed {
    pub file: File,
    pub path: PathBuf,
    /// Where the data begins in the file; the header goes before it.
    pub data_start: u64,
}

/// What there is of a download that was broken off.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Partial {
    /// How long the whole is.
    pub len: u64,
    /// The byte ranges that are there: in order, apart, none empty.
    pub have: Vec<std::ops::Range<u64>>,
    /// What the server said of the file (its `ETag` or `Last-Modified`):
    /// the rest is only fetched if it still says so.
    pub validator: String,
}

/// The data of a whole entry, read from its file as wanted, for entries
/// too large to hold in memory.
pub struct EntryFile {
    file: File,
    data_start: u64,
    len: u64,
}

impl EntryFile {
    /// How long the data is.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reads data from `offset`. Returns how much was read; none at the end.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let room = self.len.saturating_sub(offset).min(buf.len() as u64) as usize;
        if room == 0 {
            return Ok(0);
        }
        read_at(&self.file, self.data_start + offset, &mut buf[..room])
    }
}

/// Makes the names of temporary files differ within one program.
static SERIAL: AtomicU64 = AtomicU64::new(0);

/// The checksum of `len` bytes of a file from `start`.
fn sum_of(file: &File, start: u64, len: u64) -> std::io::Result<u64> {
    let mut sum = Summer::new(len);
    let mut block = vec![0u8; 1 << 16];
    let mut done = 0u64;
    while done < len {
        // Whole blocks, so that every piece but the last is a multiple of eight.
        let want = (len - done).min(block.len() as u64) as usize;
        let mut got = 0;
        while got < want {
            let n = read_at(file, start + done + got as u64, &mut block[got..want])?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            got += n;
        }
        sum.add(&block[..want]);
        done += want as u64;
    }
    Ok(sum.finish())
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

    fn keeps(&self) -> Keep {
        *self.keep.held()
    }

    /// Changes how much is kept, from the next write on.
    pub fn set_keep(&self, keep: Keep) {
        let mut now = self.keep.held();
        if *now != keep {
            *now = keep;
            self.written.store(NEVER_SWEPT, Ordering::Relaxed);
        }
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

    /// Opens an entry to read as wanted, without loading it: for audio.
    /// Marks it as just used. The length is checked and the data is not:
    /// to check that too, use [`Namespace::verify`].
    pub fn open(&self, key: &str) -> Option<EntryFile> {
        let file = File::open(self.path(key)).ok()?;
        let head = header(self.version, key);
        let mut start = vec![0u8; head.len() + SEAL];
        if read_at(&file, 0, &mut start).ok()? != start.len() || !start.starts_with(&head) {
            return None;
        }
        let len = u64::from_le_bytes(start[head.len()..head.len() + 8].try_into().ok()?);
        let data_start = start.len() as u64;
        if file.metadata().ok()?.len() != data_start + len {
            drop(file);
            let _ = fs::remove_file(self.path(key));
            self.damaged.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let _ = file.set_modified(SystemTime::now());
        Some(EntryFile { file, data_start, len })
    }

    /// Reads an entry through and says whether it is whole. `None` when
    /// there is no such entry. One that is not whole is removed.
    pub fn verify(&self, key: &str) -> Option<bool> {
        let path = self.path(key);
        let file = File::open(&path).ok()?;
        let head = header(self.version, key);
        let mut start = vec![0u8; head.len() + SEAL];
        if read_at(&file, 0, &mut start).ok()? != start.len() || !start.starts_with(&head) {
            return None;
        }
        let word = |at: usize| u64::from_le_bytes(start[at..at + 8].try_into().unwrap_or([0; 8]));
        let (len, sum) = (word(head.len()), word(head.len() + 8));
        let whole = file.metadata().is_ok_and(|m| m.len() == start.len() as u64 + len)
            && sum_of(&file, start.len() as u64, len).is_ok_and(|found| found == sum);
        if !whole {
            drop(file);
            let _ = fs::remove_file(&path);
            self.damaged.fetch_add(1, Ordering::Relaxed);
        }
        Some(whole)
    }

    /// Starts an entry that will be written a piece at a time.
    pub(crate) fn begin(&self, key: &str) -> std::io::Result<Unsealed> {
        let final_path = self.path(key);
        let parent = final_path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        let made = fs::create_dir_all(parent).and_then(|()| {
            let path = final_path.with_extension(format!(
                "{}-{}.{TMP_EXT}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            let file = File::options().read(true).write(true).create_new(true).open(&path)?;
            Ok(Unsealed { file, path, data_start: (header(self.version, key).len() + SEAL) as u64 })
        });
        if made.is_err() {
            self.write_failures.fetch_add(1, Ordering::Relaxed);
        }
        made
    }

    fn part_path(&self, key: &str) -> PathBuf {
        self.path(key).with_extension(PART_EXT)
    }

    /// Keeps an unfinished piece-at-a-time entry, with what is known of
    /// it, for [`Namespace::resume`] to take up another time. Returns
    /// false, and removes it, if that could not be done.
    pub(crate) fn set_aside(&self, key: &str, entry: &Unsealed, partial: &Partial) -> bool {
        let kept = (|| -> std::io::Result<()> {
            let have: Vec<[u64; 2]> = partial.have.iter().map(|r| [r.start, r.end]).collect();
            let note = serde_json::json!({"key": key, "len": partial.len, "have": have, "validator": partial.validator});
            let mut tail = note.to_string().into_bytes();
            let note_len = tail.len() as u64;
            tail.extend_from_slice(&note_len.to_le_bytes());
            tail.extend_from_slice(PART_MAGIC);
            // The note goes after the data, where the whole would end.
            let end = entry.data_start + partial.len;
            entry.file.set_len(end)?;
            write_at(&entry.file, end, &tail)?;
            entry.file.sync_data()?;
            fs::rename(&entry.path, self.part_path(key))
        })();
        if kept.is_err() {
            let _ = fs::remove_file(&entry.path);
        }
        kept.is_ok()
    }

    /// Takes up a download of `key` that was set aside, if there is one:
    /// the entry to go on writing, and what is in it. Only one caller
    /// gets it.
    pub(crate) fn resume(&self, key: &str) -> Option<(Unsealed, Partial)> {
        let part = self.part_path(key);
        // Out of the way first, so that nobody else takes it up as well.
        let path =
            part.with_extension(format!("{}-{}.{TMP_EXT}", std::process::id(), SERIAL.fetch_add(1, Ordering::Relaxed)));
        fs::rename(&part, &path).ok()?;
        let data_start = (header(self.version, key).len() + SEAL) as u64;
        let taken = (|| -> Option<(File, Partial)> {
            let file = File::options().read(true).write(true).open(&path).ok()?;
            let size = file.metadata().ok()?.len();
            let mut end = [0u8; 12];
            if size < 12 || read_at(&file, size - 12, &mut end).ok()? != 12 || &end[8..] != PART_MAGIC {
                return None;
            }
            let note_len = u64::from_le_bytes(end[..8].try_into().ok()?);
            let note_at = size.checked_sub(12 + note_len)?;
            let mut note = vec![0u8; usize::try_from(note_len).ok().filter(|&n| n < 1 << 20)?];
            if read_at(&file, note_at, &mut note).ok()? != note.len() {
                return None;
            }
            let note: serde_json::Value = serde_json::from_slice(&note).ok()?;
            let len = note["len"].as_u64()?;
            if note["key"].as_str()? != key || note_at != data_start + len {
                return None;
            }
            let mut have = Vec::new();
            for range in note["have"].as_array()? {
                let (start, end) = (range[0].as_u64()?, range[1].as_u64()?);
                // In order, apart, and within the file: or it is not ours.
                if start >= end || end > len || have.last().is_some_and(|last: &std::ops::Range<u64>| start <= last.end) {
                    return None;
                }
                have.push(start..end);
            }
            file.set_len(data_start + len).ok()?;
            let _ = file.set_modified(SystemTime::now());
            Some((file, Partial { len, have, validator: note["validator"].as_str()?.to_string() }))
        })();
        match taken {
            Some((file, partial)) => Some((Unsealed { file, path, data_start }, partial)),
            None => {
                let _ = fs::remove_file(&path);
                self.damaged.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Puts a finished piece-at-a-time entry of `len` bytes of data into
    /// the cache under `key`. Returns false, and removes it, if that
    /// could not be done.
    pub(crate) fn seal(&self, key: &str, entry: &Unsealed, len: u64) -> bool {
        let sealed = (|| -> std::io::Result<()> {
            entry.file.set_len(entry.data_start + len)?;
            let sum = sum_of(&entry.file, entry.data_start, len)?;
            let mut head = header(self.version, key);
            head.extend_from_slice(&len.to_le_bytes());
            head.extend_from_slice(&sum.to_le_bytes());
            write_at(&entry.file, 0, &head)?;
            entry.file.sync_data()?;
            fs::rename(&entry.path, self.path(key))
        })();
        if sealed.is_err() {
            let _ = fs::remove_file(&entry.path);
            self.write_failures.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        self.wrote(len);
        true
    }

    /// Counts what was written and sweeps when it has been enough.
    fn wrote(&self, bytes: u64) {
        // Sweeping scans the directory, so do it only after a fair amount
        // has been written, not on every put; and at the first, as a
        // program that never runs for long would not get to it otherwise.
        let enough = match self.keeps() {
            Keep::Everything => NEVER_SWEPT,
            Keep::Bytes(budget) => (budget / 16).max(1),
            Keep::Fitting => FITTING_STEP,
        };
        let since = self.written.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if since >= enough {
            if since >= NEVER_SWEPT {
                self.tag();
            }
            self.sweep();
        }
    }

    /// Marks the whole store as a cache.
    fn tag(&self) {
        let Some(root) = self.dir.parent() else { return };
        if let Ok(mut file) = File::options().write(true).create_new(true).open(root.join(TAG_NAME)) {
            let _ = file.write_all(TAG.as_bytes());
        }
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
        self.wrote(data.len() as u64);
        true
    }

    pub fn remove(&self, key: &str) -> bool {
        self.contains(key) && fs::remove_file(self.path(key)).is_ok()
    }

    /// Removes what was set aside of an entry that is not wanted after all.
    #[cfg(feature = "net")]
    pub(crate) fn remove_part(&self, key: &str) {
        let _ = fs::remove_file(self.part_path(key));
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
                if !is_entry && path.extension().is_none_or(|e| e != TMP_EXT && e != PART_EXT) {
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
            } else if path.extension().is_some_and(|e| e == PART_EXT) {
                now.duration_since(used).is_ok_and(|age| age.as_secs() > PART_KEPT_FOR)
            } else {
                // A temporary file still being written is recent; leave it.
                now.duration_since(used).is_ok_and(|age| age.as_secs() > 3600)
            };
            if stale {
                if fs::remove_file(&path).is_ok() {
                    freed += len;
                }
            } else if is_entry || path.extension().is_some_and(|e| e == PART_EXT) {
                // What was set aside counts against the budget and goes
                // like anything else when it has not been used for longest.
                live.push((path, len, used));
            }
        }
        let mut total: u64 = live.iter().map(|e| e.1).sum();
        let budget = match self.keeps() {
            Keep::Everything => None,
            Keep::Bytes(bytes) => Some(bytes),
            Keep::Fitting => Some(fitting(total, free_space(&self.dir), QUOTA.load(Ordering::Relaxed))),
        };
        if let Some(budget) = budget {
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
    fn what_is_kept_goes_by_the_disk() {
        const G: u64 = 1 << 30;
        assert_eq!(fitting(0, Some(100 * G), 0), 2 * G);
        // What is held counts as room, or it would shrink as it fills.
        assert_eq!(fitting(G, Some(9 * G), 0), G);
        assert_eq!(fitting(0, Some(2 * G), 0), FITTING_LEAST);
        // Nearly full: what the system would have us keep, if that is enough.
        assert_eq!(fitting(2 * G, Some(G / 2), 512 << 20), 512 << 20);
        assert_eq!(fitting(2 * G, Some(G / 2), 64 << 20), FITTING_LEAST);
        assert_eq!(fitting(2 * G, Some(G / 2), 0), FITTING_LEAST);
        assert_eq!(fitting(0, Some(100 * G), 64 << 20), 2 * G);
        assert!(free_space(&std::env::temp_dir()).is_some_and(|free| free > 0));
    }

    #[test]
    fn the_first_write_of_a_run_puts_things_in_order() {
        let store = temp("first");
        store.namespace("audio", 1, None).put("old", &[0; 4000]);
        assert!(fs::read_to_string(store.root().join(TAG_NAME)).unwrap().starts_with("Signature: 8a477f597d28d172789f06886806bc55"));
        std::thread::sleep(Duration::from_millis(20));
        // Far less than a sixteenth of the budget.
        let ns = store.namespace("audio", 1, Some(4050));
        assert!(ns.put("new", &[0; 100]));
        assert!(!ns.contains("old") && ns.contains("new"));
        // And again when less is to be kept.
        ns.set_keep(Keep::Bytes(250));
        std::thread::sleep(Duration::from_millis(20));
        ns.put("newest", &[0; 100]);
        assert!(ns.contains("newest") && !ns.contains("new"));
        let _ = fs::remove_dir_all(store.root());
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
