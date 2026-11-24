//! The WinFsp glue: r5's `rs_*` entry points (called from `csrc/shim.c`, declared in `csrc/shim.h`)
//! over the shared [`mapping::Mapper`]. Only pointers and C types are handled here; every
//! decision is the mapping's.

use std::ffi::c_void;
use std::slice;

use mapping::{FileInfo, Mapper, OpenFile, STATUS_SUCCESS, finish, guard, wide};

/// The plain struct shared with C (`csrc/shim.h` `sh_info`): same fields as [`FileInfo`].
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

impl From<FileInfo> for ShInfo {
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
/// `ctx` is the `Mapper` pointer given to `sh_mount`, alive until `sh_stop` returned.
unsafe fn mapper<'a>(ctx: *mut c_void) -> &'a Mapper {
    // SAFETY: see above.
    unsafe { &*(ctx as *const Mapper) }
}

/// # Safety
/// `f` is an `OpenFile` handle made by `rs_open`/`rs_create`, not yet closed.
unsafe fn file<'a>(f: *mut c_void) -> &'a OpenFile {
    // SAFETY: see above.
    unsafe { Mapper::file(f.cast()) }
}

fn put(out: *mut ShInfo, v: FileInfo) {
    // SAFETY: C passes a valid `sh_info` for every call that has an out-parameter.
    unsafe { *out = v.into() }
}

// ---------------------------------------------------------------- exported to C

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_volinfo(ctx: *mut c_void, total: *mut u64, free: *mut u64) -> i32 {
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

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_stat(ctx: *mut c_void, path: *const u16, attrs: *mut u32) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, p) = unsafe { (mapper(ctx), wide(path)) };
        finish(m.stat(p), |a| {
            // SAFETY: valid out-pointer.
            unsafe { *attrs = a }
        })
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
        finish(m.open(p, options, granted), |(f, i)| {
            // SAFETY: valid out-pointer.
            unsafe { *pfile = m.publish(f, p).cast() };
            put(info, i);
        })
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
        finish(m.create(p, options, attrs), |(f, i)| {
            // SAFETY: valid out-pointer.
            unsafe { *pfile = m.publish(f, p).cast() };
            put(info, i);
        })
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
        finish(m.overwrite(f, attrs, replace != 0), |i| put(info, i))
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
        m.cleanup_delete(f, p);
        STATUS_SUCCESS
    });
}

/// # Safety
/// `f` came from `rs_open`/`rs_create` and is closed exactly once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_close(ctx: *mut c_void, f: *mut c_void) {
    let _ = guard(|| {
        // SAFETY: C contract of the shim; ownership of the handle returns to the mapper.
        unsafe { mapper(ctx).retire(f.cast()) };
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
        // SAFETY: `buf` is `len` bytes owned by the layer for this call.
        let dst = unsafe { slice::from_raw_parts_mut(buf.cast::<u8>(), len as usize) };
        let (n, st) = m.read(f, offset, dst);
        // SAFETY: valid out-pointer.
        unsafe { *done = n as u32 };
        st
    })
}

/// # Safety
/// Called from `shim.c`; `buf` holds `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_write(
    ctx: *mut c_void,
    f: *mut c_void,
    buf: *const c_void,
    offset: u64,
    len: u32,
    to_end: i32,
    constrained: i32,
    done: *mut u32,
    info: *mut ShInfo,
) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        // SAFETY: `buf` is `len` bytes owned by the layer for this call.
        let src = unsafe { slice::from_raw_parts(buf.cast::<u8>(), len as usize) };
        finish(m.write(f, src, offset, to_end != 0, constrained != 0), |(n, i)| {
            // SAFETY: valid out-pointer.
            unsafe { *done = n };
            put(info, i);
        })
    })
}

/// A NULL `f` is a volume flush: the core's `fsync` on the root is a commit (README, row F1).
///
/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_flush(ctx: *mut c_void, f: *mut c_void, info: *mut ShInfo) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim; a non-null `f` is an open handle.
        let m = unsafe { mapper(ctx) };
        let f = (!f.is_null()).then(|| unsafe { file(f) });
        finish(m.flush(f), |i| {
            if let Some(i) = i {
                put(info, i);
            }
        })
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_getinfo(ctx: *mut c_void, f: *mut c_void, info: *mut ShInfo) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        finish(m.getinfo(f), |i| put(info, i))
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
        finish(m.setbasic(f, attrs, btime, atime, mtime, ctime), |i| put(info, i))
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
        finish(m.setsize(f, size, set_alloc != 0), |i| put(info, i))
    })
}

/// # Safety
/// Called from `shim.c` with valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_candelete(ctx: *mut c_void, f: *mut c_void) -> i32 {
    guard(|| {
        // SAFETY: C contract of the shim.
        let (m, f) = unsafe { (mapper(ctx), file(f)) };
        finish(m.candelete(f), |()| {})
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
        finish(m.rename(from, to, replace != 0), |()| {})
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
        let entries = match m.readdir_capped(f) {
            Ok(entries) => entries,
            Err(st) => return st,
        };
        for e in entries {
            let info = ShInfo::from(e.info);
            // SAFETY: `add` and `add_ctx` are the shim's; `name` and `info` live for the call.
            let st = unsafe { add(add_ctx, e.name.as_ptr(), e.name.len() as u32, &info) };
            if st < 0 {
                return st;
            }
        }
        STATUS_SUCCESS
    })
}

/// v2's stored spelling for `Open` (see `shim.h`): 1 when `out` holds the stored path (`*units` long, no
/// terminating zero), 0 when WinFsp's own answer stands.
///
/// # Safety
/// Called from `shim.c`; `out` has room for `cap_units` UTF-16 units and `units` is valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rs_normalized(
    ctx: *mut c_void,
    path: *const u16,
    out: *mut u16,
    cap_units: u32,
    units: *mut u32,
) -> i32 {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: C contract of the shim.
        let (m, p) = unsafe { (mapper(ctx), wide(path)) };
        m.stored_path_fitting(p, cap_units as usize)
    }));
    match r {
        Ok(Some(stored)) => {
            // SAFETY: `stored.len() <= cap_units`, the room `out` has; `units` is valid.
            unsafe {
                std::ptr::copy_nonoverlapping(stored.as_ptr(), out, stored.len());
                *units = stored.len() as u32;
            }
            1
        }
        _ => 0,
    }
}
