//! A named stream of a file that is already open.
//!
//! Why it exists: a conversion gives the new file the Mark-of-the-Web of the
//! image, which is a stream (`<file>:Zone.Identifier`). `std` opens a stream by
//! path only, and whoever may write to the folder can put another file under
//! either name; `NtCreateFile` opens it relative to the open file.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OVERWRITE_IF, FILE_SYNCHRONOUS_IO_NONALERT,
    NtCreateFile,
};
use windows_sys::Win32::Foundation::{RtlNtStatusToDosError, UNICODE_STRING};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

/// Opens the stream `name` of `file` for reading.
///
/// # Errors
/// The OS error; [`io::ErrorKind::NotFound`] if the file has no such stream.
pub fn open_stream(file: &File, name: &str) -> io::Result<File> {
    stream(file, name, FILE_GENERIC_READ, FILE_OPEN)
}

/// Opens the stream `name` of `file` for writing, made anew if it is there.
///
/// # Errors
/// The OS error.
pub fn create_stream(file: &File, name: &str) -> io::Result<File> {
    stream(file, name, FILE_GENERIC_WRITE, FILE_OVERWRITE_IF)
}

fn stream(file: &File, name: &str, access: u32, disposition: u32) -> io::Result<File> {
    let mut text: Vec<u16> = format!(":{name}").encode_utf16().collect();
    let bytes = u16::try_from(text.len() * 2).map_err(io::Error::other)?;
    let name = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: text.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: file.as_raw_handle(),
        ObjectName: &raw const name,
        ..OBJECT_ATTRIBUTES::default()
    };
    let mut status = IO_STATUS_BLOCK::default();
    let mut handle = std::ptr::null_mut();
    // SAFETY: `attributes` names an open handle and `name`, whose buffer is
    // `text`; all of them, and the two outputs, live across the call. No
    // allocation size and no extended attributes are given.
    let answer = unsafe {
        NtCreateFile(
            &raw mut handle,
            access,
            &raw const attributes,
            &raw mut status,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            disposition,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
            std::ptr::null(),
            0,
        )
    };
    if answer < 0 {
        // SAFETY: takes and returns a number.
        let code = unsafe { RtlNtStatusToDosError(answer) };
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    // SAFETY: a handle just opened, which nothing else owns.
    Ok(unsafe { File::from_raw_handle(handle) })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{Read, Write};
    use std::path::Path;

    use super::*;

    #[test]
    fn a_stream_belongs_to_the_open_file_whatever_has_its_name() {
        let dir = std::env::temp_dir().join(format!("chonkfs-win32-stream-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let (path, aside) = (dir.join("a"), dir.join("aside"));
        fs::write(&path, "a").unwrap();
        let file = File::options().read(true).write(true).open(&path).unwrap();
        let missing = open_stream(&file, "Zone.Identifier").unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);

        fs::rename(&path, &aside).unwrap();
        fs::write(&path, "b").unwrap();
        for text in ["a longer mark", "mark"] {
            let mut stream = create_stream(&file, "Zone.Identifier").unwrap();
            stream.write_all(text.as_bytes()).unwrap();
            drop(stream);
            let mut back = String::new();
            let mut stream = open_stream(&file, "Zone.Identifier").unwrap();
            stream.read_to_string(&mut back).unwrap();
            assert_eq!(back, text);
        }
        let by_path =
            |p: &Path| fs::read_to_string(format!("{}:Zone.Identifier", p.display())).ok();
        assert_eq!(by_path(&aside).as_deref(), Some("mark"));
        assert_eq!(by_path(&path), None);
        assert_eq!(fs::read(&aside).unwrap(), b"a");
        drop(file);
        fs::remove_dir_all(dir).unwrap();
    }
}
