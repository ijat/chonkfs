//! Starting a long-lived child that inherits only the handles it is given.
//!
//! Why it exists: on Windows a child created with handle inheritance (what
//! `std::process::Command` always asks for) gets every *inheritable* handle of
//! its parent, not only the three it was given as standard handles. A parent
//! started through SSH (or from a script, a test harness, an app) holds the
//! session's pipes as inheritable handles, so a background mount's serving
//! child would carry them along, and whoever waits for those pipes to end
//! (`ssh host "chonkfs mount ..."`) would wait for as long as the volume is
//! mounted. The fix is a `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`: the child
//! inherits exactly the listed handles and nothing else. `std` has no stable
//! way to set it, so the child is created here with `CreateProcessW`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr;

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

/// The longest command line `CreateProcessW` accepts, in UTF-16 units, with
/// its terminating NUL.
const MAX_COMMAND_LINE: usize = 32_767;

/// A child started by [`spawn_with_own_handles`]: its standard output (the
/// read end of a pipe) and a handle to wait on it with. Dropping it closes
/// both handles and neither waits for nor ends the process (T1).
#[derive(Debug)]
pub struct DetachedChild {
    /// The child's standard output, as the read end of its pipe.
    pub stdout: Option<File>,
    process: OwnedHandle,
    pid: u32,
}

impl DetachedChild {
    /// The child's process id.
    #[must_use]
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Whether the child has ended, without waiting: its exit status, or
    /// `None` while it runs.
    ///
    /// # Errors
    /// The OS error when the process handle can't be waited on or read.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        // SAFETY: `process` is a valid process handle owned by `self`; a zero
        // timeout makes the call a poll.
        let waited = unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) };
        match waited {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0u32;
                // SAFETY: the handle is valid (above) and `code` is a writable u32.
                if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(ExitStatus::from_raw(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Starts `program args…` with `creation_flags` (on top of the extended
/// startup info this needs) and gives it three handles and no others: standard
/// input from `NUL`, or with `input` from a pipe that holds those bytes and is
/// then closed (our end of it is never inherited), standard output into a new
/// pipe whose read end is [`DetachedChild::stdout`], and standard error into (a
/// duplicate of) `log`.
/// The environment and working directory are the caller's. Every handle the
/// caller holds, inheritable or not, stays with the caller.
///
/// # Errors
/// The OS error of whichever step failed. `raw_os_error()` is that of
/// `CreateProcessW` when the spawn itself is refused (a caller may react to
/// `ERROR_ACCESS_DENIED`, a job that forbids breakaway). An argument holding a
/// NUL, or a command line past the OS limit, is [`io::ErrorKind::InvalidInput`].
pub fn spawn_with_own_handles(
    program: &Path,
    args: &[OsString],
    log: &File,
    creation_flags: u32,
    input: Option<&[u8]>,
) -> io::Result<DetachedChild> {
    let mut command_line = command_line(program.as_os_str(), args)?;
    let application = wide_nul(program.as_os_str())?;

    // Our write end of the input pipe stays non-inheritable.
    let (stdin, feed) = match input {
        None => (open_nul()?, None),
        Some(bytes) => {
            let (read, write) = pipe()?;
            (duplicate_inheritable(&read)?, Some((write, bytes)))
        }
    };
    let (stdout_read, stdout_write) = pipe()?;
    let stdout_write = duplicate_inheritable(&stdout_write)?;
    let stderr = duplicate_inheritable(log)?;

    let mut list = HandleList::new(vec![
        stdin.as_raw_handle(),
        stdout_write.as_raw_handle(),
        stderr.as_raw_handle(),
    ])?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = stdin.as_raw_handle();
    startup.StartupInfo.hStdOutput = stdout_write.as_raw_handle();
    startup.StartupInfo.hStdError = stderr.as_raw_handle();
    startup.lpAttributeList = list.as_ptr();

    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: `application` and `command_line` are NUL-terminated UTF-16
    // buffers that outlive the call (the command line is writable, as the API
    // requires); the attribute list in `startup` is initialised and holds the
    // handle array, which `list` keeps alive; the three handles in it are
    // inheritable and owned by this function until after the call; null
    // security attributes, environment and directory select the defaults and
    // the caller's; `info` is a writable PROCESS_INFORMATION.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            creation_flags | EXTENDED_STARTUPINFO_PRESENT,
            ptr::null(),
            ptr::null(),
            ptr::from_ref(&startup).cast(),
            &mut info,
        )
    };
    if created == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreateProcessW` returned these two handles to this process,
    // which owns them from here; `OwnedHandle` closes each exactly once.
    let (process, _thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    if let Some((write, bytes)) = feed {
        // Far smaller than the pipe's buffer, so this never waits for the
        // child. A child that is gone already leaves nothing to do: it
        // reports for itself.
        let _ = File::from(write).write_all(bytes);
    }
    // The child's copies of stdin, stdout and stderr are closed here as
    // `stdin`, `stdout_write` and `stderr` drop; the child keeps its own.
    Ok(DetachedChild {
        stdout: Some(File::from(stdout_read)),
        process,
        pid: info.dwProcessId,
    })
}

/// The handles a child is allowed to inherit, as a process attribute list
/// `CreateProcessW` takes in its extended startup info. It owns the handle
/// array because the OS keeps a pointer into it until the process is created.
struct HandleList {
    /// Pointer-sized words, so the list is aligned as the API requires.
    storage: Vec<usize>,
    /// The array `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` points at.
    handles: Vec<HANDLE>,
}

impl HandleList {
    fn new(handles: Vec<HANDLE>) -> io::Result<HandleList> {
        let mut size = 0usize;
        // SAFETY: a null list with a writable size asks how many bytes the
        // list needs; the call is expected to fail with that answer.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: `storage` holds at least `size` bytes, aligned for a
        // pointer; `size` is writable.
        let initialised = unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut size)
        };
        if initialised == 0 {
            return Err(io::Error::last_os_error());
        }
        // From here `Drop` deletes the list.
        let mut list = HandleList { storage, handles };
        // SAFETY: the list is initialised for one attribute; `handles` is an
        // array of `len` handles that lives as long as `list`; the previous
        // value and return size are unused and null.
        let updated = unsafe {
            UpdateProcThreadAttribute(
                list.as_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                list.handles.as_ptr().cast(),
                list.handles.len() * size_of::<HANDLE>(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if updated == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }

    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for HandleList {
    fn drop(&mut self) {
        // SAFETY: the list was initialised by `new` and is deleted only here.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

/// A new anonymous pipe, neither end inheritable: (read, write).
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
    // SAFETY: two writable handle slots; null attributes make both ends
    // non-inheritable; size 0 picks the default buffer.
    if unsafe { CreatePipe(&mut read, &mut write, ptr::null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreatePipe` returned two new handles owned by this process.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        )
    })
}

/// An inheritable duplicate of `handle`, for the child to be given.
fn duplicate_inheritable(handle: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    let mut duplicate = ptr::null_mut();
    // SAFETY: the pseudo handle of the current process names it as source and
    // target; `handle` is valid for the call; `duplicate` is a writable slot.
    let ok = unsafe {
        let this = GetCurrentProcess();
        DuplicateHandle(
            this,
            handle.as_raw_handle(),
            this,
            &mut duplicate,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `DuplicateHandle` returned a new handle owned by this process.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}

/// `NUL` opened for reading as an inheritable handle: a child's empty stdin.
fn open_nul() -> io::Result<OwnedHandle> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let name: Vec<u16> = "NUL\0".encode_utf16().collect();
    // SAFETY: `name` is NUL-terminated and outlives the call; `attributes` is
    // a valid SECURITY_ATTRIBUTES; no template file.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `CreateFileW` returned a new handle owned by this process.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// `text` as NUL-terminated UTF-16; a NUL inside it is an error, since it
/// would end the string early.
fn wide_nul(text: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an argument holds a NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// The command line `CreateProcessW` takes for `program args…`, NUL-terminated,
/// quoted by the rules the C runtime and `CommandLineToArgvW` read back (the
/// ones `std::process::Command` applies): an argument is quoted when empty or
/// holding a space or tab, a `"` is preceded by a backslash, and backslashes
/// before a `"` (or the closing quote) are doubled.
fn command_line(program: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut line: Vec<u16> = Vec::new();
    for (i, arg) in std::iter::once(program)
        .chain(args.iter().map(OsString::as_os_str))
        .enumerate()
    {
        if i > 0 {
            line.push(u16::from(b' '));
        }
        push_quoted(&mut line, arg)?;
    }
    line.push(0);
    if line.len() > MAX_COMMAND_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the command line is longer than Windows allows",
        ));
    }
    Ok(line)
}

fn push_quoted(line: &mut Vec<u16>, arg: &OsStr) -> io::Result<()> {
    const BACKSLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    let wide: Vec<u16> = arg.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an argument holds a NUL",
        ));
    }
    let quote = wide.is_empty()
        || wide
            .iter()
            .any(|&c| c == u16::from(b' ') || c == u16::from(b'\t'));
    if quote {
        line.push(QUOTE);
    }
    let mut backslashes = 0usize;
    for &unit in &wide {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                // 2n+1 backslashes before an inner quote.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if quote {
        // 2n backslashes before the closing quote.
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(program: &str, args: &[&str]) -> String {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let line = command_line(OsStr::new(program), &args).unwrap();
        String::from_utf16(&line[..line.len() - 1]).unwrap()
    }

    #[test]
    fn plain_arguments_stay_bare_and_spaces_get_quotes() {
        assert_eq!(
            quoted("c:\\a b\\x.exe", &["mount", "X:"]),
            "\"c:\\a b\\x.exe\" mount X:"
        );
        assert_eq!(quoted("x", &["a b", "", "t\tt"]), "x \"a b\" \"\" \"t\tt\"");
    }

    #[test]
    fn quotes_and_backslashes_follow_the_runtime_rules() {
        assert_eq!(quoted("x", &["a\"b"]), "x a\\\"b");
        assert_eq!(quoted("x", &["c:\\dir\\"]), "x c:\\dir\\");
        assert_eq!(quoted("x", &["c:\\my dir\\"]), "x \"c:\\my dir\\\\\"");
        assert_eq!(quoted("x", &["a\\\"b c"]), "x \"a\\\\\\\"b c\"");
    }

    #[test]
    fn a_nul_or_an_overlong_line_is_invalid_input() {
        let nul = [OsString::from("a\0b")];
        let e = command_line(OsStr::new("x"), &nul).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let long = [OsString::from("a".repeat(MAX_COMMAND_LINE))];
        let e = command_line(OsStr::new("x"), &long).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }
}
