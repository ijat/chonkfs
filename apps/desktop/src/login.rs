//! Start at login: the policy and the flow of the toggle (D24, D31).
//!
//! Whether the App starts at login is one record the OS keeps (on macOS a
//! LaunchAgent, `~/Library/LaunchAgents/dev.izzat.chonkfs.login.plist`, that
//! runs `/usr/bin/open -a <this bundle> --args --login` at the next login, so
//! the App is an ordinary LaunchServices app and not a child of the launchd
//! job: P-AGENT). This module doesn't touch the record: [`LoginItems`] does,
//! and its one real implementation is luneui's login item service
//! (`platform::services::LoginService`, `AppId` [`LABEL`], so the file, label
//! and bytes are what earlier versions of the App wrote). macOS's own "Allow in
//! the Background" switch can't be read without SMAppService, which the App
//! doesn't use. On Windows the record is a value under the user's `Run` key
//! that starts the installer's launcher.
//!
//! What stays here is the App's policy and flow. Which program may register is
//! a [`Rule`], picked per OS through the profile (M4 D3): on macOS only a
//! bundle installed under `/Applications/` or `<home>/Applications/` (D31); on
//! Windows only an `.exe` inside `<home>\Programs\`, the per-user programs
//! folder lunepack installs into. Either way a build in `target/` or a smoke
//! copy never points the login item at itself. The program path comes from the
//! caller ([`crate::platform::bundle_path`]), never from argv or the
//! environment, and is checked before the record is touched. The Windows rule
//! reads the path as text, so it is tested on every OS. No file work and no OS
//! call: everything goes through the [`LoginItems`] it is given.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The job's label, and the `AppId` of the login item.
pub const LABEL: &str = "dev.izzat.chonkfs.login";

/// The App's bundle id, which the login item's record names so macOS lists the
/// login item under the App (luneui reads it from the bundle's Info.plist).
pub const BUNDLE_ID: &str = "dev.izzat.chonkfs.app";

/// The record's file name in `~/Library/LaunchAgents`: `<LABEL>.plist`.
pub const FILE_NAME: &str = "dev.izzat.chonkfs.login.plist";

/// The record of "start at login", kept by the OS.
///
/// Errors are the words for the toggle's error line. Every call may touch the
/// disk: never on the main thread.
pub trait LoginItems: Send + Sync + fmt::Debug {
    /// The program the record starts: `None` when there is no record, an error
    /// when there is one that can't be read.
    ///
    /// # Errors
    /// The reason the record can't be read.
    fn registered(&self) -> Result<Option<PathBuf>, String>;

    /// Registers `program` to start at login with the `--login` argument,
    /// replacing any record.
    ///
    /// # Errors
    /// The reason the record can't be written.
    fn register(&self, program: &Path) -> Result<(), String>;

    /// Removes the record; none there is fine.
    ///
    /// # Errors
    /// The reason the record can't be removed.
    fn unregister(&self) -> Result<(), String>;
}

/// Whether the App starts at login, as the Settings toggle shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The login item is registered.
    On,
    /// It isn't.
    Off,
    /// This build can't own the login item; the reason is shown (D31).
    Unavailable(String),
}

/// Why a bundle path can't be the login item.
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
    /// The path holds a control character or a character the record can't carry.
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
    /// The App isn't running from an installed copy (a bare cargo build; Windows).
    #[error("chonkfs isn't running from an installed copy")]
    NoProgram,
    /// The path doesn't end in `.exe` (Windows).
    #[error("{} isn't a program (its name doesn't end in .exe)", .0.display())]
    NotAnExe(PathBuf),
    /// The path holds a quote, which the login record can't carry (Windows).
    #[error("the program's path {0:?} holds a quote")]
    Quote(PathBuf),
    /// The program isn't in the per-user programs folder (Windows, M4 D3).
    #[error(
        "start at login needs chonkfs installed with its installer (it runs from {})",
        .0.display()
    )]
    NotInPrograms(PathBuf),
}

/// Which program may own the login item: the OS's rule, chosen through the
/// profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// macOS: an app bundle under `/Applications` or `<home>/Applications`.
    MacBundle,
    /// Windows: an `.exe` inside `<home>\Programs\`.
    WindowsProgram,
}

/// Why the login item couldn't be changed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The bundle may not own the login item.
    #[error(transparent)]
    Refused(#[from] Refusal),
    /// The OS refused to change the record; the words are its own.
    #[error("{0}")]
    Os(String),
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

/// Checks that `bundle` may own the login item under `rule` (D31, M4 D3).
///
/// # Errors
/// [`Refusal`] saying why not.
pub fn check_may_write(rule: Rule, home: &Path, bundle: Option<&Path>) -> Result<(), Refusal> {
    match rule {
        Rule::MacBundle => check_mac_bundle(home, bundle),
        Rule::WindowsProgram => check_windows_program(home, bundle),
    }
}

/// The macOS rule: a well-formed path under `/Applications/` or
/// `<home>/Applications/`.
fn check_mac_bundle(home: &Path, bundle: Option<&Path>) -> Result<(), Refusal> {
    let bundle = bundle.ok_or(Refusal::NoBundle)?;
    checked_text(bundle)?;
    if bundle.starts_with("/Applications") || bundle.starts_with(home.join("Applications")) {
        Ok(())
    } else {
        Err(Refusal::NotInstalled(bundle.into()))
    }
}

/// Whether `text` starts with a drive and a backslash (`X:\`): not relative,
/// not `\\?\`, not a share.
fn is_drive_path(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

/// The Windows rule, on the path's text so it holds on every OS: an absolute
/// drive path in UTF-8, no control character and no quote, an `.exe`, no `.` or
/// `..` part, and inside `<home>\Programs\` (letter case ignored). Any doubt
/// refuses.
fn check_windows_program(home: &Path, program: Option<&Path>) -> Result<(), Refusal> {
    let program = program.ok_or(Refusal::NoProgram)?;
    let text = program
        .to_str()
        .ok_or_else(|| Refusal::NotUtf8(program.into()))?;
    if !is_drive_path(text) {
        return Err(Refusal::NotAbsolute(program.into()));
    }
    if text.chars().any(|c| u32::from(c) < 0x20 || c == '\u{7f}') {
        return Err(Refusal::ControlCharacter(program.into()));
    }
    if text.contains('"') {
        return Err(Refusal::Quote(program.into()));
    }
    if !text
        .get(text.len().saturating_sub(4)..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(".exe"))
    {
        return Err(Refusal::NotAnExe(program.into()));
    }
    if text
        .split(['\\', '/'])
        .any(|part| part == "." || part == "..")
    {
        return Err(Refusal::NotNormalized(program.into()));
    }
    let programs = home
        .to_str()
        .filter(|h| is_drive_path(h))
        .map(|h| format!("{}\\Programs\\", h.trim_end_matches('\\')));
    let inside = programs.is_some_and(|prefix| {
        text.len() > prefix.len()
            && text
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(&prefix))
    });
    if inside {
        Ok(())
    } else {
        Err(Refusal::NotInPrograms(program.into()))
    }
}

/// Registers the login item for `bundle`. The record is replaced; nothing runs
/// until the next login.
///
/// # Errors
/// [`Error::Refused`] when `bundle` may not own the login item (nothing is
/// written), else [`Error::Os`].
pub fn enable(
    items: &dyn LoginItems,
    rule: Rule,
    home: &Path,
    bundle: Option<&Path>,
) -> Result<(), Error> {
    check_may_write(rule, home, bundle)?;
    let bundle = bundle.ok_or(Refusal::NoBundle)?;
    items.register(bundle).map_err(Error::Os)
}

/// Removes the login item; one that isn't there is fine. Any build may remove
/// it.
///
/// # Errors
/// [`Error::Os`] when the record is there and can't be removed.
pub fn disable(items: &dyn LoginItems) -> Result<(), Error> {
    items.unregister().map_err(Error::Os)
}

/// What the toggle shows: [`State::Unavailable`] (with the reason) when this
/// bundle may not own the login item, else On when there is a record and Off
/// when there isn't. A record that can't be read counts as On: it is there, and
/// the label is the App's own.
///
/// May touch the disk: never on the main thread.
#[must_use]
pub fn state(items: &dyn LoginItems, rule: Rule, home: &Path, bundle: Option<&Path>) -> State {
    if let Err(why) = check_may_write(rule, home, bundle) {
        return State::Unavailable(why.to_string());
    }
    match items.registered() {
        Ok(None) => State::Off,
        Ok(Some(_)) | Err(_) => State::On,
    }
}

/// At App start, with the toggle on: when the record names another bundle path
/// (the App was moved) and this bundle may own the login item, rewrites it;
/// otherwise leaves it. Returns whether it rewrote.
///
/// A record that can't be read back counts as naming another path: the label is
/// the App's own. No record means the toggle is off: nothing is created.
///
/// # Errors
/// The error when the rewrite fails.
pub fn refresh_on_start(
    items: &dyn LoginItems,
    rule: Rule,
    home: &Path,
    bundle: Option<&Path>,
) -> Result<bool, Error> {
    if check_may_write(rule, home, bundle).is_err() {
        return Ok(false);
    }
    let Some(bundle) = bundle else {
        return Ok(false);
    };
    match items.registered() {
        Ok(None) => return Ok(false),
        Ok(Some(current)) if current == bundle => return Ok(false),
        Ok(Some(_)) | Err(_) => {}
    }
    enable(items, rule, home, Some(bundle))?;
    Ok(true)
}

/// A login item kept in memory, for tests and for builds with no login item
/// service: what [`LoginItems`] promises, with nothing on disk.
#[derive(Debug, Default)]
pub struct MemoryItems {
    memory: Mutex<Memory>,
}

#[derive(Debug, Default)]
struct Memory {
    program: Option<PathBuf>,
    unreadable: bool,
    registrations: usize,
}

impl MemoryItems {
    /// An empty record.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the record a program (as if registered earlier), without counting a registration.
    pub fn set(&self, program: &Path) {
        let mut memory = self.lock();
        memory.program = Some(program.to_owned());
        memory.unreadable = false;
    }

    /// Makes the record one that is there but can't be read back.
    pub fn set_unreadable(&self) {
        let mut memory = self.lock();
        memory.program = None;
        memory.unreadable = true;
    }

    /// The program the record starts, when it is readable.
    #[must_use]
    pub fn program(&self) -> Option<PathBuf> {
        self.lock().program.clone()
    }

    /// How many times [`LoginItems::register`] has been called.
    #[must_use]
    pub fn registrations(&self) -> usize {
        self.lock().registrations
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Memory> {
        self.memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl LoginItems for MemoryItems {
    fn registered(&self) -> Result<Option<PathBuf>, String> {
        let memory = self.lock();
        if memory.unreadable {
            return Err("the record can't be read".to_owned());
        }
        Ok(memory.program.clone())
    }

    fn register(&self, program: &Path) -> Result<(), String> {
        let mut memory = self.lock();
        memory.registrations += 1;
        memory.program = Some(program.to_owned());
        memory.unreadable = false;
        Ok(())
    }

    fn unregister(&self) -> Result<(), String> {
        let mut memory = self.lock();
        memory.program = None;
        memory.unreadable = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/me";

    fn home() -> &'static Path {
        Path::new(HOME)
    }

    #[test]
    fn the_file_name_is_the_label_and_plist() {
        assert_eq!(FILE_NAME, format!("{LABEL}.plist"));
    }

    // only-on: windows: the rules are macOS bundle paths (/Applications/*.app); Windows has no login bundle until M4 (plan M3 D7)
    #[cfg(unix)]
    #[test]
    fn a_path_that_cant_be_registered_is_refused() {
        let refused =
            |p: &str| check_may_write(Rule::MacBundle, home(), Some(Path::new(p))).expect_err(p);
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
    }

    // only-on: macos, linux: a Unix path is bytes; the Windows twin below uses an unpaired surrogate
    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(std::ffi::OsStr::from_bytes(b"/A/\xff.app"));
        assert!(matches!(
            check_may_write(Rule::MacBundle, home(), Some(bad)),
            Err(Refusal::NotUtf8(_))
        ));
    }

    // only-on: windows: a Windows path is UTF-16, so the bad path holds an unpaired surrogate
    #[cfg(windows)]
    #[test]
    fn a_path_that_is_not_utf8_is_refused() {
        use std::os::windows::ffi::OsStringExt;
        let wide: Vec<u16> = "C:\\A\\".encode_utf16().chain([0xD800]).collect();
        let bad = std::path::PathBuf::from(std::ffi::OsString::from_wide(&wide));
        assert!(matches!(
            check_may_write(Rule::MacBundle, home(), Some(&bad)),
            Err(Refusal::NotUtf8(_))
        ));
    }

    // only-on: windows: the rules are macOS bundle paths (/Applications/*.app); Windows has no login bundle until M4 (plan M3 D7)
    #[cfg(unix)]
    #[test]
    fn only_an_installed_bundle_may_write() {
        let ok = |p: &str| check_may_write(Rule::MacBundle, home(), Some(Path::new(p)));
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
        assert_eq!(
            check_may_write(Rule::MacBundle, home(), None),
            Err(Refusal::NoBundle)
        );
    }

    const WIN_HOME: &str = r"C:\Users\u\AppData\Local";
    const WIN_STUB: &str = r"C:\Users\u\AppData\Local\Programs\chonkfs\chonkfs-app.exe";

    fn windows(program: &str) -> Result<(), Refusal> {
        check_may_write(
            Rule::WindowsProgram,
            Path::new(WIN_HOME),
            Some(Path::new(program)),
        )
    }

    #[test]
    fn the_installers_stub_may_own_the_login_item() {
        assert_eq!(windows(WIN_STUB), Ok(()));
        // Letter case of the extension, the folders and the home is ignored.
        assert_eq!(
            windows(r"c:\users\U\appdata\local\PROGRAMS\chonkfs\CHONKFS-APP.EXE"),
            Ok(())
        );
        assert_eq!(
            check_may_write(
                Rule::WindowsProgram,
                Path::new(r"C:\Users\u\AppData\Local\"),
                Some(Path::new(WIN_STUB))
            ),
            Ok(())
        );
    }

    #[test]
    fn a_windows_program_that_cant_be_registered_is_refused() {
        assert!(matches!(
            check_may_write(Rule::WindowsProgram, Path::new(WIN_HOME), None),
            Err(Refusal::NoProgram)
        ));
        let refused = |p: &str| windows(p).expect_err(p);
        for relative in [
            r"Programs\chonkfs\chonkfs-app.exe",
            r"\Users\u\AppData\Local\Programs\chonkfs\chonkfs-app.exe",
            r"C:Programs\chonkfs-app.exe",
            "/Users/u/AppData/Local/Programs/chonkfs/chonkfs-app.exe",
        ] {
            assert!(
                matches!(refused(relative), Refusal::NotAbsolute(_)),
                "{relative}"
            );
        }
        for prefixed in [
            r"\\?\C:\Users\u\AppData\Local\Programs\chonkfs\chonkfs-app.exe",
            r"\\server\share\Programs\chonkfs-app.exe",
        ] {
            assert!(
                matches!(refused(prefixed), Refusal::NotAbsolute(_)),
                "{prefixed}"
            );
        }
        assert!(matches!(
            refused(r"C:\Users\u\AppData\Local\Programs\chonkfs\chonkfs-app.exe.txt"),
            Refusal::NotAnExe(_)
        ));
        assert!(matches!(
            refused(r"C:\Users\u\AppData\Local\Programs\chonkfs\chonkfs-app"),
            Refusal::NotAnExe(_)
        ));
        assert!(matches!(
            refused(r"C:\Users\u\AppData\Local\Programs\chonkfs\a.app"),
            Refusal::NotAnExe(_)
        ));
    }

    #[test]
    fn a_windows_program_outside_the_programs_folder_is_refused() {
        for outside in [
            r"C:\Program Files\chonkfs\chonkfs-app.exe",
            r"C:\Users\u\AppData\Local\chonkfs-app.exe",
            r"C:\Users\u\AppData\Local\ProgramsX\chonkfs-app.exe",
            r"C:\Users\u\AppData\Local\Programs\",
            r"C:\Users\u\AppData\Local\Programs",
            r"C:\Users\other\AppData\Local\Programs\chonkfs\chonkfs-app.exe",
            r"D:\Users\u\AppData\Local\Programs\chonkfs\chonkfs-app.exe",
            r"C:\Users\u\src\chonkfs\target\debug\chonkfs-app.exe",
        ] {
            let result = windows(outside);
            assert!(
                matches!(
                    result,
                    Err(Refusal::NotInPrograms(_) | Refusal::NotAnExe(_))
                ),
                "{outside}: {result:?}"
            );
            assert!(result.is_err(), "{outside}");
        }
        // A home that is itself no drive path can't hold anything.
        for home in ["", "Local", "/Users/u/AppData/Local"] {
            assert!(
                matches!(
                    check_may_write(
                        Rule::WindowsProgram,
                        Path::new(home),
                        Some(Path::new(WIN_STUB))
                    ),
                    Err(Refusal::NotInPrograms(_))
                ),
                "{home:?}"
            );
        }
    }

    #[test]
    fn a_windows_path_with_dot_parts_is_refused() {
        for dotted in [
            r"C:\Users\u\AppData\Local\Programs\..\Programs\chonkfs\chonkfs-app.exe",
            r"C:\Users\u\AppData\Local\Programs\chonkfs\..\chonkfs\chonkfs-app.exe",
            r"C:\Users\u\AppData\Local\Programs\.\chonkfs\chonkfs-app.exe",
            r"C:\Users\u\AppData\Local\Programs\chonkfs/../chonkfs-app.exe",
            r"C:\Users\u\AppData\Local\Programs\chonkfs/./chonkfs-app.exe",
            r"C:\Users\u\..\u\AppData\Local\Programs\chonkfs\chonkfs-app.exe",
        ] {
            assert!(
                matches!(windows(dotted), Err(Refusal::NotNormalized(_))),
                "{dotted}"
            );
        }
    }

    #[test]
    fn a_windows_path_with_a_quote_or_control_character_is_refused() {
        assert!(matches!(
            windows(r#"C:\Users\u\AppData\Local\Programs\chon"kfs\chonkfs-app.exe"#),
            Err(Refusal::Quote(_))
        ));
        assert!(matches!(
            windows(r#"C:\Users\u\AppData\Local\Programs\chonkfs\chonkfs-app.exe""#),
            Err(Refusal::Quote(_))
        ));
        for bad in ["a\nb", "a\tb", "a\u{1}b", "a\u{7f}b", "a\u{0}b"] {
            let program = format!(r"C:\Users\u\AppData\Local\Programs\{bad}\chonkfs-app.exe");
            assert!(
                matches!(windows(&program), Err(Refusal::ControlCharacter(_))),
                "{bad:?}"
            );
        }
    }

    // only-on: macos, linux: the bad path is Unix bytes; the Windows twin of this test is below
    #[cfg(unix)]
    #[test]
    fn a_windows_program_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(std::ffi::OsStr::from_bytes(
            b"C:\\Users\\u\\AppData\\Local\\Programs\\\xff\\chonkfs-app.exe",
        ));
        assert!(matches!(
            check_may_write(Rule::WindowsProgram, Path::new(WIN_HOME), Some(bad)),
            Err(Refusal::NotUtf8(_))
        ));
    }

    // only-on: windows: a Windows path is UTF-16, so the bad path holds an unpaired surrogate
    #[cfg(windows)]
    #[test]
    fn a_windows_program_that_is_not_utf8_is_refused() {
        use std::os::windows::ffi::OsStringExt;
        let wide: Vec<u16> = r"C:\Users\u\AppData\Local\Programs\"
            .encode_utf16()
            .chain([0xD800])
            .chain(r"\chonkfs-app.exe".encode_utf16())
            .collect();
        let bad = PathBuf::from(std::ffi::OsString::from_wide(&wide));
        assert!(matches!(
            check_may_write(Rule::WindowsProgram, Path::new(WIN_HOME), Some(&bad)),
            Err(Refusal::NotUtf8(_))
        ));
    }

    #[test]
    fn every_windows_refusal_speaks_windows() {
        let refusals = [
            windows(r"Programs\a.exe"),
            windows(r"C:\Users\u\AppData\Local\Programs\a.txt"),
            windows(r"C:\Program Files\a.exe"),
            windows(r"C:\Users\u\AppData\Local\Programs\..\a.exe"),
            windows("C:\\Users\\u\\AppData\\Local\\Programs\\\"a.exe"),
            windows("C:\\Users\\u\\AppData\\Local\\Programs\\\u{1}a.exe"),
            check_may_write(Rule::WindowsProgram, Path::new(WIN_HOME), None),
        ];
        for refusal in refusals {
            let text = refusal.expect_err("refused").to_string();
            for mac in ["/Applications", "app bundle", ".app", "Finder", "macOS"] {
                assert!(!text.contains(mac), "{text:?} names {mac}");
            }
        }
    }

    #[test]
    fn the_flow_over_a_windows_program_registers_and_refuses() {
        let items = MemoryItems::new();
        let stub = Path::new(WIN_STUB);
        let home = Path::new(WIN_HOME);
        let rule = Rule::WindowsProgram;
        assert_eq!(state(&items, rule, home, Some(stub)), State::Off);
        enable(&items, rule, home, Some(stub)).expect("enable");
        assert_eq!(items.program(), Some(stub.to_owned()));
        assert_eq!(state(&items, rule, home, Some(stub)), State::On);
        // A dev build is unavailable and nothing is written.
        let dev = Path::new(r"C:\src\chonkfs\target\debug\chonkfs-app.exe");
        assert!(matches!(
            state(&items, rule, home, Some(dev)),
            State::Unavailable(_)
        ));
        assert!(enable(&items, rule, home, Some(dev)).is_err());
        assert_eq!(items.registrations(), 1);
    }

    #[test]
    fn an_os_error_keeps_its_words() {
        assert_eq!(
            Error::Os("cannot write /x".into()).to_string(),
            "cannot write /x"
        );
    }
}
