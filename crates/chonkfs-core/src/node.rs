//! Creating inodes: `create`, `mknod`, `mkdir`, `symlink` and `link`.

use chonkfs_format::{DirentRecord, FileKind, InodeRecord, Timestamp, dirent_key, inode_key};
use chonkfs_vfs::{Ctx, Entry, Fh, Ino, OpenFlags, VfsError};

use crate::error::{Result, vfs};
use crate::inode::{MAX_LINKS, Working, alloc_ino, entry_of, kind_in};
use crate::name::Name;
use crate::schema::{Tables, find_dirent};
use crate::volume::{Outcome, Shared};

/// Longest symlink target, in bytes.
const MAX_SYMLINK_TARGET: usize = 1023;

/// What `insert_node` creates.
struct NodeSpec<'a> {
    kind: FileKind,
    perm: u16,
    rdev: u64,
    target: Option<&'a [u8]>,
}

impl Shared {
    /// Adds the new inode and its directory entry, and updates the parent.
    /// Fails with `Exists` if the name is taken.
    #[allow(clippy::too_many_arguments)]
    fn insert_node(
        &self,
        t: &mut Tables<'_>,
        w: &mut Working,
        ctx: &Ctx,
        parent: u64,
        name: &Name,
        spec: &NodeSpec<'_>,
        now: Timestamp,
    ) -> Result<(u64, InodeRecord)> {
        let parent_rec = w.live_dir(&t.inode, parent)?;
        let (parent_gid, parent_nlink) = (parent_rec.gid, parent_rec.nlink);
        if find_dirent(&t.dirent, parent, &name.key)?.is_some() {
            return vfs(VfsError::Exists);
        }
        let is_dir = spec.kind == FileKind::Dir;
        if is_dir && parent_nlink >= MAX_LINKS {
            return vfs(VfsError::TooManyLinks);
        }
        let ino = alloc_ino(&mut t.sup)?;
        let rec = InodeRecord {
            kind: spec.kind,
            perm: spec.perm & 0o7777,
            uid: ctx.uid,
            gid: parent_gid,
            nlink: if is_dir { 2 } else { 1 },
            flags: 0,
            size: spec.target.map_or(0, |s| s.len() as u64),
            rdev: spec.rdev,
            parent: if is_dir { parent } else { 0 },
            atime: now,
            mtime: now,
            ctime: now,
            btime: now,
        };
        let dirent = DirentRecord {
            ino,
            kind: spec.kind,
            name: name.text.clone(),
        };
        t.dirent.insert(
            dirent_key(parent, &name.key).as_slice(),
            dirent.encode().as_slice(),
        )?;
        if let Some(target) = spec.target {
            t.symlink.insert(inode_key(ino).as_slice(), target)?;
        }
        let p = w.edit(&t.inode, parent)?;
        p.size += 1;
        p.mtime = now;
        p.ctime = now;
        if is_dir {
            p.nlink += 1;
        }
        w.add(ino, rec.clone());
        Ok((ino, rec))
    }

    fn make_node(&self, ctx: &Ctx, parent: Ino, name: &[u8], spec: NodeSpec<'_>) -> Result<Entry> {
        let name = self.parse_name(name)?;
        let now = self.now()?;
        self.mutate(|t| {
            let mut w = Working::default();
            let (ino, rec) = self.insert_node(t, &mut w, ctx, parent.0, &name, &spec, now)?;
            w.flush(&mut t.inode)?;
            self.refs.add_lookup(ino);
            Ok(entry_of(ino, &rec))
        })
    }

    pub(crate) fn mknod(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        kind: chonkfs_vfs::FileKind,
        perm: u16,
        rdev: u64,
    ) -> Result<Entry> {
        let kind = kind_in(kind);
        if matches!(kind, FileKind::Dir | FileKind::Symlink) {
            return vfs(VfsError::InvalidArgument);
        }
        let is_device = matches!(kind, FileKind::CharDevice | FileKind::BlockDevice);
        self.make_node(
            ctx,
            parent,
            name,
            NodeSpec {
                kind,
                perm,
                rdev: if is_device { rdev } else { 0 },
                target: None,
            },
        )
    }

    pub(crate) fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry> {
        self.make_node(
            ctx,
            parent,
            name,
            NodeSpec {
                kind: FileKind::Dir,
                perm,
                rdev: 0,
                target: None,
            },
        )
    }

    pub(crate) fn symlink(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        target: &[u8],
    ) -> Result<Entry> {
        if target.is_empty() {
            return vfs(VfsError::InvalidArgument);
        }
        if target.len() > MAX_SYMLINK_TARGET {
            return vfs(VfsError::NameTooLong);
        }
        self.make_node(
            ctx,
            parent,
            name,
            NodeSpec {
                kind: FileKind::Symlink,
                // Symlink permissions are not enforced anywhere; 0o755 is what
                // other file systems show.
                perm: 0o755,
                rdev: 0,
                target: Some(target),
            },
        )
    }

    /// Creates a regular file, or (when not `exclusive`) opens the existing one.
    pub(crate) fn create(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        perm: u16,
        flags: OpenFlags,
        exclusive: bool,
    ) -> Result<(Entry, Fh)> {
        let name = self.parse_name(name)?;
        let now = self.now()?;
        let (mut entry, existing_file) = self.mutate_if(|t| {
            let mut w = Working::default();
            w.live_dir(&t.inode, parent.0)?;
            if let Some(existing) = find_dirent(&t.dirent, parent.0, &name.key)? {
                if exclusive {
                    return vfs(VfsError::Exists);
                }
                let rec = w.peek(&t.inode, existing.ino)?;
                self.check_openable(rec.kind)?;
                self.refs.add_lookup(existing.ino);
                // An existing symlink is opened itself and never truncated.
                return Ok(Outcome::Unchanged((
                    entry_of(existing.ino, rec),
                    rec.kind == FileKind::File,
                )));
            }
            let spec = NodeSpec {
                kind: FileKind::File,
                perm,
                rdev: 0,
                target: None,
            };
            let (ino, rec) = self.insert_node(t, &mut w, ctx, parent.0, &name, &spec, now)?;
            w.flush(&mut t.inode)?;
            self.refs.add_lookup(ino);
            Ok(Outcome::Changed((entry_of(ino, &rec), false)))
        })?;
        if existing_file && flags.truncate {
            // A separate section: truncating takes the inode lock, which must
            // come before the transaction. The lookup reference is already
            // counted, so give it back if the truncate fails.
            match self.truncate_to_zero(entry.attr.ino.0) {
                Ok(attr) => entry.attr = attr,
                Err(e) => {
                    self.forget(entry.attr.ino, 1);
                    return Err(e);
                }
            }
        }
        let fh = self.open_file_handle(entry.attr.ino.0, flags);
        Ok((entry, fh))
    }

    pub(crate) fn link(
        &self,
        _ctx: &Ctx,
        ino: Ino,
        new_parent: Ino,
        new_name: &[u8],
    ) -> Result<Entry> {
        let name = self.parse_name(new_name)?;
        let now = self.now()?;
        self.mutate(|t| {
            let mut w = Working::default();
            let src = w.peek(&t.inode, ino.0)?;
            if src.kind == FileKind::Dir {
                return vfs(VfsError::NotPermitted);
            }
            // An unlinked file can't be given a name again.
            if src.nlink == 0 {
                return vfs(VfsError::NotFound);
            }
            let kind = src.kind;
            w.live_dir(&t.inode, new_parent.0)?;
            if find_dirent(&t.dirent, new_parent.0, &name.key)?.is_some() {
                return vfs(VfsError::Exists);
            }
            let src = w.edit(&t.inode, ino.0)?;
            if src.nlink >= MAX_LINKS {
                return vfs(VfsError::TooManyLinks);
            }
            src.nlink += 1;
            src.ctime = now;
            let entry = entry_of(ino.0, src);
            let dirent = DirentRecord {
                ino: ino.0,
                kind,
                name: name.text.clone(),
            };
            t.dirent.insert(
                dirent_key(new_parent.0, &name.key).as_slice(),
                dirent.encode().as_slice(),
            )?;
            let p = w.edit(&t.inode, new_parent.0)?;
            p.size += 1;
            p.mtime = now;
            p.ctime = now;
            w.flush(&mut t.inode)?;
            self.refs.add_lookup(ino.0);
            Ok(entry)
        })
    }
}
