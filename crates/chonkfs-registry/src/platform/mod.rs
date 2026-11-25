//! What differs per operating system in the registry (plan D1): where its
//! files live, where a volume mounts by default, and how a daemon's entry
//! proves that the daemon is alive. Every target picks its own file; none
//! falls back to another system's places.
//!
//! The entry protocol each side provides, used by `entry`:
//! - `state_root`: the per-user root the places hang off.
//! - `register(tmp, path, text)`: publishes an entry at `path` (through the
//!   temp file `tmp`) and returns the file whose lock proves life.
//! - `release(lock, path)`: after the entry at `path` was removed, lets go of
//!   the lock (and on Windows its sidecar).
//! - `remove_stale_lock(path)`: what a stale entry leaves besides its file.
//! - `liveness(pid, file, path)` and `probe_release(path)`: the outside view.
//! - `plain(path)`: the spelling `normalize` returns for a resolved path.
//! - `drive_root(path)` and `same_path(a, b)`: the drive-letter mount point
//!   form and the case rule of path comparison (Windows only; Unix has none).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(all(unix, not(target_os = "linux")))]
mod macos;
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) use macos::*;

#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

/// The Unix entry protocol, the same on macOS and Linux (C6): the entry file
/// itself is `flock`ed exclusively for the daemon's life, and a daemon is
/// alive only if its pid exists and the lock is held.
#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::{self, ErrorKind, Write};
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};

    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};

    use crate::Error;
    use crate::entry::{Liveness, Release};

    /// `HOME`; unset or empty is an error.
    pub(crate) fn state_root() -> Result<PathBuf, Error> {
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .ok_or(Error::HomeNotSet)
    }

    /// Writes `text` to `tmp`, locks it and renames it to `path`. The
    /// returned file is the entry itself, locked until it is dropped.
    pub(crate) fn register(tmp: &Path, path: &Path, text: &str) -> Result<fs::File, Error> {
        let res = (|| -> io::Result<fs::File> {
            let mut f = fs::File::create(tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            // Locked before it gets its listed name, so no reader ever sees
            // this entry unlocked while the daemon lives. A fresh temp file
            // nobody else knows about: the lock can't be contended.
            f.try_lock().map_err(io::Error::from)?;
            fs::rename(tmp, path)?;
            Ok(f)
        })();
        res.map_err(|e| {
            let _ = fs::remove_file(tmp);
            Error::io("write", path, e)
        })
    }

    /// The entry is already removed; dropping its file releases the lock.
    pub(crate) fn release(lock: fs::File, _path: &Path) {
        drop(lock);
    }

    /// A Unix entry leaves nothing behind but its own file.
    #[allow(clippy::unnecessary_wraps)] // the Windows side can fail
    pub(crate) fn remove_stale_lock(_path: &Path) -> Result<(), Error> {
        Ok(())
    }

    /// Alive when the pid exists and the lock on `file` (the entry, already
    /// open) is held (plan D22).
    pub(crate) fn liveness(pid: i32, file: &fs::File, path: &Path) -> Liveness {
        if !pid_exists(pid) {
            return Liveness::Gone;
        }
        // A shared probe: other CLIs probing the same entry at the same moment
        // hold shared locks too, so `WouldBlock` comes only from the daemon's
        // exclusive lock (F5). Released again when `file` is dropped.
        match file.try_lock_shared() {
            Ok(()) => Liveness::Gone,
            Err(fs::TryLockError::WouldBlock) => Liveness::Alive,
            // Unexpected on a file this process just read. Gone is the safe
            // verdict: it never sends `umount` to a mount whose daemon may be
            // dead (C-DEADMOUNT); wrongly applied to a live daemon, it only
            // drops that mount's entry, and the mount still ends normally.
            Err(fs::TryLockError::Error(e)) => {
                tracing::warn!(path = %path.display(), error = %e, "can't probe mount entry; treating it as gone");
                Liveness::Gone
            }
        }
    }

    /// One look at the entry at `path`: `None` while its daemon holds it,
    /// else how the registration ended.
    pub(crate) fn probe_release(path: &Path) -> Option<Release> {
        let file = match fs::File::open(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Some(Release::Closed),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "can't open mount entry");
                return Some(Release::NotConfirmed);
            }
            Ok(file) => file,
        };
        // Shared, like `liveness`: concurrent probes never contend with each
        // other, only with the daemon's exclusive lock.
        match file.try_lock_shared() {
            Err(fs::TryLockError::WouldBlock) => None,
            Err(fs::TryLockError::Error(e)) => {
                tracing::warn!(path = %path.display(), error = %e, "can't probe mount entry");
                Some(Release::NotConfirmed)
            }
            // The daemon removes its entry *before* releasing the lock, so
            // with the lock in hand the name tells: gone (or replaced) means
            // it was removed after a clean close.
            Ok(()) => {
                let same = match (file.metadata(), fs::symlink_metadata(path)) {
                    (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
                    _ => false,
                };
                Some(if same {
                    Release::NotConfirmed
                } else {
                    Release::Closed
                })
            }
        }
    }

    /// A resolved Unix path is already plain.
    pub(crate) fn plain(path: PathBuf) -> PathBuf {
        path
    }

    /// Unix mount points are directories, never a drive letter.
    pub(crate) fn drive_root(_path: &Path) -> Option<PathBuf> {
        None
    }

    /// Unix paths are compared as written.
    pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
        a == b
    }

    /// Whether a process with this pid exists (ours or another user's).
    pub(crate) fn pid_exists(pid: i32) -> bool {
        let Some(pid) = Pid::from_raw(pid) else {
            return false;
        };
        // EPERM: it exists but belongs to someone else. Any other error is
        // unexpected; count it as existing so nothing is declared dead on a guess.
        !matches!(test_kill_process(pid), Err(Errno::SRCH))
    }
}
