//! The folder dialog (`IFileOpenDialog` picking folders), on a thread of its
//! own: `Show` runs a message loop until the dialog closes, so it never runs
//! on the caller's thread, which is an application's event loop.
//!
//! The thread is not joined. A process that ends while the dialog is open
//! takes the thread with it.

use std::ffi::{OsString, c_void};
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    SIGDN_FILESYSPATH,
};

fn failed(e: windows::core::Error) -> io::Error {
    io::Error::other(format!("the folder dialog: {e}"))
}

/// Shows the folder dialog owned by the window `owner` (an `HWND`; none for a
/// dialog of its own) and returns at once. `done` is called exactly once, on
/// the dialog's thread, with the folder picked, `None` when the dialog was
/// cancelled, or the reason it could not be shown.
///
/// The caller keeps to one dialog at a time.
pub fn choose_folder(
    owner: Option<u64>,
    done: impl FnOnce(io::Result<Option<PathBuf>>) + Send + 'static,
) {
    // Shared, so that `done` still runs when the thread can't start.
    let done = Arc::new(Mutex::new(Some(done)));
    let theirs = Arc::clone(&done);
    let spawned = thread::Builder::new()
        .name("chonkfs-folder-dialog".into())
        .spawn(move || answer(&theirs, run(owner)));
    if let Err(why) = spawned {
        answer(&done, Err(why));
    }
}

/// Calls `done`, if nothing has yet.
fn answer<F: FnOnce(io::Result<Option<PathBuf>>)>(
    done: &Mutex<Option<F>>,
    picked: io::Result<Option<PathBuf>>,
) {
    let done = done.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(done) = done {
        done(picked);
    }
}

/// Runs the dialog on this thread, which has no COM apartment yet.
fn run(owner: Option<u64>) -> io::Result<Option<PathBuf>> {
    // SAFETY: initialises COM for this new thread; paired with
    // `CoUninitialize` below only when it succeeded.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) }
        .ok()
        .map_err(failed)?;
    let picked = show(owner);
    // SAFETY: pairs the successful `CoInitializeEx` of this thread above; the
    // interfaces `show` made are released by now.
    unsafe { CoUninitialize() };
    picked.map_err(failed)
}

fn show(owner: Option<u64>) -> windows::core::Result<Option<PathBuf>> {
    // SAFETY: COM is initialised on this thread; the class is the system's and
    // the interface asked for is its own.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) }?;
    // SAFETY: a live interface of this thread's apartment.
    let options = unsafe { dialog.GetOptions() }?;
    // SAFETY: as above; the flags only narrow what the dialog offers.
    unsafe {
        dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR)
    }?;
    let owner = owner.map(|handle| HWND(handle as usize as *mut c_void));
    // SAFETY: a live interface; the owner is a window handle or none, and a
    // stale one only makes the call fail.
    match unsafe { dialog.Show(owner) } {
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
        shown => shown?,
    }
    // SAFETY: a live interface, after a `Show` that succeeded.
    let item = unsafe { dialog.GetResult() }?;
    // SAFETY: a live item; the string it returns is ours to free.
    let name = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }?;
    // SAFETY: a successful `GetDisplayName` gives a NUL-terminated string that
    // stays valid until it is freed below.
    let path = PathBuf::from(OsString::from_wide(unsafe { name.as_wide() }));
    // SAFETY: the string came from `CoTaskMemAlloc` and isn't used after this.
    unsafe { CoTaskMemFree(Some(name.0.cast::<c_void>())) };
    Ok(path.is_absolute().then_some(path))
}
