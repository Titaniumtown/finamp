//! Where a track's bytes come from.
//!
//! The decoder reads through [`ByteSource`], so a track can come from a
//! file, from memory, or later from a cache that is still being filled over
//! the network, without the decoder knowing which.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

use symphonia::core::io::MediaSource;

/// Random access to the bytes of one track.
pub trait ByteSource: Send + Sync {
    /// The total length in bytes, when it is known.
    fn len(&self) -> Option<u64>;

    /// Reads into `buf` from `offset` and returns how many bytes were read;
    /// zero means the end. May wait for bytes that have not arrived yet.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

    /// How many bytes from `offset` on can be read without waiting.
    fn ready(&self, offset: u64) -> u64 {
        self.len().map_or(u64::MAX, |len| len.saturating_sub(offset))
    }

    /// Tells the source that reading will continue from `offset`, so one
    /// that fetches its bytes can start on that part.
    fn expect(&mut self, _offset: u64) {}
}

/// A file on disk.
pub struct FileBytes {
    file: File,
    len: u64,
    /// Where the file's own cursor is, to seek only when a read is elsewhere.
    at: u64,
}

impl FileBytes {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self { file, len, at: 0 })
    }
}

impl ByteSource for FileBytes {
    fn len(&self) -> Option<u64> {
        Some(self.len)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset != self.at {
            self.file.seek(SeekFrom::Start(offset))?;
            self.at = offset;
        }
        let n = self.file.read(buf)?;
        self.at += n as u64;
        Ok(n)
    }
}

/// A whole track in the cache.
impl ByteSource for crate::store::EntryFile {
    fn len(&self) -> Option<u64> {
        Some(crate::store::EntryFile::len(self))
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        crate::store::EntryFile::read_at(self, offset, buf)
    }
}

/// A track held in memory.
pub struct MemoryBytes(pub Arc<[u8]>);

impl ByteSource for MemoryBytes {
    fn len(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let from = (offset as usize).min(self.0.len());
        let n = buf.len().min(self.0.len() - from);
        buf[..n].copy_from_slice(&self.0[from..from + n]);
        Ok(n)
    }
}

/// A byte source that can be handed to more than one reader, one after
/// the other: for starting a file over with a fresh reader.
#[derive(Clone)]
pub(crate) struct SharedBytes(Arc<std::sync::Mutex<Box<dyn ByteSource>>>);

impl SharedBytes {
    pub fn new(source: Box<dyn ByteSource>) -> Self {
        Self(Arc::new(std::sync::Mutex::new(source)))
    }
}

impl ByteSource for SharedBytes {
    fn len(&self) -> Option<u64> {
        self.0.lock().ok().and_then(|s| s.len())
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.lock() {
            Ok(mut s) => s.read_at(offset, buf),
            Err(_) => Err(io::Error::other("the byte source failed earlier")),
        }
    }

    fn ready(&self, offset: u64) -> u64 {
        self.0.lock().map_or(0, |s| s.ready(offset))
    }

    fn expect(&mut self, offset: u64) {
        if let Ok(mut s) = self.0.lock() {
            s.expect(offset);
        }
    }
}

/// A [`ByteSource`] with a cursor, as the container readers want it.
pub(crate) struct Cursor {
    source: Box<dyn ByteSource>,
    at: u64,
    /// The next question about the length is answered "unknown".
    shy: std::sync::atomic::AtomicBool,
    /// Every question about the length is.
    hidden: bool,
    skim: Option<Skim>,
}

/// A stretch of the file a container reader only passes over on its way
/// to what is behind it: the audio of an MP4 file whose index is at the
/// end. The reader "skips" it by reading the last 64 kB of it, which for
/// a file that is still arriving is a request for audio that is not
/// wanted yet. While skimming, reads in the stretch that would have to
/// wait are answered with zeros instead.
pub(crate) struct Skim {
    pub from: u64,
    pub to: u64,
    /// Set when the skimming is over: when the reader, having passed
    /// over the stretch, goes back to before it to start for real; or
    /// by whoever made the cursor.
    pub over: Arc<std::sync::atomic::AtomicBool>,
    /// Set when zeros were handed out.
    pub used: Arc<std::sync::atomic::AtomicBool>,
}

/// Tags at the very end of a file (ID3v1, APE) are within this of it.
const TAIL_TAGS: u64 = 1024;

impl Cursor {
    /// A cursor that never says how long the file is. A reader given
    /// this plays the file from its start like any other, but does not
    /// go to its end to see how long the track is, and cannot seek.
    pub fn without_length(source: Box<dyn ByteSource>) -> Self {
        Self { source, at: 0, shy: std::sync::atomic::AtomicBool::new(false), hidden: true, skim: None }
    }

    /// For handing to the format probe. The probe's first act, when it
    /// is told how long the file is, is to look for tags at its end. For
    /// a file that is still arriving that look is a request to the far
    /// end of it, and another to come back, before a note is played. So
    /// when the end is not there yet, the first question about the
    /// length, which is the probe's, goes unanswered; the format reader
    /// that asks next is told. Tags at the end of such a file go unread.
    pub fn for_probing(source: Box<dyn ByteSource>) -> Self {
        let end_missing = source.len().is_some_and(|len| {
            let tail = len.min(TAIL_TAGS);
            source.ready(len - tail) < tail
        });
        Self { source, at: 0, shy: std::sync::atomic::AtomicBool::new(end_missing), hidden: false, skim: None }
    }

    /// A cursor that keeps nothing back: the probe will go to the end
    /// of the file for tags, whether or not that has arrived.
    pub fn plain(source: Box<dyn ByteSource>) -> Self {
        Self { source, at: 0, shy: std::sync::atomic::AtomicBool::new(false), hidden: false, skim: None }
    }

    pub fn skimming(mut self, skim: Skim) -> Self {
        self.skim = Some(skim);
        self
    }
}

impl Read for Cursor {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(skim) = self.skim.as_ref().filter(|s| !s.over.load(Relaxed)) {
            if self.at >= skim.from && self.at < skim.to && self.source.ready(self.at) == 0 {
                let n = buf.len().min((skim.to - self.at) as usize);
                buf[..n].fill(0);
                self.at += n as u64;
                skim.used.store(true, Relaxed);
                return Ok(n);
            }
        }
        let n = self.source.read_at(self.at, buf)?;
        self.at += n as u64;
        Ok(n)
    }
}

impl Seek for Cursor {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.at.checked_add_signed(d),
            SeekFrom::End(d) => match self.source.len().filter(|_| !self.hidden) {
                Some(len) => len.checked_add_signed(d),
                None => return Err(io::Error::new(io::ErrorKind::Unsupported, "length unknown")),
            },
        };
        let target =
            target.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        if let Some(skim) = self.skim.as_ref() {
            use std::sync::atomic::Ordering::Relaxed;
            if target < skim.from && skim.used.load(Relaxed) {
                skim.over.store(true, Relaxed);
            }
        }
        if target != self.at {
            self.at = target;
            self.source.expect(target);
        }
        Ok(target)
    }
}

impl MediaSource for Cursor {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        if self.hidden || self.shy.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return None;
        }
        self.source.len()
    }
}
