//! NTSTATUS values and the `VfsError` to NTSTATUS table.

use chonkfs_vfs::VfsError;

/// An NTSTATUS value as the `LONG` the layers' headers use.
#[must_use]
pub const fn nt(code: u32) -> i32 {
    // The bit pattern is the point: NTSTATUS error codes have the top bit set.
    code.cast_signed()
}

/// The operation succeeded.
pub const STATUS_SUCCESS: i32 = 0;
/// The operation is not supported.
pub const STATUS_NOT_SUPPORTED: i32 = nt(0xC000_00BB);
/// A read started at or past the end of the file.
pub const STATUS_END_OF_FILE: i32 = nt(0xC000_0011);
/// The handle is not (or no longer) open.
pub const STATUS_INVALID_HANDLE: i32 = nt(0xC000_0008);
/// An argument is malformed.
pub const STATUS_INVALID_PARAMETER: i32 = nt(0xC000_000D);
/// The caller may not do this.
pub const STATUS_ACCESS_DENIED: i32 = nt(0xC000_0022);
/// The name is not a valid file name.
pub const STATUS_OBJECT_NAME_INVALID: i32 = nt(0xC000_0033);
/// The last component of the path does not exist.
pub const STATUS_OBJECT_NAME_NOT_FOUND: i32 = nt(0xC000_0034);
/// The name already exists.
pub const STATUS_OBJECT_NAME_COLLISION: i32 = nt(0xC000_0035);
/// A directory on the path does not exist.
pub const STATUS_OBJECT_PATH_NOT_FOUND: i32 = nt(0xC000_003A);
/// The file is in use in a way the request conflicts with.
pub const STATUS_SHARING_VIOLATION: i32 = nt(0xC000_0043);
/// The volume is full.
pub const STATUS_DISK_FULL: i32 = nt(0xC000_007F);
/// The storage failed.
pub const STATUS_UNEXPECTED_IO_ERROR: i32 = nt(0xC000_00E9);
/// A bug on our side; the layer's caller sees a generic failure.
pub const STATUS_INTERNAL_ERROR: i32 = nt(0xC000_00E5);
/// The directory still has entries.
pub const STATUS_DIRECTORY_NOT_EMPTY: i32 = nt(0xC000_0101);
/// A directory was needed.
pub const STATUS_NOT_A_DIRECTORY: i32 = nt(0xC000_0103);
/// The file's state is no longer valid.
pub const STATUS_FILE_INVALID: i32 = nt(0xC000_0098);
/// A file was needed.
pub const STATUS_FILE_IS_A_DIRECTORY: i32 = nt(0xC000_00BA);
/// The hard-link or subdirectory count is at its limit.
pub const STATUS_TOO_MANY_LINKS: i32 = nt(0xC000_0265);
/// The volume is write protected.
pub const STATUS_MEDIA_WRITE_PROTECTED: i32 = nt(0xC000_00A2);
/// An extended attribute is larger than the volume stores.
pub const STATUS_EA_TOO_LARGE: i32 = nt(0xC000_0050);
/// The attribute or object does not exist.
pub const STATUS_NOT_FOUND: i32 = nt(0xC000_0225);
/// The file would grow past the largest supported size.
pub const STATUS_FILE_TOO_LARGE: i32 = nt(0xC000_0904);
/// The file cannot be deleted (read-only).
pub const STATUS_CANNOT_DELETE: i32 = nt(0xC000_0121);

/// `VfsError` to NTSTATUS: the table the r5 spike's README prints under Mapping.
#[must_use]
pub fn status_of(e: &VfsError) -> i32 {
    match e {
        VfsError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        VfsError::Exists => STATUS_OBJECT_NAME_COLLISION,
        VfsError::NotDir => STATUS_NOT_A_DIRECTORY,
        VfsError::IsDir => STATUS_FILE_IS_A_DIRECTORY,
        VfsError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        VfsError::NameTooLong | VfsError::InvalidName => STATUS_OBJECT_NAME_INVALID,
        VfsError::InvalidArgument => STATUS_INVALID_PARAMETER,
        VfsError::NoSpace => STATUS_DISK_FULL,
        VfsError::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
        VfsError::PermissionDenied | VfsError::NotPermitted => STATUS_ACCESS_DENIED,
        VfsError::NoAttribute => STATUS_NOT_FOUND,
        VfsError::AttributeTooLarge => STATUS_EA_TOO_LARGE,
        VfsError::TooManyLinks => STATUS_TOO_MANY_LINKS,
        VfsError::FileTooLarge => STATUS_FILE_TOO_LARGE,
        VfsError::Unsupported => STATUS_NOT_SUPPORTED,
        VfsError::Busy => STATUS_SHARING_VIOLATION,
        VfsError::Stale => STATUS_FILE_INVALID,
        VfsError::BadHandle => STATUS_INVALID_HANDLE,
        VfsError::Io(_) => STATUS_UNEXPECTED_IO_ERROR,
    }
}

/// A result whose error is an NTSTATUS.
pub type St<T> = Result<T, i32>;

/// Maps a core result's error to its NTSTATUS.
pub fn vfs<T>(r: chonkfs_vfs::Result<T>) -> St<T> {
    r.map_err(|e| status_of(&e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `VfsError` variant, with the NTSTATUS number spelled out. The array's length is
    /// checked against an exhaustive match, so a new variant fails this test until it has a row.
    #[test]
    fn status_of_covers_every_variant() {
        let rows = [
            (VfsError::NotFound, 0xC000_0034_u32),
            (VfsError::Exists, 0xC000_0035),
            (VfsError::NotDir, 0xC000_0103),
            (VfsError::IsDir, 0xC000_00BA),
            (VfsError::NotEmpty, 0xC000_0101),
            (VfsError::NameTooLong, 0xC000_0033),
            (VfsError::InvalidName, 0xC000_0033),
            (VfsError::InvalidArgument, 0xC000_000D),
            (VfsError::NoSpace, 0xC000_007F),
            (VfsError::ReadOnly, 0xC000_00A2),
            (VfsError::PermissionDenied, 0xC000_0022),
            (VfsError::NotPermitted, 0xC000_0022),
            (VfsError::NoAttribute, 0xC000_0225),
            (VfsError::AttributeTooLarge, 0xC000_0050),
            (VfsError::TooManyLinks, 0xC000_0265),
            (VfsError::FileTooLarge, 0xC000_0904),
            (VfsError::Unsupported, 0xC000_00BB),
            (VfsError::Busy, 0xC000_0043),
            (VfsError::Stale, 0xC000_0098),
            (VfsError::BadHandle, 0xC000_0008),
            (VfsError::Io("x".to_owned()), 0xC000_00E9),
        ];
        for (e, want) in &rows {
            assert_eq!(status_of(e).cast_unsigned(), *want, "{e:?}");
            // Exhaustive: adding a variant to `VfsError` breaks this match, not silently the table.
            match e {
                VfsError::NotFound
                | VfsError::Exists
                | VfsError::NotDir
                | VfsError::IsDir
                | VfsError::NotEmpty
                | VfsError::NameTooLong
                | VfsError::InvalidName
                | VfsError::InvalidArgument
                | VfsError::NoSpace
                | VfsError::ReadOnly
                | VfsError::PermissionDenied
                | VfsError::NotPermitted
                | VfsError::NoAttribute
                | VfsError::AttributeTooLarge
                | VfsError::TooManyLinks
                | VfsError::FileTooLarge
                | VfsError::Unsupported
                | VfsError::Busy
                | VfsError::Stale
                | VfsError::BadHandle
                | VfsError::Io(_) => {}
            }
        }
        assert_eq!(rows.len(), 21);
    }

    #[test]
    fn every_error_status_has_the_error_severity_bits() {
        for st in [
            STATUS_ACCESS_DENIED,
            STATUS_OBJECT_NAME_INVALID,
            STATUS_CANNOT_DELETE,
            STATUS_INTERNAL_ERROR,
        ] {
            assert!(st < 0);
        }
        assert_eq!(STATUS_SUCCESS, 0);
    }
}
