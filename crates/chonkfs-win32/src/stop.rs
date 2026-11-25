//! The named stop event: a serving process creates `Local\chonkfs-stop-<pid>`
//! for itself and waits on it; whoever asks it to stop signals it.
//!
//! Security: the name holds only a decimal pid, never image or user text.
//! The creator uses the default security descriptor (its token's default
//! DACL), and creation fails when the name already exists, so a process that
//! squatted the name can deny service but never receive a stop request meant
//! for the daemon. Requesters open the event with `EVENT_MODIFY_STATE` only.
//! `Local\` is used because `Global\` needs `SeCreateGlobalPrivilege`.

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent, WaitForSingleObject,
};

/// The event's name for a process: `Local\chonkfs-stop-<pid>`, NUL-terminated
/// UTF-16. Built from a `u32` only.
fn event_name(pid: u32) -> Vec<u16> {
    format!("Local\\chonkfs-stop-{pid}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// The stop event of the current process, owned by it and closed on drop.
#[derive(Debug)]
pub struct StopEvent {
    handle: OwnedHandle,
}

impl StopEvent {
    /// Creates this process's stop event: manual reset, not set, default
    /// security. Fails with [`io::ErrorKind::AlreadyExists`] when an event of
    /// that name exists (this process created one already, or another
    /// process took the name): the caller must not trust it.
    pub fn create() -> io::Result<StopEvent> {
        let name = event_name(std::process::id());
        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the
        // call; null security attributes select the default descriptor.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: reads the calling thread's last error right after the call
        // above, before anything else can overwrite it.
        let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        // SAFETY: `raw` is a valid handle `CreateEventW` returned and nothing
        // else owns it; `OwnedHandle` takes sole ownership and closes it.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        if already {
            drop(handle);
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the stop event of this process already exists",
            ));
        }
        Ok(StopEvent { handle })
    }

    /// Waits until the event is set (`true`) or `timeout` passes (`false`);
    /// `None` waits without limit. Durations beyond what the OS call takes
    /// are clamped to its largest finite wait.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<bool> {
        let ms = match timeout {
            None => INFINITE,
            Some(d) => u32::try_from(d.as_millis())
                .unwrap_or(INFINITE - 1)
                .min(INFINITE - 1),
        };
        // SAFETY: the handle is a valid event handle owned by `self` for the
        // whole call.
        let r = unsafe { WaitForSingleObject(self.handle.as_raw_handle(), ms) };
        match r {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            WAIT_FAILED => Err(io::Error::last_os_error()),
            other => Err(io::Error::other(format!(
                "unexpected wait result {other:#x}"
            ))),
        }
    }
}

/// What [`request_stop`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopRequest {
    /// The event exists and was set.
    Sent,
    /// No event of that name is reachable from this session: the process
    /// isn't listening (or has gone, or lives in another session).
    NoListener,
}

/// Sets the stop event of process `pid`.
pub fn request_stop(pid: u32) -> io::Result<StopRequest> {
    let name = event_name(pid);
    // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the call.
    let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if raw.is_null() {
        let err = io::Error::last_os_error();
        return if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            Ok(StopRequest::NoListener)
        } else {
            Err(err)
        };
    }
    // SAFETY: `raw` is a valid handle `OpenEventW` returned and nothing else
    // owns it; `OwnedHandle` takes sole ownership and closes it.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: the handle is a valid event handle opened with
    // `EVENT_MODIFY_STATE`, owned by `handle` for the whole call.
    let ok = unsafe { SetEvent(handle.as_raw_handle()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(StopRequest::Sent)
}
