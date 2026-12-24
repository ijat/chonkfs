//! Who owns a file, and giving a new file the access rules of the one it is
//! about to replace.
//!
//! Why it exists: a conversion makes a new file and renames it over the image.
//! A new file takes its folder's access rules, which can be wider than those
//! the image was given; on a decrypted volume that would open its contents to
//! more people than could read the image. `std` knows neither owners nor
//! access lists. The rename itself is `std::fs::rename`, which replaces a file
//! that is still open.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, EqualSid, GetFileSecurityW, GetSecurityDescriptorOwner,
    GetTokenInformation, OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSID,
    SetFileSecurityW, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner,
    TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::volume::keeps_permissions;

/// A buffer aligned for any structure the calls here fill in.
struct Buffer(Vec<u64>);

impl Buffer {
    fn of(bytes: u32) -> Self {
        Self(vec![0; (bytes as usize).div_ceil(8)])
    }

    fn as_mut_ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the path holds a NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// Calls `fill` twice: for the size it needs, then with a buffer of that size.
/// `fill` gets the buffer, its size in bytes and where to put the needed size,
/// and returns the call's result.
fn sized(mut fill: impl FnMut(*mut c_void, u32, &mut u32) -> i32) -> io::Result<Buffer> {
    let mut needed = 0u32;
    if fill(std::ptr::null_mut(), 0, &mut needed) == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(e);
        }
    }
    let mut buffer = Buffer::of(needed);
    let size = needed;
    if fill(buffer.as_mut_ptr(), size, &mut needed) == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

/// The parts `what` of the security descriptor of `path`.
fn descriptor(path: &[u16], what: OBJECT_SECURITY_INFORMATION) -> io::Result<Buffer> {
    // SAFETY: `path` is NUL-terminated (`wide`); `sized` passes a buffer of the
    // size it says, or none with size 0.
    sized(|buffer, size, needed| unsafe {
        GetFileSecurityW(path.as_ptr(), what, buffer, size, needed)
    })
}

/// This process's token, closed when dropped.
struct Token(HANDLE);

impl Token {
    fn open() -> io::Result<Self> {
        let mut token = std::ptr::null_mut();
        // SAFETY: the pseudo handle of this process is always valid; `token`
        // is writable.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(token))
    }

    fn information(&self, class: TOKEN_INFORMATION_CLASS) -> io::Result<Buffer> {
        // SAFETY: the token is open while `self` lives; `sized` passes a buffer
        // of the size it says, or none with size 0.
        sized(|buffer, size, needed| unsafe {
            GetTokenInformation(self.0, class, buffer, size, needed)
        })
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: opened by `open` and closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

/// Whether the file at `path` belongs to this process's user, or to the group
/// Windows makes the owner of what this process creates (the administrators,
/// for an elevated one). A volume without access lists (FAT, exFAT) knows no
/// owners: everything on it is everybody's.
///
/// # Errors
/// The OS error when the owner can't be read; the answer is then unknown.
pub fn owned_by_caller(path: &Path) -> io::Result<bool> {
    if !keeps_permissions(path)? {
        return Ok(true);
    }
    let mut descriptor = descriptor(&wide(path)?, OWNER_SECURITY_INFORMATION)?;
    let mut owner: PSID = std::ptr::null_mut();
    let mut defaulted = 0;
    // SAFETY: `descriptor` holds the descriptor the call above filled in and
    // outlives `owner`, which points into it.
    let ok =
        unsafe { GetSecurityDescriptorOwner(descriptor.as_mut_ptr(), &mut owner, &mut defaulted) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if owner.is_null() {
        return Ok(false);
    }
    let token = Token::open()?;
    let mut user = token.information(TokenUser)?;
    let mut creates_as = token.information(TokenOwner)?;
    // SAFETY: each buffer was filled in with the structure of its class, is
    // aligned for it, and outlives the SID that points into it.
    let (user, creates_as) = unsafe {
        (
            (*user.as_mut_ptr().cast::<TOKEN_USER>()).User.Sid,
            (*creates_as.as_mut_ptr().cast::<TOKEN_OWNER>()).Owner,
        )
    };
    // SAFETY: all three are valid SIDs in buffers that are still alive.
    Ok(unsafe { EqualSid(owner, user) != 0 || EqualSid(owner, creates_as) != 0 })
}

/// Gives the file `to` the owner and the access list of the file `from`, as
/// they are: inherited entries too, which `to`'s folder might not give. Does
/// nothing on a volume without access lists.
///
/// # Errors
/// The OS error when either can't be read or written; `to` may then have the
/// rules of its folder.
pub fn copy_access(from: &Path, to: &Path) -> io::Result<()> {
    if !keeps_permissions(from)? {
        return Ok(());
    }
    let what = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = descriptor(&wide(from)?, what)?;
    let to = wide(to)?;
    // SAFETY: `to` is NUL-terminated; `descriptor` holds a complete descriptor
    // with the parts `what` names.
    if unsafe { SetFileSecurityW(to.as_ptr(), what, descriptor.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;

    /// Two new files in a folder of their own.
    fn files(name: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("chonkfs-win32-{name}-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        (dir, a, b)
    }

    /// What `icacls` lists for `path`, without the path.
    fn rules(path: &Path) -> String {
        let o = Command::new("icacls").arg(path).output().unwrap();
        assert!(o.status.success(), "{o:?}");
        String::from_utf8_lossy(&o.stdout).replace(&*path.to_string_lossy(), "")
    }

    #[test]
    fn a_new_file_is_the_callers_and_a_system_file_is_not() {
        let (dir, a, _) = files("owner");
        assert!(owned_by_caller(&a).unwrap());
        let windows = std::env::var("SystemRoot").unwrap();
        // TrustedInstaller's.
        assert!(!owned_by_caller(&Path::new(&windows).join("explorer.exe")).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn narrower_access_rules_are_copied() {
        let (dir, a, b) = files("access");
        let user = std::env::var("USERNAME").unwrap();
        let narrowed = Command::new("icacls")
            .arg(&a)
            .args(["/inheritance:r", "/grant:r", &format!("{user}:F")])
            .output()
            .unwrap();
        assert!(narrowed.status.success(), "{narrowed:?}");
        assert_ne!(rules(&a), rules(&b));
        copy_access(&a, &b).unwrap();
        assert_eq!(rules(&a), rules(&b));
        assert_eq!(fs::read(&b).unwrap(), b"b");
        fs::remove_dir_all(dir).unwrap();
    }
}
