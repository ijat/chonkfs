//! What macOS and Linux share: file and directory modes, and the signal a
//! child ended with. `windows.rs` answers the same names, with "not applied"
//! where Windows has no such thing. The pure modules (state, login,
//! controller) call these instead of `std::os::unix`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// The variable that names the root of the App's files and the CLI's registry:
/// the home directory.
pub const ROOT_VAR: &str = "HOME";

/// Documents come as open requests (Apple Events), not on the command line:
/// the arguments aren't acted on (plan M2 D3).
pub const DOCUMENTS_IN_ARGV: bool = false;

/// Whether the opener's exit status says if it worked (`/usr/bin/open`: 0).
pub const OPENER_STATUS_IS_JUDGED: bool = true;

/// Opens Finder windows and URLs (D42): a child, so a dead mount point can
/// hang it but never the App.
pub const OPEN: &str = "/usr/bin/open";

/// Any non-empty `HOME` is a root; the caller checked that.
#[must_use]
pub fn root_is_usable(_root: &Path) -> bool {
    true
}

/// `<home>/Library/Application Support`: the folder every App keeps its files
/// in, and the one luneui's single-instance lock lives under.
#[must_use]
pub fn support_dir(root: &Path) -> PathBuf {
    root.join("Library/Application Support")
}

/// `<home>/Library/Application Support/chonkfs/app`: the App's state
/// directory, beside the CLI's registry.
#[must_use]
pub fn state_dir(root: &Path) -> PathBuf {
    support_dir(root).join("chonkfs/app")
}

/// The opener's program and arguments for `target` (D42): `/usr/bin/open
/// <target>`. `target` is an absolute path or a URL, so it can't be read as
/// an option.
///
/// # Errors
/// Never: what is opened is the caller's rule on this OS.
pub fn opener(target: &OsStr) -> Result<(PathBuf, Vec<OsString>), String> {
    Ok((PathBuf::from(OPEN), vec![target.to_owned()]))
}

/// Nothing to set: a child of a Unix process has no console window.
pub fn configure_child(_cmd: &mut Command) {}

/// The drive letters in use: none, because a mount point here is a folder
/// (`TargetKind::Folders`) and nothing asks.
#[must_use]
pub fn drive_letters_in_use() -> u32 {
    0
}

/// A directory builder that creates with `mode` (before the umask).
#[must_use]
pub fn dir_builder(mode: u32) -> DirBuilder {
    let mut builder = DirBuilder::new();
    builder.mode(mode);
    builder
}

/// Sets `path`'s permission bits to exactly `mode`: the umask can't narrow it.
///
/// # Errors
/// Whatever `chmod` answers.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, Permissions::from_mode(mode))
}

/// `options`, creating a file with `mode` (before the umask).
pub fn with_mode(options: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    options.mode(mode)
}

/// Sets the permission bits of the open `file` to exactly `mode`: the umask
/// can't narrow it.
///
/// # Errors
/// Whatever `fchmod` answers.
pub fn set_file_mode(file: &File, mode: u32) -> io::Result<()> {
    file.set_permissions(Permissions::from_mode(mode))
}

/// Makes the existing directory `dir` have exactly the permission bits `mode`
/// (the lowest nine: no file type, no setuid), and touches it only when it
/// has other bits.
///
/// # Errors
/// Whatever `stat` or `chmod` answers.
pub fn repair_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    if fs::metadata(dir)?.permissions().mode() & 0o777 != mode {
        set_mode(dir, mode)?;
    }
    Ok(())
}

/// The signal that ended a child, when one did.
#[must_use]
pub fn exit_signal(status: &ExitStatus) -> Option<i32> {
    status.signal()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layout_is_the_one_the_app_always_had() {
        let home = Path::new("/Users/me");
        assert_eq!(
            support_dir(home),
            Path::new("/Users/me/Library/Application Support")
        );
        assert_eq!(
            state_dir(home),
            Path::new("/Users/me/Library/Application Support/chonkfs/app")
        );
        assert_eq!(ROOT_VAR, "HOME");
        assert!(root_is_usable(Path::new("relative")));
    }

    #[test]
    fn the_opener_is_usr_bin_open_with_the_target_alone() {
        let (program, args) = opener(OsStr::new("/Volumes/a")).expect("always");
        assert_eq!(program, Path::new("/usr/bin/open"));
        assert_eq!(args, [OsString::from("/Volumes/a")]);
    }
}
