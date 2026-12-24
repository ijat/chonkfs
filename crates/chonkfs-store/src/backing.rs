//! Where the bytes of an image live.
//!
//! The store talks to a [`Backing`] instead of a `File` so tests can swap in
//! a simulated disk that loses unsynced writes (see `testing`).

use std::fmt::Debug;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::error::{Result, StoreError};
use crate::platform;

/// Space on the host volume that holds an image, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostSpace {
    /// Size of the volume.
    pub total: u64,
    /// Unused space, including what only privileged processes may use.
    pub free: u64,
    /// Unused space available to this process: what an image can grow into.
    pub avail: u64,
}

/// Positional I/O on one image file.
pub trait Backing: Debug + Send + Sync {
    /// Reads exactly `buf.len()` bytes at `offset`; reading past the end is an error.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Writes all of `data` at `offset`, growing the file if needed.
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()>;
    /// Current length in bytes.
    fn len(&self) -> io::Result<u64>;
    /// Whether the backing holds no bytes at all.
    fn is_empty(&self) -> io::Result<bool> {
        Ok(self.len()? == 0)
    }
    /// Truncates or zero-extends.
    fn set_len(&self, len: u64) -> io::Result<()>;
    /// Durability barrier: when it returns, every earlier write is on stable
    /// storage. On macOS that takes `F_FULLFSYNC`; plain `fsync` only reaches
    /// the drive's cache.
    fn sync(&self) -> io::Result<()>;
    /// Free space on the volume holding the image, or `None` when the
    /// backing has no host volume (simulated disks).
    fn host_space(&self) -> io::Result<Option<HostSpace>> {
        Ok(None)
    }
}

impl<B: Backing + ?Sized> Backing for Arc<B> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        (**self).write_at(offset, data)
    }
    fn len(&self) -> io::Result<u64> {
        (**self).len()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        (**self).set_len(len)
    }
    fn sync(&self) -> io::Result<()> {
        (**self).sync()
    }
    fn host_space(&self) -> io::Result<Option<HostSpace>> {
        (**self).host_space()
    }
}

/// Lets a store hand its backing (and the lock a [`FileBacking`] holds) to
/// the next store opened on it; see [`Store::into_backing`](crate::Store::into_backing).
impl<B: Backing + ?Sized> Backing for Box<B> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        (**self).read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        (**self).write_at(offset, data)
    }
    fn len(&self) -> io::Result<u64> {
        (**self).len()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        (**self).set_len(len)
    }
    fn sync(&self) -> io::Result<()> {
        (**self).sync()
    }
    fn host_space(&self) -> io::Result<Option<HostSpace>> {
        (**self).host_space()
    }
}

/// An image in a regular file, held under a lock (std's `File::try_lock`:
/// `flock` on Unix, `LockFileEx` on Windows) for as long as this value lives:
/// exclusive when writable, shared when read-only.
#[derive(Debug)]
pub struct FileBacking {
    file: File,
}

impl FileBacking {
    /// Creates a new, empty image file; fails if `path` exists.
    pub fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        Self::locked(file, true)
    }

    /// Opens an existing image file.
    pub fn open(path: &Path, writable: bool) -> Result<Self> {
        let file = OpenOptions::new().read(true).write(writable).open(path)?;
        Self::locked(file, writable)
    }

    /// An image file that is open already, for a caller that must use this very
    /// file whatever its path leads to by now. The lock belongs to the open
    /// file: it lasts until every handle cloned from it is closed, or one of
    /// them is unlocked.
    pub fn from_file(file: File, writable: bool) -> Result<Self> {
        Self::locked(file, writable)
    }

    fn locked(file: File, exclusive: bool) -> Result<Self> {
        let res = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match res {
            Ok(()) => Ok(Self { file }),
            Err(TryLockError::WouldBlock) => Err(StoreError::Locked),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }
}

impl Backing for FileBacking {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        platform::read_exact_at(&self.file, buf, offset)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        platform::write_all_at(&self.file, data, offset)
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync(&self) -> io::Result<()> {
        let _span = tracing::trace_span!("store.full_fsync").entered();
        platform::durable_sync(&self.file)
    }

    fn host_space(&self) -> io::Result<Option<HostSpace>> {
        platform::host_space(&self.file)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn backing() -> (tempfile::TempDir, FileBacking) {
        let dir = tempfile::tempdir().unwrap();
        let backing = FileBacking::create(&dir.path().join("a.chonk")).unwrap();
        (dir, backing)
    }

    #[test]
    fn reading_across_the_end_of_the_file_is_unexpected_eof() {
        let (_dir, b) = backing();
        b.write_at(0, &[7u8; 100]).unwrap();
        let mut buf = [0u8; 50];
        let err = b.read_at(75, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let err = b.read_at(1000, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_write_past_the_end_reads_back_equal_with_a_zero_gap() {
        let (_dir, b) = backing();
        let data: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        b.write_at(4096, &data).unwrap();
        assert_eq!(b.len().unwrap(), 4096 + 70_000);
        let mut back = vec![0u8; data.len()];
        b.read_at(4096, &mut back).unwrap();
        assert_eq!(back, data);
        let mut gap = [0xFFu8; 4096];
        b.read_at(0, &mut gap).unwrap();
        assert_eq!(gap, [0u8; 4096]);
    }

    #[test]
    fn shrinking_then_reading_past_the_new_end_is_unexpected_eof() {
        let (_dir, b) = backing();
        b.write_at(0, &[1u8; 8192]).unwrap();
        b.set_len(4096).unwrap();
        let mut buf = [0u8; 16];
        let err = b.read_at(4090, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        b.read_at(4080, &mut buf).unwrap();
        assert_eq!(buf, [1u8; 16]);
    }

    #[test]
    fn host_space_is_reported_for_a_file_on_every_os() {
        let (_dir, b) = backing();
        assert!(b.host_space().unwrap().is_some());
    }
}
