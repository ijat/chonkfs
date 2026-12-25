//! Linux: FUSE through libfuse3 and the kernel, no place where volumes
//! appear on their own. The rest of the Unix side is in `unix.rs`.

use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use chonkfs_mount_fuse::FuseBackend;
use chonkfs_vfs::MountBackend;

/// "No such attribute": `ENODATA` on Linux.
pub(crate) const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NODATA;

/// Extended attributes the system keeps for itself: none that a file's owner
/// would miss.
pub(crate) const SYSTEM_ATTRIBUTES: &[&[u8]] = &[];

/// Flushes `file` (or a folder opened as one) to stable storage.
pub(crate) fn full_sync(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// The extended attribute that holds a file's access list (POSIX ACL).
const ACCESS_LIST: &str = "system.posix_acl_access";

/// The extended attribute through which an NFS version 4 server's list shows.
const NFS4_LIST: &str = "system.nfs4_acl";

/// Extended attributes that say who may open a file: one that can't be copied
/// is a failure.
pub(crate) const ACCESS_ATTRIBUTES: &[&[u8]] = &[ACCESS_LIST.as_bytes(), NFS4_LIST.as_bytes()];

/// Whether the file system `path` is on keeps NFS version 4 access lists. They
/// are the server's: the client can't remove what a folder handed down, and a
/// change of the mode may make the server write the list anew. chonkfs can't
/// keep others out there as it does elsewhere, so its commands warn.
pub(crate) fn keeps_nfs4_lists(path: &Path) -> io::Result<bool> {
    let mut size_only = [0_u8; 0];
    has_list(rustix::fs::getxattr(path, NFS4_LIST, &mut size_only))
}

/// What the answer to a question for an access list means.
fn has_list(answer: rustix::io::Result<usize>) -> io::Result<bool> {
    match answer {
        Ok(_) => Ok(true),
        Err(NO_ATTRIBUTE | rustix::io::Errno::NOTSUP) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Creates the file `path`, which must not exist, readable by its owner alone.
///
/// A folder's default access list is handed to the new file. The mode 0600
/// makes its entries ineffective, but the next `chmod` that gives the group
/// anything would bring them to life, so the list is removed. That can't be
/// done to an NFS version 4 list ([`keeps_nfs4_lists`]).
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    use rustix::io::Errno;
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    match rustix::fs::fremovexattr(&file, ACCESS_LIST) {
        // None there, or a file system without access lists.
        Ok(()) | Err(NO_ATTRIBUTE | Errno::NOTSUP) => Ok(file),
        // This call made it.
        Err(e) => Err(match std::fs::remove_file(path) {
            Err(left) if left.kind() != io::ErrorKind::NotFound => io::Error::other(format!(
                "{e}; the empty file can't be removed either ({left}), delete it yourself"
            )),
            _ => e.into(),
        }),
    }
}

/// Linux keeps an access list as an extended attribute
/// ([`ACCESS_ATTRIBUTES`]), which is copied as one.
pub(crate) fn copy_access_rules(_from: &File, _to: &File) -> io::Result<()> {
    Ok(())
}

/// Nothing a file carries itself forbids its removal here: the folder decides.
#[allow(clippy::unnecessary_wraps)] // the macOS side can fail
pub(crate) fn allow_removal(_file: &File) -> io::Result<()> {
    Ok(())
}

/// Every backend, in the order `--help` lists them.
pub(crate) const BACKENDS: &[MountBackend] = &[MountBackend::Serving(&FuseBackend)];

/// What `chonkfs mount --help` says about `fsync` (a sentence).
pub(crate) const MOUNT_FSYNC_HELP: &str = "An application's `fsync` commits at once, so a program that syncs often is as slow as a commit; `chonkfs eject` also commits, and with `--sync` every change commits before it returns.";

/// Help of the mount point argument.
pub(crate) const MOUNTPOINT_HELP: &str = "Existing directory to mount on (required)";

/// Help of `--log-file`.
pub(crate) const LOG_FILE_HELP: &str = "Log file of a background mount (default: <image name>.log in chonkfs's logs folder, ~/.local/state/chonkfs/logs, or under $XDG_STATE_HOME)";

/// Whether the system creates a missing mount point by itself: never on
/// Linux, the directory must exist.
pub(crate) fn system_creates_mountpoint_in(_parent: &Path) -> bool {
    false
}

/// What `eject` adds when a mount's daemon is gone: libfuse's `auto_unmount`
/// helper removed the mount within milliseconds of the daemon's death
/// (killed with SIGKILL on the Linux test machine: cleared in 50 ms,
/// DECISIONS.md), so there is nothing left to clear by hand.
pub(crate) fn gone_mount_note(mountpoint: &Path) -> String {
    format!(
        "the system removed the mount at {mp} itself (auto_unmount)",
        mp = mountpoint.display()
    )
}

/// The BSD flags to carry over: Linux has none in `stat`.
pub(crate) fn bsd_flags(_meta: &Metadata) -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_creates_mount_points() {
        assert!(!system_creates_mountpoint_in(Path::new("/Volumes")));
    }

    #[test]
    fn a_gone_daemons_note_says_the_system_removed_the_mount() {
        let note = gone_mount_note(Path::new("/mnt/x"));
        assert_eq!(
            note,
            "the system removed the mount at /mnt/x itself (auto_unmount)"
        );
        assert!(!note.contains("fusermount"), "{note}");
    }

    #[test]
    fn an_nfs4_list_is_known_by_its_attribute_alone() {
        use rustix::io::Errno;
        assert!(has_list(Ok(0)).unwrap());
        assert!(has_list(Ok(80)).unwrap());
        assert!(!has_list(Err(Errno::NODATA)).unwrap());
        assert!(!has_list(Err(Errno::NOTSUP)).unwrap());
        assert!(has_list(Err(Errno::IO)).is_err());
        // A local folder.
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(!keeps_nfs4_lists(file.path()).unwrap());
    }

    #[test]
    fn only_fuse_is_known() {
        let names: Vec<_> = BACKENDS.iter().map(MountBackend::name).collect();
        assert_eq!(names, ["fuse"]);
    }
}
