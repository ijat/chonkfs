//! What the process is started with: its arguments and where its files live.
//!
//! Pure: it reads nothing from the environment itself (the caller hands the
//! root variable's value and the arguments in), so every rule here is tested
//! without touching the real home directory.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use chonkfs_registry::entry::logs_dir_in;

use crate::platform;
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
    /// The documents the arguments name, as given (not yet made absolute):
    /// where the OS launches a document with its path on the command line
    /// (Windows), every argument that isn't `--login` and doesn't start with
    /// `-`. Empty where documents arrive another way (macOS).
    pub documents: Vec<PathBuf>,
    /// The arguments that name a document but aren't valid UTF-8, lossily
    /// decoded for the warning: they are not opened.
    pub dropped: Vec<String>,
    /// Every other argument, lossily decoded for the log; none is acted on.
    pub ignored: Vec<String>,
}

impl Launch {
    /// Reads the arguments after the program name the way this OS passes
    /// documents ([`platform::DOCUMENTS_IN_ARGV`]).
    #[must_use]
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Launch {
        Launch::parse_with(args, platform::DOCUMENTS_IN_ARGV)
    }

    /// [`Launch::parse`] with the rule given: `documents_in_argv` makes every
    /// argument that doesn't start with `-` a document (plan M3 D6).
    #[must_use]
    pub fn parse_with(args: impl IntoIterator<Item = OsString>, documents_in_argv: bool) -> Launch {
        let mut launch = Launch::default();
        for arg in args {
            let text = arg.to_str();
            if arg == LOGIN_ARG {
                launch.login = true;
            } else if documents_in_argv && !text.is_some_and(|t| t.starts_with('-')) {
                match text {
                    Some(_) => launch.documents.push(PathBuf::from(arg)),
                    None => launch.dropped.push(arg.to_string_lossy().into_owned()),
                }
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
    /// The variable that names the root of the App's files (`HOME`, or
    /// `LOCALAPPDATA` on Windows) is unset or empty.
    #[error("{} is not set", platform::ROOT_VAR)]
    HomeNotSet,
    /// It is not an absolute path (a Windows rule: a relative root would put
    /// the files wherever the App happens to run).
    #[error("{} is not an absolute path", platform::ROOT_VAR)]
    HomeNotAbsolute,
}

/// The folders and files the App owns, under one home directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    /// The parent of the state folder (`<home>/Library/Application Support` on
    /// macOS, the root itself on Windows); on macOS it must exist before the
    /// single-instance service runs.
    pub support_dir: PathBuf,
    /// The App's state (`<home>/Library/Application Support/chonkfs/app` on
    /// macOS, `<root>\chonkfs\app` on Windows; mode 0700 and files 0600
    /// where there are modes: they list your image paths).
    pub state_dir: PathBuf,
    /// The CLI's logs (`<home>/Library/Logs/chonkfs`, `<root>\chonkfs\logs`),
    /// beside the mount logs.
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

    /// The paths under the root variable's value the caller read; unset or
    /// empty is an error, and so is one [`platform::root_is_usable`] refuses.
    ///
    /// # Errors
    /// [`ConfigError::HomeNotSet`] when `home` is `None` or empty,
    /// [`ConfigError::HomeNotAbsolute`] when the OS wants an absolute root and
    /// this isn't one.
    pub fn from_home(home: Option<OsString>) -> Result<Paths, ConfigError> {
        match home {
            Some(h) if !h.is_empty() => {
                let root = PathBuf::from(h);
                if platform::root_is_usable(&root) {
                    Ok(Paths::in_home(&root))
                } else {
                    Err(ConfigError::HomeNotAbsolute)
                }
            }
            _ => Err(ConfigError::HomeNotSet),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The arguments read where the OS doesn't pass documents on the command
    /// line: every one is ignored.
    fn inert(args: impl IntoIterator<Item = OsString>) -> Launch {
        Launch::parse_with(args, false)
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn login_sets_login_mode_and_every_other_argument_is_ignored() {
        assert_eq!(inert(os(&[])), Launch::default());
        let l = inert(os(&["--login"]));
        assert!(l.login && l.ignored.is_empty());
        let l = inert(os(&["-psn_0_1", "--login", "/tmp/x.chonk"]));
        assert!(l.login);
        assert_eq!(l.ignored, ["-psn_0_1", "/tmp/x.chonk"]);
        let l = inert(os(&["--Login", "login"]));
        assert!(!l.login);
        assert_eq!(l.ignored.len(), 2);
    }

    // only-on: macos, linux: a Unix path is bytes; the Windows twin below uses an unpaired surrogate
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_argument_is_logged_lossily_and_not_acted_on() {
        use std::os::unix::ffi::OsStringExt;
        let l = inert([OsString::from_vec(vec![0x66, 0xFF])]);
        assert!(!l.login);
        assert_eq!(l.ignored, ["f\u{FFFD}"]);
    }

    // only-on: windows: a Windows path is UTF-16, so the bad argument is an unpaired surrogate
    #[cfg(windows)]
    #[test]
    fn a_non_utf8_argument_is_logged_lossily_and_not_acted_on() {
        use std::os::windows::ffi::OsStringExt;
        let l = inert([OsString::from_wide(&[0x66, 0xD800])]);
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

    // only-on: windows: HOME and any non-empty root are a Unix rule; the Windows twin is below
    #[cfg(unix)]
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

    #[test]
    fn documents_in_argv_are_every_argument_that_does_not_start_with_a_dash() {
        let l = Launch::parse_with(
            os(&["--login", "a.chonk", "C:\\x\\b.chonk", "-psn_0_1"]),
            true,
        );
        assert!(l.login);
        assert_eq!(
            l.documents,
            [PathBuf::from("a.chonk"), PathBuf::from("C:\\x\\b.chonk")]
        );
        assert_eq!(l.ignored, ["-psn_0_1"]);
        assert!(l.dropped.is_empty());
        // Where documents aren't in argv the same arguments are all inert.
        let l = inert(os(&["a.chonk", "-psn_0_1"]));
        assert!(l.documents.is_empty());
        assert_eq!(l.ignored, ["a.chonk", "-psn_0_1"]);
    }

    // only-on: macos, linux: a Unix path is bytes; the Windows twin below uses an unpaired surrogate
    #[cfg(unix)]
    #[test]
    fn a_document_that_is_not_utf8_is_dropped_and_named() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![0x66, 0xFF]);
        let l = Launch::parse_with([bad, OsString::from("ok.chonk")], true);
        assert_eq!(l.documents, [PathBuf::from("ok.chonk")]);
        assert_eq!(l.dropped, ["f\u{FFFD}"]);
    }

    // only-on: windows: a Windows path is UTF-16, so the bad document is an unpaired surrogate
    #[cfg(windows)]
    #[test]
    fn a_document_that_is_not_utf8_is_dropped_and_named() {
        use std::os::windows::ffi::OsStringExt;
        let bad = OsString::from_wide(&[0x66, 0xD800]);
        let l = Launch::parse_with([bad, OsString::from("ok.chonk")], true);
        assert_eq!(l.documents, [PathBuf::from("ok.chonk")]);
        assert_eq!(l.dropped, ["f\u{FFFD}"]);
    }

    // only-on: windows: the paths of the Windows layout under %LOCALAPPDATA%
    #[cfg(windows)]
    #[test]
    fn the_windows_paths_sit_under_the_local_app_data_root() {
        let p = Paths::in_home(Path::new(r"C:\Users\u\AppData\Local"));
        assert_eq!(p.support_dir, Path::new(r"C:\Users\u\AppData\Local"));
        assert_eq!(
            p.state_dir,
            Path::new(r"C:\Users\u\AppData\Local\chonkfs\app")
        );
        assert_eq!(
            p.logs_dir,
            Path::new(r"C:\Users\u\AppData\Local\chonkfs\logs")
        );
        assert_eq!(
            p.log_file,
            Path::new(r"C:\Users\u\AppData\Local\chonkfs\logs\app.log")
        );
    }

    // only-on: macos, linux: the absolute-root rule is Windows's; a non-empty HOME is enough there
    #[cfg(windows)]
    #[test]
    fn an_unset_empty_or_relative_windows_root_is_an_error_naming_localappdata() {
        assert_eq!(Paths::from_home(None), Err(ConfigError::HomeNotSet));
        assert_eq!(
            Paths::from_home(Some(OsString::new())),
            Err(ConfigError::HomeNotSet)
        );
        assert_eq!(
            Paths::from_home(Some(OsString::from(r"AppData\Local"))),
            Err(ConfigError::HomeNotAbsolute)
        );
        assert!(Paths::from_home(Some(OsString::from(r"C:\Users\u\AppData\Local"))).is_ok());
        for e in [ConfigError::HomeNotSet, ConfigError::HomeNotAbsolute] {
            assert!(e.to_string().starts_with("LOCALAPPDATA is "), "{e}");
        }
    }
}
