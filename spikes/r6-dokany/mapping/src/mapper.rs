//! Maps a Windows file-system layer's path-and-handle calls onto [`chonkfs_vfs::Filesystem`].
//!
//! A layer names files by full path (UTF-16, `\` separated) and hands a context back on every
//! call; the core wants inodes, handles and lookup references. A path is walked with `lookup` from
//! `Ino::ROOT`; every intermediate reference is given back at once, and the one on the final inode
//! lives in the [`OpenFile`] until `Close` (one `forget` per `lookup`).
//!
//! Each public operation is one callback's body: it takes and returns plain data, logs a failure
//! (or every call with `--trace`) and leaves the layer's types to the layer's glue.

use std::collections::HashMap;
use std::slice;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};

use chonkfs_core::{MAX_IO, Volume};
use chonkfs_vfs::{
    Attr, Ctx, Fh, FileKind, Filesystem, Ino, OpenFlags, RenameFlags, SetAttr, TimeSet, VfsError,
};

use crate::attrs::{
    DOS_FLAGS, FILE_APPEND_DATA, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_WRITE_DATA, FileInfo,
    INVALID_FILE_ATTRIBUTES, UF_HIDDEN, UF_READONLY, UF_SYSTEM, attr_bits, file_info, flags_of, time_arg,
};
use crate::names::{self, DEFAULT_NAME_CAP};
use crate::open::Mapping;
use crate::status::{
    STATUS_ACCESS_DENIED, STATUS_DIRECTORY_NOT_EMPTY, STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_INVALID, STATUS_OBJECT_PATH_NOT_FOUND, STATUS_SUCCESS,
    STATUS_UNEXPECTED_IO_ERROR, St, status_of, vfs,
};

/// Reference and handle accounting, printed at exit (README: lookup/forget balance).
#[derive(Default)]
pub struct Counts {
    pub lookups: AtomicU64,
    pub forgets: AtomicU64,
    /// Lookup references currently held (adds minus forgets).
    pub held: AtomicI64,
    /// Open files and directories not yet closed.
    pub handles: AtomicI64,
    pub fsyncs: AtomicU64,
    pub volume_flushes: AtomicU64,
    /// Directory entries `stored_path` read to find stored spellings (v2, case-insensitive volumes).
    pub spelling_scanned: AtomicU64,
    /// Names a capped listing left out for being longer than the cap (v2).
    pub skipped_long: AtomicU64,
}

/// One open instance: what a layer's per-open context stands for.
pub struct OpenFile {
    ino: Ino,
    fh: Fh,
    dir: bool,
    /// Whether this handle holds a lookup reference on `ino` (the root has none).
    owned: bool,
}

impl OpenFile {
    pub fn is_dir(&self) -> bool {
        self.dir
    }

    pub fn ino(&self) -> u64 {
        self.ino.0
    }
}

/// One listed name with its metadata, ready for a layer's directory buffer.
pub struct ListedEntry {
    pub name: Vec<u16>,
    pub info: FileInfo,
}

pub struct Mapper {
    pub(crate) fs: Arc<Volume>,
    ctx: Ctx,
    trace: bool,
    mapping: Mapping,
    /// Whether the volume compares names case-sensitively (decides whether a spelling can differ).
    pub(crate) case_sensitive: bool,
    /// v2's name cap in UTF-16 units; `None` under v1 (no check).
    name_cap: Option<u32>,
    pub counts: Counts,
    /// Open handles by box address, with the path they were opened by (leftovers print at exit).
    live: Mutex<HashMap<usize, String>>,
}

/// An inode with one lookup reference taken (unless it is the root), given back on drop.
pub(crate) struct Node<'a> {
    pub(crate) m: &'a Mapper,
    pub(crate) ino: Ino,
    pub(crate) attr: Attr,
    pub(crate) owned: bool,
}

impl Drop for Node<'_> {
    fn drop(&mut self) {
        if self.owned {
            self.m.forget(self.ino);
        }
    }
}

impl Node<'_> {
    /// Hands the reference over (to an `OpenFile`); says whether there was one.
    fn keep(mut self) -> (Ino, Attr, bool) {
        let owned = self.owned;
        self.owned = false;
        (self.ino, self.attr, owned)
    }
}

pub(crate) fn components(path: &[u16]) -> St<Vec<Vec<u8>>> {
    path.split(|&c| c == u16::from(b'\\'))
        .filter(|c| !c.is_empty())
        .map(|c| String::from_utf16(c).map(String::into_bytes).map_err(|_| STATUS_OBJECT_NAME_INVALID))
        .collect()
}

/// # Safety
/// `p` points at a NUL-terminated UTF-16 string that outlives `'a`.
pub unsafe fn wide<'a>(p: *const u16) -> &'a [u16] {
    // SAFETY: the caller guarantees the terminator.
    unsafe {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        slice::from_raw_parts(p, n)
    }
}

impl Mapper {
    pub fn new(fs: Arc<Volume>, trace: bool, mapping: Mapping) -> Self {
        let case_sensitive = fs.properties().case_sensitive;
        let name_cap = (mapping == Mapping::V2).then_some(DEFAULT_NAME_CAP);
        Self {
            fs,
            ctx: Ctx::default(),
            trace,
            mapping,
            case_sensitive,
            name_cap,
            counts: Counts::default(),
            live: Mutex::default(),
        }
    }

    /// Sets v2's name cap (UTF-16 units; default [`DEFAULT_NAME_CAP`]). Under v1 it changes nothing:
    /// v1 never checks a name.
    #[must_use]
    pub fn with_name_cap(mut self, cap: u32) -> Self {
        self.name_cap = (self.mapping == Mapping::V2).then_some(cap);
        self
    }

    /// The cap a new name is checked against; `None` under v1.
    pub fn name_cap(&self) -> Option<u32> {
        self.name_cap
    }

    /// Which mapping this run serves.
    pub fn mapping(&self) -> Mapping {
        self.mapping
    }

    /// Whether `--trace` is on.
    pub fn trace(&self) -> bool {
        self.trace
    }

    pub(crate) fn lookup(&self, parent: Ino, name: &[u8]) -> chonkfs_vfs::Result<chonkfs_vfs::Entry> {
        let e = self.fs.lookup(parent, name)?;
        self.counted();
        Ok(e)
    }

    /// Counts a reference the core just handed out (`lookup`, `create`, `mkdir`).
    fn counted(&self) {
        self.counts.lookups.fetch_add(1, Relaxed);
        self.counts.held.fetch_add(1, Relaxed);
    }

    pub(crate) fn forget(&self, ino: Ino) {
        self.fs.forget(ino, 1);
        self.counts.forgets.fetch_add(1, Relaxed);
        self.counts.held.fetch_sub(1, Relaxed);
    }

    /// Whether two (parent, name) pairs resolve to the same inode right now.
    fn same_inode(&self, a: (Ino, &[u8]), b: (Ino, &[u8])) -> bool {
        let Ok(x) = self.lookup(a.0, a.1) else { return false };
        let y = self.lookup(b.0, b.1);
        let same = y.as_ref().is_ok_and(|y| y.attr.ino == x.attr.ino);
        if let Ok(y) = &y {
            self.forget(y.attr.ino);
        }
        self.forget(x.attr.ino);
        same
    }

    /// Whether `name` under `parent` exists and is a directory.
    fn is_dir_at(&self, parent: Ino, name: &[u8]) -> bool {
        let Ok(e) = self.lookup(parent, name) else { return false };
        self.forget(e.attr.ino);
        e.attr.kind == FileKind::Dir
    }

    pub(crate) fn root(&self) -> St<Node<'_>> {
        let attr = vfs(self.fs.getattr(Ino::ROOT, None))?;
        Ok(Node { m: self, ino: Ino::ROOT, attr, owned: false })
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
            let e = self.lookup(cur.ino, c).map_err(|e| {
                if matches!(e, VfsError::NotFound) && !(is_last && last_is_target) {
                    STATUS_OBJECT_PATH_NOT_FOUND
                } else {
                    status_of(&e)
                }
            })?;
            // The old node is dropped (its reference forgotten) after the next lookup.
            cur = Node { m: self, ino: e.attr.ino, attr: e.attr, owned: true };
        }
        Ok(cur)
    }

    fn resolve(&self, path: &[u16]) -> St<Node<'_>> {
        self.walk(&components(path)?, true)
    }

    /// The directory holding `path`'s last component, and that component's name.
    fn resolve_parent(&self, path: &[u16]) -> St<(Node<'_>, Vec<u8>)> {
        let mut comps = components(path)?;
        let name = comps.pop().ok_or(STATUS_ACCESS_DENIED)?; // the root has no parent
        let parent = self.walk(&comps, false)?;
        if parent.attr.kind != FileKind::Dir {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        Ok((parent, name))
    }

    /// What `Close` does: the core's `release`, then the lookup reference the handle held.
    fn close_file(&self, f: Box<OpenFile>) {
        if f.dir {
            self.fs.releasedir(f.ino, f.fh);
        } else {
            self.fs.release(f.ino, f.fh);
        }
        if f.owned {
            self.forget(f.ino);
        }
        self.counts.handles.fetch_sub(1, Relaxed);
        if self.trace {
            eprintln!("cb close ino={}", f.ino.0);
        }
    }

    fn log(&self, op: &str, path: Option<&[u16]>, st: i32) -> i32 {
        if st != STATUS_SUCCESS && (st < 0 || self.trace) {
            let p = path.map(String::from_utf16_lossy).unwrap_or_default();
            eprintln!("cb {op} {p:?} -> 0x{:08X}", st as u32);
        } else if self.trace {
            let p = path.map(String::from_utf16_lossy).unwrap_or_default();
            eprintln!("cb {op} {p:?} ok");
        }
        st
    }

    /// Logs a finished operation (a failure always, a success with `--trace`) and passes it on.
    pub(crate) fn logged<T>(&self, op: &str, path: Option<&[u16]>, r: St<T>) -> St<T> {
        self.log(op, path, r.as_ref().err().copied().unwrap_or(STATUS_SUCCESS));
        r
    }

    // ---------------------------------------------------------------- open-file handles

    /// Boxes an open file for a layer to keep as its context, and remembers its path so a handle
    /// the layer never closes can be closed at exit.
    pub fn publish(&self, f: OpenFile, path: &[u16]) -> *mut OpenFile {
        let boxed = Box::into_raw(Box::new(f));
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(boxed as usize, String::from_utf16_lossy(path));
        if self.trace {
            eprintln!("cb open box={boxed:p}");
        }
        boxed
    }

    /// # Safety
    /// `h` came from [`publish`](Self::publish) and is not retired yet.
    pub unsafe fn file<'a>(h: *mut OpenFile) -> &'a OpenFile {
        // SAFETY: see above.
        unsafe { &*h }
    }

    /// What `Close` does for a published handle.
    ///
    /// # Safety
    /// `h` came from [`publish`](Self::publish) and is retired exactly once.
    pub unsafe fn retire(&self, h: *mut OpenFile) {
        if self.trace {
            eprintln!("cb close box={h:p}");
        }
        self.live.lock().unwrap_or_else(PoisonError::into_inner).remove(&(h as usize));
        // SAFETY: as above; ownership of the box returns here.
        self.close_file(unsafe { Box::from_raw(h) });
    }

    /// Closes the handles a layer never delivered a `Close` for (the kernel keeps cached file
    /// objects until the volume goes away, and the dispatcher is already stopped by then), so
    /// the core sees every `release` and `forget`. Returns their paths.
    ///
    /// # Safety
    /// No callback may run any more (the dispatcher is stopped).
    pub unsafe fn close_leftovers(&self) -> Vec<String> {
        let live = std::mem::take(&mut *self.live.lock().unwrap_or_else(PoisonError::into_inner));
        let mut paths = Vec::with_capacity(live.len());
        for (addr, path) in live {
            // SAFETY: `addr` is a box `publish` handed out that `retire` never took
            // back (it would have removed it from `live`); callers guarantee nobody else uses it.
            self.close_file(unsafe { Box::from_raw(addr as *mut OpenFile) });
            paths.push(path);
        }
        paths
    }

    // ---------------------------------------------------------------- operations

    fn open_node(&self, node: Node<'_>, options: u32, granted: u32) -> St<(OpenFile, Attr)> {
        let is_dir = node.attr.kind == FileKind::Dir;
        if is_dir && options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(STATUS_FILE_IS_A_DIRECTORY);
        }
        if !is_dir && options & FILE_DIRECTORY_FILE != 0 {
            return Err(STATUS_NOT_A_DIRECTORY);
        }
        if !is_dir && node.attr.flags & UF_READONLY != 0 && granted & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0 {
            return Err(STATUS_ACCESS_DENIED);
        }
        let fh = if is_dir {
            vfs(self.fs.opendir(&self.ctx, node.ino))?
        } else {
            let flags = OpenFlags {
                read: true,
                write: granted & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0,
                ..OpenFlags::default()
            };
            vfs(self.fs.open(&self.ctx, node.ino, flags))?
        };
        let (ino, attr, owned) = node.keep();
        self.counts.handles.fetch_add(1, Relaxed);
        Ok((OpenFile { ino, fh, dir: is_dir, owned }, attr))
    }

    fn create_node(&self, path: &[u16], options: u32) -> St<(OpenFile, Attr)> {
        let (parent, name) = self.resolve_parent(path)?;
        self.check_new_name(&name)?;
        let (entry, fh, dir) = if options & FILE_DIRECTORY_FILE != 0 {
            let e = vfs(self.fs.mkdir(&self.ctx, parent.ino, &name, 0o755))?;
            self.counted();
            match self.fs.opendir(&self.ctx, e.attr.ino) {
                Ok(fh) => (e, fh, true),
                Err(err) => {
                    self.forget(e.attr.ino);
                    return Err(status_of(&err));
                }
            }
        } else {
            let flags = OpenFlags { read: true, write: true, ..OpenFlags::default() };
            let (e, fh) = vfs(self.fs.create(&self.ctx, parent.ino, &name, 0o644, flags, true))?;
            self.counted();
            (e, fh, false)
        };
        self.counts.handles.fetch_add(1, Relaxed);
        Ok((OpenFile { ino: entry.attr.ino, fh, dir, owned: true }, entry.attr))
    }

    /// v2: a new name longer than the cap is refused before the core is asked (D3).
    fn check_new_name(&self, name: &[u8]) -> St<()> {
        match self.name_cap {
            Some(cap) if names::exceeds(name, cap) => Err(STATUS_OBJECT_NAME_INVALID),
            _ => Ok(()),
        }
    }

    fn size_of(&self, f: &OpenFile) -> St<u64> {
        Ok(vfs(self.fs.getattr(f.ino, Some(f.fh)))?.size)
    }

    fn info_of(&self, f: &OpenFile) -> St<FileInfo> {
        Ok(file_info(&vfs(self.fs.getattr(f.ino, Some(f.fh)))?))
    }

    /// Total and free bytes of the volume.
    pub fn volinfo(&self) -> St<(u64, u64)> {
        let r = vfs(self.fs.statfs()).map(|s| {
            let unit = u64::from(s.block_size);
            (s.blocks.saturating_mul(unit), s.blocks_avail.saturating_mul(unit))
        });
        self.logged("volinfo", None, r)
    }

    /// Attributes of `path` without opening it.
    pub fn stat(&self, path: &[u16]) -> St<u32> {
        let r = self.resolve(path).map(|n| attr_bits(&n.attr));
        self.logged("stat", Some(path), r)
    }

    /// Opens an existing file or directory.
    pub fn open(&self, path: &[u16], options: u32, granted: u32) -> St<(OpenFile, FileInfo)> {
        let r = self
            .resolve(path)
            .and_then(|n| self.open_node(n, options, granted))
            .map(|(f, attr)| (f, file_info(&attr)));
        self.logged("open", Some(path), r)
    }

    /// Creates a file or (with `FILE_DIRECTORY_FILE`) a directory and opens it.
    pub fn create(&self, path: &[u16], options: u32, attrs: u32) -> St<(OpenFile, FileInfo)> {
        let r = self
            .create_node(path, options)
            .and_then(|(f, attr)| match flags_of(attrs, false) {
                0 => Ok((f, attr)),
                flags => {
                    let set = SetAttr { flags: Some(flags), ..SetAttr::default() };
                    vfs(self.fs.setattr(&self.ctx, f.ino, Some(f.fh), &set)).map(|a| (f, a))
                }
            })
            .map(|(f, attr)| (f, file_info(&attr)));
        self.logged("create", Some(path), r)
    }

    /// Truncates an open file (`replace`: a supersede, else an overwrite).
    pub fn overwrite(&self, f: &OpenFile, attrs: u32, replace: bool) -> St<FileInfo> {
        // NTFS: a supersede (replace) drops the old DOS bits, an overwrite keeps them; the given bits are
        // added either way, and ARCHIVE is set again by the write.
        let cur = vfs(self.fs.getattr(f.ino, Some(f.fh))).map(|a| a.flags).unwrap_or(0);
        let kept = if replace { 0 } else { cur & (UF_READONLY | UF_HIDDEN | UF_SYSTEM) };
        let flags = (cur & !DOS_FLAGS) | kept | flags_of(attrs, false);
        let set = SetAttr { size: Some(0), flags: Some(flags), ..SetAttr::default() };
        let r = vfs(self.fs.setattr(&self.ctx, f.ino, Some(f.fh), &set)).map(|a| file_info(&a));
        self.logged("overwrite", None, r)
    }

    /// Only called for a delete: removes the name the handle was opened by.
    pub fn cleanup_delete(&self, f: &OpenFile, path: &[u16]) {
        let r = self.resolve_parent(path).and_then(|(parent, name)| {
            if f.dir {
                vfs(self.fs.rmdir(&self.ctx, parent.ino, &name))
            } else {
                vfs(self.fs.unlink(&self.ctx, parent.ino, &name))
            }
        });
        let _ = self.logged("cleanup-delete", Some(path), r);
    }

    /// Reads into `dst`; returns the bytes read and the status (END_OF_FILE when nothing was left).
    pub fn read(&self, f: &OpenFile, offset: u64, dst: &mut [u8]) -> (usize, i32) {
        let mut total = 0usize;
        let mut st = STATUS_SUCCESS;
        while total < dst.len() {
            let want = (dst.len() - total).min(MAX_IO) as u32;
            match self.fs.read(f.ino, Some(f.fh), offset + total as u64, want) {
                Ok(data) if data.is_empty() => break,
                Ok(data) => {
                    dst[total..total + data.len()].copy_from_slice(&data);
                    total += data.len();
                    if data.len() < want as usize {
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
        let st = if st == STATUS_END_OF_FILE && !self.trace { st } else { self.log("read", None, st) };
        (total, st)
    }

    /// Writes `src`; returns the bytes written and the file's metadata afterwards.
    pub fn write(&self, f: &OpenFile, src: &[u8], mut offset: u64, to_end: bool, constrained: bool) -> St<(u32, FileInfo)> {
        let mut src = src;
        let r = (|| -> St<u32> {
            if constrained {
                // Paging I/O never extends the file.
                let size = self.size_of(f)?;
                if offset >= size {
                    return Ok(0);
                }
                src = &src[..src.len().min((size - offset) as usize)];
            } else if to_end {
                offset = self.size_of(f)?;
            }
            let mut written = 0usize;
            while written < src.len() {
                let chunk = &src[written..(written + MAX_IO).min(src.len())];
                let n = vfs(self.fs.write(f.ino, Some(f.fh), offset + written as u64, chunk))? as usize;
                if n == 0 {
                    return Err(STATUS_UNEXPECTED_IO_ERROR);
                }
                written += n;
            }
            Ok(written as u32)
        })();
        let r = r.and_then(|done| self.info_of(f).map(|i| (done, i)));
        self.logged("write", None, r)
    }

    /// A `None` file is a volume flush: the core's `fsync` on the root is a commit (README, row F1).
    pub fn flush(&self, f: Option<&OpenFile>) -> St<Option<FileInfo>> {
        let r = match f {
            None => {
                self.counts.volume_flushes.fetch_add(1, Relaxed);
                eprintln!("flush: volume -> fsync(root)");
                vfs(self.fs.fsync(Ino::ROOT, None, false)).map(|()| None)
            }
            Some(f) => {
                self.counts.fsyncs.fetch_add(1, Relaxed);
                eprintln!("flush: ino={} -> {}", f.ino.0, if f.dir { "fsyncdir" } else { "fsync" });
                let r = if f.dir {
                    self.fs.fsyncdir(f.ino, Some(f.fh), false)
                } else {
                    self.fs.fsync(f.ino, Some(f.fh), false)
                };
                vfs(r).and_then(|()| self.info_of(f)).map(Some)
            }
        };
        self.logged("flush", None, r)
    }

    pub fn getinfo(&self, f: &OpenFile) -> St<FileInfo> {
        let r = self.info_of(f);
        self.logged("getinfo", None, r)
    }

    /// Sets DOS attributes and times; a time of 0 or all ones, and `INVALID_FILE_ATTRIBUTES`, mean "leave it".
    pub fn setbasic(&self, f: &OpenFile, attrs: u32, btime: u64, atime: u64, mtime: u64, ctime: u64) -> St<FileInfo> {
        let flags = (attrs != INVALID_FILE_ATTRIBUTES).then(|| {
            // The three user flags are replaced, every other BSD flag stays.
            let cur = vfs(self.fs.getattr(f.ino, Some(f.fh))).map(|a| a.flags).unwrap_or(0);
            (cur & !DOS_FLAGS) | flags_of(attrs, true)
        });
        let set = SetAttr {
            flags,
            atime: time_arg(atime).map(TimeSet::At),
            mtime: time_arg(mtime).map(TimeSet::At),
            btime: time_arg(btime),
            ctime: time_arg(ctime),
            ..SetAttr::default()
        };
        let r = if set == SetAttr::default() {
            self.info_of(f)
        } else {
            vfs(self.fs.setattr(&self.ctx, f.ino, Some(f.fh), &set)).map(|a| file_info(&a))
        };
        self.logged("setbasic", None, r)
    }

    /// Sets the end of file, or (`set_alloc`) the allocation size.
    pub fn setsize(&self, f: &OpenFile, size: u64, set_alloc: bool) -> St<FileInfo> {
        let r = (|| -> St<FileInfo> {
            // An allocation size only matters when it cuts the file; the core allocates itself.
            if set_alloc && size >= self.size_of(f)? {
                return self.info_of(f);
            }
            let set = SetAttr { size: Some(size), ..SetAttr::default() };
            Ok(file_info(&vfs(self.fs.setattr(&self.ctx, f.ino, Some(f.fh), &set))?))
        })();
        self.logged("setsize", None, r)
    }

    /// Whether the file or directory may be deleted (a directory only when empty).
    pub fn candelete(&self, f: &OpenFile) -> St<()> {
        let r = (|| -> St<()> {
            if !f.dir {
                return Ok(());
            }
            let mut real = 0;
            vfs(self.fs.readdir(f.ino, Some(f.fh), 0, &mut |e| {
                if e.name != b"." && e.name != b".." {
                    real += 1;
                }
                real == 0 // stop at the first real entry
            }))?;
            if real > 0 { Err(STATUS_DIRECTORY_NOT_EMPTY) } else { Ok(()) }
        })();
        self.logged("candelete", None, r)
    }

    pub fn rename(&self, from: &[u16], to: &[u16], replace: bool) -> St<()> {
        let r = (|| -> St<()> {
            let (op, oname) = self.resolve_parent(from)?;
            let (np, nname) = self.resolve_parent(to)?;
            self.check_new_name(&nname)?;
            // Windows asks for ReplaceIfExists = FALSE when a name only changes case or
            // normalization (`foo` -> `Foo`) and expects success: the destination is the
            // source itself, which the core's `no_replace` would call `Exists`.
            let same = self.same_inode((op.ino, &oname), (np.ino, &nname));
            // NTFS never replaces a directory, whatever ReplaceIfExists says (winfsp-tests rename_test);
            // POSIX rename may replace an empty one, so the core would say yes.
            if replace && !same && self.is_dir_at(np.ino, &nname) {
                return Err(STATUS_ACCESS_DENIED);
            }
            let flags = RenameFlags { no_replace: !replace && !same, exchange: false };
            vfs(self.fs.rename(&self.ctx, op.ino, &oname, np.ino, &nname, flags))
        })();
        self.logged("rename", Some(from), r)
    }

    /// [`readdir`](Self::readdir) for a layer that cannot show a name longer than the cap (its
    /// driver ends an enumeration whose marker is too long). Under v2 the entries longer than the
    /// cap are left out and counted; under v1 it is `readdir` unchanged.
    pub fn readdir_capped(&self, f: &OpenFile) -> St<Vec<ListedEntry>> {
        let all = self.readdir(f)?;
        let Some(cap) = self.name_cap else { return Ok(all) };
        let (kept, skipped) = names::within_cap(all, cap);
        if skipped > 0 {
            self.counts.skipped_long.fetch_add(skipped, Relaxed);
            if self.trace {
                eprintln!("cb readdir: {skipped} name(s) longer than {cap} units left out");
            }
        }
        Ok(kept)
    }

    /// Lists a directory with every entry's metadata. Only a non-root directory lists "." and ".."
    /// (as memfs does). Names are UTF-16; an entry removed meanwhile is left out.
    pub fn readdir(&self, f: &OpenFile) -> St<Vec<ListedEntry>> {
        let r = (|| -> St<Vec<ListedEntry>> {
            // Collect first, then ask for attributes: no core call nests inside the sink.
            let mut entries = Vec::new();
            vfs(self.fs.readdir(f.ino, Some(f.fh), 0, &mut |e| {
                entries.push(e.clone());
                true
            }))?;
            let mut out = Vec::with_capacity(entries.len());
            for e in entries {
                if (e.name == b"." || e.name == b"..") && f.ino == Ino::ROOT {
                    continue;
                }
                let Ok(attr) = self.fs.getattr(e.ino, None) else { continue }; // removed meanwhile
                let name = String::from_utf8_lossy(&e.name).encode_utf16().collect();
                out.push(ListedEntry { name, info: file_info(&attr) });
            }
            Ok(out)
        })();
        self.logged("readdir", None, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_core::testing::fixture;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn mapper(case_sensitive: bool) -> Mapper {
        let fx = fixture(case_sensitive);
        // The disk and clock belong to the fixture; the mapper only needs the volume.
        Mapper::new(Arc::new(fx.vol), false, Mapping::V1)
    }

    fn balanced(m: &Mapper) {
        let c = &m.counts;
        assert_eq!(c.held.load(Relaxed), 0, "lookup references still held");
        assert_eq!(c.handles.load(Relaxed), 0, "handles still open");
        assert_eq!(c.lookups.load(Relaxed), c.forgets.load(Relaxed), "one forget per lookup");
    }

    /// A walk of `\a\b\c` keeps one reference (the handle's) and gives every other one back at once;
    /// closing the handle gives that one back too.
    #[test]
    fn walk_of_a_three_component_path_balances_lookups_and_forgets() {
        let m = mapper(true);
        for dir in ["\\a", "\\a\\b"] {
            let (f, _) = m.create(&w(dir), FILE_DIRECTORY_FILE, 0).unwrap();
            let h = m.publish(f, &w(dir));
            // SAFETY: just published, retired once below.
            unsafe { m.retire(h) };
        }
        let (f, info) = m.create(&w("\\a\\b\\c"), 0, 0).unwrap();
        assert_eq!(info.size, 0);
        let h = m.publish(f, &w("\\a\\b\\c"));
        assert_eq!(m.counts.held.load(Relaxed), 1, "only the handle's own reference is held");
        // SAFETY: as above.
        unsafe { m.retire(h) };
        balanced(&m);

        let (f, _) = m.open(&w("\\a\\b\\c"), 0, 0).unwrap();
        assert_eq!(m.counts.held.load(Relaxed), 1);
        let h = m.publish(f, &w("\\a\\b\\c"));
        // SAFETY: as above.
        unsafe { m.retire(h) };
        balanced(&m);

        // A missing parent is "path not found", a missing leaf "name not found"; neither leaks a reference.
        assert_eq!(m.open(&w("\\a\\x\\c"), 0, 0).err(), Some(STATUS_OBJECT_PATH_NOT_FOUND));
        assert_eq!(m.open(&w("\\a\\b\\x"), 0, 0).err(), Some(crate::status::STATUS_OBJECT_NAME_NOT_FOUND));
        balanced(&m);
    }

    /// A rename that only changes case on a case-insensitive volume resolves both names to one inode.
    #[test]
    fn same_inode_for_a_case_only_rename_on_a_case_insensitive_volume() {
        let m = mapper(false);
        let (f, _) = m.create(&w("\\foo"), 0, 0).unwrap();
        let h = m.publish(f, &w("\\foo"));
        // SAFETY: just published, retired once.
        unsafe { m.retire(h) };
        assert!(m.same_inode((Ino::ROOT, b"foo"), (Ino::ROOT, b"FOO")));
        assert!(!m.same_inode((Ino::ROOT, b"foo"), (Ino::ROOT, b"bar")));
        // ReplaceIfExists = FALSE and the destination is the source itself: success, spelling changes.
        m.rename(&w("\\foo"), &w("\\Foo"), false).unwrap();
        let (d, _) = m.open(&w("\\"), 0, 0).unwrap();
        let names: Vec<String> = m.readdir(&d).unwrap().iter().map(|e| String::from_utf16_lossy(&e.name)).collect();
        assert_eq!(names, ["Foo"]);
        let h = m.publish(d, &w("\\"));
        // SAFETY: as above.
        unsafe { m.retire(h) };
        balanced(&m);
    }

    /// Writes, reads back and deletes through the neutral operations.
    #[test]
    fn write_read_and_delete_round_trip() {
        let m = mapper(true);
        let (f, _) = m.create(&w("\\f"), 0, 0).unwrap();
        let (done, info) = m.write(&f, b"hello", 0, false, false).unwrap();
        assert_eq!((done, info.size), (5, 5));
        let mut buf = [0u8; 8];
        assert_eq!(m.read(&f, 0, &mut buf), (5, STATUS_SUCCESS));
        assert_eq!(&buf[..5], b"hello");
        assert_eq!(m.read(&f, 5, &mut buf), (0, STATUS_END_OF_FILE));
        m.cleanup_delete(&f, &w("\\f"));
        let h = m.publish(f, &w("\\f"));
        // SAFETY: as above.
        unsafe { m.retire(h) };
        assert!(m.open(&w("\\f"), 0, 0).is_err());
        balanced(&m);
    }

    fn v2(cap: u32) -> Mapper {
        let fx = fixture(false);
        Mapper::new(Arc::new(fx.vol), false, Mapping::V2).with_name_cap(cap)
    }

    fn create_ok(m: &Mapper, name: &str) {
        let (f, _) = m.create(&w(&format!("\\{name}")), 0, 0).unwrap();
        let h = m.publish(f, &w(name));
        // SAFETY: just published, retired once.
        unsafe { m.retire(h) };
    }

    const INVALID: i32 = 0xC000_0033_u32 as i32;

    /// Cap 85: 85 kana (255 B) create, 86 are refused by the mapping, so are 86 ASCII.
    #[test]
    fn cap_85_refuses_the_86th_unit() {
        let m = v2(85);
        assert_eq!(m.name_cap(), Some(85));
        create_ok(&m, &"\u{3041}".repeat(85));
        assert_eq!(m.create(&w(&format!("\\{}", "\u{3041}".repeat(86))), 0, 0).err(), Some(INVALID));
        assert_eq!(m.create(&w(&format!("\\{}", "a".repeat(86))), 0, FILE_DIRECTORY_FILE).err(), Some(INVALID));
        assert_eq!(m.counts.lookups.load(Relaxed), m.counts.forgets.load(Relaxed) + m.counts.held.load(Relaxed) as u64);
    }

    /// Cap 255: 255 ASCII create; 256 ASCII is the mapping's refusal; 86 kana (258 B) pass the
    /// mapping and are refused by the core's 255-byte format limit.
    #[test]
    fn cap_255_leaves_the_byte_limit_to_the_core() {
        let m = v2(255);
        create_ok(&m, &"a".repeat(255));
        assert_eq!(m.create(&w(&format!("\\{}", "a".repeat(256))), 0, 0).err(), Some(INVALID));
        let kana86 = "\u{3041}".repeat(86);
        assert!(!names::exceeds(kana86.as_bytes(), 255), "the mapping lets it through");
        assert_eq!(m.create(&w(&format!("\\{kana86}")), 0, 0).err(), Some(INVALID), "the core's NameTooLong");
    }

    /// The mapping never blocks an existing long name: found, opened, renamed away and deleted
    /// under cap 85 (the driver may, the mapping does not). Renaming onto a long name is refused.
    #[test]
    fn existing_long_names_stay_reachable_and_rename_onto_one_is_refused() {
        let m = v2(85);
        let long = "a".repeat(255);
        let ctx = Ctx::default();
        let flags = OpenFlags { read: true, write: true, ..OpenFlags::default() };
        let (e, fh) = m.fs.create(&ctx, Ino::ROOT, long.as_bytes(), 0o644, flags, true).unwrap();
        m.fs.release(e.attr.ino, fh);
        m.fs.forget(e.attr.ino, 1);
        let (f, info) = m.open(&w(&format!("\\{long}")), 0, 0).unwrap();
        assert_eq!(info.size, 0);
        let h = m.publish(f, &w("\\long"));
        // SAFETY: as above.
        unsafe { m.retire(h) };
        create_ok(&m, "short");
        assert_eq!(m.rename(&w("\\short"), &w(&format!("\\{}", "b".repeat(86))), false).err(), Some(INVALID));
        m.rename(&w(&format!("\\{long}")), &w("\\tiny"), false).unwrap();
        let (f, _) = m.open(&w("\\tiny"), 0, 0).unwrap();
        m.cleanup_delete(&f, &w("\\tiny"));
        let h = m.publish(f, &w("\\tiny"));
        // SAFETY: as above.
        unsafe { m.retire(h) };
        assert!(m.open(&w("\\tiny"), 0, 0).is_err());
        balanced(&m);
    }

    /// The capped listing drops exactly the names longer than the cap and counts them; v1 lists all.
    #[test]
    fn capped_listing_counts_what_it_leaves_out() {
        let ctx = Ctx::default();
        let flags = OpenFlags { read: true, write: true, ..OpenFlags::default() };
        for (mapping, cap, want, skipped) in [(Mapping::V2, 85, 2, 2), (Mapping::V2, 255, 4, 0), (Mapping::V1, 85, 4, 0)] {
            let fx = fixture(false);
            let m = Mapper::new(Arc::new(fx.vol), false, mapping).with_name_cap(cap);
            for n in ["a".repeat(84), "b".repeat(85), "c".repeat(86), "d".repeat(255)] {
                let (e, fh) = m.fs.create(&ctx, Ino::ROOT, n.as_bytes(), 0o644, flags, true).unwrap();
                m.fs.release(e.attr.ino, fh);
                m.fs.forget(e.attr.ino, 1);
            }
            let (d, _) = m.open(&w("\\"), 0, 0).unwrap();
            let listed = m.readdir_capped(&d).unwrap();
            assert_eq!((listed.len(), m.counts.skipped_long.load(Relaxed)), (want, skipped), "{mapping:?} cap {cap}");
            assert_eq!(m.readdir(&d).unwrap().len(), 4, "the plain listing stays whole");
            let h = m.publish(d, &w("\\"));
            // SAFETY: as above.
            unsafe { m.retire(h) };
        }
    }

    /// v1 is step 2's behaviour: no name check (even when a cap is given), no spelling scan, the whole listing.
    #[test]
    fn v1_checks_no_name_and_scans_nothing() {
        let fx = fixture(false);
        let m = Mapper::new(Arc::new(fx.vol), false, Mapping::V1).with_name_cap(85);
        assert_eq!(m.name_cap(), None);
        create_ok(&m, &"a".repeat(86));
        create_ok(&m, "Mixed");
        assert_eq!(m.stored_path(&w("\\MIXED")).unwrap(), w("\\MIXED"));
        assert_eq!(m.counts.spelling_scanned.load(Relaxed), 0);
        balanced(&m);
    }
}
