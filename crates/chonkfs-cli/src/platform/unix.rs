//! What macOS and Linux share: the FUSE adapter as the one serving backend,
//! POSIX signals and sessions, `getuid`, extended attributes, `st_dev`.

use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::Duration;

use anyhow::{Result, anyhow};
use chonkfs_core::Owner;
use chonkfs_mount_fuse::FuseBackend;
use chonkfs_registry::entry::Entry;
use chonkfs_vfs::{ServingBackend, UnmountOutcome};
use rustix::process::{Pid, Signal, kill_process};

use super::NO_ATTRIBUTE;

/// The backend used when none is named.
pub(crate) const DEFAULT_BACKEND: &str = "fuse";

/// The serving backend that ends mounts here: `chonkfs eject` unmounts through
/// it, since registry entries record no backend and each OS has one serving
/// backend (an OS with two would have to record it in the entry).
pub(crate) fn serving_default() -> &'static dyn ServingBackend {
    &FuseBackend
}

/// Ends the mount `entry` records, which is served by a live daemon of this
/// session: the serving backend's own unmount, the way the system's tool
/// does it.
pub(crate) fn end_mount(entry: &Entry, force: bool) -> UnmountOutcome {
    serving_default().unmount(&entry.mountpoint, force)
}

/// Help of `eject --force`.
pub(crate) const EJECT_FORCE_HELP: &str =
    "Unmount even if files are open (their programs lose access)";

/// Prepares the serving child of a background mount before it is spawned:
/// nothing on Unix, the child detaches itself ([`detach_self`]).
pub(crate) fn detach(_cmd: &mut Command) {}

/// Detaches the serving child from its starting terminal, from inside the
/// child: its own session, so the terminal's SIGINT/SIGHUP no longer reach it.
pub(crate) fn detach_self() -> Result<(), String> {
    rustix::process::setsid()
        .map(|_| ())
        .map_err(|e| format!("setsid failed: {e}"))
}

/// Asks a child process to end, the polite way (SIGTERM): if it mounted in
/// the meantime, it unmounts first (T1). Never SIGKILL.
pub(crate) fn ask_child_to_stop(child: &Child) {
    if let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
        let _ = kill_process(pid, Signal::TERM);
    }
}

/// How long a supervised child gets to exit after [`ask_child_to_stop`]
/// before it is killed.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(2);

/// The owner of a new volume's root directory: the caller.
pub(crate) fn volume_owner() -> Owner {
    Owner {
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    }
}

/// Largest quarantine value read from an image (real ones are well under
/// 1 KiB).
const MAX_QUARANTINE_LEN: usize = 64 * 1024;

/// The value of the extended attribute `attribute` on the image file, if it
/// has one: the quarantine macOS puts on downloaded files (see
/// `mount::inherited_xattrs`). Fails closed: if the image's attributes can't
/// be read, nothing is mounted.
pub(crate) fn quarantine_of(image: &Path, attribute: &str) -> Result<Option<Vec<u8>>> {
    let mut value = Vec::with_capacity(MAX_QUARANTINE_LEN);
    match rustix::fs::getxattr(image, attribute, rustix::buffer::spare_capacity(&mut value)) {
        Ok(_) => Ok(Some(value)),
        // No attribute, or a file system without attributes: not quarantined.
        Err(e) if e == NO_ATTRIBUTE || e == rustix::io::Errno::NOTSUP => Ok(None),
        Err(e) => Err(anyhow!(
            "can't check whether {} is quarantined: {e}",
            image.display()
        )),
    }
}

/// The device a file lives on: a mount point is on another device than its
/// parent once something is mounted there.
pub(crate) fn device(meta: &Metadata) -> io::Result<u64> {
    Ok(meta.dev())
}

/// How a crashed child ended, for a message: `SIGABRT`, `exit code 101`.
pub(crate) fn describe_exit(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    let Some(sig) = status.signal() else {
        return status.to_string();
    };
    let named = [
        (Signal::ABORT, "SIGABRT"),
        (Signal::SEGV, "SIGSEGV"),
        (Signal::BUS, "SIGBUS"),
        (Signal::ILL, "SIGILL"),
        (Signal::FPE, "SIGFPE"),
        (Signal::TRAP, "SIGTRAP"),
        (Signal::SYS, "SIGSYS"),
        (Signal::KILL, "SIGKILL"),
        (Signal::TERM, "SIGTERM"),
        (Signal::INT, "SIGINT"),
        (Signal::HUP, "SIGHUP"),
        (Signal::PIPE, "SIGPIPE"),
    ];
    named
        .iter()
        .find(|(s, _)| s.as_raw() == sig)
        .map_or_else(|| format!("signal {sig}"), |(_, name)| (*name).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_serving_default_is_the_default_backend() {
        assert_eq!(serving_default().name(), DEFAULT_BACKEND);
    }
}
