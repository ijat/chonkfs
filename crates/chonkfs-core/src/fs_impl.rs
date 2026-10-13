//! `Filesystem` for [`Volume`]: each method forwards to the operation in
//! `Shared` and converts the error once, at this boundary.
//!
//! The `sync` option lives here too (H6): a mutating method commits after its
//! operation returned, outside every epoch section, through the same group
//! commit `fsync` uses. Reads and handle bookkeeping never commit.

use chonkfs_vfs::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, Filesystem, FsProperties, Ino, OpenFlags,
    RenameFlags, Result, SetAttr, StatFs, XattrMode,
};

use crate::volume::Volume;

impl Volume {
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
        Ok(self.shared.lookup(parent, name)?)
    }

    fn forget(&self, ino: Ino, count: u64) {
        self.shared.forget(ino, count);
    }

    fn getattr(&self, ino: Ino, fh: Option<Fh>) -> Result<Attr> {
        Ok(self.shared.getattr(ino, fh)?)
    }

    fn setattr(&self, _ctx: &Ctx, ino: Ino, _fh: Option<Fh>, set: &SetAttr) -> Result<Attr> {
        self.synced(self.shared.setattr(ino, set))
    }

    fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        Ok(self.shared.readlink(ino)?)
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
        self.synced(self.shared.mknod(ctx, parent, name, kind, perm, rdev))
    }

    fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry> {
        self.synced(self.shared.mkdir(ctx, parent, name, perm))
    }

    fn symlink(&self, ctx: &Ctx, parent: Ino, name: &[u8], target: &[u8]) -> Result<Entry> {
        self.synced(self.shared.symlink(ctx, parent, name, target))
    }

    fn link(&self, ctx: &Ctx, ino: Ino, new_parent: Ino, new_name: &[u8]) -> Result<Entry> {
        self.synced(self.shared.link(ctx, ino, new_parent, new_name))
    }

    fn unlink(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.synced(self.shared.unlink(ctx, parent, name))
    }

    fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.synced(self.shared.rmdir(ctx, parent, name))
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
            self.shared
                .rename(ctx, parent, name, new_parent, new_name, flags),
        )
    }

    fn open(&self, ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        let opened = self.shared.open(ctx, ino, flags);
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
            self.shared
                .create(ctx, parent, name, perm, flags, exclusive),
        )
    }

    fn read(&self, ino: Ino, _fh: Option<Fh>, offset: u64, size: u32) -> Result<Vec<u8>> {
        Ok(self.shared.read(ino, offset, size)?)
    }

    fn write(&self, ino: Ino, fh: Option<Fh>, offset: u64, data: &[u8]) -> Result<u32> {
        self.synced(self.shared.write(ino, fh, offset, data))
    }

    fn flush(&self, _ino: Ino, _fh: Option<Fh>) -> Result<()> {
        Ok(())
    }

    fn release(&self, ino: Ino, fh: Fh) {
        self.shared.release_handle(ino, fh);
    }

    fn fsync(&self, _ino: Ino, _fh: Option<Fh>, _datasync: bool) -> Result<()> {
        Ok(self.shared.commit_now()?)
    }

    fn opendir(&self, ctx: &Ctx, ino: Ino) -> Result<Fh> {
        Ok(self.shared.opendir(ctx, ino)?)
    }

    fn readdir(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        offset: u64,
        sink: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<()> {
        Ok(self.shared.readdir(ino, fh, offset, sink)?)
    }

    fn releasedir(&self, ino: Ino, fh: Fh) {
        self.shared.release_handle(ino, fh);
    }

    fn fsyncdir(&self, _ino: Ino, _fh: Option<Fh>, _datasync: bool) -> Result<()> {
        Ok(self.shared.commit_now()?)
    }

    fn setxattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<()> {
        self.synced(self.shared.setxattr(ctx, ino, name, value, mode))
    }

    fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        Ok(self.shared.getxattr(ino, name)?)
    }

    fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>> {
        Ok(self.shared.listxattr(ino)?)
    }

    fn removexattr(&self, ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()> {
        self.synced(self.shared.removexattr(ctx, ino, name))
    }

    /// Permissions aren't enforced (FSKit ignores denials anyway), so any
    /// inode that exists is accessible, and the answer needs no I/O.
    fn access(&self, _ctx: &Ctx, _ino: Ino, _mask: u32) -> Result<()> {
        Ok(())
    }
}
