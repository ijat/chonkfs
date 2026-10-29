//! Directory operations: `lookup`, `unlink`, `rmdir`, `rename`, `readdir`.

use std::sync::Arc;

use chonkfs_format::{DirentRecord, FileKind, ROOT_INO, dirent_key, inode_key};
use chonkfs_vfs::{Ctx, DirEntry, Entry, Fh, Ino, RenameFlags, VfsError};

use crate::error::{CoreError, Result, vfs};
use crate::handles::Snapshot;
use crate::inode::{MAX_LINKS, Working, dec, dec64, entry_of, kind_out};
use crate::name::Name;
use crate::schema::{Tables, View, find_dirent, get_inode, has_children, list_dir};
use crate::volume::{Outcome, Shared};

/// How far up the `parent` chain a rename looks for a loop before deciding the
/// tree is damaged.
const MAX_DEPTH: u32 = 1 << 20;

/// Directories listed as `.` and `..` before the real entries.
const DOT_ENTRIES: u64 = 2;

impl Shared {
    /// Reads and counts the reference in one `ref_section`, so a purge can't
    /// delete the inode between the read and the count (H1).
    pub(crate) fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Entry> {
        self.ref_section(|| self.lookup_counted(parent, name))
    }

    fn lookup_counted(&self, parent: Ino, name: &[u8]) -> Result<Entry> {
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        let dir = get_inode(&v.inode, parent.0)?;
        if dir.kind != FileKind::Dir {
            return vfs(VfsError::NotDir);
        }
        let (ino, rec) = match name {
            b"." => (parent.0, dir),
            b".." => (dir.parent, get_inode(&v.inode, dir.parent)?),
            _ => {
                let name = self.parse_name(name)?;
                if dir.nlink == 0 {
                    return vfs(VfsError::NotFound);
                }
                let Some(d) = find_dirent(&v.dirent, parent.0, &name.key)? else {
                    return vfs(VfsError::NotFound);
                };
                (d.ino, get_inode(&v.inode, d.ino)?)
            }
        };
        self.race_point("lookup");
        self.refs.add_lookup(ino);
        Ok(entry_of(ino, &rec))
    }

    /// Drops one hard link of `ino`; at zero it becomes an orphan.
    fn drop_link(
        &self,
        t: &mut Tables<'_>,
        w: &mut Working,
        ino: u64,
        now: chonkfs_format::Timestamp,
    ) -> Result<()> {
        let r = w.edit(&t.inode, ino)?;
        r.nlink = dec(r.nlink, "link count")?;
        r.ctime = now;
        if r.nlink == 0 {
            self.add_orphan(t, ino)?;
        }
        Ok(())
    }

    /// Lists `ino` in `fs.orphan` and asks the next commit to look at it.
    /// The hint may outlive an aborted transaction; a purge that finds
    /// nothing is harmless.
    fn add_orphan(&self, t: &mut Tables<'_>, ino: u64) -> Result<()> {
        t.orphan.insert(inode_key(ino).as_slice(), [].as_slice())?;
        self.hint_purge();
        Ok(())
    }

    pub(crate) fn unlink(&self, _ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        let name = self.parse_name(name)?;
        let now = self.now()?;
        self.mutate(|t| {
            let mut w = Working::default();
            w.live_dir(&t.inode, parent.0)?;
            let Some(d) = find_dirent(&t.dirent, parent.0, &name.key)? else {
                return vfs(VfsError::NotFound);
            };
            if d.kind == FileKind::Dir {
                return vfs(VfsError::IsDir);
            }
            t.dirent
                .remove(dirent_key(parent.0, &name.key).as_slice())?;
            self.drop_link(t, &mut w, d.ino, now)?;
            let p = w.edit(&t.inode, parent.0)?;
            p.size = dec64(p.size, "directory size")?;
            p.mtime = now;
            p.ctime = now;
            w.flush(&mut t.inode)
        })
    }

    pub(crate) fn rmdir(&self, _ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        let name = self.parse_name(name)?;
        let now = self.now()?;
        self.mutate(|t| {
            let mut w = Working::default();
            w.live_dir(&t.inode, parent.0)?;
            let Some(d) = find_dirent(&t.dirent, parent.0, &name.key)? else {
                return vfs(VfsError::NotFound);
            };
            if d.kind != FileKind::Dir {
                return vfs(VfsError::NotDir);
            }
            if has_children(&t.dirent, d.ino)? {
                return vfs(VfsError::NotEmpty);
            }
            t.dirent
                .remove(dirent_key(parent.0, &name.key).as_slice())?;
            let dir = w.edit(&t.inode, d.ino)?;
            dir.nlink = 0;
            dir.ctime = now;
            self.add_orphan(t, d.ino)?;
            let p = w.edit(&t.inode, parent.0)?;
            p.nlink = dec(p.nlink, "parent link count")?;
            p.size = dec64(p.size, "directory size")?;
            p.mtime = now;
            p.ctime = now;
            w.flush(&mut t.inode)
        })
    }

    /// Fails with `InvalidArgument` if `target_parent` is `moved` or lies
    /// below it: moving a directory into itself would cut it off from the root.
    fn ensure_not_inside(
        &self,
        t: &Tables<'_>,
        w: &mut Working,
        moved: u64,
        target_parent: u64,
    ) -> Result<()> {
        let mut cur = target_parent;
        for _ in 0..MAX_DEPTH {
            if cur == moved {
                return vfs(VfsError::InvalidArgument);
            }
            if cur == ROOT_INO {
                return Ok(());
            }
            cur = w.peek(&t.inode, cur)?.parent;
        }
        Err(CoreError::Corrupt("directory parent chain loops".into()))
    }

    pub(crate) fn rename(
        &self,
        _ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> Result<()> {
        let src_name = self.parse_name(name)?;
        let dst_name = self.parse_name(new_name)?;
        if flags.no_replace && flags.exchange {
            return vfs(VfsError::InvalidArgument);
        }
        let now = self.now()?;
        self.mutate_if(|t| {
            let mut w = Working::default();
            w.live_dir(&t.inode, parent.0)?;
            w.live_dir(&t.inode, new_parent.0)?;
            let Some(src) = find_dirent(&t.dirent, parent.0, &src_name.key)? else {
                return vfs(VfsError::NotFound);
            };
            let dst = find_dirent(&t.dirent, new_parent.0, &dst_name.key)?;
            if flags.no_replace && dst.is_some() {
                return vfs(VfsError::Exists);
            }
            if flags.exchange && dst.is_none() {
                return vfs(VfsError::NotFound);
            }
            let slots = Slots {
                parent: parent.0,
                new_parent: new_parent.0,
                src_name: &src_name,
                dst_name: &dst_name,
                now,
            };
            if let Some(d) = &dst
                && d.ino == src.ino
            {
                return self.rename_same_inode(t, &mut w, &slots, &src);
            }
            match (flags.exchange, dst) {
                (true, Some(dst)) => self.exchange(t, &mut w, &slots, &src, &dst)?,
                (_, dst) => self.rename_replacing(t, &mut w, &slots, &src, dst.as_ref())?,
            }
            w.flush(&mut t.inode)?;
            Ok(Outcome::Changed(()))
        })
    }

    /// The source and destination name are one inode: a no-op, unless it is
    /// the same entry under a different spelling (case or normalization only),
    /// which updates the stored name.
    fn rename_same_inode(
        &self,
        t: &mut Tables<'_>,
        w: &mut Working,
        s: &Slots<'_>,
        src: &DirentRecord,
    ) -> Result<Outcome<()>> {
        let same_entry = s.parent == s.new_parent && s.src_name.key == s.dst_name.key;
        if !same_entry || src.name == s.dst_name.text {
            return Ok(Outcome::Unchanged(()));
        }
        let renamed = DirentRecord {
            name: s.dst_name.text.clone(),
            ..src.clone()
        };
        t.dirent.insert(
            dirent_key(s.parent, &s.src_name.key).as_slice(),
            renamed.encode().as_slice(),
        )?;
        w.edit(&t.inode, src.ino)?.ctime = s.now;
        self.touch_dirs(t, w, s)?;
        w.flush(&mut t.inode)?;
        Ok(Outcome::Changed(()))
    }

    fn touch_dirs(&self, t: &Tables<'_>, w: &mut Working, s: &Slots<'_>) -> Result<()> {
        for dir in [s.parent, s.new_parent] {
            let p = w.edit(&t.inode, dir)?;
            p.mtime = s.now;
            p.ctime = s.now;
        }
        Ok(())
    }

    fn rename_replacing(
        &self,
        t: &mut Tables<'_>,
        w: &mut Working,
        s: &Slots<'_>,
        src: &DirentRecord,
        dst: Option<&DirentRecord>,
    ) -> Result<()> {
        let src_is_dir = src.kind == FileKind::Dir;
        if let Some(d) = dst {
            match (src_is_dir, d.kind == FileKind::Dir) {
                (true, false) => return vfs(VfsError::NotDir),
                (false, true) => return vfs(VfsError::IsDir),
                (true, true) if has_children(&t.dirent, d.ino)? => {
                    return vfs(VfsError::NotEmpty);
                }
                _ => {}
            }
        }
        if src_is_dir {
            self.ensure_not_inside(t, w, src.ino, s.new_parent)?;
        }
        if let Some(d) = dst {
            if d.kind == FileKind::Dir {
                // The replaced directory is empty; it and its ".." link go.
                let gone = w.edit(&t.inode, d.ino)?;
                gone.nlink = 0;
                gone.ctime = s.now;
                self.add_orphan(t, d.ino)?;
                let p = w.edit(&t.inode, s.new_parent)?;
                p.nlink = dec(p.nlink, "parent link count")?;
            } else {
                self.drop_link(t, w, d.ino, s.now)?;
            }
            let p = w.edit(&t.inode, s.new_parent)?;
            p.size = dec64(p.size, "directory size")?;
        }
        t.dirent
            .remove(dirent_key(s.parent, &s.src_name.key).as_slice())?;
        let p = w.edit(&t.inode, s.parent)?;
        p.size = dec64(p.size, "directory size")?;
        let moved = DirentRecord {
            ino: src.ino,
            kind: src.kind,
            name: s.dst_name.text.clone(),
        };
        t.dirent.insert(
            dirent_key(s.new_parent, &s.dst_name.key).as_slice(),
            moved.encode().as_slice(),
        )?;
        w.edit(&t.inode, s.new_parent)?.size += 1;
        if src_is_dir && s.parent != s.new_parent {
            let p = w.edit(&t.inode, s.parent)?;
            p.nlink = dec(p.nlink, "parent link count")?;
            w.edit(&t.inode, s.new_parent)?.nlink += 1;
            w.edit(&t.inode, src.ino)?.parent = s.new_parent;
        }
        w.edit(&t.inode, src.ino)?.ctime = s.now;
        self.touch_dirs(t, w, s)?;
        check_links(w, &t.inode, &[s.parent, s.new_parent])
    }

    /// Swaps what the two names refer to (`RENAME_EXCHANGE`); the slots keep
    /// their own stored spellings.
    fn exchange(
        &self,
        t: &mut Tables<'_>,
        w: &mut Working,
        s: &Slots<'_>,
        src: &DirentRecord,
        dst: &DirentRecord,
    ) -> Result<()> {
        if src.kind == FileKind::Dir {
            self.ensure_not_inside(t, w, src.ino, s.new_parent)?;
        }
        if dst.kind == FileKind::Dir {
            self.ensure_not_inside(t, w, dst.ino, s.parent)?;
        }
        let into_src_slot = DirentRecord {
            name: src.name.clone(),
            ..dst.clone()
        };
        let into_dst_slot = DirentRecord {
            name: dst.name.clone(),
            ..src.clone()
        };
        t.dirent.insert(
            dirent_key(s.parent, &s.src_name.key).as_slice(),
            into_src_slot.encode().as_slice(),
        )?;
        t.dirent.insert(
            dirent_key(s.new_parent, &s.dst_name.key).as_slice(),
            into_dst_slot.encode().as_slice(),
        )?;
        if s.parent != s.new_parent {
            if src.kind == FileKind::Dir {
                let p = w.edit(&t.inode, s.parent)?;
                p.nlink = dec(p.nlink, "parent link count")?;
                w.edit(&t.inode, s.new_parent)?.nlink += 1;
                w.edit(&t.inode, src.ino)?.parent = s.new_parent;
            }
            if dst.kind == FileKind::Dir {
                let p = w.edit(&t.inode, s.new_parent)?;
                p.nlink = dec(p.nlink, "parent link count")?;
                w.edit(&t.inode, s.parent)?.nlink += 1;
                w.edit(&t.inode, dst.ino)?.parent = s.parent;
            }
        }
        w.edit(&t.inode, src.ino)?.ctime = s.now;
        w.edit(&t.inode, dst.ino)?.ctime = s.now;
        self.touch_dirs(t, w, s)?;
        check_links(w, &t.inode, &[s.parent, s.new_parent])
    }

    /// Lists a directory, handing entries from `offset` to `sink`.
    pub(crate) fn readdir(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        offset: u64,
        sink: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<()> {
        if let Some(fh) = fh
            && !self.handles.is_dir_handle(fh, ino.0)
        {
            return vfs(VfsError::BadHandle);
        }
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        let dir = get_inode(&v.inode, ino.0)?;
        if dir.kind != FileKind::Dir {
            return vfs(VfsError::NotDir);
        }
        let continuing = fh
            .filter(|_| offset != 0)
            .and_then(|fh| self.handles.snapshot(fh));
        let snapshot = match continuing {
            Some(s) => s,
            None => {
                // A directory has size + 2 listed entries, so a resume point
                // past that is the "end of listing" call: nothing to scan for.
                if offset != 0 && offset >= dir.size.saturating_add(DOT_ENTRIES) {
                    return Ok(());
                }
                let s: Snapshot = Arc::new(snapshot_dir(&v, ino.0, &dir)?);
                if let Some(fh) = fh {
                    self.handles.set_snapshot(fh, Some(s.clone()));
                }
                s
            }
        };
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(snapshot.len());
        for entry in &snapshot[start..] {
            if !sink(entry) {
                return Ok(());
            }
        }
        // Handing every remaining entry to the sink doesn't end the
        // enumeration: FSKit takes fewer entries than it is offered and asks
        // again from the last one it took, and the program may have deleted
        // entries meanwhile (a fresh snapshot would then be shorter and the
        // resume offset would skip or miss entries). Only the call that
        // resumes at the end of the snapshot, which delivers nothing, ends it.
        if let Some(fh) = fh
            && start >= snapshot.len()
        {
            self.handles.set_snapshot(fh, None);
        }
        Ok(())
    }
}

/// The two names of a rename and the directories they live in.
struct Slots<'a> {
    parent: u64,
    new_parent: u64,
    src_name: &'a Name,
    dst_name: &'a Name,
    now: chonkfs_format::Timestamp,
}

/// Rejects a result that pushed a directory past the link limit.
fn check_links<T: crate::schema::Rows>(w: &mut Working, inode: &T, dirs: &[u64]) -> Result<()> {
    for dir in dirs {
        if w.peek(inode, *dir)?.nlink > MAX_LINKS {
            return vfs(VfsError::TooManyLinks);
        }
    }
    Ok(())
}

/// `.`, `..`, then the entries in name-key order; each `next` is its index + 1.
fn snapshot_dir(v: &View, ino: u64, dir: &chonkfs_format::InodeRecord) -> Result<Vec<DirEntry>> {
    let children = list_dir(&v.dirent, ino, dir.size)?;
    let mut out = Vec::with_capacity(children.len() + 2);
    out.push(DirEntry {
        ino: Ino(ino),
        kind: chonkfs_vfs::FileKind::Dir,
        name: b".".to_vec(),
        next: 1,
    });
    out.push(DirEntry {
        ino: Ino(dir.parent),
        kind: chonkfs_vfs::FileKind::Dir,
        name: b"..".to_vec(),
        next: 2,
    });
    for (i, d) in children.into_iter().enumerate() {
        out.push(DirEntry {
            ino: Ino(d.ino),
            kind: kind_out(d.kind),
            name: d.name.into_bytes(),
            next: i as u64 + DOT_ENTRIES + 1,
        });
    }
    Ok(out)
}
