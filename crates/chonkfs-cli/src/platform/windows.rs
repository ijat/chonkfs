//! Windows: no mount layer yet (the Windows mount is a later milestone), so
//! the one serving backend is a placeholder that says so. Every other command
//! works; what a mount would need (devices, quarantine, the way a serving
//! process is told to stop) is answered here, in the way that will hold
//! once there is a daemon to stop.

use std::ffi::OsStr;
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
    FileKind, Filesystem, MountBackend, MountError, MountOptions, ServingBackend, Timestamp,
    UnmountOutcome,
};
use chonkfs_win32::{StopRequest, request_stop};
use winapi_util::{Handle, file::information};

use super::{Identity, system_ts};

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

/// What import says of a symlink or a junction: both are skipped, never
/// followed (their targets are drive paths that mean nothing in a POSIX
/// image, and following one could read outside the source tree).
const LINK_SKIPPED: &str = "symbolic links and junctions are not imported on Windows";

/// A host name as the bytes the image stores: UTF-8 of a valid Unicode name.
/// A name with an unpaired surrogate is refused, never converted lossily.
pub(crate) fn name_bytes(name: &OsStr) -> io::Result<Vec<u8>> {
    name.to_str()
        .map(|n| n.as_bytes().to_vec())
        .ok_or_else(|| io::Error::other("the name is not valid Unicode"))
}

/// Identity (volume serial number, file index) and link count of the item
/// at `path`, which `meta` (read without following links) describes. Opens
/// the item, so a symlink or junction is refused first: it is never opened.
pub(crate) fn identity(path: &Path, meta: &Metadata) -> io::Result<Identity> {
    if meta.file_type().is_symlink() {
        return Err(io::Error::other(LINK_SKIPPED));
    }
    let info = information(&Handle::from_path_any(path)?)?;
    Ok(Identity {
        id: (info.volume_serial_number(), info.file_index()),
        links: info.number_of_links(),
    })
}

/// The owner import acts as: 0/0 (see [`volume_owner`]).
pub(crate) fn effective_owner() -> Owner {
    volume_owner()
}

/// The owner of a host item: 0/0, whoever owns it on the host.
pub(crate) fn owner_of(_meta: &Metadata) -> Owner {
    volume_owner()
}

/// The permission bits an item gets: directories 0o755, files 0o644, or
/// 0o444 with the read-only attribute.
pub(crate) fn mode(meta: &Metadata) -> u16 {
    mode_of(meta.is_dir(), meta.permissions().readonly())
}

fn mode_of(is_dir: bool, read_only: bool) -> u16 {
    match (is_dir, read_only) {
        (true, _) => 0o755,
        (false, true) => 0o444,
        (false, false) => 0o644,
    }
}

/// Access time of a host item.
pub(crate) fn atime(meta: &Metadata) -> Option<Timestamp> {
    meta.accessed().ok().and_then(system_ts)
}

/// Modification time of a host item.
pub(crate) fn mtime(meta: &Metadata) -> Option<Timestamp> {
    meta.modified().ok().and_then(system_ts)
}

/// Windows items carry no BSD file flags.
pub(crate) fn bsd_flags(_meta: &Metadata) -> u32 {
    0
}

/// Symlinks and junctions are not imported, so nothing is read from one.
pub(crate) fn symlink_target(_path: &Path) -> io::Result<Vec<u8>> {
    Err(io::Error::other(LINK_SKIPPED))
}

/// Windows has no fifos or device nodes to import.
pub(crate) fn special_kind(_meta: &Metadata) -> Option<(FileKind, u64)> {
    None
}

/// Windows items carry no extended attributes chonkfs reads (alternate data
/// streams are not imported).
pub(crate) fn xattr_names(_path: &Path) -> io::Result<Vec<Vec<u8>>> {
    Ok(Vec::new())
}

/// Never called while [`xattr_names`] lists nothing.
pub(crate) fn xattr_value(
    _path: &Path,
    _name: &[u8],
    _limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    Ok(None)
}

/// No value is ever read, so none is too large.
pub(crate) fn xattr_too_large(_e: &io::Error) -> bool {
    false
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

    #[test]
    fn modes_follow_the_read_only_attribute_and_directories_are_open() {
        assert_eq!(mode_of(false, false), 0o644);
        assert_eq!(mode_of(false, true), 0o444);
        assert_eq!(mode_of(true, false), 0o755);
        assert_eq!(mode_of(true, true), 0o755);
    }

    #[test]
    fn every_import_owner_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        let meta = std::fs::metadata(dir.path()).unwrap();
        let o = owner_of(&meta);
        assert_eq!((o.uid, o.gid), (0, 0));
        let o = effective_owner();
        assert_eq!((o.uid, o.gid), (0, 0));
    }

    #[test]
    fn names_must_be_valid_unicode() {
        use std::os::windows::ffi::OsStringExt;
        assert_eq!(
            name_bytes(OsStr::new("a\u{e9}")).unwrap(),
            "a\u{e9}".as_bytes()
        );
        let bad = std::ffi::OsString::from_wide(&[0x61, 0xD800, 0x62]);
        assert!(name_bytes(&bad).is_err());
    }

    #[test]
    fn two_names_of_one_file_share_an_identity_with_two_links() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"x").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let other = dir.path().join("c");
        std::fs::write(&other, b"y").unwrap();
        let id = |p: &Path| identity(p, &std::fs::symlink_metadata(p).unwrap()).unwrap();
        assert_eq!(id(&a), id(&b));
        assert_eq!(id(&a).links, 2);
        assert_ne!(id(&a).id, id(&other).id);
        assert_eq!(id(&other).links, 1);
        // Directories can be identified too.
        assert_eq!(id(dir.path()).links, 1);
    }

    #[test]
    fn a_symlink_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("t");
        std::fs::write(&target, b"x").unwrap();
        let link = dir.path().join("l");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            // Creating symlinks needs a privilege this session lacks.
            return;
        }
        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink());
        assert!(identity(&link, &meta).is_err());
        assert!(symlink_target(&link).is_err());
    }
}
