//! One mount through Dokany and its lifecycle (plan D6), the loader (D2) and the outside
//! unmount.
//!
//! Order of [`serve`], always in the calling thread: load `dokan2.dll` (cached) → parse the
//! drive letter → take the process's one serving slot → create the stop event, so a registered
//! daemon always has a listener → `Filesystem::init` → `DokanCreateFileSystem` → wait for a
//! stop (the stop event, a console event, or the volume removed from outside) → `DokanCloseHandle`
//! (unmounts if still mounted and waits for Dokany's threads) → close every handle Dokany never
//! closed (R1) → `Filesystem::destroy`, exactly once → return. The console handler a foreground
//! mount registers outlives `serve`: the caller closes the image afterwards and then calls
//! [`console_release`] (`crate::console_finished`), so closing the console waits for that close.
//!
//! Each step that must be undone is a guard whose `Drop` undoes it, declared in the order that
//! makes the drops run in reverse: the Dokany session first, then the mapper (its handles give
//! their references back), then `destroy`, then the stop event. So the order holds on every
//! path out, an early return or a panic alike, and nothing runs after `serve` returned.
//!
//! Waiting never blocks on Dokany: the loop waits on the stop event for [`POLL`] at a time and
//! asks Dokany whether the volume closed with a zero wait. The only call that waits on Dokany is
//! its own `DokanCloseHandle` at the stop. Nothing here kills a process or retries a stop.

use std::ffi::{CStr, c_void};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::Duration;

use chonkfs_vfs::{Filesystem, MountError, MountOptions, UNMOUNT_TIMEOUT, UnmountOutcome};
use chonkfs_win32::{StopEvent, StopRequest, drive_letter_in_use, request_stop};
use tracing::{info, warn};

use crate::ffi;
use crate::mapping::Mapper;

/// How long one wait on the stop event lasts before the console flag and Dokany are asked.
const POLL: Duration = Duration::from_millis(100);

/// The lowest and the first excluded `DokanVersion()` this build accepts: Dokany 2.x.
const VERSIONS: std::ops::Range<u32> = 200..300;

/// The console handler and the stop event are per process, so one mount per process at a time.
static SERVING: AtomicBool = AtomicBool::new(false);

/// The loader's outcome, once per process: the module path and versions, or why not.
static LOADED: OnceLock<Result<Loaded, String>> = OnceLock::new();

// The callbacks share the mapper across Dokany's threads.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Mapper>();
};

/// What the loader found.
#[derive(Debug)]
struct Loaded {
    path: String,
    version: u32,
    driver_version: u32,
}

fn mount_error(detail: impl Into<String>) -> MountError {
    MountError::Mount {
        detail: detail.into(),
    }
}

/// Loads `dokan2.dll` once per process; every later call answers from the cache.
fn loaded() -> Result<&'static Loaded, MountError> {
    LOADED
        .get_or_init(load)
        .as_ref()
        .map_err(|reason| MountError::Unavailable {
            reason: reason.clone(),
        })
}

fn load() -> Result<Loaded, String> {
    let mut r = ffi::LoadResult::new();
    // SAFETY: `r` is a valid, writable result struct. `cds_load` is not thread-safe; it runs
    // only here, inside `OnceLock::get_or_init`, which runs it at most once.
    let stage = unsafe { ffi::cds_load(&mut r) };
    let err = r.error;
    let why = match stage {
        ffi::LOAD_OK => None,
        ffi::LOAD_SYSTEM_DIR => Some(format!(
            "the system directory could not be read (Win32 error {err})"
        )),
        ffi::LOAD_LIBRARY => Some(format!(
            "dokan2.dll could not be loaded from the system directory (Win32 error {err}); \
             install Dokany 2.x"
        )),
        ffi::LOAD_MODULE_PATH => Some(format!(
            "the loaded dokan2.dll has no readable path (Win32 error {err})"
        )),
        ffi::LOAD_WRONG_PATH => Some(format!(
            "the dokan2.dll in this process is {}, not the one in the system directory",
            r.path()
        )),
        ffi::LOAD_SNAPSHOT => Some(format!(
            "the modules of this process could not be listed (Win32 error {err})"
        )),
        ffi::LOAD_MODULE_COUNT => Some(format!(
            "{} modules named dokan2.dll are loaded in this process, not one",
            r.modules
        )),
        ffi::LOAD_SYMBOL => Some(format!(
            "dokan2.dll ({}) has no {} (Win32 error {err}); install Dokany 2.x",
            r.path(),
            r.symbol()
        )),
        other => Some(format!(
            "the Dokany loader stopped at unknown stage {other}"
        )),
    };
    if let Some(why) = why {
        return Err(format!("Dokany 2.x is not usable: {why}"));
    }
    if !VERSIONS.contains(&r.version) || r.driver_version == 0 {
        return Err(format!(
            "Dokany 2.x is needed: {} is version {} with driver version {} (0: the driver did \
             not answer)",
            r.path(),
            r.version,
            r.driver_version
        ));
    }
    Ok(Loaded {
        path: r.path(),
        version: r.version,
        driver_version: r.driver_version,
    })
}

/// Whether Dokany can serve here: the DLL loads as D2 demands and is version 2.x.
pub(crate) fn check_available() -> Result<(), MountError> {
    loaded().map(|_| ())
}

/// The drive letter of a mount point given as `X:`, `x:` or `X:\` (D4), upper case; `None` for
/// anything else.
pub(crate) fn drive_letter(mountpoint: &Path) -> Option<u8> {
    let s = mountpoint.to_str()?.as_bytes();
    let (&letter, rest) = s.split_first()?;
    if !letter.is_ascii_alphabetic() || !(rest == b":" || rest == b":\\") {
        return None;
    }
    Some(letter.to_ascii_uppercase())
}

/// Mounts `fs` on the drive letter `opts.mountpoint` names and serves it until a stop.
pub(crate) fn serve(fs: Arc<dyn Filesystem>, opts: &MountOptions) -> Result<(), MountError> {
    let dll = loaded()?;
    let letter = drive_letter(&opts.mountpoint).ok_or_else(|| {
        mount_error(format!(
            "{} is not a drive letter; give a free drive letter such as X:",
            opts.mountpoint.display()
        ))
    })?;
    let drive = char::from(letter);
    let shown = format!("{drive}:");
    let _slot = Slot::take()?;
    if drive_letter_in_use(letter) {
        return Err(mount_error(format!(
            "drive {drive}: is in use; give a free drive letter"
        )));
    }
    let stop = StopEvent::create().map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            mount_error("another process holds this mount's stop event; not mounting")
        } else {
            mount_error(format!("can't create the stop event: {e}"))
        }
    })?;
    let props = fs.properties();
    let read_only = opts.read_only || props.read_only;

    // Declared in this order so the drops run in reverse: see the module docs.
    let started = Started::init(fs.clone())?;
    let mapper = Mapper::new(fs);
    console_attach();
    let session = Mounted::mount(&mapper, letter, props.case_sensitive, read_only, drive)?;
    info!(
        drive = %shown,
        dll = %dll.path,
        version = dll.version,
        driver_version = dll.driver_version,
        read_only,
        "serving through Dokany"
    );

    let why = wait(&stop, &session);
    match &why {
        Ok(Why::Stop) => info!(drive = %shown, "stop requested"),
        Ok(Why::Console) => info!(drive = %shown, "stop from the console"),
        Ok(Why::Removed) => info!(
            drive = %shown,
            "the volume was removed from outside (eject --force, dokanctl /u, or Dokany's \
             request timeout)"
        ),
        Err(_) => {}
    }
    drop(session);
    // The console handler stays: the caller closes the image after this returns, and a console
    // close must wait for that, not end the process now (`console_release`).
    release_leftovers(&mapper);
    drop(mapper);
    started.destroy();
    drop(stop);
    why.map(|_| info!(drive = %shown, "unmounted"))
}

/// Why serving stopped.
enum Why {
    /// The stop event was set (`chonkfs eject`, [`request_unmount`]).
    Stop,
    /// Ctrl+C, Ctrl+Break or the console closing (a foreground mount).
    Console,
    /// Dokany closed the volume: removed from outside, or its request timeout.
    Removed,
}

fn wait(stop: &StopEvent, session: &Mounted) -> Result<Why, MountError> {
    loop {
        match stop.wait(Some(POLL)) {
            Ok(true) => return Ok(Why::Stop),
            Ok(false) => {}
            Err(e) => {
                return Err(MountError::Serve {
                    detail: format!("waiting on the stop event failed: {e}; unmounted"),
                });
            }
        }
        // SAFETY: only reads a flag the console handler sets.
        if unsafe { ffi::cds_console_requested() } != 0 {
            return Ok(Why::Console);
        }
        if session.closed() {
            return Ok(Why::Removed);
        }
    }
}

/// Closes every handle Dokany never closed before it stopped (R1), so their core references
/// are given back before `destroy`.
fn release_leftovers(mapper: &Mapper) {
    let left = mapper.leftovers();
    if left.is_empty() {
        return;
    }
    warn!(
        count = left.len(),
        "closing handles Dokany did not close before the stop"
    );
    for (id, path) in left {
        tracing::debug!(handle = id.0, path, "closed at the stop");
        mapper.close(id);
    }
}

/// The process-wide serving slot.
struct Slot;

impl Slot {
    fn take() -> Result<Self, MountError> {
        SERVING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| {
                mount_error(
                    "this process already serves a Dokany mount (the stop event and the console \
                     handler are per process, so one at a time)",
                )
            })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        SERVING.store(false, Ordering::Release);
    }
}

/// `Filesystem::init` ran; `destroy` runs exactly once when this goes, on every path.
struct Started {
    fs: Arc<dyn Filesystem>,
}

impl Started {
    /// Starts the volume. A failed start is destroyed here before the error is returned.
    fn init(fs: Arc<dyn Filesystem>) -> Result<Self, MountError> {
        let started = Self { fs };
        started
            .fs
            .init()
            .map_err(|e| mount_error(format!("the volume failed to start: {e}")))?;
        Ok(started)
    }

    fn destroy(self) {
        drop(self);
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        self.fs.destroy();
    }
}

/// Registers chonkfs's console control handler (once per process) and clears its flag. It stays
/// registered after `serve` returns, until [`console_release`].
fn console_attach() {
    // SAFETY: registers the shim's handler and resets its event; serialized by the serving slot.
    unsafe { ffi::cds_console_attach() };
}

/// The process has finished with the image: unregisters the console handler and lets a waiting
/// console close end the process. Safe to call any number of times, attached or not.
pub(crate) fn console_release() {
    // SAFETY: unregisters the shim's handler if registered and sets an event created once and
    // never closed; both calls are safe from any thread at any time.
    unsafe { ffi::cds_console_release() };
}

/// A live Dokany instance; dropping it unmounts and waits for Dokany's threads.
struct Mounted(*mut ffi::Session);

impl Mounted {
    fn mount(
        mapper: &Mapper,
        letter: u8,
        case_sensitive: bool,
        read_only: bool,
        drive: char,
    ) -> Result<Self, MountError> {
        let ctx: *mut c_void = std::ptr::from_ref(mapper).cast_mut().cast();
        let mut raw: *mut ffi::Session = std::ptr::null_mut();
        // SAFETY: `ctx` points to a `Mapper` that outlives the session: the caller drops this
        // `Mounted` (whose drop returns only after Dokany's threads are gone) before the mapper,
        // and the callbacks only make shared references to it (`Mapper` is `Sync`). `raw` is a
        // valid out-pointer. The DLL is loaded (`loaded()` succeeded before).
        let rc = unsafe {
            ffi::cds_mount(
                ctx,
                u16::from(letter),
                i32::from(case_sensitive),
                i32::from(read_only),
                &mut raw,
            )
        };
        if rc != 0 || raw.is_null() {
            return Err(mount_error(if rc < 0 {
                // SAFETY: returns a pointer to a static NUL-terminated string.
                let name = unsafe { CStr::from_ptr(ffi::cds_mount_code_name(rc)) };
                format!(
                    "Dokany refused to mount {drive}: ({}, {rc})",
                    name.to_string_lossy()
                )
            } else {
                format!(
                    "setting up the Dokany mount on {drive}: failed (Win32 error {rc}); nothing \
                     was mounted"
                )
            }));
        }
        Ok(Self(raw))
    }

    /// Whether Dokany reports the volume closed; never waits.
    fn closed(&self) -> bool {
        // SAFETY: `self.0` is a live session until `drop`.
        unsafe { ffi::cds_closed(self.0) != 0 }
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // SAFETY: `self.0` is live and is freed exactly once, here; no callback runs after
        // `cds_unmount` returned.
        unsafe { ffi::cds_unmount(self.0) };
    }
}

/// Sets this process's stop event, which the running [`serve`] waits on.
pub(crate) fn request_unmount() -> bool {
    matches!(request_stop(std::process::id()), Ok(StopRequest::Sent))
}

/// `DokanRemoveMountPoint` on the letter, bounded by [`UNMOUNT_TIMEOUT`]. Never touches the
/// volume through the file system. A call that doesn't return in time is left running on its
/// thread, never waited for or retried.
pub(crate) fn unmount(mountpoint: &Path) -> UnmountOutcome {
    if let Err(e) = loaded() {
        return UnmountOutcome::Failed(e.to_string());
    }
    let Some(letter) = drive_letter(mountpoint) else {
        return UnmountOutcome::Failed(format!("{} is not a drive letter", mountpoint.display()));
    };
    let drive = char::from(letter);
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("chonkfs-dokany-unmount".into())
        .spawn(move || {
            // SAFETY: the DLL is loaded and `letter` is an ASCII upper-case letter.
            let r = unsafe { ffi::cds_remove_mount_point(u16::from(letter)) };
            let _ = tx.send(r);
        });
    if let Err(e) = spawned {
        return UnmountOutcome::Failed(format!("can't start the unmount thread: {e}"));
    }
    match rx.recv_timeout(UNMOUNT_TIMEOUT) {
        Ok(1) => UnmountOutcome::Done,
        Ok(_) => UnmountOutcome::Failed(format!(
            "Dokany did not remove {drive}: (no Dokany volume there, or it refused)"
        )),
        Err(_) => UnmountOutcome::Failed(format!(
            "Dokany did not answer within {} s about {drive}:; left alone",
            UNMOUNT_TIMEOUT.as_secs()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_letters_in_the_three_forms_and_nothing_else() {
        for (s, want) in [
            ("X:", Some(b'X')),
            ("x:", Some(b'X')),
            ("X:\\", Some(b'X')),
            ("a:", Some(b'A')),
            ("X", None),
            ("X:/", None),
            ("X:\\dir", None),
            ("XY:", None),
            ("1:", None),
            ("\\\\?\\X:", None),
            ("\\\\server\\share", None),
            ("C:\\mnt", None),
            ("", None),
            ("é:", None),
        ] {
            assert_eq!(drive_letter(Path::new(s)), want, "{s:?}");
        }
    }

    fn decision(requester: &str, owner: &str) -> i32 {
        let r: Vec<u16> = requester.encode_utf16().chain(Some(0)).collect();
        let o: Vec<u16> = owner.encode_utf16().chain(Some(0)).collect();
        // SAFETY: two NUL-terminated UTF-16 strings alive for the call.
        unsafe { ffi::cds_requester_decision_for_test(r.as_ptr(), o.as_ptr()) }
    }

    #[test]
    fn only_the_mounting_user_and_local_system_may_open() {
        let me = "S-1-5-21-1111111111-2222222222-3333333333-1001";
        assert_eq!(decision(me, me), 1, "the mounting user");
        assert_eq!(decision("S-1-5-18", me), 1, "LocalSystem");
        for other in [
            "S-1-5-21-1111111111-2222222222-3333333333-1002", // another user of the machine
            "S-1-5-21-9999999999-2222222222-3333333333-1001", // same RID, other domain
            "S-1-5-19",                                       // LOCAL SERVICE
            "S-1-5-20",                                       // NETWORK SERVICE
            "S-1-5-32-544",                                   // Administrators
            "S-1-1-0",                                        // Everyone
            "S-1-5-7",                                        // Anonymous
        ] {
            assert_eq!(decision(other, me), 0, "{other} must be denied");
        }
        // LocalSystem as the owner does not let others in.
        assert_eq!(decision("S-1-5-19", "S-1-5-18"), 0);
        assert_eq!(decision("S-1-5-18", "S-1-5-18"), 1);
    }

    /// The whole D5 decision on a token of this process's own user (so its SID is the owner's),
    /// built by the shim in one of the forms `dokany_shim.h` lists.
    fn token_decision(kind: i32) -> i32 {
        // SAFETY: takes an integer, builds and closes its own tokens.
        unsafe { ffi::cds_token_decision_for_test(kind) }
    }

    #[test]
    fn a_confined_token_of_the_mounting_user_is_refused() {
        // The numbers are dokany_shim.h's CDS_TOKEN_* kinds.
        for (kind, name, want) in [
            (0, "primary", 1),
            (1, "impersonation at SecurityImpersonation", 1),
            (2, "impersonation at SecurityDelegation", 1),
            (3, "impersonation at SecurityIdentification", 0),
            (4, "impersonation at SecurityAnonymous", 0),
            (5, "restricted", 0),
            (6, "write-restricted", 0),
            (7, "medium integrity", 1),
            (8, "low integrity", 0),
            (9, "untrusted integrity", 0),
        ] {
            assert_eq!(token_decision(kind), want, "{name}");
        }
    }

    #[test]
    fn a_sid_that_does_not_parse_is_not_a_decision() {
        assert_eq!(decision("not a sid", "S-1-5-18"), -1);
        assert_eq!(decision("S-1-5-18", ""), -1);
    }

    #[test]
    fn the_loader_answers_the_same_twice() {
        let first = check_available();
        assert_eq!(first, check_available());
    }
}
