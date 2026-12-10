//! The App's log: `tracing` events appended to `~/Library/Logs/chonkfs/app.log`
//! (D46), beside the logs of the volumes it mounts.
//!
//! The file is cut to nothing at start when it has grown past [`MAX_BYTES`], so
//! it needs no rotation. Nothing here reads the environment, and the App logs
//! no environment or configuration values.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Mutex;

use tracing::Level;

use crate::config::Paths;
use crate::platform;

/// The size over which the log is emptied at the next start (1 MiB).
pub const MAX_BYTES: u64 = 1024 * 1024;

/// The log file's mode: it can name the user's image paths (D47).
const FILE_MODE: u32 = 0o600;

/// Why the log couldn't be opened.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    /// The folder or the file couldn't be created or opened.
    #[error("can't open the log {path}: {source}")]
    Open {
        /// The log file.
        path: String,
        /// What failed.
        #[source]
        source: io::Error,
    },
}

/// Opens `file` in `dir` for appending (creating both), emptying it first when
/// it is over [`MAX_BYTES`].
///
/// # Errors
/// [`LogError::Open`] when the folder or file can't be made or opened.
pub fn open(dir: &Path, file: &Path) -> Result<File, LogError> {
    let err = |source| LogError::Open {
        path: file.display().to_string(),
        source,
    };
    std::fs::create_dir_all(dir).map_err(err)?;
    // Emptied through a plain write handle: an append handle can't be
    // truncated on Windows (it has no write-data access).
    if std::fs::metadata(file).is_ok_and(|m| m.len() > MAX_BYTES) {
        OpenOptions::new()
            .write(true)
            .open(file)
            .and_then(|f| f.set_len(0))
            .map_err(err)?;
    }
    platform::with_mode(
        OpenOptions::new().create(true).append(true).truncate(false),
        FILE_MODE,
    )
    .open(file)
    .map_err(err)
}

/// Sends `tracing` events at info and above to the log under `paths`. Call once.
///
/// # Errors
/// [`LogError::Open`] when the log can't be opened; the App then runs without
/// one.
pub fn init(paths: &Paths) -> Result<(), LogError> {
    let file = open(&paths.logs_dir, &paths.log_file)?;
    // Only fails when a subscriber is already set, which then keeps its own
    // output; the App has no other.
    let _ = tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_ansi(false)
        .with_writer(Mutex::new(file))
        .try_init();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn the_log_is_appended_to() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("Logs/chonkfs");
        let file = dir.join("app.log");
        writeln!(open(&dir, &file).expect("open"), "one").expect("write");
        writeln!(open(&dir, &file).expect("reopen"), "two").expect("write");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "one\ntwo\n");
    }

    // only-on: macos, linux: file modes are Unix permission bits; Windows has none (plan A5)
    #[cfg(unix)]
    #[test]
    fn the_log_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("Logs/chonkfs/app.log");
        drop(open(file.parent().expect("parent"), &file).expect("open"));
        let mode = std::fs::metadata(&file).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_log_over_the_limit_is_emptied_at_start_and_one_at_the_limit_is_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("app.log");
        std::fs::write(&file, vec![b'x'; MAX_BYTES as usize]).expect("write");
        drop(open(tmp.path(), &file).expect("open at the limit"));
        assert_eq!(std::fs::metadata(&file).expect("meta").len(), MAX_BYTES);
        std::fs::write(&file, vec![b'x'; MAX_BYTES as usize + 1]).expect("write");
        let mut f = open(tmp.path(), &file).expect("open over the limit");
        assert_eq!(std::fs::metadata(&file).expect("meta").len(), 0);
        f.write_all(b"fresh\n").expect("write");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "fresh\n");
    }

    #[test]
    fn an_unopenable_log_is_an_error_naming_the_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("file");
        std::fs::write(&blocker, b"x").expect("write");
        let log = blocker.join("dir").join("app.log");
        let err = open(&blocker.join("dir"), &log).expect_err("fails");
        assert!(
            err.to_string().contains(&log.display().to_string()),
            "{err}"
        );
    }
}
