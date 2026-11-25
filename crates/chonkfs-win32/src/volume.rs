//! What the volume under a path can hold.
//!
//! Why it exists: the CLI refuses an image whose `<image>:Zone.Identifier`
//! stream can't be read (M6 D9), but a volume without named streams (FAT,
//! exFAT: a USB stick) can't carry that mark at all, and opening the stream
//! there fails with an error that is not "not found". Telling the two apart
//! takes the volume's file system flags.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
use windows_sys::Win32::System::SystemServices::FILE_NAMED_STREAMS;

/// Longest volume root name `GetVolumePathNameW` is given room for; a root
/// (`C:\` or `\\?\Volume{guid}\`) is far shorter.
const ROOT_CAPACITY: u32 = 1024;

/// Whether the volume `path` is on supports named streams
/// (`FILE_NAMED_STREAMS`). `path` need not exist, but its folder must.
///
/// # Errors
/// The OS error when `path` has an interior NUL, or the volume can't be
/// resolved or queried; the answer is then unknown, not "no".
pub fn supports_named_streams(path: &Path) -> io::Result<bool> {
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
    let mut root = vec![0u16; ROOT_CAPACITY as usize];
    // SAFETY: `wide` is NUL-terminated and outlives the call; `root` is a
    // writable buffer of exactly the `ROOT_CAPACITY` units passed.
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), ROOT_CAPACITY) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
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
    Ok(flags & FILE_NAMED_STREAMS != 0)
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
    fn a_path_with_a_nul_is_an_error_not_a_no() {
        assert!(supports_named_streams(Path::new("C:\\a\0b")).is_err());
    }
}
