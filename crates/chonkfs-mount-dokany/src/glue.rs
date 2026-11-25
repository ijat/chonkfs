//! The `cd_*` entry points the C shim calls (declared in `csrc/dokany_shim.h`), over the
//! [`Mapper`]. Pointers and C types are handled here; every decision is the mapping's.
//!
//! Each entry runs its body inside [`guard`], so a Rust panic never unwinds into C or Dokany: it
//! becomes `STATUS_INTERNAL_ERROR`. Dokany calls these from many threads at once; the mapper is
//! `Sync` and keeps its own handle table, and an open file's context is a [`HandleId`], never a
//! pointer, so a stale or doubled close is a failed lookup.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::slice;

use crate::ffi::{AddFn, Info};
use crate::mapping::{
    BasicInfo, CreateRequest, Disposition, HandleId, INVALID_FILE_ATTRIBUTES, Mapper,
    STATUS_INTERNAL_ERROR, STATUS_INVALID_PARAMETER, STATUS_OBJECT_NAME_COLLISION,
    STATUS_OBJECT_NAME_INVALID, STATUS_SUCCESS, St, failure_status,
};

/// The longest path a layer can hand over: a `UNICODE_STRING` holds at most 32,767 units.
const MAX_PATH_UNITS: usize = 32_767;

/// Runs `f`, turning a panic into `STATUS_INTERNAL_ERROR`.
fn guard(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        tracing::error!("a Dokany callback panicked; answered STATUS_INTERNAL_ERROR");
        STATUS_INTERNAL_ERROR
    })
}

/// The status of `r`, after handing a success's value to `ok`.
fn finish<T>(r: St<T>, ok: impl FnOnce(T)) -> i32 {
    match r {
        Ok(v) => {
            ok(v);
            STATUS_SUCCESS
        }
        Err(st) => st,
    }
}

/// The mapper behind `ctx`.
///
/// # Safety
/// `ctx` is null or the `Mapper` pointer given to `cds_mount`, which stays alive until
/// `cds_unmount` returned (no callback runs after that).
unsafe fn mapper<'a>(ctx: *mut c_void) -> Option<&'a Mapper> {
    // SAFETY: see above; a shared reference, as `Mapper` is `Sync`.
    unsafe { ctx.cast::<Mapper>().cast_const().as_ref() }
}

/// The NUL-terminated UTF-16 string at `p`, without its NUL; `None` for null or no NUL within
/// [`MAX_PATH_UNITS`].
///
/// # Safety
/// `p` is null or points to a NUL-terminated UTF-16 string that lives for `'a`.
unsafe fn wide<'a>(p: *const u16) -> Option<&'a [u16]> {
    if p.is_null() {
        return None;
    }
    let mut n = 0usize;
    // SAFETY: the string is NUL-terminated, so every unit up to and including the NUL is
    // readable; the scan stops at the NUL or at the bound.
    while n <= MAX_PATH_UNITS && unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    if n > MAX_PATH_UNITS {
        return None;
    }
    // SAFETY: the `n` units before the NUL were just read.
    Some(unsafe { slice::from_raw_parts(p, n) })
}

/// What Dokany reads as "opened an existing object" for `disposition`.
fn existed_status(disposition: u32) -> i32 {
    match Disposition::from_u32(disposition) {
        Some(Disposition::OpenIf | Disposition::OverwriteIf | Disposition::Supersede) => {
            STATUS_OBJECT_NAME_COLLISION
        }
        _ => STATUS_SUCCESS,
    }
}

/// `ZwCreateFile` after the requester check.
///
/// # Safety
/// Called by the shim: `ctx` as [`mapper`], `path` a NUL-terminated UTF-16 string, `handle` and
/// `is_dir` writable.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn cd_create(
    ctx: *mut c_void,
    path: *const u16,
    access: u32,
    attrs: u32,
    disposition: u32,
    options: u32,
    pid: u32,
    handle: *mut u64,
    is_dir: *mut i32,
) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract, see above.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        // SAFETY: as above.
        let Some(path) = (unsafe { wide(path) }) else {
            return STATUS_OBJECT_NAME_INVALID;
        };
        if handle.is_null() || is_dir.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        let req = CreateRequest {
            path,
            access,
            attrs,
            disposition,
            options,
            pid,
        };
        match m.zw_create(&req) {
            Ok(opened) => {
                // SAFETY: both out-pointers are non-null and writable (the shim's contract).
                unsafe {
                    *handle = opened.handle.0;
                    *is_dir = i32::from(opened.is_dir);
                }
                if opened.existed {
                    existed_status(disposition)
                } else {
                    STATUS_SUCCESS
                }
            }
            Err(st) => failure_status(disposition, st),
        }
    })
}

/// `Cleanup` with `DeletePending`: removes the name the handle is now at.
///
/// # Safety
/// As [`cd_create`].
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_cleanup_delete(ctx: *mut c_void, handle: u64, path: *const u16, pid: u32) {
    let _ = guard(|| {
        // SAFETY: the shim's contract.
        if let (Some(m), Some(path)) = (unsafe { mapper(ctx) }, unsafe { wide(path) }) {
            m.cleanup_delete(HandleId(handle), path, pid);
        }
        STATUS_SUCCESS
    });
}

/// `CloseFile`: gives the handle back; a second close of one id does nothing.
///
/// # Safety
/// As [`cd_create`].
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_close(ctx: *mut c_void, handle: u64) {
    let _ = guard(|| {
        // SAFETY: the shim's contract.
        if let Some(m) = unsafe { mapper(ctx) } {
            m.close(HandleId(handle));
        }
        STATUS_SUCCESS
    });
}

/// # Safety
/// As [`cd_create`]; `buf` holds `len` writable bytes and `done` is writable.
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_read(
    ctx: *mut c_void,
    handle: u64,
    buf: *mut c_void,
    offset: u64,
    len: u32,
    done: *mut u32,
) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if done.is_null() || (buf.is_null() && len > 0) {
            return STATUS_INVALID_PARAMETER;
        }
        let dst: &mut [u8] = if len == 0 {
            &mut []
        } else {
            // SAFETY: `buf` is `len` bytes Dokany owns for this call and nothing else reads
            // or writes during it.
            unsafe { slice::from_raw_parts_mut(buf.cast::<u8>(), len as usize) }
        };
        let (n, st) = m.read(HandleId(handle), offset, dst);
        // SAFETY: non-null and writable; `n` is at most `len`, a `u32`.
        unsafe { *done = u32::try_from(n).unwrap_or(len) };
        st
    })
}

/// # Safety
/// As [`cd_create`]; `buf` holds `len` readable bytes and `done` is writable.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn cd_write(
    ctx: *mut c_void,
    handle: u64,
    buf: *const c_void,
    offset: u64,
    len: u32,
    to_end: i32,
    paging: i32,
    done: *mut u32,
) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if done.is_null() || (buf.is_null() && len > 0) {
            return STATUS_INVALID_PARAMETER;
        }
        let src: &[u8] = if len == 0 {
            &[]
        } else {
            // SAFETY: `buf` is `len` bytes Dokany owns for this call.
            unsafe { slice::from_raw_parts(buf.cast::<u8>(), len as usize) }
        };
        let r = m.write(HandleId(handle), src, offset, to_end != 0, paging != 0);
        finish(r, |(n, _)| {
            // SAFETY: non-null and writable.
            unsafe { *done = n };
        })
    })
}

/// # Safety
/// As [`cd_create`].
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_flush(ctx: *mut c_void, handle: u64) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        finish(m.flush(Some(HandleId(handle))), |()| {})
    })
}

/// # Safety
/// As [`cd_create`]; `info` is writable.
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_getinfo(ctx: *mut c_void, handle: u64, info: *mut Info) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if info.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        finish(m.getinfo(HandleId(handle)), |i| {
            // SAFETY: non-null and writable.
            unsafe { *info = i.into() };
        })
    })
}

/// 0 attributes is "leave them" (NT's `FILE_BASIC_INFORMATION`); `FILE_ATTRIBUTE_NORMAL` clears.
///
/// # Safety
/// As [`cd_create`].
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_setattrs(ctx: *mut c_void, handle: u64, attrs: u32, pid: u32) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        let basic = BasicInfo {
            attrs,
            ..BasicInfo::default()
        };
        finish(m.setbasic(HandleId(handle), &basic, pid), |_| {})
    })
}

/// A zero time is "leave it".
///
/// # Safety
/// As [`cd_create`].
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_settimes(
    ctx: *mut c_void,
    handle: u64,
    btime: u64,
    atime: u64,
    mtime: u64,
    pid: u32,
) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        let basic = BasicInfo {
            attrs: INVALID_FILE_ATTRIBUTES,
            btime,
            atime,
            mtime,
            ctime: 0,
        };
        finish(m.setbasic(HandleId(handle), &basic, pid), |_| {})
    })
}

/// # Safety
/// As [`cd_create`].
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_setsize(
    ctx: *mut c_void,
    handle: u64,
    size: u64,
    set_alloc: i32,
    pid: u32,
) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        finish(
            m.setsize(HandleId(handle), size, set_alloc != 0, pid),
            |_| {},
        )
    })
}

/// `DeleteFile` / `DeleteDirectory`: only the check (a read-only file, a directory that isn't
/// empty, the root). `pending == 0` withdraws an earlier request, which changed nothing.
///
/// # Safety
/// As [`cd_create`].
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_delete(ctx: *mut c_void, handle: u64, pending: i32) -> i32 {
    guard(|| {
        if pending == 0 {
            return STATUS_SUCCESS;
        }
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        finish(m.candelete(HandleId(handle)), |()| {})
    })
}

/// # Safety
/// As [`cd_create`]; both paths are NUL-terminated UTF-16 strings.
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_rename(
    ctx: *mut c_void,
    path: *const u16,
    newpath: *const u16,
    replace: i32,
    pid: u32,
) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        // SAFETY: as above.
        let (Some(from), Some(to)) = (unsafe { wide(path) }, unsafe { wide(newpath) }) else {
            return STATUS_OBJECT_NAME_INVALID;
        };
        finish(m.rename(from, to, replace != 0, pid), |()| {})
    })
}

/// Lists every entry through `add`; a negative answer from `add` stops with that status.
///
/// # Safety
/// As [`cd_create`]; `add` and `add_ctx` are the shim's and valid for the call.
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_readdir(
    ctx: *mut c_void,
    handle: u64,
    add: Option<AddFn>,
    add_ctx: *mut c_void,
) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        let Some(add) = add else {
            return STATUS_INVALID_PARAMETER;
        };
        let entries = match m.readdir(HandleId(handle)) {
            Ok(entries) => entries,
            Err(st) => return st,
        };
        for e in entries {
            let info = Info::from(e.info);
            // A stored name is at most 255 bytes, so its UTF-16 fits `u32`.
            let units = u32::try_from(e.name.len()).unwrap_or(u32::MAX);
            // SAFETY: `add` and `add_ctx` are the shim's; `name` holds `units` units and
            // `info` is a valid `Info`, both alive for the call.
            let st = unsafe { add(add_ctx, e.name.as_ptr(), units, &info) };
            if st < 0 {
                return st;
            }
        }
        STATUS_SUCCESS
    })
}

/// # Safety
/// As [`cd_create`]; `total` and `free` are writable.
#[unsafe(no_mangle)]
unsafe extern "C" fn cd_volinfo(ctx: *mut c_void, total: *mut u64, free: *mut u64) -> i32 {
    guard(|| {
        // SAFETY: the shim's contract.
        let Some(m) = (unsafe { mapper(ctx) }) else {
            return STATUS_INTERNAL_ERROR;
        };
        if total.is_null() || free.is_null() {
            return STATUS_INVALID_PARAMETER;
        }
        finish(m.volume_info(), |(t, f)| {
            // SAFETY: both non-null and writable.
            unsafe {
                *total = t;
                *free = f;
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_becomes_an_internal_error() {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        #[allow(clippy::panic)]
        let st = guard(|| panic!("boom"));
        std::panic::set_hook(prev);
        assert_eq!(st, STATUS_INTERNAL_ERROR);
        assert_eq!(guard(|| 7), 7);
    }

    #[test]
    fn the_existed_marker_is_the_collision_only_for_three_dispositions() {
        for (d, want) in [
            (0, STATUS_OBJECT_NAME_COLLISION), // SUPERSEDE
            (1, STATUS_SUCCESS),               // OPEN
            (2, STATUS_SUCCESS),               // CREATE (never opens an existing one)
            (3, STATUS_OBJECT_NAME_COLLISION), // OPEN_IF
            (4, STATUS_SUCCESS),               // OVERWRITE
            (5, STATUS_OBJECT_NAME_COLLISION), // OVERWRITE_IF
            (9, STATUS_SUCCESS),
        ] {
            assert_eq!(existed_status(d), want, "disposition {d}");
        }
    }

    #[test]
    fn wide_stops_at_the_nul_and_refuses_null() {
        let s: Vec<u16> = "\\a\\b\0junk".encode_utf16().collect();
        // SAFETY: NUL-terminated buffer alive for the call.
        assert_eq!(unsafe { wide(s.as_ptr()) }, Some(&s[..4]));
        // SAFETY: null is allowed.
        assert_eq!(unsafe { wide(std::ptr::null()) }, None);
    }

    #[test]
    fn a_null_context_is_an_internal_error_not_a_crash() {
        let path: Vec<u16> = "\\x\0".encode_utf16().collect();
        let (mut h, mut d) = (0u64, 0i32);
        // SAFETY: null context is handled; the other pointers are valid.
        let st = unsafe {
            cd_create(
                std::ptr::null_mut(),
                path.as_ptr(),
                0,
                0,
                1,
                0,
                1,
                &mut h,
                &mut d,
            )
        };
        assert_eq!(st, STATUS_INTERNAL_ERROR);
        assert_eq!(h, 0);
        let mut done = 0u32;
        // SAFETY: as above.
        let st = unsafe {
            cd_read(
                std::ptr::null_mut(),
                1,
                std::ptr::null_mut(),
                0,
                0,
                &mut done,
            )
        };
        assert_eq!(st, STATUS_INTERNAL_ERROR);
    }
}
