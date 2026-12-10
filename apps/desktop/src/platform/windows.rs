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

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use winit::error::EventLoopError;
use winit::event_loop::EventLoop;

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

/// There is no folder to choose on Windows (plan M3 D2): every mount target is a
/// drive letter. `done` gets `None` at once, and the call is logged.
pub fn choose_folder(done: impl FnOnce(Option<PathBuf>) + 'static) {
    tracing::warn!("a folder panel was asked for; Windows mounts at drive letters only");
    done(None);
}

/// The App has no bundle on Windows; start at login waits for the installer
/// (plan M3 D7).
#[must_use]
pub fn bundle_path() -> Option<PathBuf> {
    None
}
