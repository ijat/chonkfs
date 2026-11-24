//! NTSTATUS values and the `VfsError` to NTSTATUS table (r5 README, Mapping section).

use chonkfs_vfs::VfsError;

/// An NTSTATUS value as the `LONG` both layers' headers use.
pub const fn nt(code: u32) -> i32 {
    code as i32
}

pub const STATUS_SUCCESS: i32 = 0;
pub const STATUS_NOT_SUPPORTED: i32 = nt(0xC000_00BB);
pub const STATUS_END_OF_FILE: i32 = nt(0xC000_0011);
pub const STATUS_INVALID_HANDLE: i32 = nt(0xC000_0008);
pub const STATUS_INVALID_PARAMETER: i32 = nt(0xC000_000D);
pub const STATUS_ACCESS_DENIED: i32 = nt(0xC000_0022);
pub const STATUS_OBJECT_NAME_INVALID: i32 = nt(0xC000_0033);
pub const STATUS_OBJECT_NAME_NOT_FOUND: i32 = nt(0xC000_0034);
pub const STATUS_OBJECT_NAME_COLLISION: i32 = nt(0xC000_0035);
pub const STATUS_OBJECT_PATH_NOT_FOUND: i32 = nt(0xC000_003A);
pub const STATUS_SHARING_VIOLATION: i32 = nt(0xC000_0043);
pub const STATUS_DISK_FULL: i32 = nt(0xC000_007F);
pub const STATUS_UNEXPECTED_IO_ERROR: i32 = nt(0xC000_00E9);
pub const STATUS_INTERNAL_ERROR: i32 = nt(0xC000_00E5);
pub const STATUS_DIRECTORY_NOT_EMPTY: i32 = nt(0xC000_0101);
pub const STATUS_NOT_A_DIRECTORY: i32 = nt(0xC000_0103);
pub const STATUS_FILE_INVALID: i32 = nt(0xC000_0098);
pub const STATUS_FILE_IS_A_DIRECTORY: i32 = nt(0xC000_00BA);
pub const STATUS_TOO_MANY_LINKS: i32 = nt(0xC000_0265);
pub const STATUS_MEDIA_WRITE_PROTECTED: i32 = nt(0xC000_00A2);
pub const STATUS_EA_TOO_LARGE: i32 = nt(0xC000_0050);
pub const STATUS_NOT_FOUND: i32 = nt(0xC000_0225);
pub const STATUS_FILE_TOO_LARGE: i32 = nt(0xC000_0904);

/// VfsError to NTSTATUS: the table the r5 README's Mapping section prints.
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

/// Stores a success value through `put` and returns the NTSTATUS to hand the layer.
pub fn finish<T>(r: St<T>, put: impl FnOnce(T)) -> i32 {
    match r {
        Ok(v) => {
            put(v);
            STATUS_SUCCESS
        }
        Err(st) => st,
    }
}

/// Runs a callback body so a panic becomes `STATUS_INTERNAL_ERROR` instead of unwinding into C.
pub fn guard(f: impl FnOnce() -> i32) -> i32 {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(STATUS_INTERNAL_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row of the r5 README's error table, with the NTSTATUS number spelled out.
    #[test]
    fn status_of_covers_every_row_of_the_readme_table() {
        let rows: [(VfsError, u32); 19] = [
            (VfsError::NotFound, 0xC000_0034),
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
        ];
        for (e, want) in rows {
            assert_eq!(status_of(&e) as u32, want, "{e:?}");
        }
        assert_eq!(status_of(&VfsError::BadHandle) as u32, 0xC000_0008);
        assert_eq!(status_of(&VfsError::Io("x".to_owned())) as u32, 0xC000_00E9);
    }

    #[test]
    fn guard_turns_a_panic_into_an_internal_error() {
        assert_eq!(guard(|| STATUS_SUCCESS), STATUS_SUCCESS);
        let st = guard(|| panic!("boom"));
        assert_eq!(st, STATUS_INTERNAL_ERROR);
    }
}
