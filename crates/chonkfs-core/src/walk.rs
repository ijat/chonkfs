//! A bounded walk over a volume through the `Filesystem` calls a mount makes.
//!
//! Used to exercise a crafted image's directory tree, attributes, extended
//! attributes, symlinks and file data before it is served (the preflight) and
//! by the fuzz targets. Only a crash or hang matters, so per-call errors are
//! counted, not reported.

use std::collections::VecDeque;

use chonkfs_vfs::{FileKind, Filesystem, Ino};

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
}
