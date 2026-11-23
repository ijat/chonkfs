//! [`VfsError`] → errno, the only place chonkfs turns its errors into numbers.
//!
//! Values come from `rustix::io::Errno`, never literals: they differ between
//! operating systems (`ENOTEMPTY` is 66 on macOS and 39 on Linux).

#![cfg_attr(not(chonkfs_fuse), allow(dead_code))]

use chonkfs_vfs::VfsError;
use rustix::io::Errno;

/// "No such attribute": `ENOATTR` on the BSDs, `ENODATA` on Linux.
#[cfg(target_vendor = "apple")]
pub(crate) const NO_ATTRIBUTE: Errno = Errno::NOATTR;
/// "No such attribute": `ENOATTR` on the BSDs, `ENODATA` on Linux.
#[cfg(not(target_vendor = "apple"))]
pub(crate) const NO_ATTRIBUTE: Errno = Errno::NODATA;

/// The errno a FUSE reply carries for `err`.
pub(crate) fn errno(err: &VfsError) -> Errno {
    match err {
        VfsError::NotFound => Errno::NOENT,
        VfsError::Exists => Errno::EXIST,
        VfsError::NotDir => Errno::NOTDIR,
        VfsError::IsDir => Errno::ISDIR,
        VfsError::NotEmpty => Errno::NOTEMPTY,
        VfsError::NameTooLong => Errno::NAMETOOLONG,
        VfsError::InvalidName => Errno::ILSEQ,
        VfsError::InvalidArgument => Errno::INVAL,
        VfsError::NoSpace => Errno::NOSPC,
        VfsError::ReadOnly => Errno::ROFS,
        VfsError::PermissionDenied => Errno::ACCESS,
        VfsError::NotPermitted => Errno::PERM,
        VfsError::NoAttribute => NO_ATTRIBUTE,
        VfsError::AttributeTooLarge => Errno::TOOBIG,
        VfsError::TooManyLinks => Errno::MLINK,
        VfsError::FileTooLarge => Errno::FBIG,
        VfsError::Unsupported => Errno::NOTSUP,
        VfsError::Busy => Errno::BUSY,
        VfsError::Stale => Errno::STALE,
        VfsError::BadHandle => Errno::BADF,
        VfsError::Io(_) => Errno::IO,
    }
}

/// `unlink` of a directory: macOS answers `EPERM` (`man 2 unlink`), where
/// the core says `IsDir`.
#[cfg(target_vendor = "apple")]
pub(crate) fn unlink_errno(err: &VfsError) -> Errno {
    match err {
        VfsError::IsDir => Errno::PERM,
        other => errno(other),
    }
}

/// `unlink` of a directory: Linux answers `EISDIR` (`man 2 unlink`), as the
/// core says.
#[cfg(not(target_vendor = "apple"))]
pub(crate) fn unlink_errno(err: &VfsError) -> Errno {
    errno(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_has_its_errno() {
        let table = [
            (VfsError::NotFound, Errno::NOENT),
            (VfsError::Exists, Errno::EXIST),
            (VfsError::NotDir, Errno::NOTDIR),
            (VfsError::IsDir, Errno::ISDIR),
            (VfsError::NotEmpty, Errno::NOTEMPTY),
            (VfsError::NameTooLong, Errno::NAMETOOLONG),
            (VfsError::InvalidName, Errno::ILSEQ),
            (VfsError::InvalidArgument, Errno::INVAL),
            (VfsError::NoSpace, Errno::NOSPC),
            (VfsError::ReadOnly, Errno::ROFS),
            (VfsError::PermissionDenied, Errno::ACCESS),
            (VfsError::NotPermitted, Errno::PERM),
            (VfsError::NoAttribute, NO_ATTRIBUTE),
            (VfsError::AttributeTooLarge, Errno::TOOBIG),
            (VfsError::TooManyLinks, Errno::MLINK),
            (VfsError::FileTooLarge, Errno::FBIG),
            (VfsError::Unsupported, Errno::NOTSUP),
            (VfsError::Busy, Errno::BUSY),
            (VfsError::Stale, Errno::STALE),
            (VfsError::BadHandle, Errno::BADF),
            (VfsError::Io("x".into()), Errno::IO),
        ];
        for (err, want) in table {
            assert_eq!(errno(&err), want, "{err:?}");
        }
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn macos_numbers() {
        // Spot checks against <sys/errno.h> on macOS.
        assert_eq!(errno(&VfsError::NotEmpty).raw_os_error(), 66);
        assert_eq!(errno(&VfsError::NoAttribute).raw_os_error(), 93);
        assert_eq!(errno(&VfsError::Unsupported).raw_os_error(), 45);
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn unlinking_a_directory_is_eperm() {
        assert_eq!(unlink_errno(&VfsError::IsDir), Errno::PERM);
        assert_eq!(unlink_errno(&VfsError::NotFound), Errno::NOENT);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unlinking_a_directory_is_eisdir_on_linux() {
        assert_eq!(unlink_errno(&VfsError::IsDir), Errno::ISDIR);
        assert_eq!(unlink_errno(&VfsError::NotFound), Errno::NOENT);
        assert_eq!(errno(&VfsError::NoAttribute).raw_os_error(), 61, "ENODATA");
    }
}
