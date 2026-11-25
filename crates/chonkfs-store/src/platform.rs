//! What differs per operating system in positional file I/O, making data
//! durable and asking the host volume for its free space.

use std::fs::File;
use std::io;

use crate::backing::HostSpace;

/// Flushes `file` all the way to stable storage. macOS needs `F_FULLFSYNC`:
/// its plain `fsync` stops at the drive's cache (CLAUDE.md, durability).
/// Spelled out rather than relying on std's `sync_all` (which does the same
/// today) because crash safety depends on it. Elsewhere `fsync` (Linux) or
/// `FlushFileBuffers` (Windows), both what `sync_all` calls, is the full flush.
#[cfg(target_vendor = "apple")]
pub(crate) fn durable_sync(file: &File) -> io::Result<()> {
    rustix::fs::fcntl_fullfsync(file)?;
    Ok(())
}

/// As the macOS one: here `sync_all` is the full flush.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn durable_sync(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Reads exactly `buf.len()` bytes at `offset`; end of file before `buf` is
/// full is [`io::ErrorKind::UnexpectedEof`].
#[cfg(unix)]
pub(crate) fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

/// Writes all of `data` at `offset`, growing the file if needed.
#[cfg(unix)]
pub(crate) fn write_all_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, data, offset)
}

/// Reads exactly `buf.len()` bytes at `offset`; end of file before `buf` is
/// full is [`io::ErrorKind::UnexpectedEof`], as on Unix. `seek_read` may
/// return short and moves the file cursor, which nothing here relies on.
#[cfg(windows)]
pub(crate) fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes all of `data` at `offset`, growing the file if needed; a write of
/// zero bytes is [`io::ErrorKind::WriteZero`], as on Unix. `seek_write` may
/// return short and moves the file cursor, which nothing here relies on.
#[cfg(windows)]
pub(crate) fn write_all_at(file: &File, mut data: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        match file.seek_write(data, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => {
                data = &data[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Free space on the volume holding `file`, from `fstatvfs`.
#[cfg(unix)]
pub(crate) fn host_space(file: &File) -> io::Result<Option<HostSpace>> {
    let v = rustix::fs::fstatvfs(file)?;
    // Block counts are in units of `f_frsize`.
    let bytes = |blocks: u64| blocks.saturating_mul(v.f_frsize);
    Ok(Some(HostSpace {
        total: bytes(v.f_blocks),
        free: bytes(v.f_bfree),
        avail: bytes(v.f_bavail),
    }))
}

/// Free space on the volume holding `file`, from `GetDiskFreeSpaceExW`
/// (`chonkfs-win32`). A drive Dokany serves reports it as its own free space,
/// and Explorer refuses a copy that doesn't fit, so "unknown" would read as a
/// full disk.
#[cfg(windows)]
pub(crate) fn host_space(file: &File) -> io::Result<Option<HostSpace>> {
    let space = chonkfs_win32::space_of_file(file)?;
    Ok(Some(HostSpace {
        total: space.total,
        free: space.free,
        avail: space.avail,
    }))
}
