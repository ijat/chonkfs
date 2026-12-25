//! Windows Hello as a question before a saved key is used. It guards no secret:
//! it only answers whether the person at the screen confirmed it was them.
//!
//! The prompt belongs to a window. With a console program that is its console's
//! window; an application passes its own, since a console-less child has none.
//! Without either, nothing is asked: a prompt owned by an invisible window of
//! the child is shown without the focus, and what the user types would go to
//! the window in front.

use std::io;
use std::thread;
use std::time::{Duration, Instant};

use windows::Security::Credentials::UI::{
    UserConsentVerificationResult, UserConsentVerifier, UserConsentVerifierAvailability,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::{
    IUserConsentVerifierInterop, RO_INIT_MULTITHREADED, RoInitialize,
};
use windows::core::{HSTRING, factory};
use windows_future::{AsyncStatus, IAsyncOperation};
use windows_sys::Win32::System::Console::GetConsoleWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;

/// How often an open question is looked at.
const POLL: Duration = Duration::from_millis(100);
/// Longest wait for the answer to the availability question.
const AVAILABILITY_WAIT: Duration = Duration::from_secs(10);

/// Whether this account can be asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Yes.
    Available,
    /// No PIN, fingerprint or face is set up.
    NotSetUp,
    /// Turned off by policy.
    Disabled,
    /// The device is in use.
    Busy,
}

/// How a question ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The user confirmed.
    Verified,
    /// The user closed the question.
    Cancelled,
    /// Nobody answered in time; the dialog may stay on screen, and an answer
    /// to it later reaches nobody.
    TimedOut,
    /// Nothing is set up to ask with.
    NotSetUp,
    /// Too many wrong tries, or a policy said no.
    Refused,
}

fn failed(e: windows::core::Error) -> io::Error {
    io::Error::other(format!("Windows Hello: {e}"))
}

/// Starts the Windows Runtime on this thread. A thread that already has
/// another kind of apartment keeps it, which these calls work in as well.
fn start_runtime() {
    // SAFETY: initialises COM for the calling thread; the call that would undo
    // it is left to the thread's end.
    let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
}

/// Polls `op` until it ends or `limit` passes. `None` for the latter.
fn finish<T>(op: &IAsyncOperation<T>, limit: Duration) -> io::Result<Option<T>>
where
    T: windows::core::RuntimeType + 'static,
{
    let end = Instant::now() + limit;
    loop {
        if op.Status().map_err(failed)? != AsyncStatus::Started {
            return op.GetResults().map(Some).map_err(failed);
        }
        if Instant::now() >= end {
            // The dialog stays (seen on Windows 11); its answer is discarded.
            let _ = op.Cancel();
            return Ok(None);
        }
        thread::sleep(POLL);
    }
}

/// Whether this account can be asked. Shows nothing.
///
/// # Errors
/// The runtime's refusal, or no answer in time.
pub fn availability() -> io::Result<Availability> {
    start_runtime();
    let op = UserConsentVerifier::CheckAvailabilityAsync().map_err(failed)?;
    let value = finish(&op, AVAILABILITY_WAIT)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "Windows Hello gave no answer"))?;
    Ok(match value {
        UserConsentVerifierAvailability::Available => Availability::Available,
        UserConsentVerifierAvailability::DisabledByPolicy => Availability::Disabled,
        UserConsentVerifierAvailability::DeviceBusy => Availability::Busy,
        // A machine without Hello set up answers "device not present" too.
        _ => Availability::NotSetUp,
    })
}

/// The window the question belongs to: `window` if it names one, else the
/// console's.
fn owner(window: Option<u64>) -> io::Result<HWND> {
    let handle = match window {
        Some(handle) => handle as usize as *mut core::ffi::c_void,
        // SAFETY: asks for this process's console window; nothing is passed.
        None => unsafe { GetConsoleWindow() },
    };
    // SAFETY: `IsWindow` accepts any value and only answers whether it is one.
    if handle.is_null() || unsafe { IsWindow(handle) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "there is no window to show the Windows Hello prompt in",
        ));
    }
    Ok(HWND(handle))
}

/// Asks the user to confirm with Windows Hello, showing `message`, and waits at
/// most `limit`.
///
/// # Errors
/// No window to ask in, or the runtime's refusal.
pub fn request(message: &str, window: Option<u64>, limit: Duration) -> io::Result<Answer> {
    let owner = owner(window)?;
    start_runtime();
    let interop: IUserConsentVerifierInterop =
        factory::<UserConsentVerifier, IUserConsentVerifierInterop>().map_err(failed)?;
    // SAFETY: `owner` was checked to be a window, and the message is copied by
    // the call.
    let op: IAsyncOperation<UserConsentVerificationResult> =
        unsafe { interop.RequestVerificationForWindowAsync(owner, &HSTRING::from(message)) }
            .map_err(failed)?;
    let Some(result) = finish(&op, limit)? else {
        return Ok(Answer::TimedOut);
    };
    Ok(match result {
        UserConsentVerificationResult::Verified => Answer::Verified,
        UserConsentVerificationResult::Canceled => Answer::Cancelled,
        UserConsentVerificationResult::DeviceNotPresent
        | UserConsentVerificationResult::NotConfiguredForUser => Answer::NotSetUp,
        _ => Answer::Refused,
    })
}
