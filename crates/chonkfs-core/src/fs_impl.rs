//! `Filesystem` for [`Volume`]: each method forwards to the operation in
//! `Shared` and converts the error once, at this boundary.
//!
//! The data path (`read`, `write`, size changes) is not implemented yet and
//! answers `Unsupported`.

use chonkfs_vfs::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, Filesystem, FsProperties, Ino, OpenFlags,
    RenameFlags, Result, SetAttr, StatFs, VfsError, XattrMode,
};

use crate::volume::Volume;

impl Filesystem for Volume {
    fn properties(&self) -> FsProperties {
        FsProperties {
            case_sensitive: self.shared.case_sensitive,
            read_only: self.shared.read_only,
        }
    }

    fn init(&self) -> Result<()> {
        Ok(())
    }

    fn destroy(&self) {
        self.shared.refs.clear();
        self.shared.handles.clear();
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
        Ok(self.shared.setattr(ino, set)?)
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
        Ok(self.shared.mknod(ctx, parent, name, kind, perm, rdev)?)
    }

    fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry> {
        Ok(self.shared.mkdir(ctx, parent, name, perm)?)
    }

    fn symlink(&self, ctx: &Ctx, parent: Ino, name: &[u8], target: &[u8]) -> Result<Entry> {
        Ok(self.shared.symlink(ctx, parent, name, target)?)
    }

    fn link(&self, ctx: &Ctx, ino: Ino, new_parent: Ino, new_name: &[u8]) -> Result<Entry> {
        Ok(self.shared.link(ctx, ino, new_parent, new_name)?)
    }

    fn unlink(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        Ok(self.shared.unlink(ctx, parent, name)?)
    }

    fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        Ok(self.shared.rmdir(ctx, parent, name)?)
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
        Ok(self
            .shared
            .rename(ctx, parent, name, new_parent, new_name, flags)?)
    }

    fn open(&self, ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        Ok(self.shared.open(ctx, ino, flags)?)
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
        Ok(self
            .shared
            .create(ctx, parent, name, perm, flags, exclusive)?)
    }

    fn read(&self, _ino: Ino, _fh: Option<Fh>, _offset: u64, _size: u32) -> Result<Vec<u8>> {
        Err(VfsError::Unsupported)
    }

    fn write(&self, _ino: Ino, _fh: Option<Fh>, _offset: u64, _data: &[u8]) -> Result<u32> {
        Err(VfsError::Unsupported)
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
        Ok(self.shared.setxattr(ctx, ino, name, value, mode)?)
    }

    fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        Ok(self.shared.getxattr(ino, name)?)
    }

    fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>> {
        Ok(self.shared.listxattr(ino)?)
    }

    fn removexattr(&self, ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()> {
        Ok(self.shared.removexattr(ctx, ino, name)?)
    }

    /// Permissions aren't enforced (FSKit ignores denials anyway), so any
    /// inode that exists is accessible, and the answer needs no I/O.
    fn access(&self, _ctx: &Ctx, _ino: Ino, _mask: u32) -> Result<()> {
        Ok(())
    }
}
