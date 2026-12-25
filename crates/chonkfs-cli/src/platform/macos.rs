//! macOS: FUSE through macFUSE's FSKit backend, volumes under `/Volumes`.
//! Also compiled on other non-Linux Unix targets, which only build the stub
//! adapter. The rest of the Unix side is in `unix.rs`.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

use chonkfs_mount_fuse::FuseBackend;
use chonkfs_vfs::{MountBackend, MountError, MountOptions, SystemBackend};

/// "No such attribute": `ENOATTR` on the BSDs.
pub(crate) const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NOATTR;

/// Extended attributes the system keeps for itself: it gives each file its own
/// and lets nobody set them.
pub(crate) const SYSTEM_ATTRIBUTES: &[&[u8]] = &[b"com.apple.provenance", b"com.apple.macl"];

/// Flushes `file` (or a folder opened as one) to stable storage. A plain
/// `fsync` stops at the drive's cache here.
#[cfg(target_vendor = "apple")]
pub(crate) fn full_sync(file: &File) -> io::Result<()> {
    Ok(rustix::fs::fcntl_fullfsync(file)?)
}

/// As the macOS one: elsewhere `fsync` is the full flush.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn full_sync(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Extended attributes that say who may open a file: none, an access control
/// list is not one of them here ([`copy_access_rules`]).
pub(crate) const ACCESS_ATTRIBUTES: &[&[u8]] = &[];

/// Whether the file system `path` is on keeps access lists that only Linux's
/// NFS client shows: not a question here.
#[allow(clippy::unnecessary_wraps)] // the Linux side can fail
pub(crate) fn keeps_nfs4_lists(_path: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Creates the file `path`, which must not exist, readable by its owner alone:
/// without the entries its folder's access control list hands down.
#[cfg(target_os = "macos")]
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    chonkfs_keystore::platform::macos::create_private(path)
}

/// Other systems built from this file: the mode alone.
#[cfg(not(target_os = "macos"))]
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Makes the access control list of the new file `to` that of the image
/// `from`: a deny rule that vanished, or an entry the folder added, would open
/// the volume to more people than before.
#[cfg(target_os = "macos")]
pub(crate) fn copy_access_rules(from: &File, to: &File) -> io::Result<()> {
    chonkfs_keystore::platform::macos::copy_access_rules(from, to)
}

/// Other systems built from this file have no lists of their own to copy.
#[cfg(not(target_os = "macos"))]
pub(crate) fn copy_access_rules(_from: &File, _to: &File) -> io::Result<()> {
    Ok(())
}

/// Takes from `file`, one of chonkfs's own that is to be removed, whatever
/// access list it took over from the image: an entry can forbid the removal.
#[cfg(target_os = "macos")]
pub(crate) fn allow_removal(file: &File) -> io::Result<()> {
    chonkfs_keystore::platform::macos::clear_access_rules(file)
}

/// Other systems built from this file have no lists of their own.
#[cfg(not(target_os = "macos"))]
pub(crate) fn allow_removal(_file: &File) -> io::Result<()> {
    Ok(())
}

/// Every backend, in the order `--help` lists them.
pub(crate) const BACKENDS: &[MountBackend] = &[
    MountBackend::Serving(&FuseBackend),
    MountBackend::System(&FskitBackend),
];

/// What `chonkfs mount --help` says about `fsync` (a sentence).
pub(crate) const MOUNT_FSYNC_HELP: &str = "`fsync` doesn't force a commit (macOS's FSKit backend doesn't pass it on); use `chonkfs eject`, or mount with `--sync`, when data must be on disk now.";

/// Help of the mount point argument.
pub(crate) const MOUNTPOINT_HELP: &str =
    "Existing directory to mount on (default: /Volumes/<image name>)";

/// Help of `--log-file`.
pub(crate) const LOG_FILE_HELP: &str =
    "Log file of a background mount (default: ~/Library/Logs/chonkfs/<image name>.log)";

/// Whether the system creates a missing mount point directly under `parent`
/// by itself: macFUSE does under `/Volumes` (plan D14 rev1).
pub(crate) fn system_creates_mountpoint_in(parent: &Path) -> bool {
    parent == Path::new("/Volumes")
}

/// What `eject` adds when a mount's daemon is gone: macOS may keep listing
/// the mount point.
pub(crate) fn gone_mount_note(mountpoint: &Path) -> String {
    format!(
        "macOS may still list {mp} and hang programs that open it, which chonkfs can't clear \
         (see the docs on stuck mounts)",
        mp = mountpoint.display()
    )
}

/// `UF_COMPRESSED`: the file's data is in APFS/HFS+ transparent compression
/// (`decmpfs`). Reading it returns the plain bytes, which is what is
/// imported, so the flag would claim a compression that isn't there.
#[cfg(target_os = "macos")]
const UF_COMPRESSED: u32 = 0x20;

/// The user-settable half of the BSD flags. The system half (`SF_*`) needs
/// root on the host, so a copy through a mount by the user drops it too.
#[cfg(target_os = "macos")]
const USER_FLAGS: u32 = 0x0000_ffff;

/// The BSD flags to carry over: the user half, without `UF_COMPRESSED`.
#[cfg(target_os = "macos")]
pub(crate) fn bsd_flags(meta: &Metadata) -> u32 {
    use std::os::macos::fs::MetadataExt as _;
    meta.st_flags() & USER_FLAGS & !UF_COMPRESSED
}

/// The BSD flags to carry over: other systems have none in `stat`.
#[cfg(not(target_os = "macos"))]
pub(crate) fn bsd_flags(_meta: &Metadata) -> u32 {
    0
}

/// An own FSKit extension (DESIGN.md §3 → Native FSKit). Not built: signing
/// an extension with the FSKit entitlement takes a paid Apple Developer
/// Program membership, so this entry only says why it can't mount.
struct FskitBackend;

impl FskitBackend {
    fn unavailable() -> MountError {
        MountError::Unavailable {
            reason: "chonkfs has no FSKit extension yet (signing one needs a paid Apple \
                     Developer Program membership); use the default backend, fuse"
                .into(),
        }
    }
}

impl SystemBackend for FskitBackend {
    fn name(&self) -> &'static str {
        "fskit"
    }

    fn check_available(&self) -> Result<(), MountError> {
        Err(Self::unavailable())
    }

    fn mount(&self, _image: &Path, _opts: &MountOptions) -> Result<(), MountError> {
        Err(Self::unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fskit_explains_why_it_is_unavailable() {
        let err = FskitBackend.check_available().unwrap_err();
        assert!(
            err.to_string().contains("paid Apple Developer Program"),
            "{err}"
        );
    }

    #[test]
    fn fuse_and_fskit_are_known() {
        let names: Vec<_> = BACKENDS.iter().map(MountBackend::name).collect();
        assert_eq!(names, ["fuse", "fskit"]);
    }

    #[test]
    fn volumes_creates_its_mount_points() {
        assert!(system_creates_mountpoint_in(Path::new("/Volumes")));
        assert!(!system_creates_mountpoint_in(Path::new("/tmp")));
    }

    #[test]
    fn the_gone_note_names_the_mount_point() {
        let note = gone_mount_note(Path::new("/Volumes/x"));
        assert!(
            note.starts_with("macOS may still list /Volumes/x"),
            "{note}"
        );
    }
}
