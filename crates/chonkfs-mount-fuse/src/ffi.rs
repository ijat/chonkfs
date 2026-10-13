//! The C boundary: functions the shim exports to Rust, and the `ck_*`
//! functions Rust exports to the shim (declared in `csrc/chonkfs_fuse.h`).
//!
//! Every `ck_*` function:
//! - runs its body inside [`guard`], so a panic becomes `EIO` instead of
//!   unwinding into C (which would abort the daemon and wedge the mount);
//! - turns its raw pointers into references or slices only for the duration
//!   of the call, and keeps none afterwards;
//! - returns 0 or a positive errno value.
//!
//! The pointer contracts each function relies on are the shim's side of the
//! ABI: `ud` is the session passed to `chonkfs_fuse_new` (alive until
//! `chonkfs_fuse_destroy` returns), byte strings are `(ptr, len)` pairs
//! readable for the call, and out-pointers are writable, properly aligned
//! locals of the calling C function.

// The `ck_*` signatures mirror the C header one to one.
#![allow(clippy::too_many_arguments)]

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};

use chonkfs_vfs::{Ctx, DirEntry, Fh, Ino, VfsError};
use rustix::io::Errno;
use tracing::{error, info, trace_span, warn};

use crate::abi::{
    self, CkAttrReply, CkCtx, CkEntry, CkSetAttr, CkStatfs, XattrAction, attr_out, entry_out,
};
use crate::errno::{errno, unlink_errno};
use crate::session::Session;

/// `ck_dir_add_fn` from the header.
pub(crate) type DirAddFn = unsafe extern "C" fn(
    cookie: *mut c_void,
    name: *const u8,
    len: usize,
    ino: u64,
    mode: u32,
    next: u64,
) -> c_int;

unsafe extern "C" {
    pub(crate) fn chonkfs_fuse_new(
        argc: c_int,
        argv: *mut *mut c_char,
        ud: *mut c_void,
    ) -> *mut c_void;
    pub(crate) fn chonkfs_fuse_mount(se: *mut c_void, mountpoint: *const c_char) -> c_int;
    pub(crate) fn chonkfs_fuse_loop(se: *mut c_void, max_threads: c_uint) -> c_int;
    pub(crate) fn chonkfs_fuse_unmount(se: *mut c_void);
    pub(crate) fn chonkfs_fuse_destroy(se: *mut c_void);
    pub(crate) fn chonkfs_fuse_pkgversion() -> *const c_char;
    pub(crate) fn chonkfs_signals_install(fd: c_int) -> c_int;
    pub(crate) fn chonkfs_signals_restore();
    pub(crate) fn chonkfs_signals_seen() -> c_int;
    pub(crate) fn chonkfs_signals_active() -> c_int;
}

/// What a `ck_*` body fails with: already an errno.
type CkResult = Result<(), Errno>;

/// Runs a callback body: catches panics (→ `EIO`), refuses requests once the
/// session has failed to start, and turns the outcome into a C return value.
/// `op` names the request in its `fuse` trace span (per-request latency
/// profiles, `chonkfs mount --profile`).
fn guard(ud: *mut c_void, op: &'static str, body: impl FnOnce(&Session) -> CkResult) -> c_int {
    let _span = trace_span!("fuse", op).entered();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `ud` is `Arc::as_ptr` of the `Session` that `session::run`
        // passed to `chonkfs_fuse_new`; libfuse hands it back unchanged. `run`
        // holds that `Arc` until `serve` has returned, and `serve` destroys
        // the libfuse session (`FuseSession` drop → `chonkfs_fuse_destroy`)
        // on every path before returning, so no callback can run once the
        // `Session` may be freed. Callbacks only create shared references
        // (`Session` is `Sync`). `as_ref` handles a null pointer.
        let Some(session) = (unsafe { ud.cast::<Session>().as_ref() }) else {
            return Err(Errno::IO);
        };
        if session.refusing() {
            return Err(Errno::IO);
        }
        body(session)
    }));
    match outcome {
        Ok(Ok(())) => 0,
        Ok(Err(e)) => e.raw_os_error(),
        Err(_) => {
            error!("panic in a FUSE callback; replied EIO");
            Errno::IO.raw_os_error()
        }
    }
}

/// Like [`guard`] for callbacks that reply nothing (`forget`, `release`, …).
fn guard_void(ud: *mut c_void, op: &'static str, body: impl FnOnce(&Session)) {
    let _ = guard(ud, op, |s| {
        body(s);
        Ok(())
    });
}

fn vfs(e: VfsError) -> Errno {
    errno(&e)
}

/// The byte string `(ptr, len)`.
///
/// # Safety
/// `ptr` must be readable for `len` bytes for the rest of the call (or may be
/// null when `len` is 0).
unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], Errno> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(Errno::INVAL);
    }
    // SAFETY: non-null and readable for `len` bytes per this function's contract.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// The writable buffer `(ptr, cap)`.
///
/// # Safety
/// `ptr` must be writable for `cap` bytes for the rest of the call and not
/// aliased by anything Rust holds (or may be null when `cap` is 0).
unsafe fn buffer<'a>(ptr: *mut u8, cap: usize) -> Result<&'a mut [u8], Errno> {
    if cap == 0 {
        return Ok(&mut []);
    }
    if ptr.is_null() {
        return Err(Errno::INVAL);
    }
    // SAFETY: non-null, writable and unaliased for `cap` bytes per this
    // function's contract.
    Ok(unsafe { std::slice::from_raw_parts_mut(ptr, cap) })
}

/// Writes `value` through an out-pointer.
///
/// # Safety
/// `ptr` must be null or valid and aligned for writing a `T`.
unsafe fn put<T>(ptr: *mut T, value: T) -> CkResult {
    if ptr.is_null() {
        return Err(Errno::INVAL);
    }
    // SAFETY: non-null, valid and aligned per this function's contract; `T`
    // is a plain-data type, so overwriting needs no drop.
    unsafe { ptr.write(value) };
    Ok(())
}

/// The request context behind `ctx`.
///
/// # Safety
/// `ctx` must be null or point to a readable `CkCtx`.
unsafe fn ctx_in(ctx: *const CkCtx) -> Result<Ctx, Errno> {
    // SAFETY: null or readable per this function's contract.
    let c = unsafe { ctx.as_ref() }.ok_or(Errno::INVAL)?;
    Ok(Ctx {
        uid: c.uid,
        gid: c.gid,
        pid: c.pid,
    })
}

/// An offset from the kernel; negative ones are invalid.
fn offset(off: i64) -> Result<u64, Errno> {
    u64::try_from(off).map_err(|_| Errno::INVAL)
}

/// A handle from the kernel; 0 means "none" (no prior open).
fn fh(raw: u64) -> Option<Fh> {
    (raw != 0).then_some(Fh(raw))
}

fn entry(s: &Session, e: &chonkfs_vfs::Entry, out: *mut CkEntry) -> CkResult {
    let reply = entry_out(e, s.attr_timeout, s.entry_timeout);
    // SAFETY: `out` is the caller's writable `struct ck_entry` (module contract).
    let put_ok = unsafe { put(out, reply) };
    if put_ok.is_err() {
        // The entry can't be delivered: give the reference back.
        s.fs.forget(e.attr.ino, 1);
    }
    put_ok
}

fn attr_reply(s: &Session, a: &chonkfs_vfs::Attr, out: *mut CkAttrReply) -> CkResult {
    let reply = CkAttrReply {
        attr: attr_out(a),
        timeout: s.attr_timeout.as_secs_f64(),
    };
    // SAFETY: `out` is the caller's writable `struct ck_attr_reply` (module contract).
    unsafe { put(out, reply) }
}

/// Copies `data` into the C buffer `(buf, cap)` per the `getxattr` size
/// protocol and reports the length through `len`.
///
/// # Safety
/// As for [`buffer`] and [`put`].
unsafe fn reply_bytes(data: &[u8], buf: *mut u8, cap: usize, len: *mut usize) -> CkResult {
    let (n, copy) = abi::fit(data, cap).ok_or(Errno::RANGE)?;
    if copy {
        // SAFETY: per this function's contract.
        let out = unsafe { buffer(buf, cap) }?;
        out[..n].copy_from_slice(data);
    }
    // SAFETY: per this function's contract.
    unsafe { put(len, n) }
}

// ---- Lifecycle ------------------------------------------------------------

/// Whether `init` should ask for case-insensitive lookups.
///
/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_case_insensitive(ud: *mut c_void) -> c_int {
    let mut yes = false;
    guard_void(ud, "case_insensitive", |s| yes = s.case_insensitive);
    c_int::from(yes)
}

/// FUSE `init`: the session is serving.
///
/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_init(
    ud: *mut c_void,
    capable_darwin: u64,
    want_darwin: u64,
    reply_buf_cleared: c_int,
    case_ok: c_int,
) {
    guard_void(ud, "init", |s| {
        info!(
            capable_darwin = format_args!("{capable_darwin:#x}"),
            want_darwin = format_args!("{want_darwin:#x}"),
            "FUSE init"
        );
        s.init(reply_buf_cleared != 0, case_ok != 0);
    });
}

/// FUSE `destroy`: no kernel references remain.
///
/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_destroy(ud: *mut c_void) {
    // Not through `guard`: a refusing session still has to be destroyed.
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as in `guard`.
        if let Some(s) = unsafe { ud.cast::<Session>().as_ref() } {
            s.destroy();
        }
    }));
    if outcome.is_err() {
        error!("panic while destroying the FUSE session");
    }
}

// ---- Namespace ------------------------------------------------------------

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_lookup(
    ud: *mut c_void,
    parent: u64,
    name: *const u8,
    len: usize,
    out: *mut CkEntry,
) -> c_int {
    guard(ud, "lookup", |s| {
        // SAFETY: module contract: `name` is readable for `len` bytes.
        let name = unsafe { bytes(name, len) }?;
        let e = s.fs.lookup(Ino(parent), name).map_err(vfs)?;
        entry(s, &e, out)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_forget(ud: *mut c_void, ino: u64, count: u64) {
    // Not through `guard`: references must balance even on a refusing session.
    let _span = trace_span!("fuse", op = "forget").entered();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as in `guard`.
        if let Some(s) = unsafe { ud.cast::<Session>().as_ref() } {
            s.fs.forget(Ino(ino), count);
        }
    }));
    if outcome.is_err() {
        error!("panic in FUSE forget");
    }
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_getattr(
    ud: *mut c_void,
    ino: u64,
    fh_raw: u64,
    out: *mut CkAttrReply,
) -> c_int {
    guard(ud, "getattr", |s| {
        let a = s.fs.getattr(Ino(ino), fh(fh_raw)).map_err(vfs)?;
        attr_reply(s, &a, out)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_setattr(
    ud: *mut c_void,
    ctx: *const CkCtx,
    ino: u64,
    fh_raw: u64,
    set: *const CkSetAttr,
    out: *mut CkAttrReply,
) -> c_int {
    guard(ud, "setattr", |s| {
        // SAFETY: module contract: `ctx` points to the caller's `struct ck_ctx`.
        let ctx = unsafe { ctx_in(ctx) }?;
        // SAFETY: module contract: `set` points to the caller's `struct ck_setattr`.
        let raw = unsafe { set.as_ref() }.ok_or(Errno::INVAL)?;
        let changes = abi::setattr_in(raw).map_err(vfs)?;
        let a =
            s.fs.setattr(&ctx, Ino(ino), fh(fh_raw), &changes)
                .map_err(vfs)?;
        attr_reply(s, &a, out)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_readlink(
    ud: *mut c_void,
    ino: u64,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    guard(ud, "readlink", |s| {
        let target = s.fs.readlink(Ino(ino)).map_err(vfs)?;
        if target.len() > cap {
            warn!(
                ino,
                len = target.len(),
                "symlink target longer than the reply buffer"
            );
            return Err(Errno::IO);
        }
        // SAFETY: module contract: `buf` is writable for `cap` bytes.
        let out = unsafe { buffer(buf, cap) }?;
        out[..target.len()].copy_from_slice(&target);
        // SAFETY: module contract: `len` is the caller's writable `size_t`.
        unsafe { put(len, target.len()) }
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_mknod(
    ud: *mut c_void,
    ctx: *const CkCtx,
    parent: u64,
    name: *const u8,
    len: usize,
    mode: u32,
    rdev: u64,
    out: *mut CkEntry,
) -> c_int {
    guard(ud, "mknod", |s| {
        // SAFETY: module contract (context and name).
        let (ctx, name) = unsafe { (ctx_in(ctx)?, bytes(name, len)?) };
        let kind = abi::kind_of(mode).ok_or(Errno::INVAL)?;
        let e =
            s.fs.mknod(&ctx, Ino(parent), name, kind, abi::perm_of(mode), rdev)
                .map_err(vfs)?;
        entry(s, &e, out)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_mkdir(
    ud: *mut c_void,
    ctx: *const CkCtx,
    parent: u64,
    name: *const u8,
    len: usize,
    mode: u32,
    out: *mut CkEntry,
) -> c_int {
    guard(ud, "mkdir", |s| {
        // SAFETY: module contract (context and name).
        let (ctx, name) = unsafe { (ctx_in(ctx)?, bytes(name, len)?) };
        let e =
            s.fs.mkdir(&ctx, Ino(parent), name, abi::perm_of(mode))
                .map_err(vfs)?;
        entry(s, &e, out)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_unlink(
    ud: *mut c_void,
    ctx: *const CkCtx,
    parent: u64,
    name: *const u8,
    len: usize,
) -> c_int {
    guard(ud, "unlink", |s| {
        // SAFETY: module contract (context and name).
        let (ctx, name) = unsafe { (ctx_in(ctx)?, bytes(name, len)?) };
        s.fs.unlink(&ctx, Ino(parent), name)
            .map_err(|e| unlink_errno(&e))
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_rmdir(
    ud: *mut c_void,
    ctx: *const CkCtx,
    parent: u64,
    name: *const u8,
    len: usize,
) -> c_int {
    guard(ud, "rmdir", |s| {
        // SAFETY: module contract (context and name).
        let (ctx, name) = unsafe { (ctx_in(ctx)?, bytes(name, len)?) };
        s.fs.rmdir(&ctx, Ino(parent), name).map_err(vfs)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_symlink(
    ud: *mut c_void,
    ctx: *const CkCtx,
    parent: u64,
    name: *const u8,
    len: usize,
    target: *const u8,
    target_len: usize,
    out: *mut CkEntry,
) -> c_int {
    guard(ud, "symlink", |s| {
        // SAFETY: module contract (context, name and target).
        let (ctx, name, target) =
            unsafe { (ctx_in(ctx)?, bytes(name, len)?, bytes(target, target_len)?) };
        let e = s.fs.symlink(&ctx, Ino(parent), name, target).map_err(vfs)?;
        entry(s, &e, out)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_rename(
    ud: *mut c_void,
    ctx: *const CkCtx,
    parent: u64,
    name: *const u8,
    len: usize,
    new_parent: u64,
    new_name: *const u8,
    new_len: usize,
    flags: u32,
) -> c_int {
    guard(ud, "rename", |s| {
        // SAFETY: module contract (context and both names).
        let (ctx, name, new_name) =
            unsafe { (ctx_in(ctx)?, bytes(name, len)?, bytes(new_name, new_len)?) };
        let flags = abi::rename_flags(flags).map_err(vfs)?;
        s.fs.rename(&ctx, Ino(parent), name, Ino(new_parent), new_name, flags)
            .map_err(vfs)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_link(
    ud: *mut c_void,
    ctx: *const CkCtx,
    ino: u64,
    new_parent: u64,
    new_name: *const u8,
    new_len: usize,
    out: *mut CkEntry,
) -> c_int {
    guard(ud, "link", |s| {
        // SAFETY: module contract (context and name).
        let (ctx, new_name) = unsafe { (ctx_in(ctx)?, bytes(new_name, new_len)?) };
        let e =
            s.fs.link(&ctx, Ino(ino), Ino(new_parent), new_name)
                .map_err(vfs)?;
        entry(s, &e, out)
    })
}

// ---- Files ------------------------------------------------------------------

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_open(
    ud: *mut c_void,
    ctx: *const CkCtx,
    ino: u64,
    flags: i32,
    fh_out: *mut u64,
) -> c_int {
    guard(ud, "open", |s| {
        // SAFETY: module contract (context).
        let ctx = unsafe { ctx_in(ctx) }?;
        let handle =
            s.fs.open(&ctx, Ino(ino), abi::open_flags(flags))
                .map_err(vfs)?;
        // SAFETY: module contract: `fh_out` is the caller's writable `uint64_t`.
        let put_ok = unsafe { put(fh_out, handle.0) };
        if put_ok.is_err() {
            s.fs.release(Ino(ino), handle);
        }
        put_ok
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_create(
    ud: *mut c_void,
    ctx: *const CkCtx,
    parent: u64,
    name: *const u8,
    len: usize,
    mode: u32,
    flags: i32,
    out: *mut CkEntry,
    fh_out: *mut u64,
) -> c_int {
    guard(ud, "create", |s| {
        // SAFETY: module contract (context and name).
        let (ctx, name) = unsafe { (ctx_in(ctx)?, bytes(name, len)?) };
        let (e, handle) =
            s.fs.create(
                &ctx,
                Ino(parent),
                name,
                abi::perm_of(mode),
                abi::open_flags(flags),
                abi::exclusive(flags),
            )
            .map_err(vfs)?;
        // SAFETY: module contract: `fh_out` is the caller's writable `uint64_t`.
        if let Err(err) = unsafe { put(fh_out, handle.0) } {
            s.fs.release(e.attr.ino, handle);
            s.fs.forget(e.attr.ino, 1);
            return Err(err);
        }
        entry(s, &e, out).inspect_err(|_| s.fs.release(e.attr.ino, handle))
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_read(
    ud: *mut c_void,
    ino: u64,
    fh_raw: u64,
    off: i64,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    guard(ud, "read", |s| {
        let size = u32::try_from(cap).map_err(|_| Errno::INVAL)?;
        let data =
            s.fs.read(Ino(ino), fh(fh_raw), offset(off)?, size)
                .map_err(vfs)?;
        if data.len() > cap {
            error!(
                ino,
                got = data.len(),
                cap,
                "read returned more than asked for"
            );
            return Err(Errno::IO);
        }
        // SAFETY: module contract: `buf` is writable for `cap` bytes.
        let out = unsafe { buffer(buf, cap) }?;
        out[..data.len()].copy_from_slice(&data);
        // SAFETY: module contract: `len` is the caller's writable `size_t`.
        unsafe { put(len, data.len()) }
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_write(
    ud: *mut c_void,
    ino: u64,
    fh_raw: u64,
    off: i64,
    data: *const u8,
    len: usize,
    written: *mut usize,
) -> c_int {
    guard(ud, "write", |s| {
        // SAFETY: module contract: `data` is readable for `len` bytes.
        let data = unsafe { bytes(data, len) }?;
        let n =
            s.fs.write(Ino(ino), fh(fh_raw), offset(off)?, data)
                .map_err(vfs)?;
        let n = usize::try_from(n).map_err(|_| Errno::IO)?;
        // SAFETY: module contract: `written` is the caller's writable `size_t`.
        unsafe { put(written, n) }
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_flush(ud: *mut c_void, ino: u64, fh_raw: u64) -> c_int {
    guard(ud, "flush", |s| {
        s.fs.flush(Ino(ino), fh(fh_raw)).map_err(vfs)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_release(ud: *mut c_void, ino: u64, fh_raw: u64) {
    release_like(ud, "release", |s| {
        if let Some(h) = fh(fh_raw) {
            s.fs.release(Ino(ino), h);
        }
    });
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_fsync(ud: *mut c_void, ino: u64, fh_raw: u64, datasync: c_int) -> c_int {
    guard(ud, "fsync", |s| {
        s.fs.fsync(Ino(ino), fh(fh_raw), datasync != 0).map_err(vfs)
    })
}

// ---- Directories ------------------------------------------------------------

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_opendir(
    ud: *mut c_void,
    ctx: *const CkCtx,
    ino: u64,
    fh_out: *mut u64,
) -> c_int {
    guard(ud, "opendir", |s| {
        // SAFETY: module contract (context).
        let ctx = unsafe { ctx_in(ctx) }?;
        let handle = s.fs.opendir(&ctx, Ino(ino)).map_err(vfs)?;
        // SAFETY: module contract: `fh_out` is the caller's writable `uint64_t`.
        let put_ok = unsafe { put(fh_out, handle.0) };
        if put_ok.is_err() {
            s.fs.releasedir(Ino(ino), handle);
        }
        put_ok
    })
}

/// # Safety
/// See the module docs; additionally `add` must be the shim's `dir_add` and
/// `cookie` its `struct dirbuf`, both valid for the call.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_readdir(
    ud: *mut c_void,
    ino: u64,
    fh_raw: u64,
    off: i64,
    add: Option<DirAddFn>,
    cookie: *mut c_void,
) -> c_int {
    guard(ud, "readdir", |s| {
        let add = add.ok_or(Errno::INVAL)?;
        let mut sink = |e: &DirEntry| -> bool {
            let mode = abi::type_bits(e.kind);
            // SAFETY: `add` and `cookie` are the shim's callback and its buffer,
            // valid for this call; `e.name` is readable for its length while
            // `add` copies it.
            unsafe { add(cookie, e.name.as_ptr(), e.name.len(), e.ino.0, mode, e.next) != 0 }
        };
        s.fs.readdir(Ino(ino), fh(fh_raw), offset(off)?, &mut sink)
            .map_err(vfs)
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_releasedir(ud: *mut c_void, ino: u64, fh_raw: u64) {
    release_like(ud, "releasedir", |s| {
        if let Some(h) = fh(fh_raw) {
            s.fs.releasedir(Ino(ino), h);
        }
    });
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_fsyncdir(ud: *mut c_void, ino: u64, fh_raw: u64, datasync: c_int) -> c_int {
    guard(ud, "fsyncdir", |s| {
        s.fs.fsyncdir(Ino(ino), fh(fh_raw), datasync != 0)
            .map_err(vfs)
    })
}

/// Handle bookkeeping that must happen even on a refusing session.
fn release_like(ud: *mut c_void, op: &'static str, body: impl FnOnce(&Session)) {
    let _span = trace_span!("fuse", op).entered();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as in `guard`.
        if let Some(s) = unsafe { ud.cast::<Session>().as_ref() } {
            body(s);
        }
    }));
    if outcome.is_err() {
        error!("panic while releasing a FUSE handle");
    }
}

// ---- Volume -------------------------------------------------------------------

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_statfs(ud: *mut c_void, out: *mut CkStatfs) -> c_int {
    guard(ud, "statfs", |s| {
        let st = s.fs.statfs().map_err(vfs)?;
        // SAFETY: module contract: `out` is the caller's writable `struct ck_statfs`.
        unsafe { put(out, abi::statfs_out(&st)) }
    })
}

// ---- Extended attributes ----------------------------------------------------

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_setxattr(
    ud: *mut c_void,
    ctx: *const CkCtx,
    ino: u64,
    name: *const u8,
    name_len: usize,
    value: *const u8,
    value_len: usize,
    flags: i32,
    position: u32,
) -> c_int {
    guard(ud, "setxattr", |s| {
        // SAFETY: module contract (context, name and value).
        let (ctx, name, value) = unsafe {
            (
                ctx_in(ctx)?,
                bytes(name, name_len)?,
                bytes(value, value_len)?,
            )
        };
        let action = abi::xattr_action(value.len(), flags, position).map_err(vfs)?;
        let inherited = &s.inherited_xattrs;
        if inherited.covers(name) {
            // S4/S6: the overlay answers; sets are also stored in the image.
            return match action {
                XattrAction::Set(mode) => inherited
                    .set(&*s.fs, &ctx, ino, name, value, mode)
                    .map_err(vfs),
                XattrAction::Remove => match inherited.remove(&*s.fs, ino, name) {
                    Ok(()) | Err(VfsError::NoAttribute) => Ok(()),
                    Err(e) => Err(vfs(e)),
                },
            };
        }
        match action {
            XattrAction::Set(mode) => {
                s.fs.setxattr(&ctx, Ino(ino), name, value, mode)
                    .map_err(vfs)
            }
            // D18: a removal of a missing attribute succeeds.
            XattrAction::Remove => match s.fs.removexattr(&ctx, Ino(ino), name) {
                Ok(()) | Err(VfsError::NoAttribute) => Ok(()),
                Err(e) => Err(vfs(e)),
            },
        }
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_getxattr(
    ud: *mut c_void,
    ino: u64,
    name: *const u8,
    name_len: usize,
    position: u32,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    guard(ud, "getxattr", |s| {
        if position != 0 {
            return Err(vfs(VfsError::Unsupported));
        }
        // SAFETY: module contract (name).
        let name = unsafe { bytes(name, name_len) }?;
        let value = s
            .inherited_xattrs
            .getxattr(&*s.fs, ino, name)
            .map_err(vfs)?;
        // SAFETY: module contract: `buf` is writable for `cap` bytes, `len`
        // is the caller's writable `size_t`.
        unsafe { reply_bytes(&value, buf, cap, len) }
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_listxattr(
    ud: *mut c_void,
    ino: u64,
    buf: *mut u8,
    cap: usize,
    len: *mut usize,
) -> c_int {
    guard(ud, "listxattr", |s| {
        let names = s.inherited_xattrs.listxattr(&*s.fs, ino).map_err(vfs)?;
        // SAFETY: module contract: `buf` is writable for `cap` bytes, `len`
        // is the caller's writable `size_t`.
        unsafe { reply_bytes(&abi::xattr_list(&names), buf, cap, len) }
    })
}

/// # Safety
/// See the module docs.
#[unsafe(no_mangle)]
unsafe extern "C" fn ck_removexattr(
    ud: *mut c_void,
    ctx: *const CkCtx,
    ino: u64,
    name: *const u8,
    name_len: usize,
) -> c_int {
    guard(ud, "removexattr", |s| {
        // SAFETY: module contract (context and name).
        let (ctx, name) = unsafe { (ctx_in(ctx)?, bytes(name, name_len)?) };
        if s.inherited_xattrs.covers(name) {
            // S4: only this mount's own value can be removed.
            return s.inherited_xattrs.remove(&*s.fs, ino, name).map_err(vfs);
        }
        s.fs.removexattr(&ctx, Ino(ino), name).map_err(vfs)
    })
}
