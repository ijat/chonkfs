//! The shell calls the App needs: its AppUserModelID (how the taskbar groups
//! its windows and names its notifications), the Windows folder (where
//! `explorer.exe` is, found by an absolute path and never by a program
//! search) and the right to bring a running copy's window to the front.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::UI::Shell::{
    GetCurrentProcessExplicitAppUserModelID, SetCurrentProcessExplicitAppUserModelID,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

/// The most UTF-16 units an AppUserModelID may have (`SetCurrentProcess…`
/// documents 128, terminator included in the shell's own buffer, so the id
/// itself stops at 128).
const MAX_AUMID_UNITS: usize = 128;

/// The first buffer for the Windows folder (`MAX_PATH`); a longer answer
/// grows it.
const FIRST_BUFFER: usize = 260;

/// What the shell answers when the process has no explicit id: `E_FAIL`
/// (read on Windows 11; `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)` is accepted too,
/// as the documentation leaves the code open).
#[allow(clippy::cast_possible_wrap)]
const NOT_SET: [i32; 2] = [0x8000_4005_u32 as i32, 0x8007_0490_u32 as i32];

/// Whether `value` is an HRESULT that says success.
fn succeeded(value: i32) -> bool {
    value >= 0
}

/// The error for a failed HRESULT, named by what was asked.
fn hresult_error(what: &str, hr: i32) -> io::Error {
    io::Error::other(format!("{what} failed (HRESULT {hr:#010x})"))
}

/// The UTF-16 form of `id`, NUL-terminated, once it is a valid AppUserModelID:
/// not empty, no NUL, no space, at most 128 units. The checks run before any
/// call into the OS.
fn aumid_wide(id: &str) -> io::Result<Vec<u16>> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidInput, why.to_owned());
    if id.is_empty() {
        return Err(bad("an AppUserModelID can't be empty"));
    }
    if id.contains('\0') {
        return Err(bad("an AppUserModelID can't contain a NUL"));
    }
    if id.contains(' ') {
        return Err(bad("an AppUserModelID can't contain a space"));
    }
    let mut wide: Vec<u16> = id.encode_utf16().collect();
    if wide.len() > MAX_AUMID_UNITS {
        return Err(bad("an AppUserModelID is at most 128 UTF-16 units"));
    }
    wide.push(0);
    Ok(wide)
}

/// Gives this process the explicit AppUserModelID `id`, before it makes any
/// window or tray icon, so the taskbar groups them under it.
///
/// # Errors
/// [`io::ErrorKind::InvalidInput`] for an empty id, one with a NUL or a space,
/// or one over 128 UTF-16 units (nothing is asked of the OS); otherwise the
/// shell's refusal.
pub fn set_app_user_model_id(id: &str) -> io::Result<()> {
    let wide = aumid_wide(id)?;
    // SAFETY: `wide` is NUL-terminated and outlives the call, which copies it.
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(wide.as_ptr()) };
    if succeeded(hr) {
        Ok(())
    } else {
        Err(hresult_error("setting the AppUserModelID", hr))
    }
}

/// The explicit AppUserModelID of this process, or `None` when none is set.
///
/// # Errors
/// The shell's refusal, or an id that isn't valid UTF-16.
pub fn app_user_model_id() -> io::Result<Option<String>> {
    let mut out: *mut u16 = std::ptr::null_mut();
    // SAFETY: `out` is a valid place for the callee to store an owned pointer.
    let hr = unsafe { GetCurrentProcessExplicitAppUserModelID(&raw mut out) };
    if NOT_SET.contains(&hr) {
        return Ok(None);
    }
    if !succeeded(hr) {
        return Err(hresult_error("reading the AppUserModelID", hr));
    }
    if out.is_null() {
        return Ok(None);
    }
    // SAFETY: on success `out` points at a NUL-terminated UTF-16 string the
    // callee allocated with `CoTaskMemAlloc`; it is read to its terminator
    // and released exactly once below.
    let text = unsafe {
        let mut len = 0;
        while *out.add(len) != 0 {
            len += 1;
        }
        String::from_utf16(std::slice::from_raw_parts(out, len))
    };
    // SAFETY: `out` came from `CoTaskMemAlloc` and isn't used after this.
    unsafe { CoTaskMemFree(out.cast()) };
    text.map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The Windows folder (`C:\Windows`), always an absolute path.
///
/// # Errors
/// The OS's refusal, or an answer that isn't absolute.
pub fn windows_dir() -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; FIRST_BUFFER];
    loop {
        let size = u32::try_from(buffer.len())
            .map_err(|_| io::Error::other("the Windows folder's path is too long"))?;
        // SAFETY: `buffer` is writable for `size` UTF-16 units.
        let written = unsafe { GetWindowsDirectoryW(buffer.as_mut_ptr(), size) } as usize;
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        if written >= buffer.len() {
            // Too short: `written` is the size needed, terminator included.
            buffer.resize(written + 1, 0);
            continue;
        }
        let path = PathBuf::from(OsString::from_wide(&buffer[..written]));
        return if path.is_absolute() {
            Ok(path)
        } else {
            Err(io::Error::other(
                "the Windows folder isn't an absolute path",
            ))
        };
    }
}

/// Lets any process bring its window to the front (`AllowSetForegroundWindow`
/// with `ASFW_ANY`): the App calls it before it hands its launch to a
/// running copy, so that copy's window may come forward.
///
/// # Errors
/// The OS's refusal. The caller only logs it: the hand-off still works.
pub fn allow_any_foreground() -> io::Result<()> {
    // SAFETY: takes a process id (here the "any process" marker) and no pointers.
    if unsafe { AllowSetForegroundWindow(ASFW_ANY) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_the_shell_would_refuse_is_refused_before_the_call() {
        let too_long = "a".repeat(MAX_AUMID_UNITS + 1);
        for bad in ["", "a b", "a\0b", " ", too_long.as_str()] {
            let err = set_app_user_model_id(bad).expect_err(bad);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{bad:?}");
        }
        assert!(aumid_wide(&"a".repeat(MAX_AUMID_UNITS)).is_ok());
    }

    #[test]
    fn an_id_set_reads_back_equal() {
        // A test process of its own: no other test here sets or reads one.
        assert_eq!(app_user_model_id().expect("read"), None);
        set_app_user_model_id("dev.izzat.chonkfs.test").expect("set");
        assert_eq!(
            app_user_model_id().expect("read").as_deref(),
            Some("dev.izzat.chonkfs.test")
        );
    }

    #[test]
    fn the_windows_folder_is_absolute_and_holds_explorer() {
        let dir = windows_dir().expect("windows dir");
        assert!(dir.is_absolute(), "{dir:?}");
        assert!(dir.join("explorer.exe").is_file(), "{dir:?}");
    }
}
