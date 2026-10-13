//! Inode records: conversions to the VFS types, the per-operation working set,
//! and `getattr`/`setattr`/`readlink`.

use std::collections::btree_map::Entry as MapEntry;
use std::collections::{BTreeMap, BTreeSet};

use chonkfs_format::{self as format, InodeRecord, NEXT_INO_KEY, inode_key};
use chonkfs_vfs::{Attr, Entry, Fh, FileKind, Ino, SetAttr, TimeSet, Timestamp, VfsError};
use redb::{ReadableTable, Table};

use crate::data::{MAX_FILE_SIZE, truncate_rows};
use crate::error::{CoreError, Result, vfs};
use crate::schema::{Rows, View, get_inode};
use crate::volume::{Outcome, Shared};

/// Most hard links to a file, and most subdirectories (plus 2) of a directory.
pub(crate) const MAX_LINKS: u32 = 32767;
/// Inode numbers above this are refused, so the adapter's `ino + 2` mapping
/// (macOS FSKit shows FUSE inode `n` as `n + 2`) can't overflow.
pub(crate) const MAX_INO: u64 = 1 << 63;
/// `Attr.blocks` is computed from this allocation unit.
const BLOCK_SIZE: u64 = 4096;

pub(crate) fn kind_out(k: format::FileKind) -> FileKind {
    match k {
        format::FileKind::File => FileKind::File,
        format::FileKind::Dir => FileKind::Dir,
        format::FileKind::Symlink => FileKind::Symlink,
        format::FileKind::Fifo => FileKind::Fifo,
        format::FileKind::Socket => FileKind::Socket,
        format::FileKind::CharDevice => FileKind::CharDevice,
        format::FileKind::BlockDevice => FileKind::BlockDevice,
    }
}

pub(crate) fn kind_in(k: FileKind) -> format::FileKind {
    match k {
        FileKind::File => format::FileKind::File,
        FileKind::Dir => format::FileKind::Dir,
        FileKind::Symlink => format::FileKind::Symlink,
        FileKind::Fifo => format::FileKind::Fifo,
        FileKind::Socket => format::FileKind::Socket,
        FileKind::CharDevice => format::FileKind::CharDevice,
        FileKind::BlockDevice => format::FileKind::BlockDevice,
    }
}

pub(crate) fn ts_out(t: format::Timestamp) -> Timestamp {
    Timestamp {
        secs: t.secs,
        nanos: t.nanos,
    }
}

/// Converts a caller-supplied time; the record format can't hold a
/// nanosecond field of a full second or more.
pub(crate) fn ts_in(t: Timestamp) -> Result<format::Timestamp> {
    if t.nanos >= 1_000_000_000 {
        return vfs(VfsError::InvalidArgument);
    }
    Ok(format::Timestamp {
        secs: t.secs,
        nanos: t.nanos,
    })
}

/// What `stat` reports for `rec`.
///
/// `blocks` is the size rounded up to 4 KiB, in 512-byte units: an
/// approximation (holes and block rounding aren't reflected), and FSKit
/// reports allocation as size anyway.
pub(crate) fn attr_of(ino: u64, rec: &InodeRecord) -> Attr {
    Attr {
        ino: Ino(ino),
        kind: kind_out(rec.kind),
        perm: rec.perm,
        nlink: rec.nlink,
        uid: rec.uid,
        gid: rec.gid,
        size: rec.size,
        blocks: rec.size.div_ceil(BLOCK_SIZE).saturating_mul(BLOCK_SIZE) / 512,
        atime: ts_out(rec.atime),
        mtime: ts_out(rec.mtime),
        ctime: ts_out(rec.ctime),
        btime: ts_out(rec.btime),
        rdev: rec.rdev,
        flags: rec.flags,
    }
}

/// The reply for an entry handed to the kernel. Inode numbers are never
/// reused, so the generation is always 0.
pub(crate) fn entry_of(ino: u64, rec: &InodeRecord) -> Entry {
    Entry {
        attr: attr_of(ino, rec),
        generation: 0,
    }
}

/// Hands out the next inode number.
pub(crate) fn alloc_ino(sup: &mut Table<'_, &'static str, u64>) -> Result<u64> {
    let next = match sup.get(NEXT_INO_KEY)? {
        Some(v) => v.value(),
        None => return Err(CoreError::Corrupt("fs.super has no next_ino".into())),
    };
    if next > MAX_INO {
        return vfs(VfsError::NoSpace);
    }
    sup.insert(NEXT_INO_KEY, next + 1)?;
    Ok(next)
}

/// The inode records one operation reads and changes.
///
/// Operations touch a handful of inodes, some of which can be the same one
/// under two names (both parents of a rename, say). Loading each inode once
/// and writing the changed ones back at the end keeps every update visible to
/// the next step of the same operation.
#[derive(Default)]
pub(crate) struct Working {
    recs: BTreeMap<u64, InodeRecord>,
    dirty: BTreeSet<u64>,
}

impl Working {
    fn load<T: Rows>(&mut self, t: &T, ino: u64) -> Result<&mut InodeRecord> {
        match self.recs.entry(ino) {
            MapEntry::Occupied(o) => Ok(o.into_mut()),
            MapEntry::Vacant(v) => Ok(v.insert(get_inode(t, ino)?)),
        }
    }

    /// Reads an inode without marking it changed.
    pub fn peek<T: Rows>(&mut self, t: &T, ino: u64) -> Result<&InodeRecord> {
        Ok(&*self.load(t, ino)?)
    }

    /// Reads an inode to be changed; it is written back by [`flush`](Self::flush).
    pub fn edit<T: Rows>(&mut self, t: &T, ino: u64) -> Result<&mut InodeRecord> {
        self.dirty.insert(ino);
        self.load(t, ino)
    }

    /// Adds a freshly created inode.
    pub fn add(&mut self, ino: u64, rec: InodeRecord) {
        self.dirty.insert(ino);
        self.recs.insert(ino, rec);
    }

    /// Writes every changed inode to `fs.inode`.
    pub fn flush(&self, inode: &mut Table<'_, &'static [u8], &'static [u8]>) -> Result<()> {
        for ino in &self.dirty {
            if let Some(rec) = self.recs.get(ino) {
                inode.insert(inode_key(*ino).as_slice(), rec.encode().as_slice())?;
            }
        }
        Ok(())
    }

    /// The directory `ino`, which must exist, be a directory and still be
    /// linked (a removed directory the kernel still remembers is gone).
    pub fn live_dir<T: Rows>(&mut self, t: &T, ino: u64) -> Result<&InodeRecord> {
        let rec = self.peek(t, ino)?;
        if rec.kind != format::FileKind::Dir {
            return vfs(VfsError::NotDir);
        }
        if rec.nlink == 0 {
            return vfs(VfsError::NotFound);
        }
        Ok(rec)
    }
}

/// `n - 1` for a counter that consistency says is at least 1.
pub(crate) fn dec(n: u32, what: &str) -> Result<u32> {
    n.checked_sub(1)
        .ok_or_else(|| CoreError::Corrupt(format!("{what} would drop below zero")))
}

/// `n - 1` for a 64-bit counter (directory sizes).
pub(crate) fn dec64(n: u64, what: &str) -> Result<u64> {
    n.checked_sub(1)
        .ok_or_else(|| CoreError::Corrupt(format!("{what} would drop below zero")))
}

impl Shared {
    pub(crate) fn getattr(&self, ino: Ino, _fh: Option<Fh>) -> Result<Attr> {
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        Ok(attr_of(ino.0, &get_inode(&v.inode, ino.0)?))
    }

    /// Applies `set`. A size change truncates or extends a regular file (see
    /// `data.rs`) in the same transaction as the other fields.
    pub(crate) fn setattr(&self, ino: Ino, set: &SetAttr) -> Result<Attr> {
        let explicit = [set.atime, set.mtime]
            .into_iter()
            .flatten()
            .filter_map(|t| match t {
                TimeSet::At(at) => Some(at),
                TimeSet::Now => None,
            })
            .chain(set.ctime)
            .chain(set.btime);
        for at in explicit {
            ts_in(at)?;
        }
        if *set == SetAttr::default() {
            return self.getattr(ino, None);
        }
        if set.size.is_some_and(|size| size > MAX_FILE_SIZE) {
            return vfs(VfsError::FileTooLarge);
        }
        let now = self.now()?;
        let others = SetAttr { size: None, ..*set } != SetAttr::default();
        let mut freed = Vec::new();
        self.epoch_section(|| {
            // Truncating rewrites mappings, so the file's lock is held from
            // before the transaction (lock order: epoch, stripe, redb).
            let _file = set.size.map(|_| self.locks.lock(ino.0));
            let attr = self.run_txn(|t| {
                let mut w = Working::default();
                let mut resized = false;
                if let Some(size) = set.size {
                    resized = truncate_rows(t, &mut w, ino.0, size, now, &mut freed)?;
                }
                if !others {
                    // Only a size: a truncate to the current size changes nothing.
                    let attr = attr_of(ino.0, w.peek(&t.inode, ino.0)?);
                    w.flush(&mut t.inode)?;
                    return Ok(if resized {
                        Outcome::Changed(attr)
                    } else {
                        Outcome::Unchanged(attr)
                    });
                }
                let r = w.edit(&t.inode, ino.0)?;
                if let Some(p) = set.perm {
                    r.perm = p & 0o7777;
                }
                if let Some(uid) = set.uid {
                    r.uid = uid;
                }
                if let Some(gid) = set.gid {
                    r.gid = gid;
                }
                if let Some(f) = set.flags {
                    r.flags = f;
                }
                let resolve = |t: TimeSet| match t {
                    TimeSet::Now => Ok(now),
                    TimeSet::At(at) => ts_in(at),
                };
                if let Some(a) = set.atime {
                    r.atime = resolve(a)?;
                }
                if let Some(m) = set.mtime {
                    r.mtime = resolve(m)?;
                }
                if let Some(b) = set.btime {
                    r.btime = ts_in(b)?;
                }
                r.ctime = match set.ctime {
                    Some(c) => ts_in(c)?,
                    None => now,
                };
                let attr = attr_of(ino.0, r);
                w.flush(&mut t.inode)?;
                Ok(Outcome::Changed(attr))
            })?;
            self.free_extents(&freed);
            Ok(attr)
        })
    }

    pub(crate) fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        let rec = get_inode(&v.inode, ino.0)?;
        if rec.kind != format::FileKind::Symlink {
            return vfs(VfsError::InvalidArgument);
        }
        match v.symlink.get(inode_key(ino.0).as_slice())? {
            Some(target) => Ok(target.value().to_vec()),
            None => Err(CoreError::Corrupt(format!(
                "symlink {} has no target",
                ino.0
            ))),
        }
    }
}
