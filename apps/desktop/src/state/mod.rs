//! The App's persistent and cross-process state. Pure Rust, no toolkit, so it
//! builds and tests on every platform.
//!
//! The App's own files live in one directory (mode 0700, files 0600: they list
//! the user's image paths): [`images`] (the recent images and their choices),
//! and [`settings`]. This module names them and holds the two file
//! rules every one of them follows:
//!
//! - **Reading** never loses a file: one that isn't UTF-8, is over
//!   [`MAX_BYTES`] or can't be read is renamed to `<name>.unreadable-<unix s>`
//!   (never overwriting anything) and the App starts empty.
//! - **Writing** replaces the whole file atomically: a private temp file in the
//!   same directory, then a rename.
//!
//! Nothing here reads the environment; callers hand in `home` and the time.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::platform;

pub mod images;
pub mod settings;

/// The largest state file the App reads (D22); a bigger one is set aside.
pub const MAX_BYTES: usize = 1024 * 1024;

/// The mode of the App's files (D47).
pub(crate) const FILE_MODE: u32 = 0o600;

/// The state directory's mode (D47): it lists the user's image paths.
const DIR_MODE: u32 = 0o700;

/// The folder every App keeps its files in (`<home>/Library/Application
/// Support` on macOS, the `%LOCALAPPDATA%` root on Windows), and the one
/// luneui's single-instance lock lives under on macOS.
#[must_use]
pub fn support_dir(home: &Path) -> PathBuf {
    platform::support_dir(home)
}

/// The App's state directory, beside the CLI's registry (`…/chonkfs/app`).
#[must_use]
pub fn state_dir(home: &Path) -> PathBuf {
    platform::state_dir(home)
}

/// The recent-images file.
#[must_use]
pub fn images_path(home: &Path) -> PathBuf {
    state_dir(home).join("images")
}

/// The settings file.
#[must_use]
pub fn settings_path(home: &Path) -> PathBuf {
    state_dir(home).join("settings")
}

/// Why the state directory couldn't be prepared.
#[derive(Debug, thiserror::Error)]
#[error("can't prepare {path}: {source}")]
pub struct PrepareError {
    /// The directory.
    pub path: String,
    /// What failed.
    #[source]
    pub source: io::Error,
}

/// Creates the state directory `dir` (and its parents) with mode 0700, and
/// makes it 0700 if it already exists with another mode. The App calls it once
/// at start, after it has become the one running copy.
///
/// # Errors
/// [`PrepareError`] when the directory can't be created or made private.
pub fn prepare_dir(dir: &Path) -> Result<(), PrepareError> {
    let err = |source| PrepareError {
        path: dir.display().to_string(),
        source,
    };
    platform::dir_builder(DIR_MODE)
        .recursive(true)
        .create(dir)
        .map_err(err)?;
    platform::repair_dir_mode(dir, DIR_MODE).map_err(err)?;
    Ok(())
}

/// The mode a created Application Support folder gets: what the OS gives it.
const SUPPORT_DIR_MODE: u32 = 0o755;

/// Creates the Application Support folder `dir` (and its parents) when it is
/// missing, and touches nothing else: the mode of one that exists is left as it
/// is, and the App's own state directory isn't made.
///
/// luneui's single-instance service makes only its own folder inside it and
/// fails when `dir` isn't there, as on a user whose `~/Library` is new. The
/// App calls this before the service, so a second copy still writes nothing of
/// its own.
///
/// # Errors
/// [`PrepareError`] when the directory can't be created.
pub fn ensure_support_dir(dir: &Path) -> Result<(), PrepareError> {
    platform::dir_builder(SUPPORT_DIR_MODE)
        .recursive(true)
        .create(dir)
        .map_err(|source| PrepareError {
            path: dir.display().to_string(),
            source,
        })
}

/// Why a state file couldn't be written.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// The contents can't be encoded (a path with a line break or that isn't
    /// UTF-8).
    #[error(transparent)]
    Encode(#[from] chonkfs_registry::Error),
    /// A file operation failed.
    #[error("can't {what} {path}: {source}")]
    Io {
        /// The verb (`write`, `rename`).
        what: &'static str,
        /// The path acted on.
        path: String,
        /// What failed.
        #[source]
        source: io::Error,
    },
}

/// Reads a state file whole. `None` when it doesn't exist or was set aside
/// (see the module docs); the caller then starts empty.
///
/// `now` (unix seconds) names the set-aside file.
pub(crate) fn read_text(path: &Path, now: u64) -> Option<String> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "state file can't be opened");
            set_aside(path, now);
            return None;
        }
    };
    let mut bytes = Vec::new();
    if let Err(e) = (&mut file)
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
    {
        tracing::warn!(path = %path.display(), error = %e, "state file can't be read");
        set_aside(path, now);
        return None;
    }
    if bytes.len() > MAX_BYTES {
        tracing::warn!(path = %path.display(), "state file is over 1 MiB");
        set_aside(path, now);
        return None;
    }
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(_) => {
            tracing::warn!(path = %path.display(), "state file is not UTF-8");
            set_aside(path, now);
            None
        }
    }
}

/// How many names `<name>.unreadable-<now>[-n]` are tried before giving up.
const ASIDE_TRIES: u32 = 100;

/// Renames `path` to `<name>.unreadable-<now>` (with `-1`, `-2`, … when that
/// exists): a hard link, which fails instead of replacing, then the old name is
/// removed. Failure is logged; the file stays where it is and the next save
/// replaces it.
fn set_aside(path: &Path, now: u64) {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return;
    };
    for n in 0..ASIDE_TRIES {
        let suffix = if n == 0 {
            format!("{name}.unreadable-{now}")
        } else {
            format!("{name}.unreadable-{now}-{n}")
        };
        let target = path.with_file_name(suffix);
        match fs::hard_link(path, &target) {
            Ok(()) => {
                if let Err(e) = fs::remove_file(path) {
                    tracing::warn!(path = %path.display(), error = %e, "can't remove the file set aside");
                } else {
                    tracing::warn!(from = %path.display(), to = %target.display(), "state file set aside");
                }
                return;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "can't set the state file aside");
                return;
            }
        }
    }
    tracing::warn!(path = %path.display(), "no free name to set the state file aside");
}

/// Replaces `path` with `text`: a temp file in the same directory with the
/// given `mode` (not narrowed by the umask), then a rename. The directory must
/// exist. A failure leaves the old file and no temp file.
pub(crate) fn write_atomic(path: &Path, text: &str, mode: u32) -> Result<(), WriteError> {
    let io_err = |what, p: &Path, source| WriteError::Io {
        what,
        path: p.display().to_string(),
        source,
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    // A leftover from a crash: removed, so the new one is created private.
    match fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err("remove", &tmp, e)),
    }
    let written = (|| {
        let mut file = platform::with_mode(OpenOptions::new().write(true).create_new(true), mode)
            .open(&tmp)
            .map_err(|e| io_err("write", &tmp, e))?;
        platform::set_file_mode(&file, mode)
            .and_then(|()| file.write_all(text.as_bytes()))
            .and_then(|()| file.sync_all())
            .map_err(|e| io_err("write", &tmp, e))
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        io_err("rename", path, e)
    })
}

/// A path as text for a `key=value` file; an error when it isn't UTF-8 or holds
/// a line break (D28), so it can't be stored.
pub(crate) fn path_text(path: &Path) -> Result<&str, chonkfs_registry::Error> {
    let text = path
        .to_str()
        .ok_or_else(|| chonkfs_registry::Error::PathNotUtf8 { path: path.into() })?;
    if text.contains(['\n', '\r']) {
        return Err(chonkfs_registry::Error::PathLineBreak { path: path.into() });
    }
    Ok(text)
}

/// The value of a path key: `Ok(None)` when absent, the path when absolute,
/// `Err` (with why) when present but not absolute.
pub(crate) fn absolute_path(
    fields: &chonkfs_registry::kv::Fields,
    key: &str,
) -> Result<Option<PathBuf>, String> {
    match fields.get(key) {
        None => Ok(None),
        Some(v) if v.starts_with('/') || Path::new(v).is_absolute() => Ok(Some(PathBuf::from(v))),
        Some(_) => Err(format!("{key} is not an absolute path")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_path_must_be_absolute_on_this_os() {
        let get = |text: &str| {
            let fields = chonkfs_registry::kv::decode(text).expect("decode");
            absolute_path(&fields, "p")
        };
        assert_eq!(get("p=/x/y\n"), Ok(Some(PathBuf::from("/x/y"))));
        assert_eq!(get("q=1\n"), Ok(None));
        assert!(get("p=rel/x\n").is_err());
        assert!(get("p=Y:\n").is_err());
    }

    // only-on: macos, linux: a drive path is absolute on Windows only
    #[cfg(windows)]
    #[test]
    fn a_windows_drive_path_is_absolute() {
        let get = |text: &str| {
            let fields = chonkfs_registry::kv::decode(text).expect("decode");
            absolute_path(&fields, "p")
        };
        assert_eq!(
            get("p=C:\\Users\\me\\A.chonk\n"),
            Ok(Some(PathBuf::from("C:\\Users\\me\\A.chonk")))
        );
        assert_eq!(get("p=T:\\\n"), Ok(Some(PathBuf::from("T:\\"))));
        assert!(get("p=rel\\x\n").is_err());
        assert!(
            get("p=T:\n").is_err(),
            "a drive-relative path is not absolute"
        );
    }

    // only-on: windows: the macOS layout under ~/Library; the Windows twin follows
    #[cfg(unix)]
    #[test]
    fn the_paths_hang_off_the_home_dir() {
        let home = Path::new("/h");
        assert_eq!(
            state_dir(home),
            Path::new("/h/Library/Application Support/chonkfs/app")
        );
        assert_eq!(
            images_path(home),
            Path::new("/h/Library/Application Support/chonkfs/app/images")
        );
        assert_eq!(
            settings_path(home),
            Path::new("/h/Library/Application Support/chonkfs/app/settings")
        );
    }

    // only-on: macos, linux: the Windows layout under %LOCALAPPDATA%; the macOS one is the test above
    #[cfg(windows)]
    #[test]
    fn the_paths_hang_off_the_local_app_data_root() {
        let root = Path::new(r"C:\Users\u\AppData\Local");
        assert_eq!(support_dir(root), root);
        assert_eq!(
            state_dir(root),
            Path::new(r"C:\Users\u\AppData\Local\chonkfs\app")
        );
        assert_eq!(
            images_path(root),
            Path::new(r"C:\Users\u\AppData\Local\chonkfs\app\images")
        );
        assert_eq!(
            settings_path(root),
            Path::new(r"C:\Users\u\AppData\Local\chonkfs\app\settings")
        );
    }

    #[test]
    fn the_support_dir_is_made_with_its_parents_and_left_alone_after() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = support_dir(tmp.path());
        ensure_support_dir(&dir).expect("ensure");
        assert!(dir.is_dir());
        assert!(!state_dir(tmp.path()).exists(), "the state dir isn't made");
        // A second call is not an error.
        ensure_support_dir(&dir).expect("ensure again");
    }

    #[test]
    fn the_state_directory_is_made_with_its_parents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("a/b/app");
        prepare_dir(&dir).expect("prepare");
        assert!(dir.is_dir());
        // Again: nothing to do, and no error.
        prepare_dir(&dir).expect("prepare again");
    }

    #[test]
    fn a_directory_that_cant_be_made_is_an_error_naming_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blocker = tmp.path().join("file");
        fs::write(&blocker, b"x").expect("write");
        let err = prepare_dir(&blocker.join("app")).expect_err("must fail");
        let named = Path::new("file").join("app");
        assert!(
            err.to_string().contains(&named.display().to_string()),
            "{err}"
        );
    }

    #[test]
    fn a_missing_file_reads_as_nothing_and_nothing_is_set_aside() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(read_text(&tmp.path().join("images"), 5), None);
        assert_eq!(fs::read_dir(tmp.path()).expect("ls").count(), 0);
    }

    #[test]
    fn a_file_over_a_mebibyte_is_renamed_aside_not_deleted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("images");
        let big = vec![b'a'; MAX_BYTES + 1];
        fs::write(&file, &big).expect("write");
        assert_eq!(read_text(&file, 77), None);
        assert!(!file.exists());
        let aside = tmp.path().join("images.unreadable-77");
        assert_eq!(fs::read(&aside).expect("aside"), big);
    }

    #[test]
    fn a_file_of_exactly_a_mebibyte_is_read() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("images");
        fs::write(&file, vec![b'a'; MAX_BYTES]).expect("write");
        assert_eq!(read_text(&file, 1).map(|t| t.len()), Some(MAX_BYTES));
        assert!(file.exists());
    }

    #[test]
    fn a_file_that_isnt_utf8_is_set_aside_and_an_earlier_aside_is_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("settings");
        let earlier = tmp.path().join("settings.unreadable-9");
        fs::write(&earlier, b"first").expect("write");
        fs::write(&file, [0xff, 0xfe, b'\n']).expect("write");
        assert_eq!(read_text(&file, 9), None);
        assert_eq!(fs::read(&earlier).expect("read"), b"first");
        assert_eq!(
            fs::read(tmp.path().join("settings.unreadable-9-1")).expect("aside"),
            [0xff, 0xfe, b'\n']
        );
        assert!(!file.exists());
    }

    #[test]
    fn writing_is_atomic_and_leaves_no_temp_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("images");
        write_atomic(&file, "a=1\n", FILE_MODE).expect("write");
        write_atomic(&file, "a=2\n", FILE_MODE).expect("rewrite");
        assert_eq!(fs::read_to_string(&file).expect("read"), "a=2\n");
        let names: Vec<_> = fs::read_dir(tmp.path())
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["images"]);
    }

    #[test]
    fn a_write_into_a_missing_directory_fails_and_names_the_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("gone/images");
        let err = write_atomic(&file, "a=1\n", FILE_MODE).expect_err("must fail");
        assert!(err.to_string().contains("gone"), "{err}");
    }

    // only-on: macos, linux: file and directory modes are Unix permission bits; Windows has none (plan A5)
    #[cfg(unix)]
    mod modes {
        use std::os::unix::fs::PermissionsExt;

        use super::super::*;

        fn mode(p: &Path) -> u32 {
            fs::metadata(p).expect("metadata").permissions().mode() & 0o777
        }

        #[test]
        fn a_support_dir_mode_the_user_chose_stays() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = support_dir(tmp.path());
            ensure_support_dir(&dir).expect("ensure");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod");
            ensure_support_dir(&dir).expect("ensure again");
            assert_eq!(mode(&dir), 0o700);
        }

        #[test]
        fn the_state_directory_is_made_private_with_its_parents() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path().join("a/b/app");
            prepare_dir(&dir).expect("prepare");
            assert_eq!(mode(&dir), 0o700);
            prepare_dir(&dir).expect("prepare again");
            assert_eq!(mode(&dir), 0o700);
        }

        #[test]
        fn an_existing_open_directory_is_made_private() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let dir = tmp.path().join("app");
            fs::create_dir(&dir).expect("mkdir");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod");
            prepare_dir(&dir).expect("prepare");
            assert_eq!(mode(&dir), 0o700);
        }

        #[test]
        fn a_written_file_is_private() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let file = tmp.path().join("images");
            write_atomic(&file, "a=1\n", FILE_MODE).expect("write");
            write_atomic(&file, "a=2\n", FILE_MODE).expect("rewrite");
            assert_eq!(mode(&file), 0o600);
        }

        #[test]
        fn a_stale_temp_file_with_another_mode_is_replaced_by_a_private_one() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let stale = tmp.path().join(".images.tmp");
            fs::write(&stale, b"junk").expect("write");
            fs::set_permissions(&stale, fs::Permissions::from_mode(0o644)).expect("chmod");
            let file = tmp.path().join("images");
            write_atomic(&file, "a=1\n", FILE_MODE).expect("write");
            assert!(!stale.exists());
            assert_eq!(mode(&file), 0o600);
        }

        #[test]
        fn the_mode_is_the_one_asked_for_whatever_the_umask() {
            let tmp = tempfile::tempdir().expect("tempdir");
            let file = tmp.path().join("agent.plist");
            write_atomic(&file, "x", 0o644).expect("write");
            assert_eq!(mode(&file), 0o644);
        }
    }
}
