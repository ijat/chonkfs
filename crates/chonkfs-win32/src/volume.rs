//! What the volume under a path can hold.
//!
//! Why it exists: the CLI refuses an image whose `<image>:Zone.Identifier`
//! stream can't be read (M6 D9), but a volume without named streams (FAT,
//! exFAT: a USB stick) can't carry that mark at all, and opening the stream
//! there fails with an error that is not "not found". Telling the two apart
//! takes the volume's file system flags.
//!
//! And the free space of the volume an image lives on: a mounted chonkfs drive
//! reports it as its own free space (what Explorer checks before it copies a
//! file in), since an image grows into it.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
    GetVolumeInformationW, GetVolumePathNameW,
};
use windows_sys::Win32::System::SystemServices::{FILE_NAMED_STREAMS, FILE_PERSISTENT_ACLS};

/// Longest volume root name `GetVolumePathNameW` is given room for; a root
/// (`C:\` or `\\?\Volume{guid}\`) is far shorter.
const ROOT_CAPACITY: u32 = 1024;

/// The root of the volume a NUL-terminated `path` is on (`C:\` or
/// `\\?\Volume{guid}\`), NUL-terminated.
fn volume_root(path: &[u16]) -> io::Result<Vec<u16>> {
    let mut root = vec![0u16; ROOT_CAPACITY as usize];
    // SAFETY: `path` is NUL-terminated by the callers and outlives the call;
    // `root` is a writable buffer of exactly the `ROOT_CAPACITY` units passed.
    let ok = unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), ROOT_CAPACITY) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(root)
}

/// Whether the volume `path` is on supports named streams
/// (`FILE_NAMED_STREAMS`). `path` need not exist, but its folder must.
///
/// # Errors
/// The OS error when `path` has an interior NUL, or the volume can't be
/// resolved or queried; the answer is then unknown, not "no".
pub fn supports_named_streams(path: &Path) -> io::Result<bool> {
    Ok(file_system_flags(path)? & FILE_NAMED_STREAMS != 0)
}

/// Whether the volume `path` is on keeps access lists
/// (`FILE_PERSISTENT_ACLS`): on FAT and exFAT anyone who can reach a file can
/// read it. `path` need not exist, but its folder must.
///
/// # Errors
/// As [`supports_named_streams`].
pub fn keeps_permissions(path: &Path) -> io::Result<bool> {
    Ok(file_system_flags(path)? & FILE_PERSISTENT_ACLS != 0)
}

/// As [`supports_named_streams`], of the volume the open `file` is on.
///
/// # Errors
/// The OS error when the volume can't be queried.
pub fn file_supports_named_streams(file: &File) -> io::Result<bool> {
    Ok(flags_by_handle(file)? & FILE_NAMED_STREAMS != 0)
}

/// As [`keeps_permissions`], of the volume the open `file` is on.
///
/// # Errors
/// The OS error when the volume can't be queried.
pub fn file_keeps_permissions(file: &File) -> io::Result<bool> {
    Ok(flags_by_handle(file)? & FILE_PERSISTENT_ACLS != 0)
}

/// The file system flags of the volume `file` is on.
fn flags_by_handle(file: &File) -> io::Result<u32> {
    let mut flags = 0u32;
    // SAFETY: `file` is open across the call; the optional outputs other than
    // `flags` are null with sizes 0, as allowed; `flags` is a writable u32.
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags)
}

/// The file system flags of the volume `path` is on.
fn file_system_flags(path: &Path) -> io::Result<u32> {
    let wide: Vec<u16> = OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    if wide[..wide.len() - 1].contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path holds a NUL",
        ));
    }
    let root = volume_root(&wide)?;
    let mut flags = 0u32;
    // SAFETY: `root` was NUL-terminated by the successful call above; the
    // optional outputs other than `flags` are null with sizes 0, as allowed;
    // `flags` is a valid writable u32.
    let ok = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(flags)
}

/// Space on a volume, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeSpace {
    /// Size of the volume.
    pub total: u64,
    /// Unused space, including what this user's quota doesn't allow.
    pub free: u64,
    /// Unused space available to this user: what a file there can grow into.
    pub avail: u64,
}

/// The space on the volume that holds `file`, asked of the open handle (no
/// path to race with a rename).
///
/// # Errors
/// The OS error when the file's path or its volume can't be resolved or
/// queried; the answer is then unknown, not zero.
pub fn space_of_file(file: &File) -> io::Result<VolumeSpace> {
    let handle = file.as_raw_handle();
    let mut path = vec![0u16; ROOT_CAPACITY as usize];
    loop {
        let capacity = u32::try_from(path.len()).unwrap_or(u32::MAX);
        // SAFETY: `handle` is open for the call (`file` is borrowed); `path`
        // is a writable buffer of exactly `capacity` units; flags 0 ask for
        // the normalised DOS path (`\\?\C:\...`).
        let len = unsafe { GetFinalPathNameByHandleW(handle, path.as_mut_ptr(), capacity, 0) };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < capacity {
            // `len` units were written, without the NUL.
            path.truncate(len as usize);
            break;
        }
        // Too small: `len` is the size needed, with the NUL.
        path.resize(len as usize, 0);
    }
    path.push(0);
    let root = volume_root(&path)?;
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `root` was NUL-terminated by the successful call above; the
    // three outputs are valid writable u64s.
    let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(VolumeSpace { total, free, avail })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_volume_of_the_temp_dir_holds_streams_and_a_file_there_need_not_exist() {
        let dir = std::env::temp_dir();
        assert!(matches!(supports_named_streams(&dir), Ok(true)));
        let absent = dir.join("no-such-file.chonk");
        assert!(matches!(supports_named_streams(&absent), Ok(true)));
    }

    #[test]
    fn the_space_of_a_file_on_the_temp_volume_is_plausible() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("chonkfs-win32-space-{}", std::process::id()));
        let file = File::create(&path).unwrap();
        let space = space_of_file(&file).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(space.total > 0, "{space:?}");
        assert!(
            space.avail <= space.free && space.free <= space.total,
            "{space:?}"
        );
        assert!(space.avail > 0, "the temp volume is full? {space:?}");
    }

    #[test]
    fn a_path_with_a_nul_is_an_error_not_a_no() {
        assert!(supports_named_streams(Path::new("C:\\a\0b")).is_err());
    }
}
