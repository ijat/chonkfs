//! Handles and lookup references: `open`, `opendir`, `release`, `releasedir`
//! and `forget`.

use chonkfs_format::FileKind;
use chonkfs_vfs::{Ctx, Fh, Ino, OpenFlags, VfsError};

use crate::error::{Result, vfs};
use crate::schema::{View, get_inode};
use crate::volume::Shared;

impl Shared {
    /// Whether a file of this kind can be opened as a file.
    pub(crate) fn check_openable(&self, kind: FileKind) -> Result<()> {
        match kind {
            FileKind::File => Ok(()),
            FileKind::Dir => vfs(VfsError::IsDir),
            _ => vfs(VfsError::Unsupported),
        }
    }

    /// Issues a file handle and counts the open.
    pub(crate) fn open_file_handle(&self, ino: u64, flags: OpenFlags) -> Fh {
        let fh = self.handles.open_file(ino, flags.append);
        self.refs.add_open(ino);
        fh
    }

    pub(crate) fn open(&self, _ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        let rec = get_inode(&v.inode, ino.0)?;
        self.check_openable(rec.kind)?;
        if (flags.write || flags.truncate) && self.read_only {
            return vfs(VfsError::ReadOnly);
        }
        if flags.truncate {
            self.truncate_to_zero(ino.0)?;
        }
        Ok(self.open_file_handle(ino.0, flags))
    }

    pub(crate) fn opendir(&self, _ctx: &Ctx, ino: Ino) -> Result<Fh> {
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        if get_inode(&v.inode, ino.0)?.kind != FileKind::Dir {
            return vfs(VfsError::NotDir);
        }
        let fh = self.handles.open_dir(ino.0);
        self.refs.add_open(ino.0);
        Ok(fh)
    }

    /// Closes a file or directory handle. Unknown handles are ignored: a
    /// forced unmount may have discarded them already.
    pub(crate) fn release_handle(&self, ino: Ino, fh: Fh) {
        match self.handles.release(fh) {
            Some(opened) => self.refs.drop_open(opened),
            None => tracing::debug!(ino = ino.0, fh = fh.0, "release of an unknown handle"),
        }
    }

    pub(crate) fn forget(&self, ino: Ino, count: u64) {
        self.refs.forget(ino.0, count);
    }
}
