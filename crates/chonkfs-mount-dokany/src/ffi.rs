//! Declarations of the C shim's functions (`csrc/dokany_shim.h`) and of the plain types shared
//! with it. The `cd_*` functions the shim calls back are defined in [`glue`](crate::glue).

use std::ffi::{c_char, c_void};

use crate::mapping::FileInfo;

/// `cds_info`: one file's metadata, the fields of [`FileInfo`].
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Info {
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

impl From<FileInfo> for Info {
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

/// `cds_add_fn`: what `cd_readdir` calls per entry.
pub(crate) type AddFn = unsafe extern "C" fn(*mut c_void, *const u16, u32, *const Info) -> i32;

/// Stages of `cds_load` (`CDS_LOAD_*`).
pub(crate) const LOAD_OK: u32 = 0;
pub(crate) const LOAD_SYSTEM_DIR: u32 = 1;
pub(crate) const LOAD_LIBRARY: u32 = 2;
pub(crate) const LOAD_MODULE_PATH: u32 = 3;
pub(crate) const LOAD_WRONG_PATH: u32 = 4;
pub(crate) const LOAD_SNAPSHOT: u32 = 5;
pub(crate) const LOAD_MODULE_COUNT: u32 = 6;
pub(crate) const LOAD_SYMBOL: u32 = 7;

/// `cds_load_result`.
#[repr(C)]
pub(crate) struct LoadResult {
    pub(crate) stage: u32,
    pub(crate) error: u32,
    pub(crate) modules: u32,
    pub(crate) version: u32,
    pub(crate) driver_version: u32,
    pub(crate) path: [u16; 520],
    pub(crate) symbol: [c_char; 48],
}

impl LoadResult {
    pub(crate) fn new() -> Self {
        Self {
            stage: 0,
            error: 0,
            modules: 0,
            version: 0,
            driver_version: 0,
            path: [0; 520],
            symbol: [0; 48],
        }
    }

    /// The loaded module's path, as far as the shim got.
    pub(crate) fn path(&self) -> String {
        let n = self
            .path
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(self.path.len());
        String::from_utf16_lossy(&self.path[..n])
    }

    /// The missing function's name.
    pub(crate) fn symbol(&self) -> String {
        let bytes: Vec<u8> = self
            .symbol
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c.to_ne_bytes()[0])
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// `cds_session`: opaque, owned by the shim between `cds_mount` and `cds_unmount`.
#[repr(C)]
pub(crate) struct Session {
    _private: [u8; 0],
}

unsafe extern "C" {
    pub(crate) fn cds_load(out: *mut LoadResult) -> u32;
    pub(crate) fn cds_mount(
        ctx: *mut c_void,
        letter: u16,
        case_sensitive: i32,
        read_only: i32,
        out: *mut *mut Session,
    ) -> i32;
    pub(crate) fn cds_closed(s: *mut Session) -> i32;
    pub(crate) fn cds_unmount(s: *mut Session);
    pub(crate) fn cds_remove_mount_point(letter: u16) -> i32;
    pub(crate) fn cds_mount_code_name(code: i32) -> *const c_char;
    pub(crate) fn cds_console_attach();
    pub(crate) fn cds_console_release();
    pub(crate) fn cds_console_requested() -> i32;
    #[cfg(test)]
    pub(crate) fn cds_requester_decision_for_test(requester: *const u16, owner: *const u16) -> i32;
    #[cfg(test)]
    pub(crate) fn cds_token_decision_for_test(kind: i32) -> i32;
}
