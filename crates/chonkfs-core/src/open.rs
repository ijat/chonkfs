//! Handles and lookup references: `open`, `opendir`, `release`, `releasedir`
//! and `forget`.

use chonkfs_format::FileKind;
use chonkfs_vfs::{Ctx, Fh, Ino, OpenFlags, VfsError};

use crate::error::{Result, vfs};
use crate::schema::{View, get_inode};
use crate::volume::Shared;

impl Shared {
    /// Whether an inode of this kind can be opened with `open`.
    ///
    /// A symlink can: macOS opens the link itself with `O_SYMLINK` (`cp -R`
    /// does it to copy a link's extended attributes). Such a handle serves
    /// metadata only (fstat, f*xattr, fchmod, futimes, ...); reads and writes
    /// through it fail in `data.rs`, as they do on APFS.
    pub(crate) fn check_openable(&self, kind: FileKind) -> Result<()> {
        match kind {
            FileKind::File | FileKind::Symlink => Ok(()),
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
        // Check and register in one section, so a purge can't delete the
        // inode in between (H1; see `ref_section`).
        let (fh, kind) = self.ref_section(|| {
            let txn = self.read_txn()?;
            let v = View::open(&txn)?;
            let rec = get_inode(&v.inode, ino.0)?;
            self.check_openable(rec.kind)?;
            if (flags.write || flags.truncate) && self.read_only {
                return vfs(VfsError::ReadOnly);
            }
            self.race_point("open");
            Ok((self.open_file_handle(ino.0, flags), rec.kind))
        })?;
        // `O_TRUNC` on a symlink's own descriptor succeeds and changes
        // nothing, as on APFS.
        if flags.truncate && kind == FileKind::File {
            // Its own epoch section (it takes the inode lock first); the open
            // handle keeps the inode from being purged meanwhile.
            if let Err(e) = self.truncate_to_zero(ino.0) {
                self.release_handle(ino, fh);
                return Err(e);
            }
        }
        Ok(fh)
    }

    pub(crate) fn opendir(&self, _ctx: &Ctx, ino: Ino) -> Result<Fh> {
        self.ref_section(|| {
            let txn = self.read_txn()?;
            let v = View::open(&txn)?;
            if get_inode(&v.inode, ino.0)?.kind != FileKind::Dir {
                return vfs(VfsError::NotDir);
            }
            let fh = self.handles.open_dir(ino.0);
            self.refs.add_open(ino.0);
            Ok(fh)
        })
    }

    /// Closes a file or directory handle. Unknown handles are ignored: a
    /// forced unmount may have discarded them already.
    pub(crate) fn release_handle(&self, ino: Ino, fh: Fh) {
        match self.handles.release(fh) {
            Some(opened) => {
                if self.refs.drop_open(opened) {
                    self.note_unreferenced(opened);
                }
            }
            None => tracing::debug!(ino = ino.0, fh = fh.0, "release of an unknown handle"),
        }
    }

    pub(crate) fn forget(&self, ino: Ino, count: u64) {
        if self.refs.forget(ino.0, count) {
            self.note_unreferenced(ino.0);
        }
    }
}
