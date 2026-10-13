//! The [`Filesystem`] trait: everything a mount adapter may ask of a volume.

use crate::error::Result;
use crate::types::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, FsProperties, Ino, OpenFlags, RenameFlags, SetAttr,
    StatFs, XattrMode,
};

/// An inode-based file system, shaped like the kernel's own VFS so that every
/// adapter maps onto it one to one.
///
/// # Conventions
///
/// - **Names** are raw bytes straight from the kernel. The volume validates
///   them (UTF-8, no `/` or NUL, at most 255 bytes) and answers
///   [`InvalidName`](crate::VfsError::InvalidName),
///   [`InvalidArgument`](crate::VfsError::InvalidArgument) or
///   [`NameTooLong`](crate::VfsError::NameTooLong).
/// - **Lookup references.** `lookup`, `create`, `mknod`, `mkdir`, `symlink`
///   and `link` each hand out one [`Entry`] and add one lookup reference to
///   its inode. The adapter gives references back with [`forget`](Self::forget),
///   and **must forget any reference it fails to deliver** (e.g. the kernel
///   interrupted the request). An unlinked inode lives until its last
///   reference and last open handle are gone.
/// - **Handles.** `open`, `create` and `opendir` issue an [`Fh`] that stays
///   valid until `release` / `releasedir`. Calls that take `Option<Fh>` accept
///   `None` because some kernels operate without a prior open.
/// - **Contexts.** [`Ctx`] says who asks, as far as the backend knows: its
///   `uid`/`gid` may be 0 on data operations and `pid` is 0 when unknown. The
///   volume stores `ctx.uid` as the owner of what it creates. `perm` arguments
///   arrive already masked by the caller's umask.
/// - **Durability.** Mutations are acknowledged when applied, not when durable.
///   [`fsync`](Self::fsync) and [`fsyncdir`](Self::fsyncdir) are the barriers:
///   they return `Ok` only after a commit that began after the call did.
///   Some backends never call them (macOS FSKit doesn't forward `fsync`), so
///   a volume also commits on its own schedule and at [`destroy`](Self::destroy).
/// - **Concurrency.** Any method may be called from many threads at once,
///   including several calls on one inode.
pub trait Filesystem: Send + Sync {
    /// Fixed properties of the volume; valid before [`init`](Self::init).
    fn properties(&self) -> FsProperties;

    /// Called once when the adapter is serving: the mount is live and requests
    /// may follow. Start background work (periodic commits) here, not at open,
    /// so a failed mount leaves nothing running.
    fn init(&self) -> Result<()>;

    /// Called once when serving ends and the kernel holds no references any
    /// more. Stops background work, forgets every lookup reference and open
    /// handle (a forced unmount sends no `release`), and leaves the volume
    /// ready to be closed.
    fn destroy(&self);

    /// Space and limits of the whole volume.
    fn statfs(&self) -> Result<StatFs>;

    /// Finds `name` in directory `parent`; `.` is `parent`, `..` its parent.
    /// Adds a lookup reference.
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Entry>;

    /// Drops `count` lookup references to `ino` (saturating at zero).
    fn forget(&self, ino: Ino, count: u64);

    /// Attributes of `ino`; `fh` is the handle the kernel is asking through, if any.
    fn getattr(&self, ino: Ino, fh: Option<Fh>) -> Result<Attr>;

    /// Changes attributes and returns the result. A `size` change truncates or
    /// extends (with zeros) a regular file.
    fn setattr(&self, ctx: &Ctx, ino: Ino, fh: Option<Fh>, set: &SetAttr) -> Result<Attr>;

    /// The target of a symbolic link.
    fn readlink(&self, ino: Ino) -> Result<Vec<u8>>;

    /// Creates a special file: a regular file, fifo, socket, or device with
    /// number `rdev`. Directories and symlinks have their own calls. Adds a
    /// lookup reference.
    fn mknod(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        kind: FileKind,
        perm: u16,
        rdev: u64,
    ) -> Result<Entry>;

    /// Creates a directory. Adds a lookup reference.
    fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry>;

    /// Creates a symbolic link to `target`. Adds a lookup reference.
    fn symlink(&self, ctx: &Ctx, parent: Ino, name: &[u8], target: &[u8]) -> Result<Entry>;

    /// Adds a hard link to `ino` named `new_name` in `new_parent`. Adds a
    /// lookup reference.
    fn link(&self, ctx: &Ctx, ino: Ino, new_parent: Ino, new_name: &[u8]) -> Result<Entry>;

    /// Removes a non-directory name.
    fn unlink(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()>;

    /// Removes an empty directory.
    fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()>;

    /// Moves `name` in `parent` to `new_name` in `new_parent`, atomically
    /// replacing an existing destination of a compatible kind unless
    /// `flags.no_replace`.
    fn rename(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> Result<()>;

    /// Opens a regular file, or a symlink itself (macOS `open(O_SYMLINK)`,
    /// used by `cp -R` to copy a link's attributes). A symlink's handle is
    /// metadata-only: `getattr`, `setattr`, the xattr calls and `fsync` work,
    /// `read`, `write` and a size change fail, and `O_TRUNC` is ignored.
    /// Directories are [`IsDir`](crate::VfsError::IsDir); other kinds are
    /// [`Unsupported`](crate::VfsError::Unsupported).
    fn open(&self, ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh>;

    /// Creates a regular file and opens it. With `exclusive` an existing name
    /// is `Exists`; without it the existing file is opened (truncated if
    /// `flags.truncate`). Adds a lookup reference.
    fn create(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        perm: u16,
        flags: OpenFlags,
        exclusive: bool,
    ) -> Result<(Entry, Fh)>;

    /// Reads up to `size` bytes at `offset`; a short or empty reply means end of file.
    fn read(&self, ino: Ino, fh: Option<Fh>, offset: u64, size: u32) -> Result<Vec<u8>>;

    /// Writes `data` at `offset` and returns how many bytes were written.
    fn write(&self, ino: Ino, fh: Option<Fh>, offset: u64, data: &[u8]) -> Result<u32>;

    /// A file descriptor was closed. Not a durability barrier.
    fn flush(&self, ino: Ino, fh: Option<Fh>) -> Result<()>;

    /// The last descriptor on `fh` is gone; the handle is invalid afterwards.
    fn release(&self, ino: Ino, fh: Fh);

    /// Durability barrier for a file (see the trait's *Durability*): returns
    /// `Ok` only after a commit that began after this call did. `datasync`
    /// may be ignored; the whole volume is committed either way.
    fn fsync(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()>;

    /// Opens a directory for reading.
    fn opendir(&self, ctx: &Ctx, ino: Ino) -> Result<Fh>;

    /// Lists a directory, handing each entry to `sink`.
    ///
    /// - Offset 0 starts a fresh enumeration; `.` and `..` come first.
    /// - Each entry's `next` is the offset that resumes after it and is never 0.
    /// - `sink` returns `false` to say "buffer full, this entry was not
    ///   consumed"; `readdir` then stops and returns `Ok`, and the caller
    ///   resumes from the last consumed entry's `next`.
    /// - Offset 0 on a handle takes a new snapshot of the directory, so a
    ///   listing repeated through a long-lived handle sees new names. Later
    ///   offsets continue that snapshot; concurrent enumerations of one handle
    ///   may see a mixed listing but never an error.
    fn readdir(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        offset: u64,
        sink: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<()>;

    /// The directory handle is gone; it is invalid afterwards.
    fn releasedir(&self, ino: Ino, fh: Fh);

    /// Durability barrier for a directory; same contract as [`fsync`](Self::fsync).
    fn fsyncdir(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()>;

    /// Sets an extended attribute. Empty values are legal.
    fn setxattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<()>;

    /// The value of an extended attribute; `NoAttribute` if missing.
    fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>>;

    /// The names of all extended attributes, in a stable order.
    fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>>;

    /// Removes an extended attribute; `NoAttribute` if missing.
    fn removexattr(&self, ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()>;

    /// Whether `ctx` may access `ino` in the way `mask` asks (an
    /// OS-specific bit set the volume doesn't interpret). chonkfs 0.1
    /// enforces no permissions: `Ok` for any inode that exists.
    fn access(&self, ctx: &Ctx, ino: Ino, mask: u32) -> Result<()>;
}
