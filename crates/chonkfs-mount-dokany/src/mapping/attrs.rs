//! Windows-side bits and units: create options, DOS attribute bits (and their home in the
//! core's BSD flags), FILETIME conversion, and the layer-neutral [`FileInfo`].

use chonkfs_vfs::{Attr, FileKind, Timestamp};

/// `CreateOptions`: the object must be a directory.
pub const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
/// `CreateOptions`: the object must not be a directory.
pub const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
/// Access right: write file data.
pub const FILE_WRITE_DATA: u32 = 0x2;
/// Access right: append to the file.
pub const FILE_APPEND_DATA: u32 = 0x4;
/// DOS attribute: directory.
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
/// DOS attribute: read-only.
pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
/// DOS attribute: hidden.
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
/// DOS attribute: system.
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
/// DOS attribute: archive.
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
/// DOS attribute: no other attribute is set.
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
/// "Leave the attributes alone" in a set-attributes call.
pub const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
/// BSD user flag the core keeps opaque for DOS SYSTEM (the home macOS's own SMB mapping uses).
pub const UF_SYSTEM: u32 = 0x80;
/// BSD user flag for DOS READONLY.
pub const UF_READONLY: u32 = 0x1000;
/// BSD user flag for DOS HIDDEN.
pub const UF_HIDDEN: u32 = 0x8000;
/// DOS ARCHIVE is the opposite of BSD `SF_ARCHIVED` ("has been archived"): a new file starts with ARCHIVE set.
pub const SF_ARCHIVED: u32 = 0x1_0000;
/// Bytes per allocation unit the volume advertises.
pub const ALLOCATION_UNIT: u64 = 4096;
/// Seconds between 1601-01-01 (FILETIME) and 1970-01-01 (the core's clock).
const EPOCH_DIFF: i64 = 11_644_473_600;

/// The flag bits that stand for DOS attributes.
pub const DOS_FLAGS: u32 = UF_READONLY | UF_HIDDEN | UF_SYSTEM | SF_ARCHIVED;

/// A core timestamp as a FILETIME (100 ns since 1601), clamped to the representable range.
#[must_use]
pub fn to_filetime(t: Timestamp) -> u64 {
    let ticks =
        i128::from(t.secs.saturating_add(EPOCH_DIFF)) * 10_000_000 + i128::from(t.nanos / 100);
    u64::try_from(ticks.max(0)).unwrap_or(u64::MAX)
}

/// A FILETIME as a core timestamp.
#[must_use]
pub fn from_filetime(ft: u64) -> Timestamp {
    Timestamp {
        // `ft / 10^7` is below 2^41, so it fits `i64`.
        secs: i64::try_from(ft / 10_000_000).unwrap_or(i64::MAX) - EPOCH_DIFF,
        // `(ft % 10^7) * 100` is below 10^9, so it fits `u32`.
        nanos: u32::try_from((ft % 10_000_000) * 100).unwrap_or(0),
    }
}

/// A "leave it alone" time from a layer (0, or all ones).
#[must_use]
pub fn time_arg(ft: u64) -> Option<Timestamp> {
    (ft != 0 && ft != u64::MAX).then(|| from_filetime(ft))
}

/// One file's metadata with times already as FILETIME: what a layer's glue copies into its own
/// info struct.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileInfo {
    /// Inode number.
    pub ino: u64,
    /// DOS attribute bits.
    pub attrs: u32,
    /// Hard-link count.
    pub nlink: u32,
    /// Size in bytes (0 for a directory).
    pub size: u64,
    /// Size rounded up to [`ALLOCATION_UNIT`] (0 for a directory).
    pub alloc: u64,
    /// Creation time.
    pub btime: u64,
    /// Access time.
    pub atime: u64,
    /// Write time.
    pub mtime: u64,
    /// Change time.
    pub ctime: u64,
}

/// DOS attribute bits the core can hold, as BSD flags. `explicit`: an attribute set without
/// ARCHIVE clears it; a create always starts with ARCHIVE set, as NTFS does.
#[must_use]
pub fn flags_of(attrs: u32, explicit: bool) -> u32 {
    (if attrs & FILE_ATTRIBUTE_READONLY != 0 {
        UF_READONLY
    } else {
        0
    }) | (if attrs & FILE_ATTRIBUTE_HIDDEN != 0 {
        UF_HIDDEN
    } else {
        0
    }) | (if attrs & FILE_ATTRIBUTE_SYSTEM != 0 {
        UF_SYSTEM
    } else {
        0
    }) | (if explicit && attrs & FILE_ATTRIBUTE_ARCHIVE == 0 {
        SF_ARCHIVED
    } else {
        0
    })
}

/// A file reports ARCHIVE until an attribute set drops it, then NORMAL when no other bit is left,
/// as NTFS does. READONLY, HIDDEN and SYSTEM come from the flags; TEMPORARY and the rest have no
/// home.
#[must_use]
pub fn attr_bits(a: &Attr) -> u32 {
    if a.kind == FileKind::Dir {
        return FILE_ATTRIBUTE_DIRECTORY | dos_bits(a.flags);
    }
    let bits = dos_bits(a.flags)
        | (if a.flags & SF_ARCHIVED == 0 {
            FILE_ATTRIBUTE_ARCHIVE
        } else {
            0
        });
    if bits == 0 {
        FILE_ATTRIBUTE_NORMAL
    } else {
        bits
    }
}

/// The READONLY, HIDDEN and SYSTEM bits of BSD flags, as DOS attributes.
#[must_use]
pub fn dos_bits(flags: u32) -> u32 {
    (if flags & UF_READONLY != 0 {
        FILE_ATTRIBUTE_READONLY
    } else {
        0
    }) | (if flags & UF_HIDDEN != 0 {
        FILE_ATTRIBUTE_HIDDEN
    } else {
        0
    }) | (if flags & UF_SYSTEM != 0 {
        FILE_ATTRIBUTE_SYSTEM
    } else {
        0
    })
}

/// An `Attr` as a layer sees it.
#[must_use]
pub fn file_info(a: &Attr) -> FileInfo {
    let is_dir = a.kind == FileKind::Dir;
    FileInfo {
        ino: a.ino.0,
        attrs: attr_bits(a),
        nlink: a.nlink,
        // The core reports a directory's entry count as its size; Windows wants 0.
        size: if is_dir { 0 } else { a.size },
        alloc: if is_dir {
            0
        } else {
            a.size
                .div_ceil(ALLOCATION_UNIT)
                .saturating_mul(ALLOCATION_UNIT)
        },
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

    fn attr(kind: FileKind, flags: u32) -> Attr {
        let t = Timestamp { secs: 0, nanos: 0 };
        Attr {
            ino: Ino(7),
            kind,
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

    /// DOS bits survive the trip through BSD flags for every combination of the four bits: an
    /// attribute set without ARCHIVE drops it, a file with no bit left reads NORMAL.
    #[test]
    fn dos_bits_round_trip_through_flags_for_every_combination() {
        for bits in 0..16u32 {
            let attrs = ((bits & 1) * FILE_ATTRIBUTE_READONLY)
                | (((bits >> 1) & 1) * FILE_ATTRIBUTE_HIDDEN)
                | (((bits >> 2) & 1) * FILE_ATTRIBUTE_SYSTEM)
                | (((bits >> 3) & 1) * FILE_ATTRIBUTE_ARCHIVE);
            let got = attr_bits(&attr(FileKind::File, flags_of(attrs, true)));
            let want = if attrs == 0 {
                FILE_ATTRIBUTE_NORMAL
            } else {
                attrs
            };
            assert_eq!(got, want, "explicit set of {attrs:#x}");

            // A directory never reports ARCHIVE or NORMAL; the other three survive.
            let dir = attr_bits(&attr(FileKind::Dir, flags_of(attrs, true)));
            assert_eq!(
                dir,
                FILE_ATTRIBUTE_DIRECTORY
                    | (attrs
                        & (FILE_ATTRIBUTE_READONLY
                            | FILE_ATTRIBUTE_HIDDEN
                            | FILE_ATTRIBUTE_SYSTEM)),
                "directory with {attrs:#x}"
            );
        }
        // A create: ARCHIVE is on whatever the caller asked for, and the other bits are kept.
        for attrs in [
            0,
            FILE_ATTRIBUTE_READONLY,
            FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM,
        ] {
            let got = attr_bits(&attr(FileKind::File, flags_of(attrs, false)));
            assert_eq!(
                got,
                attrs | FILE_ATTRIBUTE_ARCHIVE,
                "create with {attrs:#x}"
            );
        }
        // NORMAL on a set means "no bits": it clears everything.
        assert_eq!(
            attr_bits(&attr(FileKind::File, flags_of(FILE_ATTRIBUTE_NORMAL, true))),
            FILE_ATTRIBUTE_NORMAL
        );
        assert_eq!(
            dos_bits(DOS_FLAGS),
            FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
        );
    }

    #[test]
    fn file_info_reports_directories_as_empty_and_rounds_allocation_up() {
        let f = file_info(&attr(FileKind::File, 0));
        assert_eq!((f.size, f.alloc, f.ino, f.nlink), (5000, 8192, 7, 1));
        let d = file_info(&Attr {
            size: 3,
            ..attr(FileKind::Dir, 0)
        });
        assert_eq!((d.size, d.alloc), (0, 0));
        let huge = file_info(&Attr {
            size: u64::MAX,
            ..attr(FileKind::File, 0)
        });
        // Rounding up past `u64::MAX` saturates instead of wrapping.
        assert_eq!(huge.alloc, u64::MAX);
    }

    #[test]
    fn filetime_round_trip_and_leave_alone_values() {
        let t = Timestamp {
            secs: 1_700_000_000,
            nanos: 123_456_700,
        };
        assert_eq!(from_filetime(to_filetime(t)), t);
        assert_eq!(
            to_filetime(Timestamp {
                secs: -EPOCH_DIFF - 10,
                nanos: 0
            }),
            0
        );
        assert_eq!(time_arg(0), None);
        assert_eq!(time_arg(u64::MAX), None);
        assert_eq!(time_arg(to_filetime(t)), Some(t));
        // The extremes neither panic nor wrap.
        assert_eq!(
            to_filetime(Timestamp {
                secs: i64::MAX,
                nanos: 0
            }),
            u64::MAX
        );
        let _ = from_filetime(u64::MAX - 1);
    }
}
