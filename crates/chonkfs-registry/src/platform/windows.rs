//! Windows: the registry under `%LOCALAPPDATA%\chonkfs` (plan D4), no
//! no default mount point (M6 D4: a drive letter is always named), the drive
//! letter and case rules of paths, and liveness from a sidecar lock (plan D2).
//!
//! A Windows lock is mandatory: an entry locked whole couldn't be read while
//! its daemon lives (r5 L-A). So the entry `<id>.mount` is never locked; the
//! empty `<id>.lock` beside it is created first, locked exclusively for the
//! daemon's life and removed after the entry. The lock dies with its process
//! (r5 L-C: free again within 6 ms of `TerminateProcess`), so the pid is not
//! consulted. Only std locks are used: the registry stays free of `unsafe`.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Component, Path, PathBuf, Prefix};

use crate::Error;
use crate::entry::{Liveness, Release};

/// Suffix of an entry's sidecar lock file.
const LOCK_SUFFIX: &str = "lock";

/// The per-user root from the value of `LOCALAPPDATA`: it counts only if set,
/// non-empty and absolute; there is no fallback (plan D4). Takes the value so
/// the rule is testable without touching the process environment.
pub(crate) fn local_app_data_from(value: Option<&OsStr>) -> Result<PathBuf, Error> {
    match value.map(Path::new) {
        Some(dir) if dir.is_absolute() => Ok(dir.to_path_buf()),
        _ => Err(Error::StateRootNotSet {
            variable: "LOCALAPPDATA",
        }),
    }
}

/// `%LOCALAPPDATA%`, checked by [`local_app_data_from`].
pub(crate) fn state_root() -> Result<PathBuf, Error> {
    local_app_data_from(std::env::var_os("LOCALAPPDATA").as_deref())
}

/// `<root>\chonkfs\mounts`.
pub(crate) fn mounts_dir_in(root: &Path) -> PathBuf {
    root.join("chonkfs").join("mounts")
}

/// `<root>\chonkfs\logs`, where background mounts log.
pub(crate) fn logs_dir_in(root: &Path) -> PathBuf {
    root.join("chonkfs").join("logs")
}

/// As [`mounts_dir_in`]: the root already is the environment's answer.
pub(crate) fn mounts_dir(root: &Path) -> PathBuf {
    mounts_dir_in(root)
}

/// As [`logs_dir_in`].
pub(crate) fn logs_dir(root: &Path) -> PathBuf {
    logs_dir_in(root)
}

/// No default mount point on Windows: the drive letter is always named, as on
/// Linux (a default letter would be a surprise; M6 D4).
pub(crate) fn default_mountpoint(_name: &str) -> Option<PathBuf> {
    None
}

/// The sidecar lock file of the entry at `path`.
fn sidecar(path: &Path) -> PathBuf {
    path.with_extension(LOCK_SUFFIX)
}

/// Creates and locks the sidecar, then writes `text` to `tmp` and renames it
/// to `path`. Any failure removes what this call created, so no entry exists
/// without a locked sidecar while its daemon lives. Returns the sidecar,
/// locked until it is dropped.
pub(crate) fn register(tmp: &Path, path: &Path, text: &str) -> Result<fs::File, Error> {
    let lock_path = sidecar(path);
    // `create_new`: a sidecar of the same name (an orphan, or a squatter) is
    // never adopted; ids are unique per process start.
    let lock = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .map_err(|e| Error::io("create", &lock_path, e))?;
    // A file this call just created: the lock can't be contended.
    if let Err(e) = lock.try_lock() {
        let _ = fs::remove_file(&lock_path);
        return Err(Error::io("create", &lock_path, io::Error::from(e)));
    }
    let res = (|| -> io::Result<()> {
        let mut f = fs::File::create(tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(tmp, path)
    })();
    match res {
        Ok(()) => Ok(lock),
        Err(e) => {
            let _ = fs::remove_file(tmp);
            // Removed while still locked, then released: no prober ever sees
            // this sidecar free while it exists.
            let _ = fs::remove_file(&lock_path);
            drop(lock);
            Err(Error::io("write", path, e))
        }
    }
}

/// The entry is already removed: removes the sidecar, then releases its lock.
/// A sidecar that can't be removed is only a warning: with its lock released
/// it is an orphan, which `list` ignores.
pub(crate) fn release(lock: fs::File, path: &Path) {
    let lock_path = sidecar(path);
    match fs::remove_file(&lock_path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            tracing::warn!(path = %lock_path.display(), error = %e, "can't remove mount entry lock");
        }
        _ => {}
    }
    drop(lock);
}

/// Removes a stale entry's sidecar; already gone is fine.
pub(crate) fn remove_stale_lock(path: &Path) -> Result<(), Error> {
    let lock_path = sidecar(path);
    match fs::remove_file(&lock_path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", lock_path, e)),
        _ => Ok(()),
    }
}

/// Alive when the sidecar of the entry at `path` is held. Read from the
/// sidecar only; `_pid` and `_file` (the open entry) are not consulted.
pub(crate) fn liveness(_pid: i32, _file: &fs::File, path: &Path) -> Liveness {
    let lock_path = sidecar(path);
    let file = match fs::File::open(&lock_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Liveness::Gone,
        Err(e) => {
            tracing::warn!(path = %lock_path.display(), error = %e, "can't open mount entry lock; treating it as gone");
            return Liveness::Gone;
        }
        Ok(file) => file,
    };
    // Shared, so concurrent probes never contend with each other, only with
    // the daemon's exclusive lock. Released when `file` is dropped.
    match file.try_lock_shared() {
        Ok(()) => Liveness::Gone,
        Err(fs::TryLockError::WouldBlock) => Liveness::Alive,
        // Gone is the safe verdict, as on Unix.
        Err(fs::TryLockError::Error(e)) => {
            tracing::warn!(path = %lock_path.display(), error = %e, "can't probe mount entry lock; treating it as gone");
            Liveness::Gone
        }
    }
}

/// One look at the sidecar of the entry at `path`: `None` while its daemon
/// holds it, else how the registration ended. The daemon removes the entry
/// before the sidecar and the sidecar before releasing it, so once the
/// sidecar is free or gone the entry tells: gone means a clean close.
pub(crate) fn probe_release(path: &Path) -> Option<Release> {
    let lock_path = sidecar(path);
    let file = match fs::File::open(&lock_path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(entry_tells(path)),
        Err(e) => {
            tracing::warn!(path = %lock_path.display(), error = %e, "can't open mount entry lock");
            return Some(Release::NotConfirmed);
        }
        Ok(file) => file,
    };
    match file.try_lock_shared() {
        Err(fs::TryLockError::WouldBlock) => None,
        Err(fs::TryLockError::Error(e)) => {
            tracing::warn!(path = %lock_path.display(), error = %e, "can't probe mount entry lock");
            Some(Release::NotConfirmed)
        }
        Ok(()) => Some(entry_tells(path)),
    }
}

/// With the sidecar released: `Closed` if the entry is gone, else
/// `NotConfirmed` (also when its state can't be read).
fn entry_tells(path: &Path) -> Release {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Release::Closed,
        _ => Release::NotConfirmed,
    }
}

/// The mount point `X:\` for a path that is one ASCII letter, a colon and at
/// most one separator (`X:`, `x:`, `X:\`, `X:/`); `None` for any other text,
/// including a path with more after the root. The letter is upper-cased.
/// Spelling only: `std::path::absolute("X:")` would give the *current
/// directory* on drive X, and a canonicalisation would ask the file system.
pub(crate) fn drive_root(path: &Path) -> Option<PathBuf> {
    let (&letter, rest) = path.to_str()?.as_bytes().split_first()?;
    if !letter.is_ascii_alphabetic() || !matches!(rest, b":" | b":\\" | b":/") {
        return None;
    }
    Some(PathBuf::from(format!(
        "{}:\\",
        char::from(letter.to_ascii_uppercase())
    )))
}

/// Whether `a` and `b` name the same place on a case-insensitive file system:
/// equal after Unicode upper-casing of both texts. A path that is not valid
/// Unicode is compared exactly (a registered path always is valid Unicode).
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => a.to_uppercase() == b.to_uppercase(),
        _ => a == b,
    }
}

/// `path` with a verbatim disk prefix `\\?\X:\` (what `canonicalize` returns)
/// turned into `X:\`, the spelling users type and other tools print. Any
/// other verbatim form (`\\?\UNC\…`, `\\?\Volume{…}`) has no such plain
/// spelling and is kept as is.
pub(crate) fn plain(path: PathBuf) -> PathBuf {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return path;
    };
    let Prefix::VerbatimDisk(letter) = prefix.kind() else {
        return path;
    };
    let mut out = PathBuf::from(format!("{}:\\", char::from(letter)));
    out.extend(parts.filter(|c| !matches!(c, Component::RootDir)));
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;

    use super::*;

    #[test]
    fn local_app_data_must_be_set_non_empty_and_absolute() {
        for value in [None, Some(""), Some("rel\\dir"), Some("\\no-drive")] {
            let err = local_app_data_from(value.map(OsStr::new)).unwrap_err();
            assert!(
                matches!(
                    err,
                    Error::StateRootNotSet {
                        variable: "LOCALAPPDATA"
                    }
                ),
                "{value:?}: {err}"
            );
            assert!(err.to_string().contains("LOCALAPPDATA"), "{err}");
        }
        assert_eq!(
            local_app_data_from(Some(OsStr::new("C:\\Users\\u\\AppData\\Local"))).ok(),
            Some(PathBuf::from("C:\\Users\\u\\AppData\\Local"))
        );
    }

    #[test]
    fn the_places_are_under_chonkfs_in_the_root() {
        let root = Path::new("C:\\Users\\u\\AppData\\Local");
        assert_eq!(
            mounts_dir_in(root),
            Path::new("C:\\Users\\u\\AppData\\Local\\chonkfs\\mounts")
        );
        assert_eq!(
            logs_dir_in(root),
            Path::new("C:\\Users\\u\\AppData\\Local\\chonkfs\\logs")
        );
        assert_eq!(mounts_dir(root), mounts_dir_in(root));
        assert_eq!(logs_dir(root), logs_dir_in(root));
        assert_eq!(default_mountpoint("My Vol"), None);
    }

    #[test]
    fn only_a_verbatim_disk_prefix_is_made_plain() {
        assert_eq!(plain("\\\\?\\C:\\x\\y".into()), Path::new("C:\\x\\y"));
        assert_eq!(plain("\\\\?\\d:\\".into()), Path::new("d:\\"));
        for kept in [
            "\\\\?\\UNC\\srv\\s\\x",
            "\\\\?\\Volume{0c1d2e3f-0000-0000-0000-000000000000}\\x",
            "C:\\x",
            "\\\\srv\\s\\x",
        ] {
            assert_eq!(plain(kept.into()), Path::new(kept), "{kept}");
        }
    }

    #[test]
    fn a_drive_letter_alone_is_the_root_of_that_drive() {
        for text in ["X:", "x:", "X:\\", "x:\\", "X:/", "x:/"] {
            assert_eq!(
                drive_root(Path::new(text)),
                Some(PathBuf::from("X:\\")),
                "{text}"
            );
        }
        for text in [
            "",
            "X",
            ":",
            "1:",
            "\u{e9}:",
            "XY:",
            "X:\\a",
            "X:a",
            "X::",
            "X:\\\\",
            "X:\\.",
            "\\\\?\\X:\\",
            "\\\\srv\\s",
            "C:\\Users",
            "X: ",
        ] {
            assert_eq!(drive_root(Path::new(text)), None, "{text:?}");
        }
    }

    #[test]
    fn paths_differing_in_case_are_the_same_place() {
        assert!(same_path(
            Path::new("C:\\Users\\Me\\x.chonk"),
            Path::new("c:\\users\\ME\\X.CHONK")
        ));
        assert!(same_path(
            Path::new("C:\\caf\u{e9}"),
            Path::new("C:\\CAF\u{c9}")
        ));
        assert!(!same_path(Path::new("C:\\a"), Path::new("C:\\b")));
        assert!(!same_path(Path::new("C:\\a"), Path::new("D:\\a")));
    }

    #[test]
    fn the_sidecar_sits_beside_the_entry() {
        assert_eq!(
            sidecar(Path::new("C:\\m\\12-34.mount")),
            Path::new("C:\\m\\12-34.lock")
        );
    }
}
