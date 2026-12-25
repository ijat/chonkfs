//! Turning a console's echo off while a secret is typed.
//!
//! Why it exists: a recovery code typed at a prompt must not stay on screen or
//! in the scroll-back, and `std` has no way to say so.

use std::io;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Console::{
    CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
};

/// Keeps the echo of this process's console input off; dropping it puts the
/// console's mode back.
#[derive(Debug)]
pub struct EchoOff {
    input: HANDLE,
    before: CONSOLE_MODE,
}

/// Turns echo off on the console standard input is, until the guard drops.
///
/// # Errors
/// The OS error when standard input is not a console or its mode can't be
/// read or set.
pub fn echo_off() -> io::Result<EchoOff> {
    // SAFETY: asks for a handle this process already has; nothing is passed in.
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if input == INVALID_HANDLE_VALUE || input.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut before: CONSOLE_MODE = 0;
    // SAFETY: `input` is the standard input handle; `before` is writable.
    if unsafe { GetConsoleMode(input, &mut before) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the same handle, with the mode just read less one flag.
    if unsafe { SetConsoleMode(input, before & !ENABLE_ECHO_INPUT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(EchoOff { input, before })
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        // SAFETY: the standard input handle and the mode it had.
        unsafe { SetConsoleMode(self.input, self.before) };
    }
}
