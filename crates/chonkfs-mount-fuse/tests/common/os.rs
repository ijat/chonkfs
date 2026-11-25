//! What the in-process mount tests expect per OS (plan D10, C3): how to
//! unmount, errno values (from rustix, never literals) and xattr behaviour.
//! The tests themselves stay OS-neutral and read these.

use std::path::Path;
#[cfg(target_vendor = "apple")]
use std::process::{Command, Stdio};
#[cfg(target_vendor = "apple")]
use std::thread;
#[cfg(target_vendor = "apple")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use chonkfs_mount_fuse::FuseBackend;
#[cfg(target_os = "linux")]
use chonkfs_vfs::{ServingBackend, UnmountOutcome};
use rustix::io::Errno;

/// Longest wait for one run of the unmount tool (the smoke suite's bound,
/// as before the port).
#[cfg(target_vendor = "apple")]
const BOUND: Duration = Duration::from_secs(15);
#[cfg(target_vendor = "apple")]
const POLL: Duration = Duration::from_millis(50);

/// Unmounts `mnt` with `/sbin/umount [-f]` and a bounded wait; whether it
/// succeeded. On timeout the tool is abandoned (never waited for or killed)
/// and reported. Never panics (used from `Drop`).
#[cfg(target_vendor = "apple")]
pub fn unmount(mnt: &Path, force: bool) -> bool {
    let mut cmd = Command::new("/sbin/umount");
    if force {
        cmd.arg("-f");
    }
    let Ok(mut child) = cmd
        .arg(mnt)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + BOUND;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => {
                eprintln!(
                    "WEDGED? unmount of {} (pid {}) didn't return; stop and report",
                    mnt.display(),
                    child.id()
                );
                return false;
            }
        }
    }
}

/// Unmounts `mnt` the way `chonkfs eject` does: `fusermount3 -u [-z]` (a
/// lazy detach when forced, plan D6), bounded by `UNMOUNT_TIMEOUT` and
/// retried while a desktop's transient path walk keeps it busy (F7), so a
/// gvfsd-trash scan can't fail a test. Whether it succeeded; a stuck tool
/// is abandoned and reported. Never panics (used from `Drop`).
#[cfg(target_os = "linux")]
pub fn unmount(mnt: &Path, force: bool) -> bool {
    match FuseBackend.unmount(mnt, force) {
        UnmountOutcome::Done => true,
        UnmountOutcome::Stuck { pid } => {
            eprintln!(
                "WEDGED? unmount of {} (pid {pid}) didn't return; stop and report",
                mnt.display()
            );
            false
        }
        other => {
            eprintln!("unmount of {}: {other:?}", mnt.display());
            false
        }
    }
}

/// "No such attribute".
#[cfg(target_vendor = "apple")]
pub const NO_ATTRIBUTE: Errno = Errno::NOATTR;
#[cfg(target_os = "linux")]
pub const NO_ATTRIBUTE: Errno = Errno::NODATA;

/// Removes an xattr the way the OS's own tools do: macOS `xattr -d`, which
/// macFUSE delivers as an empty, flag-less SETXATTR (D18); Linux
/// `removexattr(2)`, a real REMOVEXATTR.
#[cfg(target_vendor = "apple")]
pub fn remove_xattr(path: &Path, name: &str) -> Result<(), String> {
    let out = crate::run_bounded(Command::new("/usr/bin/xattr").arg("-d").arg(name).arg(path));
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{out:?}"))
    }
}

#[cfg(target_os = "linux")]
pub fn remove_xattr(path: &Path, name: &str) -> Result<(), String> {
    rustix::fs::removexattr(path, name).map_err(|e| e.to_string())
}

/// Removing a missing xattr is "no such attribute" on both OSes: `ENODATA`
/// on Linux, as `removexattr(2)` says, and `ENOATTR` on macOS since macFUSE
/// 5.5.0 (5.4.0 answered success, D18; decision Q7).
pub const REMOVE_MISSING_XATTR: Result<(), Errno> = Err(NO_ATTRIBUTE);

/// Whether an empty value set without flags is stored (Linux, D7) rather
/// than read as a removal (macOS, D18).
#[cfg(target_vendor = "apple")]
pub const EMPTY_PLAIN_SETXATTR_STORES: bool = false;
#[cfg(target_os = "linux")]
pub const EMPTY_PLAIN_SETXATTR_STORES: bool = true;

/// Whether a `statvfs` on the mount is answered by a `STATFS` the daemon
/// receives for that very call (Linux). On macOS FSKit answers from the
/// reply to an earlier request and refreshes it asynchronously, so the
/// answer can be one behind (DECISIONS.md, F5 probe).
#[cfg(target_vendor = "apple")]
pub const STATVFS_ANSWERED_BY_ITS_OWN_STATFS: bool = false;
#[cfg(target_os = "linux")]
pub const STATVFS_ANSWERED_BY_ITS_OWN_STATFS: bool = true;
