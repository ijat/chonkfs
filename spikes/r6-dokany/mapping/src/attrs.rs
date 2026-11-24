//! Windows-side bits and units: create options, DOS attribute bits (and their home in the
//! core's BSD flags), FILETIME conversion, and the layer-neutral [`FileInfo`].

use chonkfs_vfs::{Attr, FileKind, Timestamp};

// ---- CreateOptions / access / attribute bits ----
pub const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
pub const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
pub const FILE_WRITE_DATA: u32 = 0x2;
pub const FILE_APPEND_DATA: u32 = 0x4;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
pub const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
/// The core keeps BSD file flags opaque (`Attr::flags`); the three user flags macOS's own SMB mapping
/// uses for the DOS bits are the home of READONLY, HIDDEN and SYSTEM.
pub const UF_SYSTEM: u32 = 0x80;
pub const UF_READONLY: u32 = 0x1000;
pub const UF_HIDDEN: u32 = 0x8000;
/// DOS ARCHIVE is the opposite of BSD SF_ARCHIVED ("has been archived"): a new file starts with ARCHIVE set.
pub const SF_ARCHIVED: u32 = 0x1_0000;
pub const ALLOCATION_UNIT: u64 = 4096;
/// Seconds between 1601-01-01 (FILETIME) and 1970-01-01 (the core's clock).
const EPOCH_DIFF: i64 = 11_644_473_600;

/// The flag bits that stand for DOS attributes.
pub const DOS_FLAGS: u32 = UF_READONLY | UF_HIDDEN | UF_SYSTEM | SF_ARCHIVED;

// ---- time ----
pub fn to_filetime(t: Timestamp) -> u64 {
    let v = i128::from(t.secs + EPOCH_DIFF) * 10_000_000 + i128::from(t.nanos / 100);
    v.clamp(0, i128::from(u64::MAX)) as u64
}

pub fn from_filetime(ft: u64) -> Timestamp {
    Timestamp {
        secs: (ft / 10_000_000) as i64 - EPOCH_DIFF,
        nanos: ((ft % 10_000_000) * 100) as u32,
    }
}

/// A "leave it alone" time from a layer (0, or all ones).
pub fn time_arg(ft: u64) -> Option<Timestamp> {
    (ft != 0 && ft != u64::MAX).then(|| from_filetime(ft))
}

/// One file's metadata with times already as FILETIME (100 ns since 1601): what every layer's
/// glue copies into its own info struct.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub ino: u64,
    pub attrs: u32,
    pub nlink: u32,
    pub size: u64,
    pub alloc: u64,
    pub btime: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
}

/// DOS attribute bits the core can hold, as BSD flags. `explicit`: an attribute set
/// (SetBasicInfo) without ARCHIVE clears it; a create always starts with ARCHIVE set, as NTFS does.
pub fn flags_of(attrs: u32, explicit: bool) -> u32 {
    (if attrs & FILE_ATTRIBUTE_READONLY != 0 { UF_READONLY } else { 0 })
        | (if attrs & FILE_ATTRIBUTE_HIDDEN != 0 { UF_HIDDEN } else { 0 })
        | (if attrs & FILE_ATTRIBUTE_SYSTEM != 0 { UF_SYSTEM } else { 0 })
        | (if explicit && attrs & FILE_ATTRIBUTE_ARCHIVE == 0 { SF_ARCHIVED } else { 0 })
}

/// A file reports ARCHIVE until an attribute set drops it, then NORMAL when no other bit is left, as NTFS
/// does (winfsp-tests create_fileattr_test, setfileinfo_test). READONLY, HIDDEN and SYSTEM come from the
/// flags; TEMPORARY and the rest have no home.
pub fn attr_bits(a: &Attr) -> u32 {
    if a.kind == FileKind::Dir {
        return FILE_ATTRIBUTE_DIRECTORY | dos_bits(a.flags);
    }
    let bits = dos_bits(a.flags) | (if a.flags & SF_ARCHIVED == 0 { FILE_ATTRIBUTE_ARCHIVE } else { 0 });
    if bits == 0 { FILE_ATTRIBUTE_NORMAL } else { bits }
}

pub fn dos_bits(flags: u32) -> u32 {
    (if flags & UF_READONLY != 0 { FILE_ATTRIBUTE_READONLY } else { 0 })
        | (if flags & UF_HIDDEN != 0 { FILE_ATTRIBUTE_HIDDEN } else { 0 })
        | (if flags & UF_SYSTEM != 0 { FILE_ATTRIBUTE_SYSTEM } else { 0 })
}

/// An `Attr` as the layers see it.
pub fn file_info(a: &Attr) -> FileInfo {
    let is_dir = a.kind == FileKind::Dir;
    FileInfo {
        ino: a.ino.0,
        attrs: attr_bits(a),
        nlink: a.nlink,
        // The core reports a directory's entry count as its size; Windows wants 0.
        size: if is_dir { 0 } else { a.size },
        alloc: if is_dir { 0 } else { a.size.div_ceil(ALLOCATION_UNIT) * ALLOCATION_UNIT },
        btime: to_filetime(a.btime),
        atime: to_filetime(a.atime),
        mtime: to_filetime(a.mtime),
        ctime: to_filetime(a.ctime),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_vfs::Ino;

    fn file_attr(flags: u32) -> Attr {
        let t = Timestamp { secs: 0, nanos: 0 };
        Attr {
            ino: Ino(7),
            kind: FileKind::File,
            perm: 0o644,
            nlink: 1,
            uid: 0,
            gid: 0,
            size: 5000,
            blocks: 0,
            atime: t,
            mtime: t,
            ctime: t,
            btime: t,
            rdev: 0,
            flags,
        }
    }

    /// DOS bits survive the trip through BSD flags (r5's rule): an attribute set without ARCHIVE drops
    /// it, a create starts with it, and a file with no bit left reads NORMAL.
    #[test]
    fn dos_bits_round_trip_through_flags() {
        let all = FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_ARCHIVE;
        for bits in 0..16u32 {
            let attrs = ((bits & 1) * FILE_ATTRIBUTE_READONLY)
                | (((bits >> 1) & 1) * FILE_ATTRIBUTE_HIDDEN)
                | (((bits >> 2) & 1) * FILE_ATTRIBUTE_SYSTEM)
                | (((bits >> 3) & 1) * FILE_ATTRIBUTE_ARCHIVE);
            let got = attr_bits(&file_attr(flags_of(attrs, true)));
            let want = if attrs == 0 { FILE_ATTRIBUTE_NORMAL } else { attrs };
            assert_eq!(got, want, "explicit set of {attrs:#x}");
            assert_eq!(got & !all & !FILE_ATTRIBUTE_NORMAL, 0);
        }
        // A create: ARCHIVE is on whatever the caller asked for, and the other bits are kept.
        for attrs in [0, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM] {
            let got = attr_bits(&file_attr(flags_of(attrs, false)));
            assert_eq!(got, attrs | FILE_ATTRIBUTE_ARCHIVE, "create with {attrs:#x}");
        }
        // Directories never report ARCHIVE or NORMAL.
        let dir = Attr { kind: FileKind::Dir, ..file_attr(flags_of(FILE_ATTRIBUTE_HIDDEN, true)) };
        assert_eq!(attr_bits(&dir), FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN);
        assert_eq!(dos_bits(DOS_FLAGS), FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM);
    }

    #[test]
    fn file_info_reports_directories_as_empty_and_rounds_allocation_up() {
        let f = file_info(&file_attr(0));
        assert_eq!((f.size, f.alloc, f.ino, f.nlink), (5000, 8192, 7, 1));
        let d = file_info(&Attr { kind: FileKind::Dir, size: 3, ..file_attr(0) });
        assert_eq!((d.size, d.alloc), (0, 0));
    }

    #[test]
    fn filetime_round_trip_and_leave_alone_values() {
        let t = Timestamp { secs: 1_700_000_000, nanos: 123_456_700 };
        assert_eq!(from_filetime(to_filetime(t)), t);
        assert_eq!(to_filetime(Timestamp { secs: -EPOCH_DIFF - 10, nanos: 0 }), 0);
        assert_eq!(time_arg(0), None);
        assert_eq!(time_arg(u64::MAX), None);
        assert_eq!(time_arg(to_filetime(t)), Some(t));
    }
}
