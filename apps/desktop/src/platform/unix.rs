//! What macOS and Linux share: file and directory modes, and the signal a
//! child ended with. The pure modules (state, login, controller) call these
//! instead of `std::os::unix`.

use std::fs::{self, DirBuilder, Metadata, OpenOptions, Permissions};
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
    fs::set_permissions(path, file_permissions(mode))
}

/// `options`, creating a file with `mode` (before the umask).
pub fn with_mode(options: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    options.mode(mode)
}

/// Permissions with the bits `mode`.
#[must_use]
pub fn file_permissions(mode: u32) -> Permissions {
    Permissions::from_mode(mode)
}

/// The permission bits of `meta` (the lowest nine: no file type, no setuid).
#[must_use]
pub fn mode_of(meta: &Metadata) -> u32 {
    meta.permissions().mode() & 0o777
}

/// The signal that ended a child, when one did.
#[must_use]
pub fn exit_signal(status: &ExitStatus) -> Option<i32> {
    status.signal()
}
