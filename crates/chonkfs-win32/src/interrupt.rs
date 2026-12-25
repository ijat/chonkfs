//! Being told of Ctrl-C instead of being ended by it.
//!
//! Why it exists: a conversion interrupted before its swap removes its
//! unfinished file first, and one past it finishes; `std` has no way to say so.

use std::io;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::TRUE;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::core::BOOL;

type Handler = Box<dyn Fn() + Send + Sync>;

static HANDLER: OnceLock<Handler> = OnceLock::new();

/// Runs `handler`, on a thread Windows makes for it, at each Ctrl-C,
/// Ctrl-Break and closing of this process's console. The first two no longer
/// end the process; after a closing Windows ends it once `handler` returned.
///
/// # Errors
/// The OS error, or that a handler is set already: there is one per process.
pub fn on_interrupt(handler: impl Fn() + Send + Sync + 'static) -> io::Result<()> {
    HANDLER
        .set(Box::new(handler))
        .map_err(|_| io::Error::other("an interrupt handler is set already"))?;
    // SAFETY: `route` has the signature asked for and lives as long as the
    // process.
    if unsafe { SetConsoleCtrlHandler(Some(route), TRUE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Called by Windows on its own thread.
unsafe extern "system" fn route(_event: u32) -> BOOL {
    if let Some(handler) = HANDLER.get() {
        // Unwinding must not cross into Windows; the event counts as handled.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(handler));
    }
    TRUE
}
