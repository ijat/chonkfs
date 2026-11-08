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

/// An image in a regular file, held under an advisory lock (`flock`) for as
/// long as this value lives: exclusive when writable, shared when read-only.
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

#[cfg(unix)]
impl Backing for FileBacking {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, buf, offset)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(&self.file, data, offset)
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync(&self) -> io::Result<()> {
        let _span = tracing::trace_span!("store.full_fsync").entered();
        // Spelled out rather than relying on std's `sync_all` (which does the
        // same today) because crash safety depends on it.
        #[cfg(target_vendor = "apple")]
        {
            rustix::fs::fcntl_fullfsync(&self.file)?;
            Ok(())
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            self.file.sync_all()
        }
    }

    fn host_space(&self) -> io::Result<Option<HostSpace>> {
        let v = rustix::fs::fstatvfs(&self.file)?;
        // Block counts are in units of `f_frsize`.
        let bytes = |blocks: u64| blocks.saturating_mul(v.f_frsize);
        Ok(Some(HostSpace {
            total: bytes(v.f_blocks),
            free: bytes(v.f_bfree),
            avail: bytes(v.f_bavail),
        }))
    }
}
