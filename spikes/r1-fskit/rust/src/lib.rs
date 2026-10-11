//! R1 spike image: a flat, read-only, uncompressed file pack.
//!
//! Layout: `CHONKSP1` | u32 count | count × (u16 name_len, name, u64 offset, u64 size) | data.
//! All integers little-endian. Only here to prove FSKit → Rust FFI → file access.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::raw::c_char;
use std::os::unix::fs::FileExt;

pub const MAGIC: &[u8; 8] = b"CHONKSP1";

pub struct Entry {
    pub name: Vec<u8>,
    pub offset: u64,
    pub size: u64,
}

pub struct ChonkImage {
    file: File,
    pub entries: Vec<Entry>,
}

impl ChonkImage {
    pub fn open(path: &str) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut pos = 0u64;
        let mut take = |n: usize| -> io::Result<Vec<u8>> {
            let mut b = vec![0u8; n];
            file.read_exact_at(&mut b, pos)?;
            pos += n as u64;
            Ok(b)
        };
        if take(8)? != MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
        }
        let count = u32::from_le_bytes(take(4)?.try_into().unwrap());
        let mut entries = Vec::with_capacity(count as usize);
        for _ in 0..count {
            let n = u16::from_le_bytes(take(2)?.try_into().unwrap()) as usize;
            let name = take(n)?;
            let offset = u64::from_le_bytes(take(8)?.try_into().unwrap());
            let size = u64::from_le_bytes(take(8)?.try_into().unwrap());
            entries.push(Entry { name, offset, size });
        }
        Ok(Self { file, entries })
    }

    pub fn read(&self, i: usize, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let e = self.entries.get(i).ok_or(io::ErrorKind::NotFound)?;
        if off >= e.size {
            return Ok(0);
        }
        let n = buf.len().min((e.size - off) as usize);
        self.file.read_exact_at(&mut buf[..n], e.offset + off)?;
        Ok(n)
    }
}

#[no_mangle]
pub unsafe extern "C" fn chonk_open(path: *const c_char) -> *mut ChonkImage {
    let Ok(path) = CStr::from_ptr(path).to_str() else { return std::ptr::null_mut() };
    match ChonkImage::open(path) {
        Ok(img) => Box::into_raw(Box::new(img)),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn chonk_close(img: *mut ChonkImage) {
    if !img.is_null() {
        drop(Box::from_raw(img));
    }
}

#[no_mangle]
pub unsafe extern "C" fn chonk_count(img: *const ChonkImage) -> usize {
    (&*img).entries.len()
}

#[no_mangle]
pub unsafe extern "C" fn chonk_entry_name(img: *const ChonkImage, i: usize, len: *mut usize) -> *const u8 {
    let e = &(&*img).entries[i];
    *len = e.name.len();
    e.name.as_ptr()
}

#[no_mangle]
pub unsafe extern "C" fn chonk_entry_size(img: *const ChonkImage, i: usize) -> u64 {
    (&*img).entries[i].size
}

#[no_mangle]
pub unsafe extern "C" fn chonk_read(img: *const ChonkImage, i: usize, off: u64, buf: *mut u8, len: usize) -> isize {
    let buf = std::slice::from_raw_parts_mut(buf, len);
    match (&*img).read(i, off, buf) {
        Ok(n) => n as isize,
        Err(e) => -(e.raw_os_error().unwrap_or(libc_eio()) as isize),
    }
}

fn libc_eio() -> i32 {
    5
}
