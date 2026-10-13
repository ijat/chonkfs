//! `Filesystem` for [`Volume`]: each method forwards to the operation in
//! `Shared` and converts the error once, at this boundary.
//!
//! Every request but `statfs` marks the volume active (`Activity`), so the
//! background squeeze service waits for an idle volume and stops a pass when
//! someone uses it; `statfs` is polled by Finder and `df` and doesn't count.
//!
//! The `sync` option lives here too (H6): a mutating method commits after its
//! operation returned, outside every epoch section, through the same group
//! commit `fsync` uses. Reads and handle bookkeeping never commit.

use chonkfs_vfs::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, Filesystem, FsProperties, Ino, OpenFlags,
    RenameFlags, Result, SetAttr, StatFs, XattrMode,
};

use crate::volume::{Shared, Volume};

impl Volume {
    /// The shared state, for a request: marks the volume active first.
    fn active(&self) -> &Shared {
        self.shared.activity.stamp();
        &self.shared
    }

    /// With the `sync` option, makes a successful mutation durable before it
    /// is reported: a failed commit turns it into an error (and fails the
    /// volume), since the caller was promised durability on success.
    fn synced<T>(&self, done: crate::Result<T>) -> Result<T> {
        let value = done?;
        if self.shared.sync {
            self.shared.commit_now()?;
        }
        Ok(value)
    }
}

impl Filesystem for Volume {
    fn properties(&self) -> FsProperties {
        FsProperties {
            case_sensitive: self.shared.case_sensitive,
            read_only: self.shared.read_only,
        }
    }

    fn init(&self) -> Result<()> {
        Ok(self.start()?)
    }

    fn destroy(&self) {
        self.end_session();
    }

    fn statfs(&self) -> Result<StatFs> {
        Ok(self.shared.statfs()?)
    }

    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Entry> {
        Ok(self.active().lookup(parent, name)?)
    }

    fn forget(&self, ino: Ino, count: u64) {
        self.active().forget(ino, count);
    }

    fn getattr(&self, ino: Ino, fh: Option<Fh>) -> Result<Attr> {
        Ok(self.active().getattr(ino, fh)?)
    }

    fn setattr(&self, _ctx: &Ctx, ino: Ino, _fh: Option<Fh>, set: &SetAttr) -> Result<Attr> {
        self.synced(self.active().setattr(ino, set))
    }

    fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        Ok(self.active().readlink(ino)?)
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
        self.synced(self.active().mknod(ctx, parent, name, kind, perm, rdev))
    }

    fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry> {
        self.synced(self.active().mkdir(ctx, parent, name, perm))
    }

    fn symlink(&self, ctx: &Ctx, parent: Ino, name: &[u8], target: &[u8]) -> Result<Entry> {
        self.synced(self.active().symlink(ctx, parent, name, target))
    }

    fn link(&self, ctx: &Ctx, ino: Ino, new_parent: Ino, new_name: &[u8]) -> Result<Entry> {
        self.synced(self.active().link(ctx, ino, new_parent, new_name))
    }

    fn unlink(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.synced(self.active().unlink(ctx, parent, name))
    }

    fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.synced(self.active().rmdir(ctx, parent, name))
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
        self.synced(
            self.active()
                .rename(ctx, parent, name, new_parent, new_name, flags),
        )
    }

    fn open(&self, ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        let opened = self.active().open(ctx, ino, flags);
        // Only a truncating open changes anything.
        if flags.truncate {
            self.synced(opened)
        } else {
            Ok(opened?)
        }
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
        self.synced(
            self.active()
                .create(ctx, parent, name, perm, flags, exclusive),
        )
    }

    fn read(&self, ino: Ino, _fh: Option<Fh>, offset: u64, size: u32) -> Result<Vec<u8>> {
        Ok(self.active().read(ino, offset, size)?)
    }

    fn write(&self, ino: Ino, fh: Option<Fh>, offset: u64, data: &[u8]) -> Result<u32> {
        self.synced(self.active().write(ino, fh, offset, data))
    }

    fn flush(&self, _ino: Ino, _fh: Option<Fh>) -> Result<()> {
        self.active();
        Ok(())
    }

    fn release(&self, ino: Ino, fh: Fh) {
        self.active().release_handle(ino, fh);
    }

    fn fsync(&self, _ino: Ino, _fh: Option<Fh>, _datasync: bool) -> Result<()> {
        Ok(self.active().commit_now()?)
    }

    fn opendir(&self, ctx: &Ctx, ino: Ino) -> Result<Fh> {
        Ok(self.active().opendir(ctx, ino)?)
    }

    fn readdir(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        offset: u64,
        sink: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<()> {
        Ok(self.active().readdir(ino, fh, offset, sink)?)
    }

    fn releasedir(&self, ino: Ino, fh: Fh) {
        self.active().release_handle(ino, fh);
    }

    fn fsyncdir(&self, _ino: Ino, _fh: Option<Fh>, _datasync: bool) -> Result<()> {
        Ok(self.active().commit_now()?)
    }

    fn setxattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<()> {
        self.synced(self.active().setxattr(ctx, ino, name, value, mode))
    }

    fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        Ok(self.active().getxattr(ino, name)?)
    }

    fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>> {
        Ok(self.active().listxattr(ino)?)
    }

    fn removexattr(&self, ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()> {
        self.synced(self.active().removexattr(ctx, ino, name))
    }

    /// Permissions aren't enforced (FSKit ignores denials anyway), so any
    /// inode that exists is accessible, and the answer needs no I/O.
    fn access(&self, _ctx: &Ctx, _ino: Ino, _mask: u32) -> Result<()> {
        self.active();
        Ok(())
    }
}
