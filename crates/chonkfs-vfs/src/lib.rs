//! The OS-neutral view of a chonkfs volume.
//!
//! Mount adapters (FUSE today; NFS, FSKit or WinFsp later) see only this
//! crate: an inode-based [`Filesystem`] to serve, a [`MountBackend`] to serve
//! it with (one this process runs, [`ServingBackend`], or one the system
//! runs, [`SystemBackend`]), and plain data types in between. Nothing here
//! knows errno numbers, libc types or any operating system's constants;
//! adapters translate [`VfsError`] to their own error codes at the edge, and
//! `chonkfs-core` implements [`Filesystem`] without ever seeing them.

mod error;
mod fs;
mod mount;
mod types;

pub use error::{Result, VfsError};
pub use fs::Filesystem;
pub use mount::{
    MountBackend, MountError, MountOptions, ServingBackend, SystemBackend, UNMOUNT_TIMEOUT,
    UnmountOutcome,
};
pub use types::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, FsProperties, Ino, OpenFlags, RenameFlags, SetAttr,
    StatFs, TimeSet, Timestamp, XattrMode,
};
