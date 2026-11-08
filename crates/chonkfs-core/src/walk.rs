//! A bounded walk over a volume through the `Filesystem` calls a mount makes.
//!
//! Used to exercise a crafted image's directory tree, attributes, extended
//! attributes, symlinks and file data before it is served (the preflight) and
//! by the fuzz targets. Only a crash or hang matters, so per-call errors are
//! counted, not reported.

use std::collections::VecDeque;
use std::ops::Bound;

use chonkfs_format::{RecoveryRecord, decode_pack_key};
use chonkfs_vfs::{FileKind, Filesystem, Ino};
use redb::ReadableTable;

use crate::checked::{Checked, KeyOrder};
use crate::schema::{RECOVERY, open_optional};
use crate::volume::Volume;

/// Directories listed at most.
pub const MAX_DIRS: usize = 64;
/// Directory entries seen at most, over all directories.
pub const MAX_ENTRIES: usize = 512;
/// Directory levels below the root descended at most.
pub const MAX_DEPTH: usize = 16;
/// Regular files read at most.
pub const MAX_FILES: usize = 16;
/// Bytes read from the start of each file at most.
pub const MAX_READ: u64 = 64 * 1024;
/// Extended attribute names of one inode looked up at most.
pub const MAX_XATTRS: usize = 16;
/// Rows of `fs.recovery` decoded at most by [`scan_recovery_rows`]. A limit
/// of the scan, not of the format.
pub const MAX_RECOVERY_ROWS: usize = 512;

/// What [`bounded_walk`] touched.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WalkReport {
    /// Directories listed.
    pub dirs: usize,
    /// Directory entries seen, `.` and `..` included.
    pub entries: usize,
    /// Regular files read.
    pub files: usize,
    /// Calls that returned an error (ignored by the walk).
    pub errors: usize,
    /// The first regular file met and its size.
    pub first_file: Option<(Ino, u64)>,
}

/// Lists directories breadth-first from the root, then for every entry reads
/// its attributes, extended attributes, symlink target or the start of its
/// data. The `MAX_*` bounds limit the work however many rows the image
/// claims, and make a directory loop end. Errors are counted and otherwise
/// ignored: the point is that nothing in the image makes a call panic or
/// hang.
pub fn bounded_walk(fs: &impl Filesystem) -> WalkReport {
    let mut report = WalkReport::default();
    let mut queue = VecDeque::from([(Ino::ROOT, 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if report.dirs == MAX_DIRS {
            break;
        }
        report.dirs += 1;
        let mut children = Vec::new();
        let listed = fs.readdir(dir, None, 0, &mut |e| {
            if report.entries == MAX_ENTRIES {
                return false;
            }
            report.entries += 1;
            if e.name != b"." && e.name != b".." {
                children.push(e.ino);
            }
            true
        });
        report.errors += usize::from(listed.is_err());
        for ino in children {
            let Ok(attr) = fs.getattr(ino, None) else {
                report.errors += 1;
                continue;
            };
            xattrs(fs, ino, &mut report);
            match attr.kind {
                FileKind::Dir if depth < MAX_DEPTH => queue.push_back((ino, depth + 1)),
                FileKind::File if report.files < MAX_FILES => {
                    report.files += 1;
                    let read = fs.read(ino, None, 0, read_len(attr.size));
                    report.errors += usize::from(read.is_err());
                    report.first_file.get_or_insert((ino, attr.size));
                }
                FileKind::Symlink => {
                    report.errors += usize::from(fs.readlink(ino).is_err());
                }
                _ => {}
            }
        }
    }
    report
}

/// What [`scan_recovery_rows`] touched.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryScan {
    /// Rows read and decoded, good or bad.
    pub rows: usize,
    /// Rows whose key or value didn't decode, plus a refusal or read error
    /// that ended the scan.
    pub errors: usize,
}

/// Reads and decodes up to [`MAX_RECOVERY_ROWS`] rows of `fs.recovery`.
///
/// The delete path reads this table inside write transactions
/// (`drop_live_bytes`), where a panic on a damaged page ends the daemon, and
/// [`bounded_walk`] never enters it. Like the walk this only looks for a
/// crash or hang: errors are counted, the scan stops quietly at the cap, and
/// a volume without the table is a scan of nothing. Every row goes through
/// [`Checked`], as every scan of an image's rows does.
pub fn scan_recovery_rows(vol: &Volume) -> RecoveryScan {
    let mut scan = RecoveryScan::default();
    let table = match vol
        .shared
        .read_txn()
        .and_then(|txn| open_optional(&txn, RECOVERY))
    {
        Ok(Some(table)) => table,
        Ok(None) => return scan,
        Err(_) => {
            scan.errors += 1;
            return scan;
        }
    };
    let Ok(iter) = table.iter() else {
        scan.errors += 1;
        return scan;
    };
    let order = KeyOrder::new("fs.recovery", (Bound::Unbounded, Bound::Unbounded));
    for row in Checked::new(iter, order).take(MAX_RECOVERY_ROWS) {
        let Ok((key, value)) = row else {
            scan.errors += 1;
            break;
        };
        scan.rows += 1;
        scan.errors += usize::from(
            decode_pack_key(key.value()).is_err() || RecoveryRecord::decode(value.value()).is_err(),
        );
    }
    scan
}

fn read_len(size: u64) -> u32 {
    u32::try_from(size.min(MAX_READ)).unwrap_or(0)
}

fn xattrs(fs: &impl Filesystem, ino: Ino, report: &mut WalkReport) {
    match fs.listxattr(ino) {
        Ok(names) => {
            for name in names.into_iter().take(MAX_XATTRS) {
                report.errors += usize::from(fs.getxattr(ino, &name).is_err());
            }
        }
        Err(_) => report.errors += 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fixture;

    #[test]
    fn walks_an_empty_volume() {
        let f = fixture(false);
        let r = bounded_walk(&f.vol);
        assert_eq!(r.dirs, 1);
        assert_eq!(r.files, 0);
        assert_eq!(r.errors, 0);
        assert_eq!(r.first_file, None);
    }

    #[test]
    fn counts_directories_files_and_the_first_file() {
        use chonkfs_vfs::{Ctx, OpenFlags};
        let f = fixture(false);
        let ctx = Ctx::default();
        let sub = f.vol.mkdir(&ctx, Ino::ROOT, b"sub", 0o755).unwrap();
        let flags = OpenFlags {
            read: true,
            write: true,
            ..OpenFlags::default()
        };
        let (e, fh) = f
            .vol
            .create(&ctx, sub.attr.ino, b"a", 0o644, flags, true)
            .unwrap();
        f.vol.write(e.attr.ino, Some(fh), 0, b"hello").unwrap();
        f.vol.release(e.attr.ino, fh);
        let r = bounded_walk(&f.vol);
        assert_eq!(r.dirs, 2);
        assert_eq!(r.files, 1);
        assert_eq!(r.errors, 0);
        assert_eq!(r.first_file, Some((e.attr.ino, 5)));
        assert!(r.entries >= 4, "{r:?}");
    }

    fn recovery_fixture() -> crate::testing::Fixture {
        use chonkfs_format::{CREATE_FEATURES, RO_COMPAT_RECOVERY};
        let f = fixture(false);
        assert!(f.vol.shared.recovery, "the default fixture has the bit");
        assert_ne!(CREATE_FEATURES.ro_compat & RO_COMPAT_RECOVERY, 0);
        f
    }

    /// Inserts `rows` raw rows (key = pack id) in one transaction.
    fn insert_rows(vol: &Volume, rows: impl IntoIterator<Item = (u64, Vec<u8>)>) {
        let txn = vol.shared.meta.begin_write().unwrap();
        {
            let mut t = txn.open_table(RECOVERY).unwrap();
            for (id, value) in rows {
                t.insert(chonkfs_format::pack_key(id).as_slice(), value.as_slice())
                    .unwrap();
            }
        }
        txn.commit().unwrap();
    }

    #[test]
    fn a_scan_of_no_table_or_no_rows_counts_nothing() {
        // No bit, no table.
        let f = crate::testing::fixture_v1(false);
        assert_eq!(scan_recovery_rows(&f.vol), RecoveryScan::default());
        // The bit, a table with no rows (created by a write that opens it).
        let f = recovery_fixture();
        insert_rows(&f.vol, []);
        assert_eq!(scan_recovery_rows(&f.vol), RecoveryScan::default());
    }

    #[test]
    fn a_scan_stops_quietly_at_the_cap() {
        let f = recovery_fixture();
        let n = MAX_RECOVERY_ROWS as u64 + 88;
        insert_rows(&f.vol, (1..=n).map(|id| (id, Vec::new())));
        let scan = scan_recovery_rows(&f.vol);
        // Empty values don't decode; the scan still ends at the cap.
        assert_eq!(scan.rows, MAX_RECOVERY_ROWS);
        assert_eq!(scan.errors, MAX_RECOVERY_ROWS);
    }

    #[test]
    fn a_bad_row_is_counted_and_a_good_one_is_not() {
        let f = recovery_fixture();
        let row = RecoveryRecord {
            data: 1,
            parity_shards: 1,
            pack_checksum: chonkfs_format::Checksum([1; 32]),
            parity: chonkfs_format::ExtentRef {
                len: 4096,
                ..chonkfs_format::ExtentRef::default()
            },
            hashes: vec![[0; 8]; 2],
        }
        .encode();
        insert_rows(&f.vol, [(900, row), (901, vec![0xff; 5])]);
        let scan = scan_recovery_rows(&f.vol);
        assert_eq!(scan.errors, 1, "{scan:?}");
        assert!(scan.rows >= 2);
    }
}
