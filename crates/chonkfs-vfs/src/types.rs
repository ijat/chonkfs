//! Plain data exchanged between an adapter and a [`Filesystem`](crate::Filesystem).

/// An inode number, unique for the life of the volume (numbers are never reused).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ino(pub u64);

impl Ino {
    /// The root directory.
    pub const ROOT: Self = Self(1);
}

/// An open-file or open-directory handle issued by `open`, `create` or `opendir`.
///
/// `0` is never issued. Calls that the kernel may make without a prior open
/// (`getattr`, `read` on some backends) take `Option<Fh>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Fh(pub u64);

/// Who is asking, as far as the backend can tell.
///
/// Backends differ in how much they know: macOS FSKit supplies the caller's
/// uid and gid only on namespace operations, `uid`/`gid` can be 0 on data
/// operations, and `pid` is 0 whenever it is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Ctx {
    /// Effective user id of the caller.
    pub uid: u32,
    /// Effective group id of the caller.
    pub gid: u32,
    /// Process id of the caller; 0 = unknown.
    pub pid: u32,
}

/// What an inode is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link.
    Symlink,
    /// Named pipe.
    Fifo,
    /// Unix-domain socket.
    Socket,
    /// Character device.
    CharDevice,
    /// Block device.
    BlockDevice,
}

/// A point in time: seconds since the Unix epoch plus nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp {
    /// Seconds since 1970-01-01T00:00:00Z; negative before.
    pub secs: i64,
    /// Nanoseconds past `secs`, below 1,000,000,000.
    pub nanos: u32,
}

/// Attributes of an inode (what `stat` reports).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    /// The inode.
    pub ino: Ino,
    /// What it is.
    pub kind: FileKind,
    /// Permission bits (`0o7777`), without the file-type bits.
    pub perm: u16,
    /// Hard-link count.
    pub nlink: u32,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Size in bytes (directories: number of entries; symlinks: target length).
    pub size: u64,
    /// Allocated size in 512-byte units.
    pub blocks: u64,
    /// Last access.
    pub atime: Timestamp,
    /// Last content change.
    pub mtime: Timestamp,
    /// Last inode change.
    pub ctime: Timestamp,
    /// Creation time.
    pub btime: Timestamp,
    /// Device number for character and block devices; else 0.
    pub rdev: u64,
    /// BSD file flags, opaque to the volume.
    pub flags: u32,
}

/// The reply to calls that hand the kernel a new reference to an inode.
///
/// Every call that returns an `Entry` (`lookup`, `create`, `mknod`, `mkdir`,
/// `symlink`, `link`) adds one *lookup reference* to the inode, which the
/// adapter gives back with [`Filesystem::forget`](crate::Filesystem::forget).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// The inode's attributes.
    pub attr: Attr,
    /// Distinguishes a reused inode number from its predecessor. chonkfs never
    /// reuses numbers, so this is 0.
    pub generation: u64,
}

/// How a timestamp is to be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeSet {
    /// The current time.
    Now,
    /// This time.
    At(Timestamp),
}

/// Attribute changes for `setattr`; `None` leaves a field alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SetAttr {
    /// New permission bits.
    pub perm: Option<u16>,
    /// New owner.
    pub uid: Option<u32>,
    /// New group.
    pub gid: Option<u32>,
    /// New size: truncate or extend.
    pub size: Option<u64>,
    /// New access time.
    pub atime: Option<TimeSet>,
    /// New modification time.
    pub mtime: Option<TimeSet>,
    /// New change time (macOS `setchgtime`).
    pub ctime: Option<Timestamp>,
    /// New creation time.
    pub btime: Option<Timestamp>,
    /// New BSD file flags.
    pub flags: Option<u32>,
}

/// How a file is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OpenFlags {
    /// Opened for reading.
    pub read: bool,
    /// Opened for writing.
    pub write: bool,
    /// Every write goes to the end of the file. Set only by adapters whose
    /// operating system delegates append to the file system; none does in
    /// chonkfs 0.1 (macOS FSKit sends absolute offsets and strips the flag).
    pub append: bool,
    /// Truncate to zero on open.
    pub truncate: bool,
}

/// Modifiers for `rename`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenameFlags {
    /// Fail with `Exists` instead of replacing the destination.
    pub no_replace: bool,
    /// Swap source and destination; both must exist.
    pub exchange: bool,
}

/// How `setxattr` treats an existing attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum XattrMode {
    /// Create or replace.
    #[default]
    Upsert,
    /// Fail with `Exists` if the attribute is already there.
    CreateOnly,
    /// Fail with `NoAttribute` if the attribute isn't there.
    ReplaceOnly,
}

/// One directory entry from `readdir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The entry's inode.
    pub ino: Ino,
    /// Its kind.
    pub kind: FileKind,
    /// Its name as stored (UTF-8, case preserved).
    pub name: Vec<u8>,
    /// Offset to pass to `readdir` to resume after this entry; never 0.
    pub next: u64,
}

/// Volume-wide space and limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatFs {
    /// Unit of the block counts below, in bytes.
    pub block_size: u32,
    /// Total blocks.
    pub blocks: u64,
    /// Free blocks.
    pub blocks_free: u64,
    /// Free blocks available to unprivileged callers.
    pub blocks_avail: u64,
    /// Total inodes the volume can name.
    pub files: u64,
    /// Inodes still available.
    pub files_free: u64,
    /// Longest file name in bytes.
    pub name_max: u32,
    /// Whether the volume is read-only.
    pub read_only: bool,
}

/// Fixed properties of a volume, known before it is served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsProperties {
    /// Whether names that differ only in case are different files.
    pub case_sensitive: bool,
    /// Whether the volume refuses all changes.
    pub read_only: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_is_inode_one() {
        assert_eq!(Ino::ROOT, Ino(1));
    }

    #[test]
    fn defaults_change_nothing() {
        assert_eq!(SetAttr::default(), SetAttr::default());
        assert!(SetAttr::default().size.is_none());
        assert_eq!(XattrMode::default(), XattrMode::Upsert);
        assert!(!RenameFlags::default().exchange);
        assert_eq!(Ctx::default().pid, 0);
    }
}
