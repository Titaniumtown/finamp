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
}

impl Cursor {
    pub fn new(source: Box<dyn ByteSource>) -> Self {
        Self { source, at: 0 }
    }
}

impl Read for Cursor {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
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
            SeekFrom::End(d) => match self.source.len() {
                Some(len) => len.checked_add_signed(d),
                None => return Err(io::Error::new(io::ErrorKind::Unsupported, "length unknown")),
            },
        };
        let target =
            target.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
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
        self.source.len()
    }
}
