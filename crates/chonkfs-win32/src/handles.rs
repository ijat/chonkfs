//! Which handles a child process gets from this one.
//!
//! Why it exists: on Windows a child created with handle inheritance (what
//! `std::process::Command` always asks for) gets every *inheritable* handle of
//! its parent, not only the three it was given as its standard handles. A
//! process started with its output captured (a pipe from a shell, a script,
//! the test harness, an app) holds the pipe's write end as an inheritable
//! standard handle, so a long-lived child it starts would carry that write end
//! along, and whoever reads the pipe would see no end of output until the
//! child exits. For a background mount that means `chonkfs mount` seems to
//! hang for as long as the volume is mounted.

use std::io;

use windows_sys::Win32::Foundation::{
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

/// Makes this process's three standard handles non-inheritable, so no child
/// started afterwards gets them as stray handles. The process keeps using them;
/// only what children inherit changes. A child's own standard handles are
/// whatever its `Command` says (they are created for it, inheritable, at
/// spawn).
///
/// Handles that don't exist (no console, no redirection) are skipped. Every
/// handle is tried even when one fails; the first failure is returned.
///
/// # Errors
/// The OS error of the first standard handle whose flag couldn't be changed.
pub fn make_std_handles_private() -> io::Result<()> {
    let mut first_error = None;
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: takes one of the three documented constants and returns a
        // handle value (or NULL / INVALID_HANDLE_VALUE); nothing is dereferenced.
        let handle = unsafe { GetStdHandle(which) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: `handle` is this process's own standard handle, valid for
        // the call; the call only clears the inherit flag.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
            && first_error.is_none()
        {
            first_error = Some(io::Error::last_os_error());
        }
    }
    first_error.map_or(Ok(()), Err)
}
