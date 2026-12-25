//! Who owns a file, and giving a new file the access rules of the one it is
//! about to replace.
//!
//! Why it exists: a conversion makes a new file and renames it over the image.
//! A new file takes its folder's access rules, which can be wider than those
//! the image was given; on a decrypted volume that would open its contents to
//! more people than could read the image. So that file, and a new key file, are
//! made for this user alone ([`create_private`]). `std` knows neither owners
//! nor access lists. Rules are read from an open file, not from a path, which
//! somebody else may have given to another file by then. The rename itself is `std::fs::rename`, which replaces a file
//! that is still open.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, DACL_SECURITY_INFORMATION,
    EqualSid, GetKernelObjectSecurity, GetLengthSid, GetSecurityDescriptorControl,
    GetSecurityDescriptorOwner, GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor,
    IsWellKnownSid, OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    PSID, SE_DACL_AUTO_INHERIT_REQ, SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    SECURITY_DESCRIPTOR, SetKernelObjectSecurity, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
    TokenOwner, TokenUser, WinBuiltinAdministratorsSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::volume::file_keeps_permissions;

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

/// The parts `what` of the security descriptor of `file`.
fn descriptor(file: &File, what: OBJECT_SECURITY_INFORMATION) -> io::Result<Buffer> {
    // SAFETY: `file` is open across the calls; `sized` passes a buffer of the
    // size it says, or none with size 0.
    sized(|buffer, size, needed| unsafe {
        GetKernelObjectSecurity(file.as_raw_handle(), what, buffer, size, needed)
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

/// Whose a file is, seen from this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOwner {
    /// This process's user, or the group Windows makes the owner of what this
    /// process creates (the administrators, for an elevated one).
    Caller,
    /// The administrators as a group, and this process is not elevated: what
    /// an elevated program of any of them made, this user's included.
    Administrators,
    /// Somebody else.
    Other,
}

/// Whose the open `file` is. A volume without access lists (FAT, exFAT) knows
/// no owners: everything on it is everybody's.
///
/// # Errors
/// The OS error when the owner can't be read; the answer is then unknown.
pub fn owner_of(file: &File) -> io::Result<FileOwner> {
    if !file_keeps_permissions(file)? {
        return Ok(FileOwner::Caller);
    }
    let mut descriptor = descriptor(file, OWNER_SECURITY_INFORMATION)?;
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
        return Ok(FileOwner::Other);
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
    let (ours, administrators) = unsafe {
        (
            EqualSid(owner, user) != 0 || EqualSid(owner, creates_as) != 0,
            IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0,
        )
    };
    Ok(match (ours, administrators) {
        (true, _) => FileOwner::Caller,
        (_, true) => FileOwner::Administrators,
        _ => FileOwner::Other,
    })
}

/// The longest path the calls here take as it is.
const PLAIN_PATH: usize = 248;

/// `path`, which need not exist but whose folder must, in a form without a
/// limit on its length if it needs one.
fn any_length(path: &Path) -> io::Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(folder), Some(name)) if path.as_os_str().len() >= PLAIN_PATH => {
            Ok(folder.canonicalize()?.join(name))
        }
        _ => Ok(path.to_owned()),
    }
}

/// Creates the file `path`, which must not exist, open for reading and
/// writing, with an access list of one entry: everything for this process's
/// user. The list is there from the moment the file is and is protected, so
/// nothing is inherited from the folder. A volume without access lists (FAT,
/// exFAT) keeps none.
///
/// # Errors
/// The OS error; then no file was made.
pub fn create_private(path: &Path) -> io::Result<File> {
    let path = wide(&any_length(path)?)?;
    let token = Token::open()?;
    let mut user = token.information(TokenUser)?;
    // SAFETY: the buffer was filled in with a `TOKEN_USER`, is aligned for it,
    // and outlives the SID, which points into it.
    let user = unsafe { (*user.as_mut_ptr().cast::<TOKEN_USER>()).User.Sid };

    // SAFETY: a valid SID.
    let sid_len = unsafe { GetLengthSid(user) };
    // `ACCESS_ALLOWED_ACE` ends in the first word of the SID.
    let len = size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + sid_len as usize;
    let len = u32::try_from(len).map_err(io::Error::other)?;
    let mut list = Buffer::of(len);
    let list: *mut ACL = list.as_mut_ptr().cast();
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let descriptor: PSECURITY_DESCRIPTOR = (&raw mut descriptor).cast();
    // SAFETY: `list` is a writable, aligned buffer of `len` bytes with room for
    // one entry of this SID, and `descriptor` a writable descriptor; both
    // outlive the calls, and the descriptor only points to `list`.
    let made = unsafe {
        InitializeAcl(list, len, ACL_REVISION) != 0
            && AddAccessAllowedAce(list, ACL_REVISION, FILE_ALL_ACCESS, user) != 0
            && InitializeSecurityDescriptor(descriptor, SECURITY_DESCRIPTOR_REVISION) != 0
            && SetSecurityDescriptorDacl(descriptor, 1, list, 0) != 0
            && SetSecurityDescriptorControl(descriptor, SE_DACL_PROTECTED, SE_DACL_PROTECTED) != 0
    };
    if !made {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: a NUL-terminated path; `attributes`, the descriptor and the list
    // it points to live across the call; no template.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            &raw const attributes,
            // Fails on a name that is taken, a link's too.
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a handle just opened, which nothing else owns.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Gives the file open as `to` the owner and the access list of the one open as
/// `from`, as they are: inherited entries too, which `to`'s folder might not
/// give, and none of its own. Does nothing on a volume without access lists.
///
/// # Errors
/// The OS error when either can't be read or written; `to` then has the rules
/// it had.
pub fn copy_access(from: &File, to: &File) -> io::Result<()> {
    if !file_keeps_permissions(from)? {
        return Ok(());
    }
    let what = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut descriptor = descriptor(from, what)?;
    // "Follows its folder" is kept only when it is asked for.
    const FOLLOWS: u16 = SE_DACL_AUTO_INHERITED;
    const KEEP: u16 = SE_DACL_AUTO_INHERIT_REQ;
    let (mut control, mut revision) = (0, 0);
    // SAFETY: `descriptor` holds a complete, writable descriptor, and only its
    // control bits change.
    let ready = unsafe {
        GetSecurityDescriptorControl(descriptor.as_mut_ptr(), &mut control, &mut revision) != 0
            && (control & FOLLOWS == 0
                || SetSecurityDescriptorControl(descriptor.as_mut_ptr(), KEEP, KEEP) != 0)
    };
    if !ready {
        return Err(io::Error::last_os_error());
    }
    // The same file with the rights this takes, whatever its name is now.
    // SAFETY: `to` is open across the call.
    let to = unsafe {
        ReOpenFile(
            to.as_raw_handle(),
            WRITE_DAC | WRITE_OWNER,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if to == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a handle just opened, which nothing else owns.
    let to = unsafe { File::from_raw_handle(to) };
    // SAFETY: `to` is open with the rights to set these parts; `descriptor`
    // holds a complete descriptor with them.
    let set = unsafe { SetKernelObjectSecurity(to.as_raw_handle(), what, descriptor.as_mut_ptr()) };
    if set == 0 {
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

    fn open(path: &Path) -> File {
        File::open(path).unwrap()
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
        assert_eq!(owner_of(&open(&a)).unwrap(), FileOwner::Caller);
        let windows = std::env::var("SystemRoot").unwrap();
        // TrustedInstaller's.
        let theirs = Path::new(&windows).join("explorer.exe");
        assert_eq!(owner_of(&open(&theirs)).unwrap(), FileOwner::Other);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Owner and access list of `path` with every flag, as text.
    fn sddl(path: &Path) -> String {
        let o = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "(Get-Acl -LiteralPath $env:OF).Sddl",
            ])
            // One inherited from PowerShell 7 hides `Get-Acl` from this one.
            .env_remove("PSModulePath")
            .env("OF", path)
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        let text = String::from_utf8_lossy(&o.stdout).trim().to_owned();
        assert!(text.contains("D:"), "{text}");
        // The primary group decides nothing on Windows.
        let (owner, rest) = text.split_once("G:").unwrap();
        format!("{owner}{}", &rest[rest.find("D:").unwrap()..])
    }

    /// A folder that hands an entry for everyone to each new file.
    fn open_folder(dir: &Path) {
        let o = Command::new("icacls")
            .arg(dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
    }

    #[test]
    fn a_private_file_takes_nothing_from_its_folder() {
        use std::io::{Read, Seek, Write};
        let (dir, a, _) = files("private");
        open_folder(&dir);
        let ordinary = dir.join("ordinary");
        fs::write(&ordinary, "").unwrap();
        assert!(sddl(&ordinary).contains(";;;WD)"), "{}", sddl(&ordinary));

        let path = dir.join("private");
        let mut file = create_private(&path).unwrap();
        let rules = sddl(&path);
        let list = &rules[rules.find("D:").unwrap()..];
        assert!(list.starts_with("D:P"), "{list}");
        assert_eq!(list.matches('(').count(), 1, "{list}");
        // `LA`: the built-in administrator, who runs this on GitHub's machines.
        let own = ["(A;;FA;;;S-1-5-21-", "(A;;FA;;;LA)"];
        assert!(own.iter().any(|entry| list.contains(entry)), "{list}");
        file.write_all(b"secret").unwrap();
        file.rewind().unwrap();
        let mut back = String::new();
        file.read_to_string(&mut back).unwrap();
        assert_eq!(back, "secret");
        assert_eq!(owner_of(&file).unwrap(), FileOwner::Caller);

        let again = create_private(&path).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);

        // The rules of a file with inherited entries, protected no more.
        copy_access(&open(&ordinary), &file).unwrap();
        assert_eq!(sddl(&path), sddl(&ordinary));
        // And of one that has none from its folder.
        copy_access(&open(&a), &file).unwrap();
        assert_eq!(sddl(&path), sddl(&a));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_private_file_can_have_a_long_path() {
        let (dir, ..) = files("long");
        let mut folder = dir.canonicalize().unwrap();
        for _ in 0..3 {
            folder.push("f".repeat(90));
            fs::create_dir(&folder).unwrap();
        }
        // Without the prefix that lifts the limit.
        let plain = folder.to_str().unwrap().trim_start_matches(r"\\?\");
        let path = Path::new(plain).join("private");
        create_private(&path).unwrap();
        assert!(folder.join("private").exists());
        fs::remove_dir_all(dir.canonicalize().unwrap()).unwrap();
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
        // A folder that hands down no rules leaves each new file entries of
        // its own for the system and the administrators.
        let removed = Command::new("icacls")
            .arg(&a)
            .args(["/remove", "*S-1-5-18", "*S-1-5-32-544"])
            .output()
            .unwrap();
        assert!(removed.status.success(), "{removed:?}");
        assert_ne!(rules(&a), rules(&b));
        copy_access(&open(&a), &open(&b)).unwrap();
        assert_eq!(rules(&a), rules(&b));
        assert_eq!(sddl(&a), sddl(&b));
        assert_eq!(fs::read(&b).unwrap(), b"b");
        fs::remove_dir_all(dir).unwrap();
    }
}
