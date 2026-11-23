//! What differs per operating system in making a file's data durable.

use std::fs::File;
use std::io;

/// Flushes `file` all the way to stable storage. macOS needs `F_FULLFSYNC`:
/// its plain `fsync` stops at the drive's cache (CLAUDE.md, durability).
/// Spelled out rather than relying on std's `sync_all` (which does the same
/// today) because crash safety depends on it. Elsewhere `fsync` is the full
/// flush.
#[cfg(target_vendor = "apple")]
pub(crate) fn durable_sync(file: &File) -> io::Result<()> {
    rustix::fs::fcntl_fullfsync(file)?;
    Ok(())
}

/// As the macOS one: here `fsync` is the full flush.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn durable_sync(file: &File) -> io::Result<()> {
    file.sync_all()
}
