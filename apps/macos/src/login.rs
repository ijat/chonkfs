//! Start at login: the LaunchAgent the App writes (D24, D31).
//!
//! The toggle only writes or removes one file,
//! `~/Library/LaunchAgents/dev.izzat.chonkfs.login.plist`, and never runs
//! `launchctl`: the plist runs `/usr/bin/open -a <this bundle> --args --login`
//! at the next login, so the App is an ordinary LaunchServices app and not a
//! child of the launchd job (P-AGENT). macOS's own "Allow in the Background"
//! switch can't be read without SMAppService, which the App doesn't use.
//!
//! Only a bundle installed under `/Applications/` or `<home>/Applications/`
//! may write the file (D31): a build in `target/` or a smoke copy never points
//! the login item at itself. The bundle path comes from the caller (the
//! running bundle, [`crate::appkit::bundle_path`]), never from argv or the
//! environment, and is checked before it goes into the plist.
//!
//! Pure file work: reads and writes under the `home` it is given.

use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::state::{WriteError, write_atomic};

/// The job's label.
pub const LABEL: &str = "dev.izzat.chonkfs.login";

/// The App's bundle id, named in `AssociatedBundleIdentifiers` so macOS lists
/// the login item under the App.
pub const BUNDLE_ID: &str = "dev.izzat.chonkfs.app";

/// The plist's file name in `~/Library/LaunchAgents`.
pub const FILE_NAME: &str = "dev.izzat.chonkfs.login.plist";

/// The mode of the plist (D24, D47).
const PLIST_MODE: u32 = 0o644;
/// The mode of `~/Library/LaunchAgents` when this creates it.
const DIR_MODE: u32 = 0o755;
/// The most of the plist read back to find its bundle path.
const READ_LIMIT: u64 = 64 * 1024;

/// Whether the App starts at login, as the Settings toggle shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The login plist is there.
    On,
    /// It isn't.
    Off,
    /// This build can't own the login item; the reason is shown (D31).
    Unavailable(String),
}

/// Why a bundle path can't go into the plist.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The App isn't running from an application bundle (a bare cargo build).
    #[error("chonkfs isn't running from an app bundle")]
    NoBundle,
    /// The path isn't absolute.
    #[error("the app's path {} isn't absolute", .0.display())]
    NotAbsolute(PathBuf),
    /// The path doesn't end in `.app`.
    #[error("{} isn't an app bundle (its name doesn't end in .app)", .0.display())]
    NotAnApp(PathBuf),
    /// The path isn't UTF-8.
    #[error("the app's path {0:?} isn't UTF-8")]
    NotUtf8(PathBuf),
    /// The path holds a control character or a character XML can't carry.
    #[error("the app's path {0:?} holds a control character")]
    ControlCharacter(PathBuf),
    /// The path has `.` or `..` parts, so where it points isn't what it says.
    #[error("the app's path {} isn't normalized", .0.display())]
    NotNormalized(PathBuf),
    /// The bundle isn't under an Applications folder (D31).
    #[error(
        "start at login needs chonkfs in /Applications or ~/Applications (it runs from {})",
        .0.display()
    )]
    NotInstalled(PathBuf),
}

/// Why the login item couldn't be changed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The bundle may not own the login item.
    #[error(transparent)]
    Refused(#[from] Refusal),
    /// The plist couldn't be written.
    #[error(transparent)]
    Write(#[from] WriteError),
    /// A file operation failed.
    #[error("can't {what} {path}: {source}")]
    Io {
        /// The verb.
        what: &'static str,
        /// The path acted on.
        path: String,
        /// What failed.
        #[source]
        source: io::Error,
    },
}

/// `<home>/Library/LaunchAgents`.
#[must_use]
pub fn agents_dir(home: &Path) -> PathBuf {
    home.join("Library/LaunchAgents")
}

/// The login plist's path.
#[must_use]
pub fn plist_path(home: &Path) -> PathBuf {
    agents_dir(home).join(FILE_NAME)
}

/// Checks the form of a bundle path: absolute, normalized, UTF-8, ending in
/// `.app`, no control character. Returns it as text.
fn checked_text(bundle: &Path) -> Result<&str, Refusal> {
    if !bundle.is_absolute() {
        return Err(Refusal::NotAbsolute(bundle.into()));
    }
    let text = bundle
        .to_str()
        .ok_or_else(|| Refusal::NotUtf8(bundle.into()))?;
    // `\u{fffe}` and `\u{ffff}` can't appear in an XML document.
    if text
        .chars()
        .any(|c| u32::from(c) < 0x20 || c == '\u{7f}' || c == '\u{fffe}' || c == '\u{ffff}')
    {
        return Err(Refusal::ControlCharacter(bundle.into()));
    }
    if !text.ends_with(".app") {
        return Err(Refusal::NotAnApp(bundle.into()));
    }
    // Not `Path::components`: it quietly drops a `.` in the middle of a path.
    if text.split('/').any(|part| part == "." || part == "..") {
        return Err(Refusal::NotNormalized(bundle.into()));
    }
    Ok(text)
}

/// Checks that `bundle` may own the login item (D31): a well-formed path under
/// `/Applications/` or `<home>/Applications/`.
///
/// # Errors
/// [`Refusal`] saying why not.
pub fn check_may_write(home: &Path, bundle: Option<&Path>) -> Result<(), Refusal> {
    let bundle = bundle.ok_or(Refusal::NoBundle)?;
    checked_text(bundle)?;
    if bundle.starts_with("/Applications") || bundle.starts_with(home.join("Applications")) {
        Ok(())
    } else {
        Err(Refusal::NotInstalled(bundle.into()))
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The plist for `bundle`: Apple's XML plist 1.0, the path escaped.
///
/// # Errors
/// [`Refusal`] when the path is relative, isn't an `.app`, isn't UTF-8 or holds
/// a control character (nothing is produced).
pub fn encode(bundle: &Path) -> Result<String, Refusal> {
    let path = escape(checked_text(bundle)?);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
\t<key>Label</key>\n\
\t<string>{LABEL}</string>\n\
\t<key>ProgramArguments</key>\n\
\t<array>\n\
\t\t<string>/usr/bin/open</string>\n\
\t\t<string>-a</string>\n\
\t\t<string>{path}</string>\n\
\t\t<string>--args</string>\n\
\t\t<string>--login</string>\n\
\t</array>\n\
\t<key>RunAtLoad</key>\n\
\t<true/>\n\
\t<key>LimitLoadToSessionType</key>\n\
\t<string>Aqua</string>\n\
\t<key>ProcessType</key>\n\
\t<string>Interactive</string>\n\
\t<key>AssociatedBundleIdentifiers</key>\n\
\t<array>\n\
\t\t<string>{BUNDLE_ID}</string>\n\
\t</array>\n\
</dict>\n\
</plist>\n"
    ))
}

fn io_err(what: &'static str, path: &Path, source: io::Error) -> Error {
    Error::Io {
        what,
        path: path.display().to_string(),
        source,
    }
}

/// Writes the login plist for `bundle`: creates `~/Library/LaunchAgents`
/// (mode 0755) if missing, writes a temp file in it (0644) and renames it over
/// the plist. Never runs `launchctl`: the job loads at the next login.
///
/// # Errors
/// [`Error::Refused`] when `bundle` may not own the login item (nothing is
/// written), else the file error.
pub fn enable(home: &Path, bundle: Option<&Path>) -> Result<(), Error> {
    check_may_write(home, bundle)?;
    let bundle = bundle.ok_or(Refusal::NoBundle)?;
    let text = encode(bundle)?;
    let dir = agents_dir(home);
    if !dir.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(&dir)
            .map_err(|e| io_err("create", &dir, e))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(DIR_MODE))
            .map_err(|e| io_err("create", &dir, e))?;
    }
    write_atomic(&plist_path(home), &text, PLIST_MODE)?;
    Ok(())
}

/// Removes the login plist; one that isn't there is fine. Any build may
/// remove it.
///
/// # Errors
/// [`Error::Io`] when the file is there and can't be removed.
pub fn disable(home: &Path) -> Result<(), Error> {
    let path = plist_path(home);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err("remove", &path, e)),
    }
}

/// What the toggle shows: [`State::Unavailable`] (with the reason) when this
/// bundle may not own the login item, else On when the plist exists and Off
/// when it doesn't.
///
/// Stats a file: never on the main thread.
#[must_use]
pub fn state(home: &Path, bundle: Option<&Path>) -> State {
    if let Err(why) = check_may_write(home, bundle) {
        return State::Unavailable(why.to_string());
    }
    if plist_path(home).symlink_metadata().is_ok() {
        State::On
    } else {
        State::Off
    }
}

/// The bundle path the plist at `path` opens, read back from the plist this
/// module writes (the string after `-a`); `None` when it can't be told.
fn named_bundle(path: &Path) -> Option<String> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(READ_LIMIT)
        .read_to_string(&mut text)
        .ok()?;
    let after = text.split_once("<string>-a</string>")?.1;
    let value = after
        .trim_start()
        .strip_prefix("<string>")?
        .split_once("</string>")?
        .0;
    Some(unescape(value))
}

/// At App start, with the toggle on: when the plist names another bundle path
/// (the App was moved) and this bundle may own the login item, rewrites it;
/// otherwise leaves it. Returns whether it rewrote.
///
/// A plist that can't be read back counts as naming another path: the label is
/// the App's own.
///
/// # Errors
/// The write error when the rewrite fails.
pub fn refresh_on_start(home: &Path, bundle: Option<&Path>) -> Result<bool, Error> {
    if check_may_write(home, bundle).is_err() {
        return Ok(false);
    }
    let Some(bundle) = bundle else {
        return Ok(false);
    };
    let path = plist_path(home);
    if path.symlink_metadata().is_err() {
        return Ok(false);
    }
    if named_bundle(&path).as_deref() == bundle.to_str() {
        return Ok(false);
    }
    enable(home, Some(bundle))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/me";

    fn home() -> &'static Path {
        Path::new(HOME)
    }

    #[test]
    fn the_plist_names_the_label_arguments_and_session() {
        let text = encode(Path::new("/Applications/chonkfs.app")).expect("encode");
        assert!(text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\""));
        for want in [
            "<key>Label</key>\n\t<string>dev.izzat.chonkfs.login</string>",
            "<string>/usr/bin/open</string>\n\t\t<string>-a</string>\n\t\t<string>/Applications/chonkfs.app</string>\n\t\t<string>--args</string>\n\t\t<string>--login</string>",
            "<key>RunAtLoad</key>\n\t<true/>",
            "<string>Aqua</string>",
            "<string>Interactive</string>",
            "<string>dev.izzat.chonkfs.app</string>",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
        assert!(!text.contains("KeepAlive"));
    }

    #[test]
    fn the_path_is_escaped_and_read_back() {
        let bundle = Path::new("/Applications/a&b<c>.app");
        let text = encode(bundle).expect("encode");
        assert!(text.contains("<string>/Applications/a&amp;b&lt;c&gt;.app</string>"));
        assert_eq!(unescape(&escape("a&lt;b&amp;&gt;")), "a&lt;b&amp;&gt;");
    }

    #[test]
    fn a_path_that_cant_go_into_the_plist_is_refused() {
        let refused = |p: &str| encode(Path::new(p)).expect_err(p);
        assert!(matches!(refused("a/b.app"), Refusal::NotAbsolute(_)));
        assert!(matches!(refused("/A/b"), Refusal::NotAnApp(_)));
        assert!(matches!(refused("/A/b.app/"), Refusal::NotAnApp(_)));
        for bad in [
            "/A/a\nb.app",
            "/A/a\tb.app",
            "/A/a\u{1}b.app",
            "/A/a\u{7f}b.app",
            "/A/a\u{fffe}b.app",
        ] {
            assert!(
                matches!(refused(bad), Refusal::ControlCharacter(_)),
                "{bad:?}"
            );
        }
        assert!(matches!(
            refused("/Applications/../tmp/x.app"),
            Refusal::NotNormalized(_)
        ));
        assert!(matches!(
            refused("/Applications/./x.app"),
            Refusal::NotNormalized(_)
        ));
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(std::ffi::OsStr::from_bytes(b"/A/\xff.app"));
        assert!(matches!(encode(bad), Err(Refusal::NotUtf8(_))));
    }

    #[test]
    fn only_an_installed_bundle_may_write() {
        let ok = |p: &str| check_may_write(home(), Some(Path::new(p)));
        assert_eq!(ok("/Applications/chonkfs.app"), Ok(()));
        assert_eq!(ok("/Users/me/Applications/chonkfs.app"), Ok(()));
        assert_eq!(ok("/Applications/Sub/chonkfs.app"), Ok(()));
        for bad in [
            "/Users/me/src/target/debug/chonkfs.app",
            "/Users/other/Applications/chonkfs.app",
            "/ApplicationsX/chonkfs.app",
            "/tmp/Applications/chonkfs.app",
        ] {
            assert!(matches!(ok(bad), Err(Refusal::NotInstalled(_))), "{bad}");
        }
        assert_eq!(check_may_write(home(), None), Err(Refusal::NoBundle));
    }

    #[test]
    fn the_plist_path_is_under_launch_agents() {
        assert_eq!(
            plist_path(home()),
            Path::new("/Users/me/Library/LaunchAgents/dev.izzat.chonkfs.login.plist")
        );
    }

    #[test]
    fn named_bundle_reads_back_what_encode_wrote() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("p.plist");
        for p in [
            "/Applications/a.app",
            "/Applications/a&b<c>.app",
            "/Applications/&amp;.app",
        ] {
            fs::write(&file, encode(Path::new(p)).expect("encode")).expect("write");
            assert_eq!(named_bundle(&file).as_deref(), Some(p));
        }
        fs::write(&file, "junk").expect("write");
        assert_eq!(named_bundle(&file), None);
    }
}
