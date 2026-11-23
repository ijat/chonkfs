//! Maps WinFsp's path-and-handle callbacks (arriving through `csrc/shim.c`) onto
//! [`chonkfs_vfs::Filesystem`].
//!
//! WinFsp names files by full path and hands a context pointer back on every call; the
//! core wants inodes, handles and lookup references. A path is walked with `lookup`
//! from `Ino::ROOT`; every intermediate reference is given back at once, and the one
//! on the final inode lives in the [`OpenFile`] until `Close` (one `forget` per `lookup`).

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};

use chonkfs_core::{MAX_IO, Volume};
use chonkfs_vfs::{
    Attr, Ctx, Fh, FileKind, Filesystem, Ino, OpenFlags, RenameFlags, SetAttr, TimeSet, Timestamp,
    VfsError,
};

// ---- NTSTATUS values (i32 as C's LONG) ----
const fn nt(code: u32) -> i32 {
    code as i32
}
const STATUS_SUCCESS: i32 = 0;
const STATUS_NOT_SUPPORTED: i32 = nt(0xC000_00BB);
const STATUS_END_OF_FILE: i32 = nt(0xC000_0011);
const STATUS_INVALID_HANDLE: i32 = nt(0xC000_0008);
const STATUS_INVALID_PARAMETER: i32 = nt(0xC000_000D);
const STATUS_ACCESS_DENIED: i32 = nt(0xC000_0022);
const STATUS_OBJECT_NAME_INVALID: i32 = nt(0xC000_0033);
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = nt(0xC000_0034);
const STATUS_OBJECT_NAME_COLLISION: i32 = nt(0xC000_0035);
const STATUS_OBJECT_PATH_NOT_FOUND: i32 = nt(0xC000_003A);
const STATUS_SHARING_VIOLATION: i32 = nt(0xC000_0043);
const STATUS_DISK_FULL: i32 = nt(0xC000_007F);
const STATUS_UNEXPECTED_IO_ERROR: i32 = nt(0xC000_00E9);
const STATUS_INTERNAL_ERROR: i32 = nt(0xC000_00E5);
const STATUS_DIRECTORY_NOT_EMPTY: i32 = nt(0xC000_0101);
const STATUS_NOT_A_DIRECTORY: i32 = nt(0xC000_0103);
const STATUS_FILE_INVALID: i32 = nt(0xC000_0098);
const STATUS_FILE_IS_A_DIRECTORY: i32 = nt(0xC000_00BA);
const STATUS_TOO_MANY_LINKS: i32 = nt(0xC000_0265);
const STATUS_MEDIA_WRITE_PROTECTED: i32 = nt(0xC000_00A2);
const STATUS_EA_TOO_LARGE: i32 = nt(0xC000_0050);
const STATUS_NOT_FOUND: i32 = nt(0xC000_0225);
const STATUS_FILE_TOO_LARGE: i32 = nt(0xC000_0904);

// ---- CreateOptions / access / attribute bits ----
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_WRITE_DATA: u32 = 0x2;
const FILE_APPEND_DATA: u32 = 0x4;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
/// The core keeps BSD file flags opaque (`Attr::flags`); the three user flags macOS's own SMB mapping
/// uses for the DOS bits are the home of READONLY, HIDDEN and SYSTEM.
const UF_SYSTEM: u32 = 0x80;
const UF_READONLY: u32 = 0x1000;
const UF_HIDDEN: u32 = 0x8000;
/// DOS ARCHIVE is the opposite of BSD SF_ARCHIVED ("has been archived"): a new file starts with ARCHIVE set.
const SF_ARCHIVED: u32 = 0x1_0000;
const ALLOCATION_UNIT: u64 = 4096;
/// Seconds between 1601-01-01 (FILETIME) and 1970-01-01 (the core's clock).
const EPOCH_DIFF: i64 = 11_644_473_600;

/// VfsError to NTSTATUS: the table the README's Mapping section prints.
pub fn status_of(e: &VfsError) -> i32 {
    match e {
        VfsError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        VfsError::Exists => STATUS_OBJECT_NAME_COLLISION,
        VfsError::NotDir => STATUS_NOT_A_DIRECTORY,
        VfsError::IsDir => STATUS_FILE_IS_A_DIRECTORY,
        VfsError::NotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        VfsError::NameTooLong | VfsError::InvalidName => STATUS_OBJECT_NAME_INVALID,
        VfsError::InvalidArgument => STATUS_INVALID_PARAMETER,
        VfsError::NoSpace => STATUS_DISK_FULL,
        VfsError::ReadOnly => STATUS_MEDIA_WRITE_PROTECTED,
        VfsError::PermissionDenied | VfsError::NotPermitted => STATUS_ACCESS_DENIED,
        VfsError::NoAttribute => STATUS_NOT_FOUND,
        VfsError::AttributeTooLarge => STATUS_EA_TOO_LARGE,
        VfsError::TooManyLinks => STATUS_TOO_MANY_LINKS,
        VfsError::FileTooLarge => STATUS_FILE_TOO_LARGE,
        VfsError::Unsupported => STATUS_NOT_SUPPORTED,
        VfsError::Busy => STATUS_SHARING_VIOLATION,
        VfsError::Stale => STATUS_FILE_INVALID,
        VfsError::BadHandle => STATUS_INVALID_HANDLE,
        VfsError::Io(_) => STATUS_UNEXPECTED_IO_ERROR,
    }
}

type St<T> = Result<T, i32>;

fn vfs<T>(r: chonkfs_vfs::Result<T>) -> St<T> {
    r.map_err(|e| status_of(&e))
}

// ---- time ----
fn to_filetime(t: Timestamp) -> u64 {
    let v = i128::from(t.secs + EPOCH_DIFF) * 10_000_000 + i128::from(t.nanos / 100);
    v.clamp(0, i128::from(u64::MAX)) as u64
}

fn from_filetime(ft: u64) -> Timestamp {
    Timestamp {
        secs: (ft / 10_000_000) as i64 - EPOCH_DIFF,
        nanos: ((ft % 10_000_000) * 100) as u32,
    }
}

/// A "leave it alone" time from WinFsp (0, or all ones).
fn time_arg(ft: u64) -> Option<Timestamp> {
    (ft != 0 && ft != u64::MAX).then(|| from_filetime(ft))
}

// ---- the plain struct shared with C (csrc/shim.h) ----
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct ShInfo {
    ino: u64,
    attrs: u32,
    nlink: u32,
    size: u64,
    alloc: u64,
    btime: u64,
    atime: u64,
    mtime: u64,
    ctime: u64,
}

/// The flag bits that stand for DOS attributes.
const DOS_FLAGS: u32 = UF_READONLY | UF_HIDDEN | UF_SYSTEM | SF_ARCHIVED;

/// DOS attribute bits the core can hold, as BSD flags. `explicit`: an attribute set
/// (SetBasicInfo) without ARCHIVE clears it; a create always starts with ARCHIVE set, as NTFS does.
fn flags_of(attrs: u32, explicit: bool) -> u32 {
    (if attrs & FILE_ATTRIBUTE_READONLY != 0 { UF_READONLY } else { 0 })
        | (if attrs & FILE_ATTRIBUTE_HIDDEN != 0 { UF_HIDDEN } else { 0 })
        | (if attrs & FILE_ATTRIBUTE_SYSTEM != 0 { UF_SYSTEM } else { 0 })
        | (if explicit && attrs & FILE_ATTRIBUTE_ARCHIVE == 0 { SF_ARCHIVED } else { 0 })
}

/// A file reports ARCHIVE until an attribute set drops it, then NORMAL when no other bit is left, as NTFS
/// does (winfsp-tests create_fileattr_test, setfileinfo_test). READONLY, HIDDEN and SYSTEM come from the
/// flags; TEMPORARY and the rest have no home.
fn attr_bits(a: &Attr) -> u32 {
    if a.kind == FileKind::Dir {
        return FILE_ATTRIBUTE_DIRECTORY | dos_bits(a.flags);
    }
    let bits = dos_bits(a.flags) | (if a.flags & SF_ARCHIVED == 0 { FILE_ATTRIBUTE_ARCHIVE } else { 0 });
    if bits == 0 { FILE_ATTRIBUTE_NORMAL } else { bits }
}

fn dos_bits(flags: u32) -> u32 {
    (if flags & UF_READONLY != 0 { FILE_ATTRIBUTE_READONLY } else { 0 })
        | (if flags & UF_HIDDEN != 0 { FILE_ATTRIBUTE_HIDDEN } else { 0 })
        | (if flags & UF_SYSTEM != 0 { FILE_ATTRIBUTE_SYSTEM } else { 0 })
}

fn sh_info(a: &Attr) -> ShInfo {
    let is_dir = a.kind == FileKind::Dir;
    ShInfo {
        ino: a.ino.0,
        attrs: attr_bits(a),
        nlink: a.nlink,
        // The core reports a directory's entry count as its size; Windows wants 0.
        size: if is_dir { 0 } else { a.size },
        alloc: if is_dir { 0 } else { a.size.div_ceil(ALLOCATION_UNIT) * ALLOCATION_UNIT },
        btime: to_filetime(a.btime),
        atime: to_filetime(a.atime),
        mtime: to_filetime(a.mtime),
        ctime: to_filetime(a.ctime),
    }
}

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
}

pub struct Mapper {
    fs: Arc<Volume>,
    ctx: Ctx,
    trace: bool,
    pub counts: Counts,
    /// Open handles by box address, with the path they were opened by (leftovers print at exit).
    live: Mutex<HashMap<usize, String>>,
}

/// What WinFsp's `FileContext` points at (through the C `File` wrapper).
struct OpenFile {
    ino: Ino,
    fh: Fh,
    dir: bool,
    /// Whether this handle holds a lookup reference on `ino` (the root has none).
    owned: bool,
}

/// An inode with one lookup reference taken (unless it is the root), given back on drop.
struct Node<'a> {
    m: &'a Mapper,
    ino: Ino,
    attr: Attr,
    owned: bool,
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

fn components(path: &[u16]) -> St<Vec<Vec<u8>>> {
    path.split(|&c| c == u16::from(b'\\'))
        .filter(|c| !c.is_empty())
        .map(|c| String::from_utf16(c).map(String::into_bytes).map_err(|_| STATUS_OBJECT_NAME_INVALID))
        .collect()
}

/// # Safety
/// `p` points at a NUL-terminated UTF-16 string.
unsafe fn wide<'a>(p: *const u16) -> &'a [u16] {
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
    pub fn new(fs: Arc<Volume>, trace: bool) -> Self {
        Self { fs, ctx: Ctx::default(), trace, counts: Counts::default(), live: Mutex::default() }
    }

    fn lookup(&self, parent: Ino, name: &[u8]) -> chonkfs_vfs::Result<chonkfs_vfs::Entry> {
        let e = self.fs.lookup(parent, name)?;
        self.counted();
        Ok(e)
    }

    /// Counts a reference the core just handed out (`lookup`, `create`, `mkdir`).
    fn counted(&self) {
        self.counts.lookups.fetch_add(1, Relaxed);
        self.counts.held.fetch_add(1, Relaxed);
    }

    fn forget(&self, ino: Ino) {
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

    fn root(&self) -> St<Node<'_>> {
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

    fn track(&self, boxed: *mut c_void, path: &[u16]) {
        self.live
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(boxed as usize, String::from_utf16_lossy(path));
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

    /// Closes the handles WinFsp never delivered a `Close` for (the kernel keeps cached file
    /// objects until the volume goes away, and the dispatcher is already stopped by then), so
    /// the core sees every `release` and `forget`. Returns their paths.
    ///
    /// # Safety
    /// No callback may run any more (the dispatcher is stopped).
    pub unsafe fn close_leftovers(&self) -> Vec<String> {
        let live = std::mem::take(&mut *self.live.lock().unwrap_or_else(PoisonError::into_inner));
        let mut paths = Vec::with_capacity(live.len());
        for (addr, path) in live {
            // SAFETY: `addr` is a box `rs_open`/`rs_create` handed out that `rs_close` never took
            // back (it would have removed it from `live`); callers guarantee nobody else uses it.
            self.close_file(unsafe { Box::from_raw(addr as *mut OpenFile) });
            paths.push(path);
        }
        paths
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

    fn size_of(&self, f: &OpenFile) -> St<u64> {
        Ok(vfs(self.fs.getattr(f.ino, Some(f.fh)))?.size)
    }

    fn info_of(&self, f: &OpenFile) -> St<ShInfo> {
        Ok(sh_info(&vfs(self.fs.getattr(f.ino, Some(f.fh)))?))
    }
}

fn guard(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(STATUS_INTERNAL_ERROR)
}

/// # Safety
/// `ctx` is the `Mapper` pointer given to `sh_mount`, alive until `sh_stop` returned.
unsafe fn mapper<'a>(ctx: *mut c_void) -> &'a Mapper {
    // SAFETY: see above.
    unsafe { &*(ctx as *const Mapper) }
}

/// # Safety
/// `f` is an `OpenFile` box made by `rs_open`/`rs_create`, not yet closed.
unsafe fn file<'a>(f: *mut c_void) -> &'a OpenFile {
    // SAFETY: see above.
    unsafe { &*(f as *const OpenFile) }
}

fn put(out: *mut ShInfo, v: ShInfo) {
    // SAFETY: C passes a valid `sh_info` for every call that has an out-parameter.
    unsafe { *out = v }
}

// ---------------------------------------------------------------- exported to C

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_volinfo(ctx: *mut c_void, total: *mut u64, free: *mut u64) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let m = unsafe { mapper(ctx) };
        let r = vfs(m.fs.statfs()).map(|s| {
            let unit = u64::from(s.block_size);
            // SAFETY: valid out-pointers.
            unsafe {
                *total = s.blocks.saturating_mul(unit);
                *free = s.blocks_avail.saturating_mul(unit);
            }
        });
        m.log("volinfo", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_stat(ctx: *mut c_void, path: *const u16, attrs: *mut u32) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, p) = unsafe { (mapper(ctx), wide(path)) };
        let r = m.resolve(p).map(|n| {
            // SAFETY: valid out-pointer.
            unsafe { *attrs = attr_bits(&n.attr) }
        });
        m.log("stat", Some(p), r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_open(
    ctx: *mut c_void,
    path: *const u16,
    options: u32,
    granted: u32,
    pfile: *mut *mut c_void,
    info: *mut ShInfo,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, p) = unsafe { (mapper(ctx), wide(path)) };
        let r = m.resolve(p).and_then(|n| m.open_node(n, options, granted)).map(|(f, attr)| {
            // SAFETY: valid out-pointers.
            unsafe { *pfile = Box::into_raw(Box::new(f)).cast() };
            m.track(unsafe { *pfile }, p);
            if m.trace {
                // SAFETY: just written.
                eprintln!("cb open box={:p}", unsafe { *pfile });
            }
            put(info, sh_info(&attr));
        });
        m.log("open", Some(p), r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_create(
    ctx: *mut c_void,
    path: *const u16,
    options: u32,
    attrs: u32,
    pfile: *mut *mut c_void,
    info: *mut ShInfo,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, p) = unsafe { (mapper(ctx), wide(path)) };
        let r = m
            .create_node(p, options)
            .and_then(|(f, attr)| match flags_of(attrs, false) {
                0 => Ok((f, attr)),
                flags => {
                    let set = SetAttr { flags: Some(flags), ..SetAttr::default() };
                    vfs(m.fs.setattr(&m.ctx, f.ino, Some(f.fh), &set)).map(|a| (f, a))
                }
            })
            .map(|(f, attr)| {
            // SAFETY: valid out-pointers.
            unsafe { *pfile = Box::into_raw(Box::new(f)).cast() };
            m.track(unsafe { *pfile }, p);
            put(info, sh_info(&attr));
        });
        m.log("create", Some(p), r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_overwrite(
    ctx: *mut c_void,
    f: *mut c_void,
    attrs: u32,
    replace: i32,
    info: *mut ShInfo,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        // NTFS: a supersede (replace) drops the old DOS bits, an overwrite keeps them; the given bits are
        // added either way, and ARCHIVE is set again by the write.
        let cur = vfs(m.fs.getattr(f.ino, Some(f.fh))).map(|a| a.flags).unwrap_or(0);
        let kept = if replace != 0 { 0 } else { cur & (UF_READONLY | UF_HIDDEN | UF_SYSTEM) };
        let flags = (cur & !DOS_FLAGS) | kept | flags_of(attrs, false);
        let set = SetAttr { size: Some(0), flags: Some(flags), ..SetAttr::default() };
        let r = vfs(m.fs.setattr(&m.ctx, f.ino, Some(f.fh), &set)).map(|a| put(info, sh_info(&a)));
        m.log("overwrite", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// Only called for a delete (`FspCleanupDelete`): removes the name the handle was opened by.
///
/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_cleanup(ctx: *mut c_void, f: *mut c_void, path: *const u16, _flags: u32) {
    let _ = guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f, p) = unsafe { (mapper(ctx), file(f), wide(path)) };
        let r = m.resolve_parent(p).and_then(|(parent, name)| {
            if f.dir {
                vfs(m.fs.rmdir(&m.ctx, parent.ino, &name))
            } else {
                vfs(m.fs.unlink(&m.ctx, parent.ino, &name))
            }
        });
        m.log("cleanup-delete", Some(p), r.err().unwrap_or(STATUS_SUCCESS))
    });
}

/// # Safety
/// `f` came from `rs_open`/`rs_create` and is closed exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_close(ctx: *mut c_void, f: *mut c_void) {
    let _ = guard(|| {
        // SAFETY: C contract of the shim; ownership of the box returns here.
        let m = unsafe { mapper(ctx) };
        if m.trace {
            eprintln!("cb close box={f:p}");
        }
        m.live.lock().unwrap_or_else(PoisonError::into_inner).remove(&(f as usize));
        // SAFETY: as above.
        m.close_file(unsafe { Box::from_raw(f.cast::<OpenFile>()) });
        STATUS_SUCCESS
    });
}

/// # Safety
/// Called from `shim.c`; `buf` holds `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_read(
    ctx: *mut c_void,
    f: *mut c_void,
    buf: *mut c_void,
    offset: u64,
    len: u32,
    done: *mut u32,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        // SAFETY: `buf` is `len` bytes owned by WinFsp for this call.
        let dst = unsafe { slice::from_raw_parts_mut(buf.cast::<u8>(), len as usize) };
        let mut total = 0usize;
        let mut st = STATUS_SUCCESS;
        while total < dst.len() {
            let want = (dst.len() - total).min(MAX_IO) as u32;
            match m.fs.read(f.ino, Some(f.fh), offset + total as u64, want) {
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
        // SAFETY: valid out-pointer.
        unsafe { *done = total as u32 };
        if st == STATUS_END_OF_FILE && !m.trace { st } else { m.log("read", None, st) }
    })
}

/// # Safety
/// Called from `shim.c`; `buf` holds `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_write(
    ctx: *mut c_void,
    f: *mut c_void,
    buf: *const c_void,
    mut offset: u64,
    len: u32,
    to_end: i32,
    constrained: i32,
    done: *mut u32,
    info: *mut ShInfo,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        // SAFETY: `buf` is `len` bytes owned by WinFsp for this call.
        let mut src = unsafe { slice::from_raw_parts(buf.cast::<u8>(), len as usize) };
        let r = (|| -> St<()> {
            if constrained != 0 {
                // Paging I/O never extends the file.
                let size = m.size_of(f)?;
                if offset >= size {
                    // SAFETY: valid out-pointer.
                    unsafe { *done = 0 };
                    return Ok(());
                }
                src = &src[..src.len().min((size - offset) as usize)];
            } else if to_end != 0 {
                offset = m.size_of(f)?;
            }
            let mut written = 0usize;
            while written < src.len() {
                let chunk = &src[written..(written + MAX_IO).min(src.len())];
                let n = vfs(m.fs.write(f.ino, Some(f.fh), offset + written as u64, chunk))? as usize;
                if n == 0 {
                    return Err(STATUS_UNEXPECTED_IO_ERROR);
                }
                written += n;
            }
            // SAFETY: valid out-pointer.
            unsafe { *done = written as u32 };
            Ok(())
        })();
        let r = r.and_then(|()| m.info_of(f)).map(|i| put(info, i));
        m.log("write", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// A NULL `f` is a volume flush: the core's `fsync` on the root is a commit (README, row F1).
///
/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_flush(ctx: *mut c_void, f: *mut c_void, info: *mut ShInfo) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let m = unsafe { mapper(ctx) };
        let r = if f.is_null() {
            m.counts.volume_flushes.fetch_add(1, Relaxed);
            eprintln!("flush: volume -> fsync(root)");
            vfs(m.fs.fsync(Ino::ROOT, None, false))
        } else {
            // SAFETY: non-null, see `file`.
            let f = unsafe { file(f) };
            m.counts.fsyncs.fetch_add(1, Relaxed);
            eprintln!("flush: ino={} -> {}", f.ino.0, if f.dir { "fsyncdir" } else { "fsync" });
            let r = if f.dir {
                m.fs.fsyncdir(f.ino, Some(f.fh), false)
            } else {
                m.fs.fsync(f.ino, Some(f.fh), false)
            };
            vfs(r).and_then(|()| m.info_of(f)).map(|i| put(info, i))
        };
        m.log("flush", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_getinfo(ctx: *mut c_void, f: *mut c_void, info: *mut ShInfo) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        let r = m.info_of(f).map(|i| put(info, i));
        m.log("getinfo", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_setbasic(
    ctx: *mut c_void,
    f: *mut c_void,
    attrs: u32,
    btime: u64,
    atime: u64,
    mtime: u64,
    ctime: u64,
    info: *mut ShInfo,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        let flags = (attrs != INVALID_FILE_ATTRIBUTES).then(|| {
            // The three user flags are replaced, every other BSD flag stays.
            let cur = vfs(m.fs.getattr(f.ino, Some(f.fh))).map(|a| a.flags).unwrap_or(0);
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
            m.info_of(f)
        } else {
            vfs(m.fs.setattr(&m.ctx, f.ino, Some(f.fh), &set)).map(|a| sh_info(&a))
        }
        .map(|i| put(info, i));
        m.log("setbasic", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_setsize(
    ctx: *mut c_void,
    f: *mut c_void,
    size: u64,
    set_alloc: i32,
    info: *mut ShInfo,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        let r = (|| -> St<ShInfo> {
            // An allocation size only matters when it cuts the file; the core allocates itself.
            if set_alloc != 0 && size >= m.size_of(f)? {
                return m.info_of(f);
            }
            let set = SetAttr { size: Some(size), ..SetAttr::default() };
            Ok(sh_info(&vfs(m.fs.setattr(&m.ctx, f.ino, Some(f.fh), &set))?))
        })()
        .map(|i| put(info, i));
        m.log("setsize", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_candelete(ctx: *mut c_void, f: *mut c_void) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        let r = (|| -> St<()> {
            if !f.dir {
                return Ok(());
            }
            let mut real = 0;
            vfs(m.fs.readdir(f.ino, Some(f.fh), 0, &mut |e| {
                if e.name != b"." && e.name != b".." {
                    real += 1;
                }
                real == 0 // stop at the first real entry
            }))?;
            if real > 0 { Err(STATUS_DIRECTORY_NOT_EMPTY) } else { Ok(()) }
        })();
        m.log("candelete", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_rename(
    ctx: *mut c_void,
    _f: *mut c_void,
    path: *const u16,
    newpath: *const u16,
    replace: i32,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, from, to) = unsafe { (mapper(ctx), wide(path), wide(newpath)) };
        let r = (|| -> St<()> {
            let (op, oname) = m.resolve_parent(from)?;
            let (np, nname) = m.resolve_parent(to)?;
            // Windows asks for ReplaceIfExists = FALSE when a name only changes case or
            // normalization (`foo` -> `Foo`) and expects success: the destination is the
            // source itself, which the core's `no_replace` would call `Exists`.
            let same = m.same_inode((op.ino, &oname), (np.ino, &nname));
            // NTFS never replaces a directory, whatever ReplaceIfExists says (winfsp-tests rename_test);
            // POSIX rename may replace an empty one, so the core would say yes.
            if replace != 0 && !same && m.is_dir_at(np.ino, &nname) {
                return Err(STATUS_ACCESS_DENIED);
            }
            let flags = RenameFlags { no_replace: replace == 0 && !same, exchange: false };
            vfs(m.fs.rename(&m.ctx, op.ino, &oname, np.ino, &nname, flags))
        })();
        m.log("rename", Some(from), r.err().unwrap_or(STATUS_SUCCESS))
    })
}

/// The C callback `rs_readdir` feeds, see `shim.h`.
type AddFn = unsafe extern "C" fn(*mut c_void, *const u16, u32, *const ShInfo) -> i32;

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_readdir(
    ctx: *mut c_void,
    f: *mut c_void,
    add: AddFn,
    add_ctx: *mut c_void,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        let r = (|| -> St<()> {
            // Collect first, then ask for attributes: no core call nests inside the sink.
            let mut entries = Vec::new();
            vfs(m.fs.readdir(f.ino, Some(f.fh), 0, &mut |e| {
                entries.push(e.clone());
                true
            }))?;
            for e in entries {
                // Only a non-root directory lists "." and ".." (as memfs does).
                if (e.name == b"." || e.name == b"..") && f.ino == Ino::ROOT {
                    continue;
                }
                let Ok(attr) = m.fs.getattr(e.ino, None) else { continue }; // removed meanwhile
                let name: Vec<u16> = String::from_utf8_lossy(&e.name).encode_utf16().collect();
                let info = sh_info(&attr);
                // SAFETY: `add` and `add_ctx` are the shim's; `name` and `info` live for the call.
                let st = unsafe { add(add_ctx, name.as_ptr(), name.len() as u32, &info) };
                if st < 0 {
                    return Err(st);
                }
            }
            Ok(())
        })();
        m.log("readdir", None, r.err().unwrap_or(STATUS_SUCCESS))
    })
}
