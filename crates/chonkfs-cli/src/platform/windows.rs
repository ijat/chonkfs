//! Windows: no mount layer yet (the Windows mount is a later milestone), so
//! the one serving backend is a placeholder that says so. Every other command
//! works; what a mount would need (devices, quarantine, the way a serving
//! process is told to stop) is answered here, in the way that will hold
//! once there is a daemon to stop.

use std::fs::Metadata;
use std::io;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chonkfs_core::Owner;
use chonkfs_registry::entry::Entry;
use chonkfs_vfs::{
    Filesystem, MountBackend, MountError, MountOptions, ServingBackend, UnmountOutcome,
};
use chonkfs_win32::{StopRequest, request_stop};

/// The backend used when none is named: the placeholder.
pub(crate) const DEFAULT_BACKEND: &str = "none";

/// Every backend, in the order `--help` lists them.
pub(crate) const BACKENDS: &[MountBackend] = &[MountBackend::Serving(&NoBackend)];

/// What `chonkfs mount --help` says about `fsync` (a sentence).
pub(crate) const MOUNT_FSYNC_HELP: &str = "The Windows mount layer isn't built yet, so `mount` fails here; what `fsync` does will be documented with it.";

/// Help of the mount point argument.
pub(crate) const MOUNTPOINT_HELP: &str = "Where to mount (mounting isn't available on Windows yet)";

/// Help of `--log-file`.
pub(crate) const LOG_FILE_HELP: &str = "Log file of a background mount (default: <image name>.log in chonkfs's logs folder, %LOCALAPPDATA%\\chonkfs\\logs)";

/// Help of `eject --force`.
pub(crate) const EJECT_FORCE_HELP: &str =
    "Has no effect on Windows yet (the Windows mount layer decides what forcing means)";

/// Whether the system creates a missing mount point by itself: no.
pub(crate) fn system_creates_mountpoint_in(_parent: &Path) -> bool {
    false
}

/// What `eject` adds when a mount's daemon is gone.
pub(crate) fn gone_mount_note(mountpoint: &Path) -> String {
    format!(
        "chonkfs has no Windows mount, so nothing is left mounted at {mp}",
        mp = mountpoint.display()
    )
}

/// The placeholder serving backend (`--backend none`): present so `chonkfs
/// mount` takes the real background start and fails in the serving child's
/// first call, before anything is resolved or opened. The Windows mount layer
/// replaces it.
struct NoBackend;

impl NoBackend {
    fn unavailable() -> MountError {
        MountError::Unavailable {
            reason: "chonkfs has no Windows mount layer yet; create, import, check, info, \
                     squeeze, scrub, upgrade and rollback work on images, and mounting will \
                     come with the Windows mount layer"
                .into(),
        }
    }
}

impl ServingBackend for NoBackend {
    fn name(&self) -> &'static str {
        "none"
    }

    fn check_available(&self) -> Result<(), MountError> {
        Err(Self::unavailable())
    }

    fn serve(&self, _fs: Arc<dyn Filesystem>, _opts: &MountOptions) -> Result<(), MountError> {
        Err(Self::unavailable())
    }

    fn request_unmount(&self) -> bool {
        false
    }

    fn unmount(&self, _mountpoint: &Path, _force: bool) -> UnmountOutcome {
        UnmountOutcome::Failed(Self::unavailable().to_string())
    }
}

/// Ends the mount `entry` records by asking its serving process to stop,
/// through its named stop event (`chonkfs-win32`). Never terminates a
/// process (T1), and calls no mount layer. `force` changes nothing yet.
pub(crate) fn end_mount(entry: &Entry, _force: bool) -> UnmountOutcome {
    let Ok(pid) = u32::try_from(entry.pid) else {
        return UnmountOutcome::Failed(format!("the registered pid {} is not valid", entry.pid));
    };
    match request_stop(pid) {
        Ok(StopRequest::Sent) => UnmountOutcome::Done,
        Ok(StopRequest::NoListener) => UnmountOutcome::Failed(format!(
            "the process serving {} (pid {pid}) can't be reached from this session",
            entry.mountpoint.display()
        )),
        Err(e) => UnmountOutcome::Failed(format!(
            "can't ask the process serving {} (pid {pid}) to stop: {e}",
            entry.mountpoint.display()
        )),
    }
}

/// `DETACHED_PROCESS`: no console, so nothing from the starting terminal
/// (Ctrl-C, Ctrl-Break, its closing) reaches the child.
const DETACHED_PROCESS: u32 = 0x0000_0008;
/// `CREATE_NEW_PROCESS_GROUP`: the child is not in the starter's group.
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Prepares the serving child of a background mount before it is spawned:
/// no console and its own process group, the analogue of a new session.
pub(crate) fn detach(cmd: &mut Command) {
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

/// Detaches the serving child from inside the child: nothing to do, the
/// spawn flags did it ([`detach`]).
pub(crate) fn detach_self() -> Result<(), String> {
    Ok(())
}

/// Asks a child that never became ready to end: sets its stop event, if it
/// has made one. Never terminates it (T1); a child with no event is left
/// alone.
pub(crate) fn ask_child_to_stop(child: &Child) {
    let _ = request_stop(child.id());
}

/// A supervised child gets no grace: Windows has no SIGTERM for a child
/// without a console, and it never writes the image or serves a mount.
pub(crate) const TERM_GRACE: Duration = Duration::ZERO;

/// The owner of a new volume's root directory and of imported items: 0/0.
/// chonkfs checks no permissions, so it only decides what `ls -l` shows
/// where the image is mounted on Unix.
pub(crate) fn volume_owner() -> Owner {
    Owner { uid: 0, gid: 0 }
}

/// Windows has no quarantine attribute chonkfs reads: never quarantined.
pub(crate) fn quarantine_of(_image: &Path, _attribute: &str) -> Result<Option<Vec<u8>>> {
    Ok(None)
}

/// A mount point's device: there are no mount points on Windows yet.
pub(crate) fn device(_meta: &Metadata) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "mount points are not supported on Windows yet",
    ))
}

/// First status code of the NTSTATUS error range (`0xC0000005` access
/// violation, `0xC0000409` stack buffer overrun): shown in hex.
const NTSTATUS_ERROR: u32 = 0xC000_0000;

/// How a crashed child ended, for a message: `exit code 1`, `exit code
/// 0xC0000409`.
pub(crate) fn describe_exit(status: ExitStatus) -> String {
    status.code().map_or_else(
        || status.to_string(),
        |code| describe_code(u32::from_ne_bytes(code.to_ne_bytes())),
    )
}

fn describe_code(code: u32) -> String {
    if code >= NTSTATUS_ERROR {
        format!("exit code {code:#010X}")
    } else {
        format!("exit code {code}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_codes_read_in_hex_and_plain_codes_in_decimal() {
        assert_eq!(describe_code(0xC000_0005), "exit code 0xC0000005");
        assert_eq!(describe_code(0xC000_0409), "exit code 0xC0000409");
        assert_eq!(describe_code(1), "exit code 1");
        assert_eq!(describe_code(101), "exit code 101");
    }

    #[test]
    fn a_real_exit_status_is_described() {
        use std::os::windows::process::ExitStatusExt;
        assert_eq!(
            describe_exit(ExitStatus::from_raw(0xC000_0409)),
            "exit code 0xC0000409"
        );
        assert_eq!(describe_exit(ExitStatus::from_raw(3)), "exit code 3");
    }

    #[test]
    fn the_placeholder_is_unavailable_before_anything_else() {
        let err = NoBackend.check_available().unwrap_err();
        assert!(
            matches!(&err, MountError::Unavailable { reason } if reason.contains("no Windows mount layer yet")),
            "{err}"
        );
        assert!(!NoBackend.request_unmount());
        assert!(matches!(
            NoBackend.unmount(Path::new("X:"), false),
            UnmountOutcome::Failed(_)
        ));
    }

    #[test]
    fn the_only_backend_is_the_default_and_a_serving_one() {
        let names: Vec<_> = BACKENDS.iter().map(MountBackend::name).collect();
        assert_eq!(names, [DEFAULT_BACKEND]);
        assert!(matches!(BACKENDS[0], MountBackend::Serving(_)));
    }

    #[test]
    fn nothing_creates_mount_points() {
        assert!(!system_creates_mountpoint_in(Path::new("C:\\")));
    }

    #[test]
    fn the_owner_is_zero() {
        let o = volume_owner();
        assert_eq!((o.uid, o.gid), (0, 0));
    }
}
