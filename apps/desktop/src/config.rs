//! What the process is started with: its arguments and where its files live.
//!
//! Pure: it reads nothing from the environment itself (the caller hands HOME
//! and the arguments in), so every rule here is tested without touching the
//! real home directory.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use chonkfs_registry::entry::logs_dir_in;

use crate::state;

/// The argument the login item passes: the App was started by logging in, not
/// by the user.
pub const LOGIN_ARG: &str = "--login";

/// The name of the App's log file, in the same folder as the mount logs.
pub const LOG_FILE_NAME: &str = "app.log";

/// How the App was started.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Launch {
    /// Started by the login item (`--login`).
    pub login: bool,
    /// Every other argument, lossily decoded for the log; none is acted on.
    pub ignored: Vec<String>,
}

impl Launch {
    /// Reads the arguments after the program name.
    #[must_use]
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Launch {
        let mut launch = Launch::default();
        for arg in args {
            if arg == LOGIN_ARG {
                launch.login = true;
            } else {
                launch.ignored.push(arg.to_string_lossy().into_owned());
            }
        }
        launch
    }
}

/// Why the App can't work out where its files go.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    /// `HOME` is unset or empty.
    #[error("HOME is not set")]
    HomeNotSet,
}

/// The folders and files the App owns, under one home directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// `<home>/Library/Application Support`: the parent of the state folder,
    /// which must exist before the single-instance service runs.
    pub support_dir: PathBuf,
    /// `<home>/Library/Application Support/chonkfs/app`: the App's state
    /// (mode 0700, its files 0600: they list your image paths).
    pub state_dir: PathBuf,
    /// `<home>/Library/Logs/chonkfs`, beside the mount logs.
    pub logs_dir: PathBuf,
    /// The App's own log, in [`Self::logs_dir`].
    pub log_file: PathBuf,
}

impl Paths {
    /// The paths under `home`.
    #[must_use]
    pub fn in_home(home: &Path) -> Paths {
        let state_dir = state::state_dir(home);
        let logs_dir = logs_dir_in(home);
        Paths {
            support_dir: state::support_dir(home),
            log_file: logs_dir.join(LOG_FILE_NAME),
            state_dir,
            logs_dir,
        }
    }

    /// The paths under the `HOME` the caller read; unset or empty is an error.
    ///
    /// # Errors
    /// [`ConfigError::HomeNotSet`] when `home` is `None` or empty.
    pub fn from_home(home: Option<OsString>) -> Result<Paths, ConfigError> {
        match home {
            Some(h) if !h.is_empty() => Ok(Paths::in_home(Path::new(&h))),
            _ => Err(ConfigError::HomeNotSet),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn login_sets_login_mode_and_every_other_argument_is_ignored() {
        assert_eq!(Launch::parse(os(&[])), Launch::default());
        let l = Launch::parse(os(&["--login"]));
        assert!(l.login && l.ignored.is_empty());
        let l = Launch::parse(os(&["-psn_0_1", "--login", "/tmp/x.chonk"]));
        assert!(l.login);
        assert_eq!(l.ignored, ["-psn_0_1", "/tmp/x.chonk"]);
        let l = Launch::parse(os(&["--Login", "login"]));
        assert!(!l.login);
        assert_eq!(l.ignored.len(), 2);
    }

    // only-on: macos, linux: a Unix path is bytes; the Windows twin below uses an unpaired surrogate
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_argument_is_logged_lossily_and_not_acted_on() {
        use std::os::unix::ffi::OsStringExt;
        let l = Launch::parse([OsString::from_vec(vec![0x66, 0xFF])]);
        assert!(!l.login);
        assert_eq!(l.ignored, ["f\u{FFFD}"]);
    }

    // only-on: windows: a Windows path is UTF-16, so the bad argument is an unpaired surrogate
    #[cfg(windows)]
    #[test]
    fn a_non_utf8_argument_is_logged_lossily_and_not_acted_on() {
        use std::os::windows::ffi::OsStringExt;
        let l = Launch::parse([OsString::from_wide(&[0x66, 0xD800])]);
        assert!(!l.login);
        assert_eq!(l.ignored, ["f\u{FFFD}"]);
    }

    // only-on: macos: the App keeps its own files under ~/Library, and runs only on macOS
    #[cfg(target_vendor = "apple")]
    #[test]
    fn the_paths_sit_where_the_plan_says() {
        let p = Paths::in_home(Path::new("/h"));
        assert_eq!(
            p.state_dir,
            Path::new("/h/Library/Application Support/chonkfs/app")
        );
        assert_eq!(p.logs_dir, Path::new("/h/Library/Logs/chonkfs"));
        assert_eq!(p.log_file, Path::new("/h/Library/Logs/chonkfs/app.log"));
    }

    #[test]
    fn the_app_logs_beside_the_mount_logs() {
        let home = Path::new("/h");
        let p = Paths::in_home(home);
        assert_eq!(p.logs_dir, chonkfs_registry::entry::logs_dir_in(home));
        assert_eq!(p.log_file, p.logs_dir.join(LOG_FILE_NAME));
    }

    #[test]
    fn home_unset_or_empty_is_an_error() {
        assert_eq!(Paths::from_home(None), Err(ConfigError::HomeNotSet));
        assert_eq!(
            Paths::from_home(Some(OsString::new())),
            Err(ConfigError::HomeNotSet)
        );
        assert!(Paths::from_home(Some(OsString::from("/h"))).is_ok());
        assert_eq!(ConfigError::HomeNotSet.to_string(), "HOME is not set");
    }
}
