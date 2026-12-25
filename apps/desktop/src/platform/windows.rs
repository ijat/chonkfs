//! The Windows arm of `platform`: the same names as `unix.rs` and `macos.rs`,
//! answered for Windows.
//!
//! Windows has no file modes: a folder's access rules come from the folder it
//! is made in (`%LOCALAPPDATA%` is the user's own, plan A5), so the mode
//! helpers apply nothing and report no failure, and no helper invents a mode.
//! A child that ends with no exit code has no signal to report. A visible
//! window has its taskbar button without a policy switch, and every mount
//! target is a drive letter (DECISIONS.md D96), so no folder panel exists
//! here (plan M3 D2) and there is no bundle (plan M3 D7). Documents, the image
//! panel, the single instance and the login item come from luneui's services
//! (`platform::services`).
//!
//! The Win32 calls themselves live in `chonkfs-win32`, so the App has no
//! `unsafe` (plan M3 D1).

use std::ffi::{OsStr, OsString};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use chonkfs_registry::entry::drive_root;
use winit::error::EventLoopError;
use winit::event_loop::EventLoop;

use super::profile::{self, DOKANY_URL, OsProfile, STARTUP_APPS_URL};
use super::services::INSTANCE_ID;

/// What this OS differs in: the one place the host reads (plan M3 D9).
pub const PROFILE: &OsProfile = &profile::WINDOWS;

/// The variable that names the root of the App's files and the CLI's registry:
/// the user's local application data folder.
pub const ROOT_VAR: &str = "LOCALAPPDATA";

/// A launch from a file type or a Terminal passes the document as an argument
/// (plan M3 D6).
pub const DOCUMENTS_IN_ARGV: bool = true;

/// Whether the opener's exit status says if it worked. `explorer.exe` answers
/// 1 even when it opened the folder, so the status is only logged (plan A1).
pub const OPENER_STATUS_IS_JUDGED: bool = false;

/// The pages the App opens from its own words (plan M3 D10): the Dokany
/// releases and the Startup Apps pane of Settings.
pub const OPENABLE_URLS: [&str; 2] = [DOKANY_URL, STARTUP_APPS_URL];

/// `CREATE_NO_WINDOW`: a console program started by a GUI program gets no
/// console window (plan D11, A2).
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The App's own state lives under `%LOCALAPPDATA%`, which must be an absolute
/// path (the registry's rule too).
#[must_use]
pub fn root_is_usable(root: &Path) -> bool {
    root.is_absolute()
}

/// The root itself (`%LOCALAPPDATA%`): nothing has to exist under it for the
/// single-instance service, which keeps its state in the registry and a pipe.
#[must_use]
pub fn support_dir(root: &Path) -> PathBuf {
    root.to_owned()
}

/// `%LOCALAPPDATA%\chonkfs\app`: the App's state, beside the CLI's registry.
/// The folder inherits the profile's owner-only access rules (plan A5).
#[must_use]
pub fn state_dir(root: &Path) -> PathBuf {
    root.join("chonkfs").join("app")
}

/// Whether the opener may be asked for `target`: a drive root exactly as the
/// registry spells it (`X:\`, upper case) or one of the App's own pages. The
/// mount point comes from a registry file, so anything else fails closed:
/// File Explorer would take a folder, a share, a program or a switch.
fn opener_allows(target: &str) -> bool {
    OPENABLE_URLS.contains(&target)
        || drive_root(Path::new(target)).is_some_and(|root| root.to_str() == Some(target))
}

/// The opener's program and arguments for `target` (plan D10):
/// `<Windows folder>\explorer.exe <target>`, by absolute path, so Rust's
/// program search never runs a lookalike from the App's own folder.
///
/// # Errors
/// The words for the log when `target` isn't a drive root or an App page, or
/// the Windows folder can't be found.
pub fn opener(target: &OsStr) -> Result<(PathBuf, Vec<OsString>), String> {
    let allowed = target.to_str().filter(|t| opener_allows(t));
    if allowed.is_none() {
        return Err(format!(
            "{} is not a drive root or a page the App opens",
            Path::new(target).display()
        ));
    }
    let dir = chonkfs_win32::windows_dir().map_err(|e| format!("no Windows folder: {e}"))?;
    Ok((dir.join("explorer.exe"), vec![target.to_owned()]))
}

/// Starts a console program (the CLI) without a console window of its own.
/// Stdio stays whatever the caller set: `std::process::Command` passes the
/// handles explicitly, so piped output still works.
pub fn configure_child(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// The drive letters in use now, as a bit set (bit 0 = `A:`): each letter is
/// asked from the object manager, never from a file system, so a dead mount
/// can't hang it (T3). Fails closed: a letter that can't be checked is in use.
#[must_use]
pub fn drive_letters_in_use() -> u32 {
    (b'A'..=b'Z')
        .filter(|letter| chonkfs_win32::drive_letter_in_use(*letter))
        .fold(0, |set, letter| set | 1 << (letter - b'A'))
}

/// First thing the process does (plan D8): names the App for the taskbar
/// before any window or tray icon exists. A refusal only changes how the
/// taskbar groups, so it is reported and the App goes on.
pub fn startup() {
    if let Err(e) = chonkfs_win32::set_app_user_model_id(INSTANCE_ID) {
        eprintln!("chonkfs-app: can't set the AppUserModelID: {e}");
    }
}

/// Before a launch is handed to a running copy: lets that copy bring its
/// window to the front (plan A4). A refusal is only logged: the hand-off
/// itself still works.
pub fn allow_hand_off() {
    if let Err(e) = chonkfs_win32::allow_any_foreground() {
        tracing::debug!(error = %e, "can't grant the foreground right");
    }
}

/// A directory builder. `mode` is not applied: the new folder gets the access
/// rules of the folder it is made in.
#[must_use]
pub fn dir_builder(_mode: u32) -> DirBuilder {
    DirBuilder::new()
}

/// Nothing to set: Windows has no permission bits to make exact.
///
/// # Errors
/// Never.
pub fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// `options`, unchanged: a file made on Windows has no mode to create with.
pub fn with_mode(options: &mut OpenOptions, _mode: u32) -> &mut OpenOptions {
    options
}

/// Nothing to set on the open `file`: Windows has no permission bits.
///
/// # Errors
/// Never.
pub fn set_file_mode(_file: &File, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Nothing to repair: a directory on Windows has no mode to differ from
/// `mode`.
///
/// # Errors
/// Never.
pub fn repair_dir_mode(_dir: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// A child that ended without an exit code has no signal on Windows.
#[must_use]
pub fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}

/// The event loop, with winit's Windows defaults.
///
/// # Errors
/// The loop could not be built.
pub fn event_loop<T: 'static>() -> Result<EventLoop<T>, EventLoopError> {
    EventLoop::<T>::with_user_event().build()
}

/// Nothing to switch: a visible window has its taskbar button, and the host
/// brings it to the front itself.
pub fn set_regular(_on: bool) {}

/// Shows the folder dialog owned by the window `owner` and returns at once;
/// `done` gets the folder, or `None` when the dialog was cancelled or couldn't
/// be shown. Mount targets are drive letters; the one folder asked for is the
/// new key file's. The host lets one panel be open at a time (its
/// `panel_open`), across this and the file panels.
pub fn choose_folder(owner: Option<u64>, done: impl FnOnce(Option<PathBuf>) + Send + 'static) {
    chonkfs_win32::folder_dialog::choose_folder(owner, |picked| {
        done(picked.unwrap_or_else(|why| {
            tracing::warn!(%why, "no folder was picked");
            None
        }));
    });
}

/// The program Start at login registers: the installer's launcher stub at the
/// install root, found through lunepack (plan M4 D2). `None` for a copy that
/// isn't installed (a cargo build, the tests): Start at login then shows
/// "not available here", as before the installer existed.
#[must_use]
pub fn bundle_path() -> Option<PathBuf> {
    crate::lifecycle::launcher_stub()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(text: &str) -> bool {
        opener_allows(text)
    }

    #[test]
    fn the_letters_in_use_hold_the_system_drive_and_nothing_beyond_z() {
        let set = drive_letters_in_use();
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let letter = system.as_bytes()[0].to_ascii_uppercase();
        assert_ne!(
            set & (1 << (letter - b'A')),
            0,
            "the system drive is in use"
        );
        assert!(set < 1 << 26, "no bit beyond Z:");
    }

    #[test]
    fn the_opener_takes_a_drive_root_and_the_apps_own_pages() {
        for letter in 'A'..='Z' {
            assert!(allowed(&format!("{letter}:\\")), "{letter}:\\");
        }
        assert!(allowed("https://github.com/dokan-dev/dokany/releases"));
        assert!(allowed("ms-settings:startupapps"));
    }

    #[test]
    fn the_opener_refuses_everything_else() {
        for bad in [
            "X:",
            "X:/",
            "x:\\",
            "X:\\dir",
            "X:\\dir\\",
            r"\\server\share",
            r"\\?\X:\",
            r"C:\Windows\System32",
            "/root,C:\\",
            "mnt",
            "",
            "https://example.com/",
            "https://github.com/dokan-dev/dokany/releases/",
            "ms-settings:",
            "ms-settings:startupapps /x",
        ] {
            assert!(!allowed(bad), "{bad:?}");
            assert!(opener(OsStr::new(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_allowed_target_is_opened_by_explorer_in_the_windows_folder() {
        let (program, args) = opener(OsStr::new("Z:\\")).expect("allowed");
        assert!(program.is_absolute(), "{program:?}");
        assert_eq!(program.file_name(), Some(OsStr::new("explorer.exe")));
        assert!(program.is_file(), "{program:?}");
        assert_eq!(args, [OsString::from("Z:\\")]);
    }

    #[test]
    fn a_non_utf8_target_is_refused() {
        use std::os::windows::ffi::OsStringExt;
        let bad = OsString::from_wide(&[0x58, 0x3A, 0x5C, 0xD800]);
        assert!(opener(&bad).is_err());
    }

    #[test]
    fn every_page_of_the_profile_is_one_the_opener_allows() {
        let urls = PROFILE.urls;
        for page in [urls.login_settings, urls.driver_site] {
            assert!(allowed(page), "{page}");
        }
        assert_eq!(urls.driver_settings, None);
        for page in OPENABLE_URLS {
            assert!(
                page == urls.login_settings || page == urls.driver_site,
                "{page}"
            );
        }
    }

    #[test]
    fn the_aumid_is_the_instance_id() {
        assert_eq!(INSTANCE_ID, "dev.izzat.chonkfs.app");
        assert!(INSTANCE_ID.len() <= 128 && !INSTANCE_ID.contains(' '));
    }
}
