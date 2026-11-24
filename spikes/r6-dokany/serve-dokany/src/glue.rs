//! The Dokany glue: the `rd_*` entry points (called from `csrc/dshim.c`, declared in `csrc/dshim.h`)
//! over the shared [`mapping::Mapper`]. Pointers and C types are handled here, and the one thing Dokany
//! asks of a file system that WinFsp's driver does for it: `ZwCreateFile`'s disposition table. Every
//! other decision is the mapping's.

use std::ffi::c_void;
use std::slice;

use mapping::{
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, FILE_WRITE_DATA, FileInfo, INVALID_FILE_ATTRIBUTES,
    Mapper, OpenFile, STATUS_ACCESS_DENIED, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_SHARING_VIOLATION,
    STATUS_SUCCESS, St, finish, guard, nt, wide,
};

// ---- ZwCreateFile's CreateDisposition (kernel values, not Win32's CREATE_NEW and friends) ----
const FILE_SUPERSEDE: u32 = 0;
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_OPEN_IF: u32 = 3;
const FILE_OVERWRITE: u32 = 4;
const FILE_OVERWRITE_IF: u32 = 5;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;
const STATUS_CANNOT_DELETE: i32 = nt(0xC000_0121);

/// The plain struct shared with C (`csrc/dshim.h` `di_info`): same fields as [`FileInfo`].
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct DiInfo {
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

impl From<FileInfo> for DiInfo {
    fn from(i: FileInfo) -> Self {
        Self {
            ino: i.ino,
            attrs: i.attrs,
            nlink: i.nlink,
            size: i.size,
            alloc: i.alloc,
            btime: i.btime,
            atime: i.atime,
            mtime: i.mtime,
            ctime: i.ctime,
        }
    }
}

/// # Safety
/// `ctx` is the `Mapper` pointer given to `ds_mount`, alive until `ds_stop` returned.
unsafe fn mapper<'a>(ctx: *mut c_void) -> &'a Mapper {
    // SAFETY: see above.
    unsafe { &*(ctx as *const Mapper) }
}

/// # Safety
/// `f` is an `OpenFile` handle made by `rd_create`, not yet closed.
unsafe fn file<'a>(f: *mut c_void) -> &'a OpenFile {
    // SAFETY: see above.
    unsafe { Mapper::file(f.cast()) }
}

// ---------------------------------------------------------------- ZwCreateFile

/// Closes an open that was never published (a check after the open failed).
fn discard(m: &Mapper, f: OpenFile, path: &[u16]) {
    let h = m.publish(f, path);
    // SAFETY: just published, retired once.
    unsafe { m.retire(h) };
}

/// The checks that follow a successful open or create: a delete-on-close open of a read-only file or of a
/// directory that isn't empty is refused (NTFS refuses both; Dokany leaves it to the file system).
fn finish_open(m: &Mapper, f: OpenFile, path: &[u16], options: u32, status: i32) -> St<(OpenFile, i32)> {
    if options & FILE_DELETE_ON_CLOSE != 0 {
        let checked = m.getinfo(&f).and_then(|i| {
            if !f.is_dir() && i.attrs & FILE_ATTRIBUTE_READONLY != 0 { Err(STATUS_CANNOT_DELETE) } else { m.candelete(&f) }
        });
        if let Err(st) = checked {
            discard(m, f, path);
            return Err(st);
        }
    }
    Ok((f, status))
}

/// `path` exists with the attribute bits `bits`.
fn open_existing(m: &Mapper, path: &[u16], bits: u32, access: u32, attrs: u32, disposition: u32, options: u32) -> St<(OpenFile, i32)> {
    if disposition == FILE_CREATE {
        return Err(STATUS_OBJECT_NAME_COLLISION); // a failure for FILE_CREATE: Dokany only takes it as "opened" for the three below
    }
    let overwrites = matches!(disposition, FILE_OVERWRITE | FILE_OVERWRITE_IF | FILE_SUPERSEDE);
    if overwrites {
        // An overwrite of a directory is refused, and of a hidden or system file unless the request names those
        // bits (memfs does the same; WinFsp's driver does both before the file system hears of it).
        let hides = bits & FILE_ATTRIBUTE_HIDDEN != 0 && attrs & FILE_ATTRIBUTE_HIDDEN == 0;
        let systems = bits & FILE_ATTRIBUTE_SYSTEM != 0 && attrs & FILE_ATTRIBUTE_SYSTEM == 0;
        if bits & mapping::FILE_ATTRIBUTE_DIRECTORY != 0 || hides || systems {
            return Err(STATUS_ACCESS_DENIED);
        }
    }
    // An overwrite writes: a read-only file refuses it the way it refuses a write open.
    let granted = if overwrites { access | FILE_WRITE_DATA } else { access };
    let (f, _) = m.open(path, options, granted)?;
    if overwrites && let Err(st) = m.overwrite(&f, attrs, disposition == FILE_SUPERSEDE) {
        discard(m, f, path);
        return Err(st);
    }
    // Dokany's marker for "opened an existing file" on these three dispositions.
    let status = if matches!(disposition, FILE_OPEN_IF | FILE_OVERWRITE_IF | FILE_SUPERSEDE) {
        STATUS_OBJECT_NAME_COLLISION
    } else {
        STATUS_SUCCESS
    };
    finish_open(m, f, path, options, status)
}

/// What `ZwCreateFile` decides: open the existing object, or create it, per the disposition. The
/// returned status is STATUS_SUCCESS or the collision marker, never another success.
fn zw_create(m: &Mapper, path: &[u16], access: u32, attrs: u32, disposition: u32, options: u32) -> St<(OpenFile, i32)> {
    let mut retried = false;
    loop {
        match m.stat(path) {
            Ok(bits) => return open_existing(m, path, bits, access, attrs, disposition, options),
            Err(STATUS_OBJECT_NAME_NOT_FOUND) if !matches!(disposition, FILE_OPEN | FILE_OVERWRITE) => {
                match m.create(path, options, attrs) {
                    Ok((f, _)) => return finish_open(m, f, path, options, STATUS_SUCCESS),
                    // Made by someone else between the stat and the create: look again, once.
                    Err(STATUS_OBJECT_NAME_COLLISION) if !retried => retried = true,
                    Err(st) => return Err(st),
                }
            }
            Err(st) => return Err(st),
        }
    }
}

/// # Safety
/// Called from `dshim.c` with valid pointers; `*pfile` is written only when the returned status keeps the open.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_create(
    ctx: *mut c_void,
    path: *const u16,
    access: u32,
    attrs: u32,
    disposition: u32,
    options: u32,
    pfile: *mut *mut c_void,
    is_dir: *mut i32,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, p) = unsafe { (mapper(ctx), wide(path)) };
        match zw_create(m, p, access, attrs, disposition, options) {
            Ok((f, status)) => {
                // SAFETY: valid out-pointers.
                unsafe {
                    *is_dir = i32::from(f.is_dir());
                    *pfile = m.publish(f, p).cast();
                }
                status
            }
            // The collision marker means "opened" to Dokany for these three: a failure must never carry it.
            Err(STATUS_OBJECT_NAME_COLLISION) if matches!(disposition, FILE_OPEN_IF | FILE_OVERWRITE_IF | FILE_SUPERSEDE) => {
                STATUS_SHARING_VIOLATION
            }
            Err(st) => st,
        }
    })
}

// ---------------------------------------------------------------- the rest

/// Only called with `DeletePending`: removes the name the handle was opened by.
///
/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_cleanup(ctx: *mut c_void, f: *mut c_void, path: *const u16) {
    let _ = guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f, p) = unsafe { (mapper(ctx), file(f), wide(path)) };
        m.cleanup_delete(f, p);
        STATUS_SUCCESS
    });
}

/// # Safety
/// `f` came from `rd_create` and is closed exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_close(ctx: *mut c_void, f: *mut c_void) {
    let _ = guard(|| {
        // SAFETY: C contract of the shim; ownership of the handle returns to the mapper.
        unsafe { mapper(ctx).retire(f.cast()) };
        STATUS_SUCCESS
    });
}

/// # Safety
/// Called from `dshim.c`; `buf` holds `len` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_read(ctx: *mut c_void, f: *mut c_void, buf: *mut c_void, offset: u64, len: u32, done: *mut u32) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        // SAFETY: `buf` is `len` bytes owned by Dokany for this call.
        let dst = unsafe { slice::from_raw_parts_mut(buf.cast::<u8>(), len as usize) };
        let (n, st) = m.read(f, offset, dst);
        // SAFETY: valid out-pointer.
        unsafe { *done = n as u32 };
        st
    })
}

/// # Safety
/// Called from `dshim.c`; `buf` holds `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_write(
    ctx: *mut c_void,
    f: *mut c_void,
    buf: *const c_void,
    offset: u64,
    len: u32,
    to_end: i32,
    paging: i32,
    done: *mut u32,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        // SAFETY: `buf` is `len` bytes owned by Dokany for this call.
        let src = unsafe { slice::from_raw_parts(buf.cast::<u8>(), len as usize) };
        finish(m.write(f, src, offset, to_end != 0, paging != 0), |(n, _)| {
            // SAFETY: valid out-pointer.
            unsafe { *done = n };
        })
    })
}

/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_flush(ctx: *mut c_void, f: *mut c_void) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        finish(m.flush(Some(f)), |_| {})
    })
}

/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_getinfo(ctx: *mut c_void, f: *mut c_void, info: *mut DiInfo) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        finish(m.getinfo(f), |i| {
            // SAFETY: valid out-pointer.
            unsafe { *info = i.into() }
        })
    })
}

/// A set of 0 attributes means "no change" (NT's `FILE_BASIC_INFORMATION`); `FILE_ATTRIBUTE_NORMAL` clears.
///
/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_setattrs(ctx: *mut c_void, f: *mut c_void, attrs: u32) -> i32 {
    guard(|| {
        if attrs == 0 {
            return STATUS_SUCCESS;
        }
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        finish(m.setbasic(f, attrs, 0, 0, 0, 0), |_| {})
    })
}

/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_settimes(ctx: *mut c_void, f: *mut c_void, btime: u64, atime: u64, mtime: u64) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        finish(m.setbasic(f, INVALID_FILE_ATTRIBUTES, btime, atime, mtime, 0), |_| {})
    })
}

/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_setsize(ctx: *mut c_void, f: *mut c_void, size: u64, set_alloc: i32) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        finish(m.setsize(f, size, set_alloc != 0), |_| {})
    })
}

/// `DeleteFile` / `DeleteDirectory`: only the check. `pending == 0` withdraws an earlier request, which changed nothing.
///
/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_delete(ctx: *mut c_void, f: *mut c_void, pending: i32) -> i32 {
    guard(|| {
        if pending == 0 {
            return STATUS_SUCCESS;
        }
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        let checked = if f.is_dir() {
            m.candelete(f) // not empty -> STATUS_DIRECTORY_NOT_EMPTY
        } else {
            m.getinfo(f).and_then(|i| if i.attrs & FILE_ATTRIBUTE_READONLY != 0 { Err(STATUS_CANNOT_DELETE) } else { Ok(()) })
        };
        finish(checked, |()| {})
    })
}

/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_rename(ctx: *mut c_void, path: *const u16, newpath: *const u16, replace: i32) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, from, to) = unsafe { (mapper(ctx), wide(path), wide(newpath)) };
        finish(m.rename(from, to, replace != 0), |()| {})
    })
}

/// The C callback `rd_readdir` feeds, see `dshim.h`.
type AddFn = unsafe extern "C" fn(*mut c_void, *const u16, u32, *const DiInfo) -> i32;

/// Lists every name: Dokany's directory call has no marker that a long name could break (WinFsp's has).
///
/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_readdir(ctx: *mut c_void, f: *mut c_void, add: AddFn, add_ctx: *mut c_void) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        let entries = match m.readdir(f) {
            Ok(entries) => entries,
            Err(st) => return st,
        };
        for e in entries {
            let info = DiInfo::from(e.info);
            // SAFETY: `add` and `add_ctx` are the shim's; `name` and `info` live for the call.
            let st = unsafe { add(add_ctx, e.name.as_ptr(), e.name.len() as u32, &info) };
            if st < 0 {
                return st;
            }
        }
        STATUS_SUCCESS
    })
}

/// # Safety
/// Called from `dshim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_volinfo(ctx: *mut c_void, total: *mut u64, free: *mut u64) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let m = unsafe { mapper(ctx) };
        finish(m.volinfo(), |(t, f)| {
            // SAFETY: valid out-pointers.
            unsafe {
                *total = t;
                *free = f;
            }
        })
    })
}
