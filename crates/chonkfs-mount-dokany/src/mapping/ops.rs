//! The operations: one function per callback body, over [`Filesystem`].
//!
//! A path is walked with `lookup` from the root; every intermediate reference is given back at
//! once, and the one on the final inode lives in the open file until it is closed (one `forget`
//! per `lookup`, one `release` per open). An open file's `Drop` does that giving back, so the
//! accounting cannot be skipped by an early return.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

use chonkfs_vfs::{
    Attr, Ctx, Fh, FileKind, Filesystem, Ino, OpenFlags, RenameFlags, SetAttr, TimeSet, VfsError,
};

use crate::mapping::attrs::{
    DOS_FLAGS, FILE_APPEND_DATA, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_WRITE_DATA,
    FileInfo, INVALID_FILE_ATTRIBUTES, UF_HIDDEN, UF_READONLY, UF_SYSTEM, attr_bits, file_info,
    flags_of, time_arg,
};
use crate::mapping::handles::{HandleId, HandleTable};
use crate::mapping::names::{check_new_name, listable, split_path, to_wide};
use crate::mapping::status::{
    STATUS_ACCESS_DENIED, STATUS_CANNOT_DELETE, STATUS_DIRECTORY_NOT_EMPTY, STATUS_END_OF_FILE,
    STATUS_FILE_IS_A_DIRECTORY, STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER,
    STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_PATH_NOT_FOUND, STATUS_SUCCESS,
    STATUS_UNEXPECTED_IO_ERROR, St, status_of, vfs,
};

/// The most bytes one core `read` or `write` is given. Mirrors the core's own limit
/// (`chonkfs_core::MAX_IO`; a test pins the two together) so a large request is split here.
pub const MAX_IO: usize = 1 << 20;

/// The context every call carries: the volume has no per-user ownership on Windows (D89), so the
/// owner is always uid 0 and gid 0; only the process id is the caller's.
fn caller(pid: u32) -> Ctx {
    Ctx {
        uid: 0,
        gid: 0,
        pid,
    }
}

/// The volume and the books on what the mapping holds of it.
struct Core {
    fs: Arc<dyn Filesystem>,
    /// Lookup references handed out minus given back.
    refs: AtomicI64,
    /// Open files and directories not yet closed.
    open: AtomicI64,
}

impl Core {
    fn lookup(&self, parent: Ino, name: &[u8]) -> chonkfs_vfs::Result<chonkfs_vfs::Entry> {
        let e = self.fs.lookup(parent, name)?;
        self.refs.fetch_add(1, Relaxed);
        Ok(e)
    }

    /// Counts a reference the core just handed out (`create`, `mkdir`).
    fn counted(&self) {
        self.refs.fetch_add(1, Relaxed);
    }

    fn forget(&self, ino: Ino) {
        self.fs.forget(ino, 1);
        self.refs.fetch_sub(1, Relaxed);
    }
}

/// One open file or directory: what a layer's per-open context stands for.
///
/// Dropping it is the close: the core's `release`, then the lookup reference it held.
struct OpenFile {
    core: Arc<Core>,
    ino: Ino,
    fh: Fh,
    dir: bool,
    /// Whether this handle holds a lookup reference on `ino` (the root has none).
    owned: bool,
    /// The path it was opened by, for the log line of a handle left open at a stop.
    path: String,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        if self.dir {
            self.core.fs.releasedir(self.ino, self.fh);
        } else {
            self.core.fs.release(self.ino, self.fh);
        }
        if self.owned {
            self.core.forget(self.ino);
        }
        self.core.open.fetch_sub(1, Relaxed);
    }
}

/// An inode with one lookup reference taken (unless it is the root), given back on drop.
struct Node<'a> {
    core: &'a Core,
    ino: Ino,
    attr: Attr,
    owned: bool,
}

impl Drop for Node<'_> {
    fn drop(&mut self) {
        if self.owned {
            self.core.forget(self.ino);
        }
    }
}

impl Node<'_> {
    /// Hands the reference over (to an open file); says whether there was one.
    fn keep(mut self) -> (Ino, Attr, bool) {
        let owned = self.owned;
        self.owned = false;
        (self.ino, self.attr, owned)
    }
}

/// One listed name with its metadata, ready for a layer's directory buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedEntry {
    /// The name as UTF-16.
    pub name: Vec<u16>,
    /// Its metadata.
    pub info: FileInfo,
}

/// What a set-basic-information call carries (NT's `FILE_BASIC_INFORMATION`): attributes and
/// four FILETIMEs. For every field, 0 means "leave it"; so do all ones for a time, and
/// `INVALID_FILE_ATTRIBUTES` for the attributes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BasicInfo {
    /// DOS attributes; `FILE_ATTRIBUTE_NORMAL` clears every settable bit.
    pub attrs: u32,
    /// Creation time.
    pub btime: u64,
    /// Access time.
    pub atime: u64,
    /// Write time.
    pub mtime: u64,
    /// Change time.
    pub ctime: u64,
}

/// A Windows layer's calls, mapped onto one volume.
pub struct Mapper {
    core: Arc<Core>,
    handles: HandleTable<OpenFile>,
}

impl Mapper {
    /// Maps calls onto `fs`.
    #[must_use]
    pub fn new(fs: Arc<dyn Filesystem>) -> Self {
        Self {
            core: Arc::new(Core {
                fs,
                refs: AtomicI64::new(0),
                open: AtomicI64::new(0),
            }),
            handles: HandleTable::new(),
        }
    }

    /// Lookup references currently held; 0 once every handle is closed.
    #[must_use]
    pub fn held_references(&self) -> i64 {
        self.core.refs.load(Relaxed)
    }

    /// Open files and directories not yet closed.
    #[must_use]
    pub fn open_handles(&self) -> i64 {
        self.core.open.load(Relaxed)
    }

    fn fs(&self) -> &dyn Filesystem {
        self.core.fs.as_ref()
    }

    /// Logs a finished operation (a failure at `debug`, a success at `trace`) and passes it on.
    fn logged<T>(op: &str, path: Option<&[u16]>, r: St<T>) -> St<T> {
        match &r {
            Ok(_) => tracing::trace!(op, path = ?path.map(String::from_utf16_lossy), "ok"),
            Err(st) => {
                tracing::debug!(op, path = ?path.map(String::from_utf16_lossy), status = format_args!("{:#010X}", st.cast_unsigned()), "failed")
            }
        }
        r
    }

    fn root(&self) -> St<Node<'_>> {
        let attr = vfs(self.fs().getattr(Ino::ROOT, None))?;
        Ok(Node {
            core: &self.core,
            ino: Ino::ROOT,
            attr,
            owned: false,
        })
    }

    /// Walks `comps` from the root. `last_is_target`: whether a missing final component is
    /// "name not found" (the target itself) or "path not found" (a parent being walked).
    fn walk(&self, comps: &[Vec<u8>], last_is_target: bool) -> St<Node<'_>> {
        let mut cur = self.root()?;
        for (i, c) in comps.iter().enumerate() {
            if cur.attr.kind != FileKind::Dir {
                return Err(STATUS_NOT_A_DIRECTORY);
            }
            let is_last = i + 1 == comps.len();
            let e = self.core.lookup(cur.ino, c).map_err(|e| {
                if matches!(e, VfsError::NotFound) && !(is_last && last_is_target) {
                    STATUS_OBJECT_PATH_NOT_FOUND
                } else {
                    status_of(&e)
                }
            })?;
            // The old node is dropped (its reference forgotten) after the next lookup.
            cur = Node {
                core: &self.core,
                ino: e.attr.ino,
                attr: e.attr,
                owned: true,
            };
        }
        Ok(cur)
    }

    fn resolve(&self, path: &[u16]) -> St<Node<'_>> {
        self.walk(&split_path(path)?, true)
    }

    /// The directory holding `path`'s last component, and that component's name.
    fn resolve_parent(&self, path: &[u16]) -> St<(Node<'_>, Vec<u8>)> {
        let mut comps = split_path(path)?;
        let name = comps.pop().ok_or(STATUS_ACCESS_DENIED)?; // the root has no parent
        let parent = self.walk(&comps, false)?;
        if parent.attr.kind != FileKind::Dir {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        Ok((parent, name))
    }

    /// Whether two (parent, name) pairs resolve to the same inode right now.
    fn same_inode(&self, a: (Ino, &[u8]), b: (Ino, &[u8])) -> bool {
        let Ok(x) = self.core.lookup(a.0, a.1) else {
            return false;
        };
        let y = self.core.lookup(b.0, b.1);
        let same = y.as_ref().is_ok_and(|y| y.attr.ino == x.attr.ino);
        if let Ok(y) = &y {
            self.core.forget(y.attr.ino);
        }
        self.core.forget(x.attr.ino);
        same
    }

    /// Whether `name` under `parent` exists and is a directory.
    fn is_dir_at(&self, parent: Ino, name: &[u8]) -> bool {
        let Ok(e) = self.core.lookup(parent, name) else {
            return false;
        };
        self.core.forget(e.attr.ino);
        e.attr.kind == FileKind::Dir
    }

    // ---------------------------------------------------------------- handles

    /// The open file behind `id`; a closed or never-issued id is `STATUS_INVALID_HANDLE`.
    fn file(&self, id: HandleId) -> St<Arc<OpenFile>> {
        self.handles.get(id).ok_or(STATUS_INVALID_HANDLE)
    }

    fn publish(&self, f: OpenFile) -> HandleId {
        self.core.open.fetch_add(1, Relaxed);
        self.handles.insert(f)
    }

    /// What `Close` does: gives the handle back to the core. `false` when `id` was not open (a
    /// double close), in which case the core hears nothing.
    pub fn close(&self, id: HandleId) -> bool {
        // The entry is dropped here, outside the table's lock; its `Drop` is the core's release.
        self.handles.remove(id).is_some()
    }

    /// Every file still open with the path it was opened by: what a stop closes with
    /// [`close`](Self::close) because the layer never delivered their `Close`.
    #[must_use]
    pub fn leftovers(&self) -> Vec<(HandleId, String)> {
        self.handles
            .entries()
            .into_iter()
            .map(|(id, f)| (id, f.path.clone()))
            .collect()
    }

    // ---------------------------------------------------------------- operations

    fn open_node(
        &self,
        node: Node<'_>,
        path: &[u16],
        options: u32,
        granted: u32,
        pid: u32,
    ) -> St<(HandleId, Attr)> {
        let is_dir = node.attr.kind == FileKind::Dir;
        if is_dir && options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        if !is_dir && options & FILE_DIRECTORY_FILE != 0 {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        let writes = granted & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0;
        if !is_dir && writes && node.attr.flags & UF_READONLY != 0 {
            return Err(STATUS_ACCESS_DENIED);
        }
        let ctx = caller(pid);
        let fh = if is_dir {
            vfs(self.fs().opendir(&ctx, node.ino))?
        } else {
            let flags = OpenFlags {
                read: true,
                write: writes,
                ..OpenFlags::default()
            };
            vfs(self.fs().open(&ctx, node.ino, flags))?
        };
        let (ino, attr, owned) = node.keep();
        let path = String::from_utf16_lossy(path);
        let id = self.publish(OpenFile {
            core: self.core.clone(),
            ino,
            fh,
            dir: is_dir,
            owned,
            path,
        });
        Ok((id, attr))
    }

    fn create_node(&self, path: &[u16], options: u32, pid: u32) -> St<(HandleId, Attr)> {
        let (parent, name) = self.resolve_parent(path)?;
        check_new_name(&name)?;
        let ctx = caller(pid);
        let (entry, fh, dir) = if options & FILE_DIRECTORY_FILE != 0 {
            let e = vfs(self.fs().mkdir(&ctx, parent.ino, &name, 0o755))?;
            self.core.counted();
            match self.fs().opendir(&ctx, e.attr.ino) {
                Ok(fh) => (e, fh, true),
                Err(err) => {
                    self.core.forget(e.attr.ino);
                    return Err(status_of(&err));
                }
            }
        } else {
            let flags = OpenFlags {
                read: true,
                write: true,
                ..OpenFlags::default()
            };
            let (e, fh) = vfs(self
                .fs()
                .create(&ctx, parent.ino, &name, 0o644, flags, true))?;
            self.core.counted();
            (e, fh, false)
        };
        let path = String::from_utf16_lossy(path);
        let id = self.publish(OpenFile {
            core: self.core.clone(),
            ino: entry.attr.ino,
            fh,
            dir,
            owned: true,
            path,
        });
        Ok((id, entry.attr))
    }

    /// Total and free bytes of the volume.
    ///
    /// # Errors
    /// The core's status for a failed `statfs`.
    pub fn volume_info(&self) -> St<(u64, u64)> {
        let r = vfs(self.fs().statfs()).map(|s| {
            let unit = u64::from(s.block_size);
            (
                s.blocks.saturating_mul(unit),
                s.blocks_avail.saturating_mul(unit),
            )
        });
        Self::logged("volume_info", None, r)
    }

    /// Attributes of `path` without opening it.
    ///
    /// # Errors
    /// `STATUS_OBJECT_NAME_INVALID` for a refused path, `STATUS_OBJECT_PATH_NOT_FOUND` when a
    /// parent is missing, `STATUS_OBJECT_NAME_NOT_FOUND` when only the last component is.
    pub fn stat(&self, path: &[u16]) -> St<u32> {
        let r = self.resolve(path).map(|n| attr_bits(&n.attr));
        Self::logged("stat", Some(path), r)
    }

    /// Opens an existing file or directory. `granted` is the access mask; a read-only file
    /// refuses write access.
    ///
    /// # Errors
    /// As [`stat`](Self::stat), plus `STATUS_ACCESS_DENIED` for write access to a read-only file
    /// and the directory/non-directory mismatches.
    pub fn open(
        &self,
        path: &[u16],
        options: u32,
        granted: u32,
        pid: u32,
    ) -> St<(HandleId, FileInfo)> {
        let r = self
            .resolve(path)
            .and_then(|n| self.open_node(n, path, options, granted, pid))
            .map(|(id, attr)| (id, file_info(&attr)));
        Self::logged("open", Some(path), r)
    }

    /// Creates a file or (with `FILE_DIRECTORY_FILE`) a directory and opens it; `attrs` are the
    /// DOS bits it starts with.
    ///
    /// # Errors
    /// As [`open`](Self::open), plus `STATUS_OBJECT_NAME_INVALID` for a name over the cap and
    /// the core's refusals (`STATUS_OBJECT_NAME_COLLISION`, `STATUS_DISK_FULL`, ...).
    pub fn create(
        &self,
        path: &[u16],
        options: u32,
        attrs: u32,
        pid: u32,
    ) -> St<(HandleId, FileInfo)> {
        let r = self.create_node(path, options, pid).and_then(|(id, attr)| {
            let attr = match flags_of(attrs, false) {
                0 => attr,
                flags => {
                    let set = SetAttr {
                        flags: Some(flags),
                        ..SetAttr::default()
                    };
                    let f = self.file(id)?;
                    match vfs(self.fs().setattr(&caller(pid), f.ino, Some(f.fh), &set)) {
                        Ok(a) => a,
                        Err(st) => {
                            // The file exists but the caller is told it could not be created.
                            drop(f);
                            self.close(id);
                            return Err(st);
                        }
                    }
                }
            };
            Ok((id, file_info(&attr)))
        });
        Self::logged("create", Some(path), r)
    }

    /// Truncates an open file (`replace`: a supersede, else an overwrite).
    ///
    /// # Errors
    /// `STATUS_INVALID_HANDLE` for a closed handle, else the core's status.
    pub fn overwrite(&self, id: HandleId, attrs: u32, replace: bool, pid: u32) -> St<FileInfo> {
        let r = self.file(id).and_then(|f| {
            // NTFS: a supersede (replace) drops the old DOS bits, an overwrite keeps them; the given
            // bits are added either way, and ARCHIVE is set again by the write.
            let cur = vfs(self.fs().getattr(f.ino, Some(f.fh)))
                .map(|a| a.flags)
                .unwrap_or(0);
            let kept = if replace {
                0
            } else {
                cur & (UF_READONLY | UF_HIDDEN | UF_SYSTEM)
            };
            let flags = (cur & !DOS_FLAGS) | kept | flags_of(attrs, false);
            let set = SetAttr {
                size: Some(0),
                flags: Some(flags),
                ..SetAttr::default()
            };
            vfs(self.fs().setattr(&caller(pid), f.ino, Some(f.fh), &set)).map(|a| file_info(&a))
        });
        Self::logged("overwrite", None, r)
    }

    /// Only called for a delete: removes the name the handle was opened by (`path` is where the
    /// file is now). The root has no name to remove and is refused.
    pub fn cleanup_delete(&self, id: HandleId, path: &[u16], pid: u32) {
        let r = self.file(id).and_then(|f| {
            let (parent, name) = self.resolve_parent(path)?;
            let ctx = caller(pid);
            if f.dir {
                vfs(self.fs().rmdir(&ctx, parent.ino, &name))
            } else {
                vfs(self.fs().unlink(&ctx, parent.ino, &name))
            }
        });
        let _ = Self::logged("cleanup_delete", Some(path), r);
    }

    /// Reads into `dst`; returns the bytes read and the status (`STATUS_END_OF_FILE` when
    /// nothing was left, `STATUS_SUCCESS` for a short read at the end).
    pub fn read(&self, id: HandleId, offset: u64, dst: &mut [u8]) -> (usize, i32) {
        let f = match self.file(id) {
            Ok(f) => f,
            Err(st) => return (0, st),
        };
        let mut total = 0usize;
        let mut st = STATUS_SUCCESS;
        while total < dst.len() {
            let want = (dst.len() - total).min(MAX_IO);
            let Some(at) = offset.checked_add(total as u64) else {
                break;
            };
            // `want` is at most MAX_IO (2^20), so it fits `u32`.
            match self.fs().read(
                f.ino,
                Some(f.fh),
                at,
                u32::try_from(want).unwrap_or(u32::MAX),
            ) {
                Ok(data) if data.is_empty() => break,
                Ok(data) => {
                    // A core that answers with more than asked would overrun `dst`: take what fits.
                    let n = data.len().min(dst.len() - total);
                    dst[total..total + n].copy_from_slice(&data[..n]);
                    total += n;
                    if data.len() < want {
                        break;
                    }
                }
                Err(e) => {
                    st = status_of(&e);
                    break;
                }
            }
        }
        if st == STATUS_SUCCESS && total == 0 && !dst.is_empty() {
            st = STATUS_END_OF_FILE;
        }
        if st != STATUS_END_OF_FILE && st != STATUS_SUCCESS {
            let _ = Self::logged::<()>("read", None, Err(st));
        }
        (total, st)
    }

    /// Writes `src`; returns the bytes written and the file's metadata afterwards. `to_end`
    /// appends; `constrained` (paging I/O) never extends the file.
    ///
    /// # Errors
    /// `STATUS_INVALID_HANDLE`, `STATUS_INVALID_PARAMETER` for an offset that overflows, else the
    /// core's status.
    pub fn write(
        &self,
        id: HandleId,
        src: &[u8],
        offset: u64,
        to_end: bool,
        constrained: bool,
    ) -> St<(u32, FileInfo)> {
        let r = self.file(id).and_then(|f| {
            let mut offset = offset;
            let mut src = src;
            if constrained {
                // Paging I/O never extends the file.
                let size = vfs(self.fs().getattr(f.ino, Some(f.fh)))?.size;
                if offset >= size {
                    return Ok((0, file_info(&vfs(self.fs().getattr(f.ino, Some(f.fh)))?)));
                }
                let room = usize::try_from(size - offset).unwrap_or(usize::MAX);
                src = &src[..src.len().min(room)];
            } else if to_end {
                offset = vfs(self.fs().getattr(f.ino, Some(f.fh)))?.size;
            }
            let mut written = 0usize;
            while written < src.len() {
                let chunk = &src[written..(written + MAX_IO).min(src.len())];
                let at = offset
                    .checked_add(written as u64)
                    .ok_or(STATUS_INVALID_PARAMETER)?;
                let n = vfs(self.fs().write(f.ino, Some(f.fh), at, chunk))? as usize;
                if n == 0 {
                    return Err(STATUS_UNEXPECTED_IO_ERROR);
                }
                written += n;
            }
            let info = file_info(&vfs(self.fs().getattr(f.ino, Some(f.fh)))?);
            Ok((u32::try_from(written).unwrap_or(u32::MAX), info))
        });
        Self::logged("write", None, r)
    }

    /// A flush: with a handle the core's `fsync`/`fsyncdir` on it, without one a volume flush
    /// (`fsync` on the root, which commits).
    ///
    /// # Errors
    /// `STATUS_INVALID_HANDLE`, else the core's status.
    pub fn flush(&self, id: Option<HandleId>) -> St<()> {
        let r = match id {
            None => vfs(self.fs().fsync(Ino::ROOT, None, false)),
            Some(id) => self.file(id).and_then(|f| {
                if f.dir {
                    vfs(self.fs().fsyncdir(f.ino, Some(f.fh), false))
                } else {
                    vfs(self.fs().fsync(f.ino, Some(f.fh), false))
                }
            }),
        };
        Self::logged("flush", None, r)
    }

    /// Metadata of an open file.
    ///
    /// # Errors
    /// `STATUS_INVALID_HANDLE`, else the core's status.
    pub fn getinfo(&self, id: HandleId) -> St<FileInfo> {
        let r = self
            .file(id)
            .and_then(|f| Ok(file_info(&vfs(self.fs().getattr(f.ino, Some(f.fh)))?)));
        Self::logged("getinfo", None, r)
    }

    /// Sets DOS attributes and times (see [`BasicInfo`] for what means "leave it").
    ///
    /// # Errors
    /// `STATUS_INVALID_HANDLE`, else the core's status.
    pub fn setbasic(&self, id: HandleId, basic: &BasicInfo, pid: u32) -> St<FileInfo> {
        let r = self.file(id).and_then(|f| {
            let flags = (basic.attrs != 0 && basic.attrs != INVALID_FILE_ATTRIBUTES).then(|| {
                // The three user flags (and ARCHIVE) are replaced, every other BSD flag stays.
                let cur = vfs(self.fs().getattr(f.ino, Some(f.fh)))
                    .map(|a| a.flags)
                    .unwrap_or(0);
                (cur & !DOS_FLAGS) | flags_of(basic.attrs, true)
            });
            let set = SetAttr {
                flags,
                atime: time_arg(basic.atime).map(TimeSet::At),
                mtime: time_arg(basic.mtime).map(TimeSet::At),
                btime: time_arg(basic.btime),
                ctime: time_arg(basic.ctime),
                ..SetAttr::default()
            };
            if set == SetAttr::default() {
                Ok(file_info(&vfs(self.fs().getattr(f.ino, Some(f.fh)))?))
            } else {
                vfs(self.fs().setattr(&caller(pid), f.ino, Some(f.fh), &set)).map(|a| file_info(&a))
            }
        });
        Self::logged("setbasic", None, r)
    }

    /// Sets the end of file, or (`set_alloc`) the allocation size.
    ///
    /// # Errors
    /// `STATUS_INVALID_HANDLE`, else the core's status.
    pub fn setsize(&self, id: HandleId, size: u64, set_alloc: bool, pid: u32) -> St<FileInfo> {
        let r = self.file(id).and_then(|f| {
            // An allocation size only matters when it cuts the file; the core allocates itself.
            if set_alloc && size >= vfs(self.fs().getattr(f.ino, Some(f.fh)))?.size {
                return Ok(file_info(&vfs(self.fs().getattr(f.ino, Some(f.fh)))?));
            }
            let set = SetAttr {
                size: Some(size),
                ..SetAttr::default()
            };
            Ok(file_info(&vfs(self.fs().setattr(
                &caller(pid),
                f.ino,
                Some(f.fh),
                &set,
            ))?))
        });
        Self::logged("setsize", None, r)
    }

    /// Whether the file or directory may be deleted: a read-only file never, a directory only
    /// when empty, the root never.
    ///
    /// # Errors
    /// `STATUS_CANNOT_DELETE`, `STATUS_DIRECTORY_NOT_EMPTY`, `STATUS_ACCESS_DENIED` (root),
    /// `STATUS_INVALID_HANDLE`, else the core's status.
    pub fn candelete(&self, id: HandleId) -> St<()> {
        let r = self.file(id).and_then(|f| {
            if f.ino == Ino::ROOT {
                return Err(STATUS_ACCESS_DENIED);
            }
            if !f.dir {
                let flags = vfs(self.fs().getattr(f.ino, Some(f.fh)))?.flags;
                return if flags & UF_READONLY != 0 {
                    Err(STATUS_CANNOT_DELETE)
                } else {
                    Ok(())
                };
            }
            let mut real = 0;
            vfs(self.fs().readdir(f.ino, Some(f.fh), 0, &mut |e| {
                if e.name != b"." && e.name != b".." {
                    real += 1;
                }
                real == 0 // stop at the first real entry
            }))?;
            if real > 0 {
                Err(STATUS_DIRECTORY_NOT_EMPTY)
            } else {
                Ok(())
            }
        });
        Self::logged("candelete", None, r)
    }

    /// Renames `from` to `to`; `replace` is `ReplaceIfExists`. A directory is never replaced
    /// (NTFS), and a name that only changes spelling on a case-insensitive volume succeeds and
    /// keeps the file.
    ///
    /// # Errors
    /// `STATUS_OBJECT_NAME_INVALID` for a refused path or a target over the cap,
    /// `STATUS_ACCESS_DENIED` for the root or a replace over a directory, else the core's status.
    pub fn rename(&self, from: &[u16], to: &[u16], replace: bool, pid: u32) -> St<()> {
        let r = (|| -> St<()> {
            let (op, oname) = self.resolve_parent(from)?;
            let (np, nname) = self.resolve_parent(to)?;
            check_new_name(&nname)?;
            // Windows asks for ReplaceIfExists = FALSE when a name only changes case or
            // normalization (`foo` -> `Foo`) and expects success: the destination is the source
            // itself, which the core's `no_replace` would call `Exists`.
            let same = self.same_inode((op.ino, &oname), (np.ino, &nname));
            // NTFS never replaces a directory, whatever ReplaceIfExists says; POSIX rename may
            // replace an empty one, so the core would say yes.
            if replace && !same && self.is_dir_at(np.ino, &nname) {
                return Err(STATUS_ACCESS_DENIED);
            }
            let flags = RenameFlags {
                no_replace: !replace && !same,
                exchange: false,
            };
            vfs(self
                .fs()
                .rename(&caller(pid), op.ino, &oname, np.ino, &nname, flags))
        })();
        Self::logged("rename", Some(from), r)
    }

    /// Lists a directory with every entry's metadata. Only a non-root directory lists `.` and
    /// `..`. An entry removed meanwhile is left out, and so is one whose stored name no path
    /// could name ([`listable`]: `\`, `:` and the rest; security review S2), so every listed
    /// name opens.
    ///
    /// # Errors
    /// `STATUS_INVALID_HANDLE`, else the core's status.
    pub fn readdir(&self, id: HandleId) -> St<Vec<ListedEntry>> {
        let r = self.file(id).and_then(|f| {
            // Collect first, then ask for attributes: no core call nests inside the sink.
            let mut entries = Vec::new();
            vfs(self.fs().readdir(f.ino, Some(f.fh), 0, &mut |e| {
                entries.push(e.clone());
                true
            }))?;
            let mut out = Vec::with_capacity(entries.len());
            for e in entries {
                if e.name == b"." || e.name == b".." {
                    if f.ino == Ino::ROOT {
                        continue;
                    }
                } else if !listable(&e.name) {
                    tracing::debug!(
                        name = %String::from_utf8_lossy(&e.name).escape_debug(),
                        "not listed: no Windows path can name it"
                    );
                    continue;
                }
                let Ok(attr) = self.fs().getattr(e.ino, None) else {
                    continue;
                }; // removed meanwhile
                out.push(ListedEntry {
                    name: to_wide(&e.name),
                    info: file_info(&attr),
                });
            }
            Ok(out)
        });
        Self::logged("readdir", None, r)
    }
}

/// A mapper over an in-memory volume, for the tests of this module and of `create`.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use chonkfs_core::testing::fixture;

    /// The UTF-16 of `s`.
    pub(crate) fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    /// A mapper over a fresh volume (the disk and clock live as long as the volume does).
    pub(crate) fn mapper(case_sensitive: bool) -> Mapper {
        Mapper::new(Arc::new(fixture(case_sensitive).vol))
    }

    /// Nothing is held: every reference given back, every handle closed.
    pub(crate) fn balanced(m: &Mapper) {
        assert_eq!(m.held_references(), 0, "lookup references still held");
        assert_eq!(m.open_handles(), 0, "handles still open");
        assert!(m.leftovers().is_empty(), "handles still in the table");
    }

    /// Creates `path` (a file, or a directory with `dir`) and closes it again.
    pub(crate) fn make(m: &Mapper, path: &str, dir: bool) {
        let options = if dir { FILE_DIRECTORY_FILE } else { 0 };
        let (id, _) = m.create(&w(path), options, 0, 1).unwrap();
        assert!(m.close(id));
    }

    /// The names a directory lists, in listing order.
    pub(crate) fn names(m: &Mapper, path: &str) -> Vec<String> {
        let (d, _) = m.open(&w(path), 0, 0, 1).unwrap();
        let listed = m
            .readdir(d)
            .unwrap()
            .iter()
            .map(|e| String::from_utf16_lossy(&e.name))
            .collect();
        assert!(m.close(d));
        listed
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{balanced, make, mapper, names, w};
    use super::*;
    use crate::mapping::attrs::{
        FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, to_filetime,
    };
    use crate::mapping::status::{
        STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_NAME_NOT_FOUND,
    };
    use chonkfs_vfs::Timestamp;
    use proptest::prelude::*;

    const PID: u32 = 4242;

    #[test]
    fn max_io_is_the_cores() {
        assert_eq!(MAX_IO, chonkfs_core::MAX_IO);
    }

    /// A walk of `\a\b\c` keeps one reference (the handle's) and gives every other one back at
    /// once; closing the handle gives that one back too.
    #[test]
    fn walk_of_a_three_component_path_balances_lookups_and_forgets() {
        let m = mapper(true);
        make(&m, "\\a", true);
        make(&m, "\\a\\b", true);
        let (id, info) = m.create(&w("\\a\\b\\c"), 0, 0, PID).unwrap();
        assert_eq!(info.size, 0);
        assert_eq!(
            m.held_references(),
            1,
            "only the handle's own reference is held"
        );
        assert_eq!(m.open_handles(), 1);
        assert!(m.close(id));
        balanced(&m);

        let (id, _) = m.open(&w("\\a\\b\\c"), 0, 0, PID).unwrap();
        assert_eq!(m.held_references(), 1);
        assert!(m.close(id));
        balanced(&m);

        // A missing parent is "path not found", a missing leaf "name not found"; neither leaks a reference.
        assert_eq!(
            m.open(&w("\\a\\x\\c"), 0, 0, PID).err(),
            Some(STATUS_OBJECT_PATH_NOT_FOUND)
        );
        assert_eq!(
            m.open(&w("\\a\\b\\x"), 0, 0, PID).err(),
            Some(STATUS_OBJECT_NAME_NOT_FOUND)
        );
        assert_eq!(m.stat(&w("\\x\\y\\z")), Err(STATUS_OBJECT_PATH_NOT_FOUND));
        // A file in the middle of a path is not a directory.
        assert_eq!(
            m.open(&w("\\a\\b\\c\\d"), 0, 0, PID).err(),
            Some(STATUS_NOT_A_DIRECTORY)
        );
        balanced(&m);
    }

    #[test]
    fn every_operation_refuses_a_forbidden_path_with_a_status() {
        let m = mapper(true);
        make(&m, "\\ok", false);
        for bad in [
            "",
            "ok",
            "\\\\",
            "\\ok\\",
            "\\.",
            "\\..",
            "\\a:b",
            "\\ok\\.\\x",
            "\\a/b",
        ] {
            let p = w(bad);
            assert_eq!(m.stat(&p), Err(STATUS_OBJECT_NAME_INVALID), "stat {bad:?}");
            assert_eq!(
                m.open(&p, 0, 0, PID).err(),
                Some(STATUS_OBJECT_NAME_INVALID),
                "open {bad:?}"
            );
            assert_eq!(
                m.create(&p, 0, 0, PID).err(),
                Some(STATUS_OBJECT_NAME_INVALID),
                "create {bad:?}"
            );
            assert_eq!(
                m.rename(&w("\\ok"), &p, false, PID),
                Err(STATUS_OBJECT_NAME_INVALID),
                "rename to {bad:?}"
            );
            assert_eq!(
                m.rename(&p, &w("\\new"), false, PID),
                Err(STATUS_OBJECT_NAME_INVALID),
                "rename from {bad:?}"
            );
        }
        let mut lone = w("\\x");
        lone.push(0xD800);
        assert_eq!(
            m.create(&lone, 0, 0, PID).err(),
            Some(STATUS_OBJECT_NAME_INVALID)
        );
        // The root has no parent: it can be neither created nor renamed.
        assert_eq!(
            m.create(&w("\\"), 0, 0, PID).err(),
            Some(STATUS_ACCESS_DENIED)
        );
        assert_eq!(
            m.rename(&w("\\"), &w("\\x"), false, PID),
            Err(STATUS_ACCESS_DENIED)
        );
        assert_eq!(names(&m, "\\"), ["ok"]);
        balanced(&m);
    }

    /// A rename that only changes case on a case-insensitive volume succeeds, changes the
    /// spelling, and never loses the file, whatever `ReplaceIfExists` says (P35).
    #[test]
    fn a_case_only_rename_changes_the_spelling_and_keeps_the_file() {
        for replace in [false, true] {
            let m = mapper(false);
            let (id, _) = m.create(&w("\\foo"), 0, 0, PID).unwrap();
            m.write(id, b"keep", 0, false, false).unwrap();
            assert!(m.close(id));
            assert!(m.same_inode((Ino::ROOT, b"foo"), (Ino::ROOT, b"FOO")));
            assert!(!m.same_inode((Ino::ROOT, b"foo"), (Ino::ROOT, b"bar")));
            m.rename(&w("\\foo"), &w("\\Foo"), replace, PID).unwrap();
            assert_eq!(names(&m, "\\"), ["Foo"], "replace={replace}");
            // Either spelling opens it, with its contents.
            let (id, info) = m.open(&w("\\FOO"), 0, 0, PID).unwrap();
            assert_eq!(info.size, 4);
            assert!(m.close(id));
            // The same name to itself is a success too.
            m.rename(&w("\\Foo"), &w("\\Foo"), replace, PID).unwrap();
            assert_eq!(names(&m, "\\"), ["Foo"]);
            balanced(&m);
        }
    }

    #[test]
    fn a_case_sensitive_volume_keeps_spellings_apart() {
        let m = mapper(true);
        make(&m, "\\foo", false);
        make(&m, "\\Foo", false);
        assert_eq!(m.stat(&w("\\FOO")), Err(STATUS_OBJECT_NAME_NOT_FOUND));
        // Not the same inode, so ReplaceIfExists = FALSE refuses, TRUE replaces.
        assert_eq!(
            m.rename(&w("\\foo"), &w("\\Foo"), false, PID),
            Err(STATUS_OBJECT_NAME_COLLISION)
        );
        m.rename(&w("\\foo"), &w("\\Foo"), true, PID).unwrap();
        assert_eq!(names(&m, "\\"), ["Foo"]);
        balanced(&m);
    }

    #[test]
    fn rename_never_replaces_a_directory_and_a_target_over_the_cap_is_refused() {
        let m = mapper(false);
        make(&m, "\\d", true);
        make(&m, "\\e", true);
        make(&m, "\\f", false);
        assert_eq!(
            m.rename(&w("\\f"), &w("\\d"), true, PID),
            Err(STATUS_ACCESS_DENIED)
        );
        assert_eq!(
            m.rename(&w("\\e"), &w("\\d"), true, PID),
            Err(STATUS_ACCESS_DENIED)
        );
        assert_eq!(
            m.rename(&w("\\f"), &w("\\d"), false, PID),
            Err(STATUS_OBJECT_NAME_COLLISION)
        );
        assert_eq!(names(&m, "\\"), ["d", "e", "f"]);
        // Over the cap: refused before the core is asked, and the source is untouched.
        assert_eq!(
            m.rename(&w("\\f"), &w(&format!("\\{}", "a".repeat(256))), false, PID),
            Err(STATUS_OBJECT_NAME_INVALID)
        );
        assert_eq!(
            m.rename(
                &w("\\f"),
                &w(&format!("\\{}", "\u{3041}".repeat(86))),
                false,
                PID
            ),
            Err(STATUS_OBJECT_NAME_INVALID)
        );
        // A file replaces a file with ReplaceIfExists, and a directory moves into a directory.
        make(&m, "\\g", false);
        m.rename(&w("\\f"), &w("\\g"), true, PID).unwrap();
        m.rename(&w("\\e"), &w("\\d\\e"), false, PID).unwrap();
        assert_eq!(names(&m, "\\"), ["d", "g"]);
        assert_eq!(
            m.rename(&w("\\nope"), &w("\\x"), false, PID),
            Err(STATUS_OBJECT_NAME_NOT_FOUND)
        );
        assert_eq!(
            m.rename(&w("\\g"), &w("\\nope\\x"), false, PID),
            Err(STATUS_OBJECT_PATH_NOT_FOUND)
        );
        balanced(&m);
    }

    /// 255 units create; one more is refused. An existing name of the longest size is found,
    /// renamed away and deleted: nothing but a *new* name is checked against the cap.
    #[test]
    fn the_cap_applies_to_new_names_only() {
        let m = mapper(false);
        let long = "a".repeat(255);
        make(&m, &format!("\\{long}"), false);
        assert_eq!(
            m.create(&w(&format!("\\{}", "a".repeat(256))), 0, 0, PID)
                .err(),
            Some(STATUS_OBJECT_NAME_INVALID)
        );
        assert_eq!(
            m.create(
                &w(&format!("\\{}", "\u{3041}".repeat(86))),
                0,
                FILE_DIRECTORY_FILE,
                PID
            )
            .err(),
            Some(STATUS_OBJECT_NAME_INVALID)
        );
        make(&m, &format!("\\{}", "\u{3041}".repeat(85)), false);
        let (id, info) = m.open(&w(&format!("\\{long}")), 0, 0, PID).unwrap();
        assert_eq!(info.size, 0);
        assert!(m.close(id));
        m.rename(&w(&format!("\\{long}")), &w("\\tiny"), false, PID)
            .unwrap();
        let (id, _) = m.open(&w("\\tiny"), 0, 0, PID).unwrap();
        m.cleanup_delete(id, &w("\\tiny"), PID);
        assert!(m.close(id));
        assert_eq!(m.stat(&w("\\tiny")), Err(STATUS_OBJECT_NAME_NOT_FOUND));
        // Looking up a name longer than the format allows is the core's refusal, not a panic.
        assert_eq!(
            m.stat(&w(&format!("\\{}", "b".repeat(300)))),
            Err(STATUS_OBJECT_NAME_INVALID)
        );
        balanced(&m);
    }

    /// Writes, reads back and deletes through the operations.
    #[test]
    fn write_read_and_delete_round_trip() {
        let m = mapper(true);
        let (id, _) = m.create(&w("\\f"), 0, 0, PID).unwrap();
        let (done, info) = m.write(id, b"hello", 0, false, false).unwrap();
        assert_eq!((done, info.size), (5, 5));
        let mut buf = [0u8; 8];
        assert_eq!(m.read(id, 0, &mut buf), (5, STATUS_SUCCESS));
        assert_eq!(&buf[..5], b"hello");
        assert_eq!(m.read(id, 5, &mut buf), (0, STATUS_END_OF_FILE));
        assert_eq!(m.read(id, u64::MAX, &mut buf).1, STATUS_END_OF_FILE);
        assert_eq!(m.read(id, 0, &mut []), (0, STATUS_SUCCESS));
        // Append, and a paging write that would extend the file is cut at the end.
        assert_eq!(m.write(id, b"!!", 0, true, false).unwrap().1.size, 7);
        assert_eq!(m.write(id, b"xxxxxxxx", 5, false, true).unwrap().0, 2);
        assert_eq!(m.write(id, b"y", 100, false, true).unwrap().0, 0);
        // An offset the file cannot reach is an error status (the core's), never a wrap-around.
        assert!(m.write(id, b"yy", u64::MAX, false, false).is_err());
        assert_eq!(
            m.write(id, b"", u64::MAX, false, false).map(|(n, _)| n),
            Ok(0)
        );
        m.cleanup_delete(id, &w("\\f"), PID);
        assert!(m.close(id));
        assert!(m.open(&w("\\f"), 0, 0, PID).is_err());
        balanced(&m);
    }

    /// A request larger than one core call is split and put back together.
    #[test]
    fn io_larger_than_max_io_is_split_and_reassembled() {
        let m = mapper(true);
        let (id, _) = m.create(&w("\\big"), 0, 0, PID).unwrap();
        let data: Vec<u8> = (0..(2 * MAX_IO + 777)).map(|i| (i % 251) as u8).collect();
        let (done, info) = m.write(id, &data, 3, false, false).unwrap();
        assert_eq!(
            (done as usize, info.size as usize),
            (data.len(), data.len() + 3)
        );
        let mut back = vec![0u8; data.len() + 10];
        let (n, st) = m.read(id, 3, &mut back);
        assert_eq!((n, st), (data.len(), STATUS_SUCCESS));
        assert_eq!(&back[..n], &data[..]);
        assert!(m.close(id));
        balanced(&m);
    }

    #[test]
    fn a_read_only_file_refuses_write_access_and_deletion() {
        let m = mapper(true);
        let (id, info) = m
            .create(&w("\\ro"), 0, FILE_ATTRIBUTE_READONLY, PID)
            .unwrap();
        assert_eq!(info.attrs, FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE);
        assert_eq!(m.candelete(id), Err(STATUS_CANNOT_DELETE));
        assert!(m.close(id));
        assert_eq!(
            m.open(&w("\\ro"), 0, FILE_WRITE_DATA, PID).err(),
            Some(STATUS_ACCESS_DENIED)
        );
        assert_eq!(
            m.open(&w("\\ro"), 0, FILE_APPEND_DATA, PID).err(),
            Some(STATUS_ACCESS_DENIED)
        );
        let (id, _) = m.open(&w("\\ro"), 0, 0, PID).unwrap();
        assert!(m.close(id));
        // Clearing the bit (NORMAL) makes it writable and deletable again.
        let (id, _) = m.open(&w("\\ro"), 0, 0, PID).unwrap();
        let info = m
            .setbasic(
                id,
                &BasicInfo {
                    attrs: FILE_ATTRIBUTE_NORMAL,
                    ..BasicInfo::default()
                },
                PID,
            )
            .unwrap();
        assert_eq!(info.attrs, FILE_ATTRIBUTE_NORMAL);
        assert_eq!(m.candelete(id), Ok(()));
        assert!(m.close(id));
        let (id, _) = m.open(&w("\\ro"), 0, FILE_WRITE_DATA, PID).unwrap();
        assert!(m.close(id));
        balanced(&m);
    }

    #[test]
    fn candelete_wants_an_empty_directory_and_never_the_root() {
        let m = mapper(true);
        make(&m, "\\d", true);
        make(&m, "\\d\\f", false);
        let (d, _) = m.open(&w("\\d"), 0, 0, PID).unwrap();
        assert_eq!(m.candelete(d), Err(STATUS_DIRECTORY_NOT_EMPTY));
        assert!(m.close(d));
        let (f, _) = m.open(&w("\\d\\f"), 0, 0, PID).unwrap();
        assert_eq!(m.candelete(f), Ok(()));
        m.cleanup_delete(f, &w("\\d\\f"), PID);
        assert!(m.close(f));
        let (d, _) = m.open(&w("\\d"), 0, 0, PID).unwrap();
        assert_eq!(m.candelete(d), Ok(()));
        m.cleanup_delete(d, &w("\\d"), PID);
        assert!(m.close(d));
        assert!(names(&m, "\\").is_empty());
        let (root, _) = m.open(&w("\\"), 0, 0, PID).unwrap();
        assert_eq!(m.candelete(root), Err(STATUS_ACCESS_DENIED));
        m.cleanup_delete(root, &w("\\"), PID);
        assert!(m.close(root));
        balanced(&m);
    }

    #[test]
    fn a_closed_handle_is_invalid_and_closing_twice_tells_the_core_once() {
        let m = mapper(true);
        let (id, _) = m.create(&w("\\f"), 0, 0, PID).unwrap();
        assert!(m.close(id));
        assert!(!m.close(id), "the second close finds nothing");
        balanced(&m);
        assert_eq!(m.getinfo(id), Err(STATUS_INVALID_HANDLE));
        assert_eq!(m.read(id, 0, &mut [0u8; 4]), (0, STATUS_INVALID_HANDLE));
        assert_eq!(
            m.write(id, b"x", 0, false, false).err(),
            Some(STATUS_INVALID_HANDLE)
        );
        assert_eq!(m.flush(Some(id)), Err(STATUS_INVALID_HANDLE));
        assert_eq!(m.candelete(id), Err(STATUS_INVALID_HANDLE));
        assert_eq!(
            m.setsize(id, 0, false, PID).err(),
            Some(STATUS_INVALID_HANDLE)
        );
        assert_eq!(m.readdir(id).err(), Some(STATUS_INVALID_HANDLE));
        assert_eq!(m.getinfo(HandleId(0)), Err(STATUS_INVALID_HANDLE));
        assert_eq!(m.getinfo(HandleId(u64::MAX)), Err(STATUS_INVALID_HANDLE));
        balanced(&m);
    }

    /// What a stop finds still open is listed, and closing each leaves nothing behind.
    #[test]
    fn leftovers_name_every_open_handle_and_are_empty_after_the_closes() {
        let m = mapper(true);
        make(&m, "\\d", true);
        make(&m, "\\d\\f", false);
        let ids: Vec<_> = ["\\", "\\d", "\\d\\f"]
            .iter()
            .map(|p| m.open(&w(p), 0, 0, PID).unwrap().0)
            .collect();
        let left = m.leftovers();
        assert_eq!(left.iter().map(|(id, _)| *id).collect::<Vec<_>>(), ids);
        assert_eq!(
            left.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>(),
            ["\\", "\\d", "\\d\\f"]
        );
        assert_eq!(m.open_handles(), 3);
        for (id, _) in left {
            assert!(m.close(id));
        }
        balanced(&m);
    }

    #[test]
    fn many_threads_open_write_and_close_and_nothing_is_left_held() {
        let m = Arc::new(mapper(true));
        make(&m, "\\shared", false);
        let threads: Vec<_> = (0..6u8)
            .map(|t| {
                let m = m.clone();
                std::thread::spawn(move || {
                    for i in 0..40 {
                        let own = w(&format!("\\t{t}-{i}"));
                        let (id, _) = m.create(&own, 0, 0, PID).unwrap();
                        m.write(id, b"data", 0, false, false).unwrap();
                        let (s, _) = m.open(&w("\\shared"), 0, FILE_WRITE_DATA, PID).unwrap();
                        m.write(s, b"x", u64::from(t), false, false).unwrap();
                        assert!(m.close(s));
                        m.cleanup_delete(id, &own, PID);
                        assert!(m.close(id));
                        assert!(!m.close(id));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(names(&m, "\\"), ["shared"]);
        balanced(&m);
    }

    #[test]
    fn readdir_leaves_out_names_no_path_can_name() {
        let m = mapper(true);
        make(&m, "\\d", true);
        make(&m, "\\d\\ok", false);
        let (d, _) = m.open(&w("\\d"), 0, 0, PID).unwrap();
        let ino = m.file(d).unwrap().ino;
        for name in [&b"a\\b"[..], b"..\\x", b"..\\..\\AppData\\x.cmd", b"a:b"] {
            m.fs().mkdir(&caller(PID), ino, name, 0o755).unwrap();
        }
        let mut listed = m
            .readdir(d)
            .unwrap()
            .into_iter()
            .map(|e| String::from_utf16_lossy(&e.name))
            .collect::<Vec<_>>();
        listed.sort();
        assert_eq!(listed, [".", "..", "ok"]);
        assert!(m.close(d));
        balanced(&m);
    }

    #[test]
    fn readdir_lists_dot_entries_below_the_root_only() {
        let m = mapper(true);
        make(&m, "\\d", true);
        make(&m, "\\d\\a", false);
        assert_eq!(names(&m, "\\"), ["d"]);
        let mut below = names(&m, "\\d");
        below.sort();
        assert_eq!(below, [".", "..", "a"]);
        let (d, _) = m.open(&w("\\d"), 0, 0, PID).unwrap();
        let dir = m
            .readdir(d)
            .unwrap()
            .into_iter()
            .find(|e| e.name == w("a"))
            .unwrap();
        assert_eq!(dir.info.attrs, FILE_ATTRIBUTE_ARCHIVE);
        assert!(m.close(d));
        balanced(&m);
    }

    #[test]
    fn setbasic_setsize_flush_and_volume_info_answer() {
        let m = mapper(true);
        let (id, _) = m.create(&w("\\f"), 0, FILE_ATTRIBUTE_HIDDEN, PID).unwrap();
        m.write(id, b"0123456789", 0, false, false).unwrap();
        // Zero and all-ones mean "leave it".
        let before = m.getinfo(id).unwrap();
        let same = m
            .setbasic(
                id,
                &BasicInfo {
                    attrs: INVALID_FILE_ATTRIBUTES,
                    btime: 0,
                    atime: u64::MAX,
                    mtime: 0,
                    ctime: 0,
                },
                PID,
            )
            .unwrap();
        assert_eq!(same, before);
        let same = m.setbasic(id, &BasicInfo::default(), PID).unwrap();
        assert_eq!(same, before);
        let when = to_filetime(Timestamp {
            secs: 1_600_000_000,
            nanos: 0,
        });
        let after = m
            .setbasic(
                id,
                &BasicInfo {
                    attrs: FILE_ATTRIBUTE_ARCHIVE,
                    mtime: when,
                    btime: when,
                    ..BasicInfo::default()
                },
                PID,
            )
            .unwrap();
        assert_eq!(
            (after.attrs, after.mtime, after.btime),
            (FILE_ATTRIBUTE_ARCHIVE, when, when)
        );
        // An allocation size at or past the end changes nothing; one before it cuts; EOF cuts or extends.
        assert_eq!(m.setsize(id, 100, true, PID).unwrap().size, 10);
        assert_eq!(m.setsize(id, 4, true, PID).unwrap().size, 4);
        assert_eq!(m.setsize(id, 20, false, PID).unwrap().size, 20);
        m.flush(Some(id)).unwrap();
        m.flush(None).unwrap();
        assert!(m.close(id));
        make(&m, "\\dir", true);
        let (d, _) = m.open(&w("\\dir"), 0, 0, PID).unwrap();
        assert_eq!(m.getinfo(d).unwrap().attrs, FILE_ATTRIBUTE_DIRECTORY);
        m.flush(Some(d)).unwrap();
        assert!(m.close(d));
        let (total, free) = m.volume_info().unwrap();
        assert!(total > 0 && free <= total, "{total} {free}");
        balanced(&m);
    }

    #[test]
    fn open_checks_directory_and_file_options() {
        let m = mapper(true);
        make(&m, "\\d", true);
        make(&m, "\\f", false);
        assert_eq!(
            m.open(&w("\\d"), FILE_NON_DIRECTORY_FILE, 0, PID).err(),
            Some(STATUS_FILE_IS_A_DIRECTORY)
        );
        assert_eq!(
            m.open(&w("\\f"), FILE_DIRECTORY_FILE, 0, PID).err(),
            Some(STATUS_NOT_A_DIRECTORY)
        );
        let (id, info) = m.open(&w("\\d"), FILE_DIRECTORY_FILE, 0, PID).unwrap();
        assert!(info.attrs & FILE_ATTRIBUTE_DIRECTORY != 0);
        assert!(m.close(id));
        // A create that sets the HIDDEN bit shows it, and the file is not left open on failure.
        let (id, info) = m.create(&w("\\h"), 0, FILE_ATTRIBUTE_HIDDEN, PID).unwrap();
        assert_eq!(info.attrs, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_ARCHIVE);
        assert!(m.close(id));
        assert_eq!(
            m.create(&w("\\h"), 0, 0, PID).err(),
            Some(STATUS_OBJECT_NAME_COLLISION)
        );
        balanced(&m);
    }

    /// One fresh volume for every proptest case: the answers must not depend on what is on it.
    static SHARED: std::sync::LazyLock<Mapper> = std::sync::LazyLock::new(|| {
        let m = mapper(false);
        make(&m, "\\dir", true);
        make(&m, "\\dir\\file", false);
        m
    });

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]

        /// Any UTF-16 path, through every path-taking operation: a status, no panic, no leak.
        #[test]
        fn arbitrary_paths_get_a_status_and_leak_nothing(
            units in proptest::collection::vec(prop_oneof![
                Just(u16::from(b'\\')), Just(u16::from(b'.')), Just(u16::from(b':')), Just(0xD800u16),
                Just(u16::from(b'd')), Just(u16::from(b'i')), Just(u16::from(b'r')), 0x20u16..0x7F, any::<u16>(),
            ], 0..16),
            leading_root in any::<bool>(),
        ) {
            let m = &*SHARED;
            let mut path = if leading_root { vec![u16::from(b'\\')] } else { Vec::new() };
            path.extend(units);
            let before = (m.held_references(), m.open_handles());
            let _ = m.stat(&path);
            if let Ok((id, _)) = m.open(&path, 0, 0, PID) {
                prop_assert!(m.close(id));
            }
            let _ = m.rename(&path, &w("\\dir\\file"), false, PID);
            let _ = m.rename(&w("\\dir\\file"), &path, false, PID);
            if let Ok((id, _)) = m.open(&w("\\dir\\file"), 0, 0, PID) {
                prop_assert!(m.close(id));
            }
            prop_assert_eq!((m.held_references(), m.open_handles()), before);
            // Whatever the renames did, the volume still has its two directories' worth of entries.
            prop_assert!(m.stat(&w("\\dir")).is_ok());
        }
    }
}
