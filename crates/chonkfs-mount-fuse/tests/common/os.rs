//! What the in-process mount tests expect per OS (plan D10, C3): the unmount
//! tool, errno values (from rustix, never literals) and xattr behaviour.
//! The tests themselves stay OS-neutral and read these.

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::io::Errno;

/// Longest wait for one run of the unmount tool (the smoke suite's bound,
/// as before the port).
const BOUND: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

/// The unmount command for `mnt`: macOS `/sbin/umount [-f]`; Linux
/// `fusermount3 -u [-z]` (a lazy detach when forced, plan D6).
#[cfg(target_vendor = "apple")]
fn unmount_command(mnt: &Path, force: bool) -> Command {
    let mut cmd = Command::new("/sbin/umount");
    if force {
        cmd.arg("-f");
    }
    cmd.arg(mnt);
    cmd
}

#[cfg(target_os = "linux")]
fn unmount_command(mnt: &Path, force: bool) -> Command {
    let tool = ["/usr/bin/fusermount3", "/bin/fusermount3"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("/usr/bin/fusermount3");
    let mut cmd = Command::new(tool);
    cmd.arg("-u");
    if force {
        cmd.arg("-z");
    }
    cmd.arg("--").arg(mnt);
    cmd
}

/// Unmounts `mnt` with a bounded wait; whether it succeeded. On timeout the
/// tool is abandoned (never waited for or killed) and reported. Never
/// panics (used from `Drop`).
pub fn unmount(mnt: &Path, force: bool) -> bool {
    let Ok(mut child) = unmount_command(mnt, force)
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

/// Removing a missing xattr: succeeds on macOS (it arrives as a SETXATTR,
/// D18); `ENODATA` on Linux, as `removexattr(2)` says.
#[cfg(target_vendor = "apple")]
pub const REMOVE_MISSING_XATTR: Result<(), Errno> = Ok(());
#[cfg(target_os = "linux")]
pub const REMOVE_MISSING_XATTR: Result<(), Errno> = Err(Errno::NODATA);

/// Whether an empty value set without flags is stored (Linux, D7) rather
/// than read as a removal (macOS, D18).
#[cfg(target_vendor = "apple")]
pub const EMPTY_PLAIN_SETXATTR_STORES: bool = false;
#[cfg(target_os = "linux")]
pub const EMPTY_PLAIN_SETXATTR_STORES: bool = true;
