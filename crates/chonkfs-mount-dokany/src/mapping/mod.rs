//! Maps a Windows file-system layer's path-and-handle calls onto [`chonkfs_vfs::Filesystem`].
//!
//! A layer names files by full path (UTF-16, `\` separated) and keeps a context per open file;
//! the core wants inodes, handles and lookup references. [`Mapper`] walks a path with `lookup`
//! from the root, keeps one reference per open file, and hands the layer an opaque
//! [`HandleId`] to keep as its context. Nothing here knows a layer's types: the glue passes
//! plain data in and gets plain data and NTSTATUS values back.
//!
//! The module uses only `chonkfs-vfs` and std, contains no `unsafe`, and every function that
//! takes a path or name answers with a status instead of panicking, whatever the input.
#![forbid(unsafe_code)]

mod attrs;
mod create;
mod handles;
mod names;
mod ops;
mod status;

pub use attrs::{
    ALLOCATION_UNIT, DOS_FLAGS, FILE_APPEND_DATA, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_WRITE_DATA, FileInfo,
    INVALID_FILE_ATTRIBUTES, SF_ARCHIVED, UF_HIDDEN, UF_READONLY, UF_SYSTEM, attr_bits, dos_bits,
    file_info, flags_of, from_filetime, time_arg, to_filetime,
};
pub use create::{CreateRequest, Disposition, FILE_DELETE_ON_CLOSE, Opened, failure_status};
pub use handles::{HandleId, HandleTable};
pub use names::{NAME_CAP_UNITS, NAME_MAX_BYTES, check_new_name, split_path, to_wide};
pub use ops::{BasicInfo, ListedEntry, MAX_IO, Mapper};
pub use status::{
    STATUS_ACCESS_DENIED, STATUS_CANNOT_DELETE, STATUS_DIRECTORY_NOT_EMPTY, STATUS_DISK_FULL,
    STATUS_EA_TOO_LARGE, STATUS_END_OF_FILE, STATUS_FILE_INVALID, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_FILE_TOO_LARGE, STATUS_INTERNAL_ERROR, STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER,
    STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY, STATUS_NOT_FOUND, STATUS_NOT_SUPPORTED,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND,
    STATUS_OBJECT_PATH_NOT_FOUND, STATUS_SHARING_VIOLATION, STATUS_SUCCESS, STATUS_TOO_MANY_LINKS,
    STATUS_UNEXPECTED_IO_ERROR, St, nt, status_of, vfs,
};
