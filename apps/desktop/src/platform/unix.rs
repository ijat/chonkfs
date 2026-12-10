//! What macOS and Linux share: file and directory modes, and the signal a
//! child ended with. `windows.rs` answers the same names, with "not applied"
//! where Windows has no such thing. The pure modules (state, login,
//! controller) call these instead of `std::os::unix`.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;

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
