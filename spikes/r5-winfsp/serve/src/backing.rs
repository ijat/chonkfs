//! A spike-local `Backing` over one image file on Windows (D2).
//!
//! The product's `FileBacking` is `cfg(unix)`; M3 owns the real port. This one is just
//! enough to serve an image: positional I/O through `seek_read` / `seek_write` (looped to
//! completion, as they may transfer less), `FlushFileBuffers` for the barrier, and the
//! share mode as the lock (no other process can open a writable image, or write to one that
//! is open read-only).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use chonkfs_store::Backing;

const FILE_SHARE_READ: u32 = 0x1;

#[derive(Debug)]
pub struct WinFileBacking {
    file: File,
}

impl WinFileBacking {
    /// Opens an existing image. Writable: exclusive (share mode 0). Read-only: others may read.
    pub fn open(path: &Path, writable: bool) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .share_mode(if writable { 0 } else { FILE_SHARE_READ })
            .open(path)?;
        Ok(Self { file })
    }
}

impl Backing for WinFileBacking {
    fn read_at(&self, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let n = self.file.seek_read(buf, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }

    fn write_at(&self, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = self.file.seek_write(data, offset)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            offset += n as u64;
            data = &data[n..];
        }
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync(&self) -> io::Result<()> {
        self.file.sync_all() // FlushFileBuffers
    }
}
