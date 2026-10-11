//! C-ABI shim so the libfuse (macFUSE) adapter in fuse_hl.c can drive MemFs.
//! Paths are resolved here; open files carry their inode in fi->fh.

use crate::memfs::{Attr, Kind, MemFs, SetAttr, ROOT};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static FS: OnceLock<MemFs> = OnceLock::new();

pub fn install(fs: MemFs) {
    let _ = FS.set(fs);
}

fn fs() -> &'static MemFs {
    FS.get().unwrap()
}

#[repr(C)]
pub struct BkAttr {
    ino: u64,
    kind: u32, // 0 file, 1 dir, 2 symlink
    mode: u32,
    nlink: u32,
    uid: u32,
    gid: u32,
    size: u64,
    atime: [i64; 2],
    mtime: [i64; 2],
    ctime: [i64; 2],
    crtime: [i64; 2],
}

fn ts(t: SystemTime) -> [i64; 2] {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    [d.as_secs() as i64, d.subsec_nanos() as i64]
}

fn fill(a: &Attr, out: *mut BkAttr) {
    unsafe {
        *out = BkAttr {
            ino: a.ino,
            kind: match a.kind { Kind::File => 0, Kind::Dir => 1, Kind::Symlink => 2 },
            mode: a.mode,
            nlink: a.nlink,
            uid: a.uid,
            gid: a.gid,
            size: a.size,
            atime: ts(a.atime),
            mtime: ts(a.mtime),
            ctime: ts(a.ctime),
            crtime: ts(a.crtime),
        };
    }
}

fn bytes<'a>(p: *const c_char) -> &'a [u8] {
    unsafe { CStr::from_ptr(p) }.to_bytes()
}

fn resolve(path: &[u8]) -> Result<Attr, c_int> {
    let mut a = fs().getattr(ROOT).map_err(|e| e.errno())?;
    for comp in path.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
        a = fs().lookup(a.ino, comp).map_err(|e| e.errno())?;
    }
    Ok(a)
}

/// Splits "/a/b/c" into (inode of "/a/b", "c").
fn parent_of(path: &[u8]) -> Result<(u64, &[u8]), c_int> {
    let i = path.iter().rposition(|&b| b == b'/').ok_or(22)?;
    Ok((resolve(&path[..i])?.ino, &path[i + 1..]))
}

macro_rules! tryc {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return -(e as c_int),
        }
    };
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_getattr(path: *const c_char, out: *mut BkAttr) -> c_int {
    fill(&tryc!(resolve(bytes(path))), out);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_getattr_ino(ino: u64, out: *mut BkAttr) -> c_int {
    fill(&tryc!(fs().getattr(ino).map_err(|e| e.errno())), out);
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_readlink(path: *const c_char, buf: *mut u8, len: usize) -> c_int {
    let a = tryc!(resolve(bytes(path)));
    let t = tryc!(fs().readlink(a.ino).map_err(|e| e.errno()));
    let n = t.len().min(len.saturating_sub(1));
    unsafe {
        std::ptr::copy_nonoverlapping(t.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    0
}

fn create(path: *const c_char, kind: Kind, mode: u32, target: &[u8], out: *mut BkAttr) -> c_int {
    let (dir, name) = tryc!(parent_of(bytes(path)));
    let a = tryc!(fs().create(dir, name, kind, mode, target).map_err(|e| e.errno()));
    if !out.is_null() {
        fill(&a, out);
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_create(path: *const c_char, mode: u32, out: *mut BkAttr) -> c_int {
    create(path, Kind::File, mode, b"", out)
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_mkdir(path: *const c_char, mode: u32) -> c_int {
    create(path, Kind::Dir, mode, b"", std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_symlink(target: *const c_char, path: *const c_char) -> c_int {
    create(path, Kind::Symlink, 0o755, bytes(target), std::ptr::null_mut())
}

fn remove(path: *const c_char, dir_only: bool) -> c_int {
    let (dir, name) = tryc!(parent_of(bytes(path)));
    tryc!(fs().remove(dir, name, Some(dir_only)).map_err(|e| e.errno()));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_unlink(path: *const c_char) -> c_int {
    remove(path, false)
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_rmdir(path: *const c_char) -> c_int {
    remove(path, true)
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_rename(from: *const c_char, to: *const c_char) -> c_int {
    let (fd, fname) = tryc!(parent_of(bytes(from)));
    let (td, tname) = tryc!(parent_of(bytes(to)));
    tryc!(fs().rename(fd, fname, td, tname).map_err(|e| e.errno()));
    0
}

fn setattr(path: *const c_char, sa: SetAttr) -> c_int {
    let a = tryc!(resolve(bytes(path)));
    tryc!(fs().setattr(a.ino, sa).map_err(|e| e.errno()));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_truncate(path: *const c_char, size: u64) -> c_int {
    setattr(path, SetAttr { size: Some(size), ..Default::default() })
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_truncate_ino(ino: u64, size: u64) -> c_int {
    tryc!(fs().setattr(ino, SetAttr { size: Some(size), ..Default::default() }).map_err(|e| e.errno()));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_chmod(path: *const c_char, mode: u32) -> c_int {
    setattr(path, SetAttr { mode: Some(mode), ..Default::default() })
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_chown(path: *const c_char, uid: u32, gid: u32) -> c_int {
    let uid = (uid != u32::MAX).then_some(uid);
    let gid = (gid != u32::MAX).then_some(gid);
    setattr(path, SetAttr { uid, gid, ..Default::default() })
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_utimens(path: *const c_char, a_s: i64, a_ns: i64, m_s: i64, m_ns: i64) -> c_int {
    let t = |s: i64, ns: i64| UNIX_EPOCH + Duration::new(s.max(0) as u64, ns as u32);
    setattr(path, SetAttr { atime: Some(t(a_s, a_ns)), mtime: Some(t(m_s, m_ns)), ..Default::default() })
}

/// Resolves a path to an inode for fi->fh.
#[unsafe(no_mangle)]
pub extern "C" fn bk_open(path: *const c_char, ino: *mut u64) -> c_int {
    let a = tryc!(resolve(bytes(path)));
    unsafe { *ino = a.ino };
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_read(ino: u64, buf: *mut u8, size: usize, off: u64) -> c_int {
    let (d, _) = tryc!(fs().read(ino, off, size).map_err(|e| e.errno()));
    unsafe { std::ptr::copy_nonoverlapping(d.as_ptr(), buf, d.len()) };
    d.len() as c_int
}

#[unsafe(no_mangle)]
pub extern "C" fn bk_write(ino: u64, buf: *const u8, size: usize, off: u64) -> c_int {
    let data = unsafe { std::slice::from_raw_parts(buf, size) };
    tryc!(fs().write(ino, off, data).map_err(|e| e.errno()));
    size as c_int
}

/// Calls `cb(ctx, name, attr)` per entry; stops when cb returns nonzero.
#[unsafe(no_mangle)]
pub extern "C" fn bk_readdir(
    path: *const c_char,
    cb: extern "C" fn(*mut c_void, *const c_char, *const BkAttr) -> c_int,
    ctx: *mut c_void,
) -> c_int {
    let a = tryc!(resolve(bytes(path)));
    let ents = tryc!(fs().readdir(a.ino).map_err(|e| e.errno()));
    let mut name = Vec::with_capacity(256);
    let mut attr = std::mem::MaybeUninit::<BkAttr>::uninit();
    for (n, a) in ents {
        name.clear();
        name.extend_from_slice(&n);
        name.push(0);
        fill(&a, attr.as_mut_ptr());
        if cb(ctx, name.as_ptr() as *const c_char, attr.as_ptr()) != 0 {
            break;
        }
    }
    0
}

unsafe extern "C" {
    fn bakeoff_fuse_main(argc: c_int, argv: *const *const c_char) -> c_int;
}

pub fn run(args: &[String]) -> i32 {
    let c: Vec<std::ffi::CString> = args.iter().map(|a| std::ffi::CString::new(a.as_str()).unwrap()).collect();
    let p: Vec<*const c_char> = c.iter().map(|s| s.as_ptr()).collect();
    unsafe { bakeoff_fuse_main(p.len() as c_int, p.as_ptr()) }
}
