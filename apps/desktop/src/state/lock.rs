//! The single-instance lock.
//!
//! One `chonkfs.app` per user: a second launch (a double-click on another
//! image, the login item racing a manual start) must not build a second tray
//! item. The lock is an exclusive `flock` on a file in the state directory,
//! held for the life of the process. The kernel drops it when the process ends,
//! however it ends, so a crash leaves nothing to clean up.

use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// The state directory's mode (D47): it lists the user's image paths.
const DIR_MODE: u32 = 0o700;
/// The mode of the App's files (D47).
const FILE_MODE: u32 = 0o600;

/// Why the lock couldn't be taken or the state directory prepared.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// The state directory couldn't be created or made private.
    #[error("can't prepare {path}: {source}")]
    Dir {
        /// The directory.
        path: String,
        /// What failed.
        #[source]
        source: io::Error,
    },
    /// The lock file couldn't be opened or locked.
    #[error("can't take the lock {path}: {source}")]
    File {
        /// The lock file.
        path: String,
        /// What failed.
        #[source]
        source: io::Error,
    },
}

/// The lock, held until dropped.
#[derive(Debug)]
pub struct InstanceLock {
    /// Kept open: closing the file releases the lock.
    _file: File,
}

/// What asking for the lock found.
#[derive(Debug)]
pub enum Acquired {
    /// This process is the instance.
    Held(InstanceLock),
    /// Another process holds it.
    AlreadyRunning,
}

/// Creates `dir` (mode 0700, and made 0700 if it already exists) and takes the
/// lock `file` in it, without waiting.
///
/// # Errors
/// [`LockError`] when the directory or file can't be prepared; another
/// instance holding the lock is [`Acquired::AlreadyRunning`], not an error.
pub fn acquire(dir: &Path, file: &Path) -> Result<Acquired, LockError> {
    let dir_err = |source| LockError::Dir {
        path: dir.display().to_string(),
        source,
    };
    let file_err = |source| LockError::File {
        path: file.display().to_string(),
        source,
    };
    DirBuilder::new()
        .recursive(true)
        .mode(DIR_MODE)
        .create(dir)
        .map_err(dir_err)?;
    let meta = std::fs::metadata(dir).map_err(dir_err)?;
    if meta.permissions().mode() & 0o777 != DIR_MODE {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(DIR_MODE))
            .map_err(dir_err)?;
    }
    let handle = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(FILE_MODE)
        .open(file)
        .map_err(file_err)?;
    match handle.try_lock() {
        Ok(()) => Ok(Acquired::Held(InstanceLock { _file: handle })),
        Err(TryLockError::WouldBlock) => Ok(Acquired::AlreadyRunning),
        Err(TryLockError::Error(e)) => Err(file_err(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).expect("metadata").permissions().mode() & 0o777
    }

    #[test]
    fn the_first_takes_it_and_the_second_is_told_someone_runs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("a/b/app");
        let file = dir.join("lock");
        let first = acquire(&dir, &file).expect("acquire");
        let Acquired::Held(held) = first else {
            unreachable!("first acquire must hold");
        };
        assert!(matches!(
            acquire(&dir, &file).expect("second"),
            Acquired::AlreadyRunning
        ));
        drop(held);
        assert!(matches!(
            acquire(&dir, &file).expect("after release"),
            Acquired::Held(_)
        ));
    }

    #[test]
    fn the_directory_is_private_and_so_is_the_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("app");
        let file = dir.join("lock");
        let _held = acquire(&dir, &file).expect("acquire");
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&file), 0o600);
    }

    #[test]
    fn an_existing_open_directory_is_made_private() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("app");
        std::fs::create_dir(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let _held = acquire(&dir, &dir.join("lock")).expect("acquire");
        assert_eq!(mode(&dir), 0o700);
    }

    #[test]
    fn a_directory_that_cant_be_made_is_an_error_naming_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("file");
        std::fs::write(&blocker, b"x").expect("write");
        let dir = blocker.join("app");
        let err = acquire(&dir, &dir.join("lock")).expect_err("must fail");
        assert!(matches!(err, LockError::Dir { .. }));
        assert!(err.to_string().contains("file/app"), "{err}");
    }
}
