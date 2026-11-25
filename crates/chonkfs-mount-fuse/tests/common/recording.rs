//! A [`Filesystem`] that forwards every call to an inner one and keeps each
//! `statfs` answer it gave, in order.
//!
//! Why: on macOS the mount's `statvfs` is answered from the daemon's
//! previous `STATFS` reply, refreshed asynchronously (measured for F5), and
//! the core's own numbers follow the host volume's free space, which other
//! processes change. A test can't compare the mount with a fresh read of the
//! core; it compares the mount with the answers the daemon really sent.

use std::sync::{Arc, Mutex, PoisonError};

use chonkfs_vfs::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, Filesystem, FsProperties, Ino, OpenFlags,
    RenameFlags, Result, SetAttr, StatFs, XattrMode,
};

pub struct RecordingFs {
    inner: Arc<dyn Filesystem>,
    statfs_answers: Mutex<Vec<StatFs>>,
}

impl RecordingFs {
    pub fn new(inner: Arc<dyn Filesystem>) -> Self {
        Self {
            inner,
            statfs_answers: Mutex::new(Vec::new()),
        }
    }

    /// How many `statfs` answers have been given so far.
    pub fn statfs_count(&self) -> usize {
        self.answers().len()
    }

    /// The `statfs` answers given from number `from` (a [`statfs_count`](Self::statfs_count)) on.
    pub fn statfs_since(&self, from: usize) -> Vec<StatFs> {
        self.answers().iter().skip(from).copied().collect()
    }

    fn answers(&self) -> std::sync::MutexGuard<'_, Vec<StatFs>> {
        self.statfs_answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Filesystem for RecordingFs {
    fn properties(&self) -> FsProperties {
        self.inner.properties()
    }
    fn init(&self) -> Result<()> {
        self.inner.init()
    }
    fn destroy(&self) {
        self.inner.destroy();
    }
    fn statfs(&self) -> Result<StatFs> {
        let answer = self.inner.statfs()?;
        self.answers().push(answer);
        Ok(answer)
    }
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Entry> {
        self.inner.lookup(parent, name)
    }
    fn forget(&self, ino: Ino, count: u64) {
        self.inner.forget(ino, count);
    }
    fn getattr(&self, ino: Ino, fh: Option<Fh>) -> Result<Attr> {
        self.inner.getattr(ino, fh)
    }
    fn setattr(&self, ctx: &Ctx, ino: Ino, fh: Option<Fh>, set: &SetAttr) -> Result<Attr> {
        self.inner.setattr(ctx, ino, fh, set)
    }
    fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        self.inner.readlink(ino)
    }
    fn mknod(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        kind: FileKind,
        perm: u16,
        rdev: u64,
    ) -> Result<Entry> {
        self.inner.mknod(ctx, parent, name, kind, perm, rdev)
    }
    fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry> {
        self.inner.mkdir(ctx, parent, name, perm)
    }
    fn symlink(&self, ctx: &Ctx, parent: Ino, name: &[u8], target: &[u8]) -> Result<Entry> {
        self.inner.symlink(ctx, parent, name, target)
    }
    fn link(&self, ctx: &Ctx, ino: Ino, new_parent: Ino, new_name: &[u8]) -> Result<Entry> {
        self.inner.link(ctx, ino, new_parent, new_name)
    }
    fn unlink(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.inner.unlink(ctx, parent, name)
    }
    fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.inner.rmdir(ctx, parent, name)
    }
    fn rename(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> Result<()> {
        self.inner
            .rename(ctx, parent, name, new_parent, new_name, flags)
    }
    fn open(&self, ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        self.inner.open(ctx, ino, flags)
    }
    fn create(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        perm: u16,
        flags: OpenFlags,
        exclusive: bool,
    ) -> Result<(Entry, Fh)> {
        self.inner.create(ctx, parent, name, perm, flags, exclusive)
    }
    fn read(&self, ino: Ino, fh: Option<Fh>, offset: u64, size: u32) -> Result<Vec<u8>> {
        self.inner.read(ino, fh, offset, size)
    }
    fn write(&self, ino: Ino, fh: Option<Fh>, offset: u64, data: &[u8]) -> Result<u32> {
        self.inner.write(ino, fh, offset, data)
    }
    fn flush(&self, ino: Ino, fh: Option<Fh>) -> Result<()> {
        self.inner.flush(ino, fh)
    }
    fn release(&self, ino: Ino, fh: Fh) {
        self.inner.release(ino, fh);
    }
    fn fsync(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()> {
        self.inner.fsync(ino, fh, datasync)
    }
    fn opendir(&self, ctx: &Ctx, ino: Ino) -> Result<Fh> {
        self.inner.opendir(ctx, ino)
    }
    fn readdir(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        offset: u64,
        sink: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<()> {
        self.inner.readdir(ino, fh, offset, sink)
    }
    fn releasedir(&self, ino: Ino, fh: Fh) {
        self.inner.releasedir(ino, fh);
    }
    fn fsyncdir(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()> {
        self.inner.fsyncdir(ino, fh, datasync)
    }
    fn setxattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<()> {
        self.inner.setxattr(ctx, ino, name, value, mode)
    }
    fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        self.inner.getxattr(ino, name)
    }
    fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>> {
        self.inner.listxattr(ino)
    }
    fn removexattr(&self, ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()> {
        self.inner.removexattr(ctx, ino, name)
    }
    fn access(&self, ctx: &Ctx, ino: Ino, mask: u32) -> Result<()> {
        self.inner.access(ctx, ino, mask)
    }
}
