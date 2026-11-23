//! One mount: the session state callbacks see, and the lifecycle around
//! libfuse's loop (plan D20, invariant I-EXIT).
//!
//! Order, always in the calling thread: create the session → install signal
//! handlers → start the unmount watcher → mount → serve until the kernel
//! lets go → `fuse_session_unmount` → stop the watcher → restore the
//! handlers → destroy the session (on Linux this is where `destroy` runs).
//! The process never leaves `run` while the kernel still has the volume
//! mounted through a clean path: every way out (SIGINT/SIGTERM/SIGHUP, a
//! volume that fails to start) becomes an unmount of our own mount point
//! through the OS's tool ([`os::unmount`], the bounded run
//! [`FuseBackend::unmount`](crate::FuseBackend) gives `chonkfs eject` too), which ends the
//! loop. Only eject reads Linux's "not found" as already unmounted; here it
//! is a failure the watcher retries, since the mount may still be coming up
//! (F5).
//!
//! "The kernel let go" is per OS ([`os::kernel_released`]): macOS sends
//! DESTROY; Linux sends none (F3) and the mount table decides. Which loop
//! results an unmount can produce is per OS too ([`os::loop_ended_by_unmount`]:
//! on Linux a read racing the teardown, F8).

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chonkfs_vfs::{Filesystem, MountError, MountOptions, UNMOUNT_TIMEOUT, UnmountOutcome};
use tracing::{error, info, warn};

use crate::{abi, ffi, os};

/// Request threads for `fuse_session_loop_mt` (as probed, P3).
const MAX_THREADS: c_uint = 16;
/// Pause between unmount attempts that failed (e.g. a signal that arrived
/// while the mount was still being set up).
const RETRY_EVERY: Duration = Duration::from_millis(500);
/// Attempts per unmount request: 20 × 500 ms ≈ 10 s.
const ATTEMPTS: u32 = 20;

/// Wake-up bytes for the watcher. Signal numbers are sent as themselves.
const WAKE_QUIT: u8 = 0;
const WAKE_UNMOUNT: u8 = u8::MAX;

/// Signals are process-wide, so one FUSE mount per process at a time.
static SERVING: AtomicBool = AtomicBool::new(false);

/// What every callback sees: the volume and the session's state.
pub(crate) struct Session {
    pub(crate) fs: Arc<dyn Filesystem>,
    pub(crate) attr_timeout: Duration,
    pub(crate) entry_timeout: Duration,
    pub(crate) case_insensitive: bool,
    /// Set when the session must not serve (failed start): every request
    /// gets EIO until the unmount it triggered completes.
    refusing: AtomicBool,
    failure: Mutex<Option<String>>,
    destroyed: AtomicBool,
    /// Write end of the watcher's wake-up channel (non-blocking).
    wake: UnixStream,
}

impl Session {
    pub(crate) fn refusing(&self) -> bool {
        self.refusing.load(Ordering::Acquire)
    }

    /// FUSE `init`: checks what macFUSE agreed to (the Linux shim passes
    /// values that satisfy both checks), then starts the volume.
    pub(crate) fn init(&self, reply_buf_cleared: bool, case_accepted: bool) {
        if !reply_buf_cleared {
            // Fail closed: with REPLY_BUF on, every read above 65,024 bytes
            // fails with EIO under FSKit (spike r3, finding 2).
            self.fail(
                "macFUSE kept FUSE_DARWIN_CAP_REPLY_BUF enabled; reads above 64 KiB would fail, \
                 so the volume is not served"
                    .into(),
            );
            return;
        }
        if !case_accepted {
            warn!(
                "macFUSE rejected FUSE_DARWIN_CAP_CASE_INSENSITIVE: chonkfs still matches names \
                 case-insensitively, but tools may assume a case-sensitive volume"
            );
        }
        match self.fs.init() {
            Ok(()) => info!("volume is being served"),
            Err(e) => self.fail(format!("the volume failed to start: {e}")),
        }
    }

    /// FUSE `destroy` (macOS), or session teardown after a loop that ended
    /// without one (Linux, or a failed macOS session); runs the volume's
    /// `destroy` at most once.
    pub(crate) fn destroy(&self) {
        if !self.destroyed.swap(true, Ordering::AcqRel) {
            self.fs.destroy();
        }
    }

    /// Stops serving: refuse every request and unmount (I-EXIT: the loop
    /// ends because the kernel let go, never by leaving while mounted).
    fn fail(&self, why: String) {
        error!("{why}");
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(why);
        self.refusing.store(true, Ordering::Release);
        wake(&self.wake, WAKE_UNMOUNT);
    }

    fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Sends one byte to the watcher; a full channel already holds a request.
fn wake(tx: &UnixStream, byte: u8) {
    let mut tx = tx;
    if let Err(e) = tx.write(&[byte])
        && e.kind() != ErrorKind::WouldBlock
    {
        error!(error = %e, "can't wake the unmount watcher");
    }
}

fn mount_error(detail: impl Into<String>) -> MountError {
    MountError::Mount {
        detail: detail.into(),
    }
}

/// Mounts `fs` at `opts.mountpoint` and serves it until it is unmounted.
pub(crate) fn run(fs: Arc<dyn Filesystem>, opts: &MountOptions) -> Result<(), MountError> {
    let _slot = Slot::take()?;
    let args = abi::mount_args(opts)?;
    let mountpoint = abi::mountpoint_arg(opts)?;
    let table_path = os::mount_table_path(&opts.mountpoint);
    let (wake_rx, wake_tx) =
        UnixStream::pair().map_err(|e| mount_error(format!("can't create a socket pair: {e}")))?;
    wake_tx
        .set_nonblocking(true)
        .map_err(|e| mount_error(format!("can't configure the socket pair: {e}")))?;
    let session_wake = wake_tx
        .try_clone()
        .map_err(|e| mount_error(format!("can't clone a socket: {e}")))?;
    let case_insensitive = !fs.properties().case_sensitive;
    let session = Arc::new(Session {
        fs,
        attr_timeout: opts.attr_timeout,
        entry_timeout: opts.entry_timeout,
        case_insensitive,
        refusing: AtomicBool::new(false),
        failure: Mutex::new(None),
        destroyed: AtomicBool::new(false),
        wake: session_wake,
    });
    // `session` outlives `serve`, which destroys the libfuse session (the
    // only holder of this pointer) before returning.
    serve(
        &session,
        &args,
        &mountpoint,
        &wake_tx,
        wake_rx,
        &opts.mountpoint,
        &table_path,
    )
}

#[allow(clippy::too_many_arguments)]
fn serve(
    session: &Arc<Session>,
    args: &[CString],
    mountpoint: &CStr,
    wake_tx: &UnixStream,
    wake_rx: UnixStream,
    mount_path: &Path,
    table_path: &Path,
) -> Result<(), MountError> {
    let ud: *mut c_void = Arc::as_ptr(session).cast_mut().cast();
    let mut argv: Vec<*mut c_char> = args.iter().map(|a| a.as_ptr().cast_mut()).collect();
    let argc = c_int::try_from(argv.len()).map_err(|_| mount_error("too many mount options"))?;
    // SAFETY: `argv` holds `argc` pointers to NUL-terminated strings that
    // outlive the session (`args` is borrowed for all of `serve`); libfuse
    // only reads them and copies what it keeps. `ud` points to a `Session`
    // that outlives the libfuse session (see `run`); callbacks only create
    // shared references to it, and `Session` is `Sync`.
    let raw = unsafe { ffi::chonkfs_fuse_new(argc, argv.as_mut_ptr(), ud) };
    let fuse = FuseSession::new(raw)
        .ok_or_else(|| mount_error("libfuse refused to create a session (details on stderr)"))?;
    let signals = Signals::install(wake_tx)?;
    if signals.seen() {
        return Err(mount_error(
            "interrupted by a signal before mounting; nothing was mounted",
        ));
    }
    let watcher = Watcher::spawn(
        wake_rx,
        wake_tx,
        mount_path.to_path_buf(),
        RETRY_EVERY,
        unmount_for_signal,
    )?;

    info!(
        libfuse = %pkgversion(),
        mountpoint = %mount_path.display(),
        "mounting through {}",
        os::MOUNTED_THROUGH
    );
    // SAFETY: `fuse.0` is a live session; `mountpoint` is NUL-terminated and
    // outlives the call.
    if unsafe { ffi::chonkfs_fuse_mount(fuse.0, mountpoint.as_ptr()) } != 0 {
        return Err(mount_error(format!(
            "{} couldn't mount at {} ({})",
            os::MOUNT_FAILED.0,
            mount_path.display(),
            os::MOUNT_FAILED.1
        )));
    }
    // SAFETY: `fuse.0` is a live, mounted session; the loop returns when the
    // session ends (macOS: DESTROY; Linux: the kernel drops the connection)
    // or fails.
    let rc = unsafe { ffi::chonkfs_fuse_loop(fuse.0, MAX_THREADS) };
    // Decided before `fuse_session_unmount`, which would clear a mount that
    // is still there.
    let released = os::kernel_released(session.destroyed.load(Ordering::Acquire), table_path);
    // SAFETY: `fuse.0` is live; after the kernel let go this only releases
    // the channel (as in every clean probe run); otherwise libfuse unmounts.
    unsafe { ffi::chonkfs_fuse_unmount(fuse.0) };
    drop(watcher);
    drop(signals);
    drop(fuse);

    if let Some(why) = session.failure() {
        return Err(MountError::Serve { detail: why });
    }
    if !os::loop_ended_by_unmount(rc) {
        return Err(MountError::Serve {
            detail: format!("the FUSE loop ended with error {rc}"),
        });
    }
    match released {
        Ok(true) => {}
        Ok(false) => {
            return Err(MountError::Serve {
                detail: "the FUSE loop ended without the kernel unmounting the volume".into(),
            });
        }
        Err(why) => {
            return Err(MountError::Serve {
                detail: format!(
                    "the FUSE loop ended, but whether the kernel unmounted the volume is \
                     unknown: {why}"
                ),
            });
        }
    }
    info!(mountpoint = %mount_path.display(), "unmounted");
    Ok(())
}

/// libfuse's version string, for the log.
fn pkgversion() -> String {
    // SAFETY: `fuse_pkgversion` returns a pointer to a static NUL-terminated
    // string (or null, handled).
    let p = unsafe { ffi::chonkfs_fuse_pkgversion() };
    if p.is_null() {
        return "unknown".into();
    }
    // SAFETY: non-null, NUL-terminated and static (see above).
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Whether chonkfs's handler is the current SIGTERM disposition, i.e. a
/// SIGTERM now would unmount instead of killing the process.
pub(crate) fn signal_handlers_active() -> bool {
    // SAFETY: only queries the current disposition.
    unsafe { ffi::chonkfs_signals_active() != 0 }
}

/// The process-wide "serving" slot.
struct Slot;

impl Slot {
    fn take() -> Result<Self, MountError> {
        SERVING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| {
                mount_error(
                    "this process already serves a FUSE mount (signal handling is \
                     process-wide, so one at a time)",
                )
            })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        SERVING.store(false, Ordering::Release);
    }
}

/// Owns a libfuse session; destroying it calls `destroy` if INIT ran and
/// DESTROY didn't.
struct FuseSession(*mut c_void);

impl FuseSession {
    fn new(raw: *mut c_void) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }
}

impl Drop for FuseSession {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from `chonkfs_fuse_new` and is destroyed
        // exactly once, here, after the loop (if any) has returned.
        unsafe { ffi::chonkfs_fuse_destroy(self.0) };
    }
}

/// chonkfs's SIGINT/SIGTERM/SIGHUP handlers, restored on drop.
struct Signals;

impl Signals {
    /// Installs the handlers, which write the signal number to `tx`. `tx`
    /// must stay open while they are installed (the caller owns it for
    /// longer than this guard).
    fn install(tx: &UnixStream) -> Result<Self, MountError> {
        // SAFETY: the shim stores the fd for its handler, which only calls
        // `write(2)` on it; `tx` is non-blocking and outlives this guard.
        if unsafe { ffi::chonkfs_signals_install(tx.as_raw_fd()) } != 0 {
            return Err(mount_error("can't install signal handlers"));
        }
        Ok(Self)
    }

    fn seen(&self) -> bool {
        // SAFETY: reads a flag set by the handler.
        unsafe { ffi::chonkfs_signals_seen() != 0 }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        // SAFETY: restores the dispositions saved by `install`.
        unsafe { ffi::chonkfs_signals_restore() };
    }
}

/// The watcher's unmount: a plain one, then a forced one if that didn't
/// succeed (macOS: FSKit then sends DESTROY without RELEASE, P11; Linux: a
/// lazy detach, D6), each bounded by [`UNMOUNT_TIMEOUT`].
fn unmount_for_signal(mnt: &Path) -> UnmountOutcome {
    match os::unmount(mnt, false) {
        UnmountOutcome::Done => return UnmountOutcome::Done,
        UnmountOutcome::Stuck { pid } => return stuck(mnt, pid),
        UnmountOutcome::Busy => warn!(mountpoint = %mnt.display(), "unmount busy; forcing"),
        UnmountOutcome::Failed(why) => {
            warn!(mountpoint = %mnt.display(), %why, "unmount failed; forcing");
        }
    }
    match os::unmount(mnt, true) {
        UnmountOutcome::Stuck { pid } => stuck(mnt, pid),
        UnmountOutcome::Failed(why) => {
            error!(mountpoint = %mnt.display(), %why, "forced unmount failed");
            UnmountOutcome::Failed(why)
        }
        other => other,
    }
}

fn stuck(mnt: &Path, pid: u32) -> UnmountOutcome {
    error!(
        mountpoint = %mnt.display(),
        pid,
        "the unmount tool didn't return within {:?}; the mount may be stuck",
        UNMOUNT_TIMEOUT
    );
    UnmountOutcome::Stuck { pid }
}

/// The thread that turns signals (and failed starts) into unmounts.
struct Watcher {
    tx: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    fn spawn(
        rx: UnixStream,
        tx: &UnixStream,
        mountpoint: PathBuf,
        retry: Duration,
        unmount: impl FnMut(&Path) -> UnmountOutcome + Send + 'static,
    ) -> Result<Self, MountError> {
        let tx = tx
            .try_clone()
            .map_err(|e| mount_error(format!("can't clone a socket: {e}")))?;
        let thread = thread::Builder::new()
            .name("chonkfs-unmount".into())
            .spawn(move || watch(rx, &mountpoint, retry, unmount))
            .map_err(|e| mount_error(format!("can't start the unmount watcher: {e}")))?;
        Ok(Self {
            tx,
            thread: Some(thread),
        })
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        wake(&self.tx, WAKE_QUIT);
        if let Some(t) = self.thread.take()
            && t.join().is_err()
        {
            error!("the unmount watcher panicked");
        }
    }
}

fn watch(
    mut rx: UnixStream,
    mnt: &Path,
    retry: Duration,
    mut unmount: impl FnMut(&Path) -> UnmountOutcome,
) {
    let mut attempts_left = 0u32;
    loop {
        let timeout = (attempts_left > 0).then_some(retry);
        if let Err(e) = rx.set_read_timeout(timeout) {
            error!(error = %e, "unmount watcher can't set its timeout");
            return;
        }
        let mut byte = [0u8; 1];
        match rx.read(&mut byte) {
            Ok(0) => return,
            Ok(_) if byte[0] == WAKE_QUIT => return,
            Ok(_) => {
                if byte[0] == WAKE_UNMOUNT {
                    info!("unmounting because the volume can't be served");
                } else {
                    info!(signal = byte[0], "signal received; unmounting");
                }
                if attempts_left == 0 {
                    attempts_left = ATTEMPTS;
                } else {
                    continue;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                error!(error = %e, "unmount watcher can't read its channel");
                return;
            }
        }
        if attempts_left > 0 {
            match unmount(mnt) {
                UnmountOutcome::Done | UnmountOutcome::Stuck { .. } => attempts_left = 0,
                UnmountOutcome::Busy | UnmountOutcome::Failed(_) => {
                    attempts_left -= 1;
                    if attempts_left == 0 {
                        error!(mountpoint = %mnt.display(), "giving up unmounting");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Instant;

    use rustix::process::{Signal, getpid, kill_process};

    use super::*;

    const FAST: Duration = Duration::from_millis(10);
    const POLL: Duration = Duration::from_millis(20);

    /// The slot, waiting for another test that holds it.
    fn take_slot() -> Slot {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(s) = Slot::take() {
                return s;
            }
            assert!(Instant::now() < deadline, "slot never freed");
            thread::sleep(POLL);
        }
    }

    fn channel() -> (UnixStream, UnixStream) {
        let (rx, tx) = UnixStream::pair().unwrap();
        tx.set_nonblocking(true).unwrap();
        (rx, tx)
    }

    #[test]
    fn a_signal_travels_from_the_handler_to_the_watcher() {
        let _slot = take_slot();
        let (rx, tx) = channel();
        let (seen_tx, seen_rx) = mpsc::channel();
        let watcher = Watcher::spawn(rx, &tx, PathBuf::from("/nowhere"), FAST, move |p| {
            seen_tx.send(p.to_path_buf()).unwrap();
            UnmountOutcome::Done
        })
        .unwrap();
        let signals = Signals::install(&tx).unwrap();
        // Raising SIGHUP without our handler in place would kill the test
        // process, so check first.
        assert!(signal_handlers_active());
        kill_process(getpid(), Signal::HUP).unwrap();
        let got = seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got, PathBuf::from("/nowhere"));
        assert!(signals.seen());
        drop(watcher);
        drop(signals);
        assert!(!signal_handlers_active(), "handlers restored");
    }

    #[test]
    fn failed_unmounts_are_retried_then_abandoned() {
        let (rx, tx) = channel();
        let (seen_tx, seen_rx) = mpsc::channel();
        let watcher = Watcher::spawn(rx, &tx, PathBuf::from("/m"), FAST, move |_| {
            seen_tx.send(()).unwrap();
            UnmountOutcome::Failed("no".into())
        })
        .unwrap();
        wake(&tx, WAKE_UNMOUNT);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut attempts = 0;
        while attempts < ATTEMPTS && Instant::now() < deadline {
            if seen_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
                attempts += 1;
            }
        }
        assert_eq!(attempts, ATTEMPTS);
        assert!(
            seen_rx.recv_timeout(FAST * 30).is_err(),
            "no attempts after giving up"
        );
        drop(watcher);
    }

    #[test]
    fn a_stuck_unmount_is_never_retried() {
        let (rx, tx) = channel();
        let (seen_tx, seen_rx) = mpsc::channel();
        let watcher = Watcher::spawn(rx, &tx, PathBuf::from("/m"), FAST, move |_| {
            seen_tx.send(()).unwrap();
            UnmountOutcome::Stuck { pid: 1 }
        })
        .unwrap();
        wake(&tx, WAKE_UNMOUNT);
        assert!(seen_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(seen_rx.recv_timeout(FAST * 30).is_err());
        drop(watcher);
    }

    #[test]
    fn only_one_mount_per_process() {
        let slot = take_slot();
        assert!(Slot::take().is_err());
        drop(slot);
    }
}
