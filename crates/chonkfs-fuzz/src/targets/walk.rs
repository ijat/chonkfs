//! A bounded walk over a volume through the `Filesystem` calls a mount makes.

use std::collections::VecDeque;

use chonkfs_vfs::{FileKind, Filesystem, Ino};

/// Directories listed at most.
const MAX_DIRS: usize = 64;
/// Directory entries seen at most, over all directories.
const MAX_ENTRIES: usize = 512;
/// Directory levels below the root descended at most.
const MAX_DEPTH: usize = 16;
/// Regular files read at most.
const MAX_FILES: usize = 16;
/// Bytes read from the start of each file at most.
const MAX_READ: u64 = 64 * 1024;
/// Extended attribute names of one inode looked up at most.
const MAX_XATTRS: usize = 16;

/// Lists directories breadth-first from the root, then for every entry
/// reads its attributes, extended attributes, symlink target or the start of
/// its data. The counters above bound the work however many rows the image
/// claims, and make a directory loop end. Results are ignored: only a crash
/// matters. Returns the first regular file met and its size.
pub(super) fn walk(fs: &impl Filesystem) -> Option<(Ino, u64)> {
    let mut first_file = None;
    let (mut dirs, mut entries, mut files) = (0, 0, 0);
    let mut queue = VecDeque::from([(Ino::ROOT, 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if dirs == MAX_DIRS {
            break;
        }
        dirs += 1;
        let mut children = Vec::new();
        let _ = fs.readdir(dir, None, 0, &mut |e| {
            if entries == MAX_ENTRIES {
                return false;
            }
            entries += 1;
            if e.name != b"." && e.name != b".." {
                children.push(e.ino);
            }
            true
        });
        for ino in children {
            let Ok(attr) = fs.getattr(ino, None) else {
                continue;
            };
            xattrs(fs, ino);
            match attr.kind {
                FileKind::Dir if depth < MAX_DEPTH => queue.push_back((ino, depth + 1)),
                FileKind::File if files < MAX_FILES => {
                    files += 1;
                    let _ = fs.read(ino, None, 0, read_len(attr.size));
                    first_file.get_or_insert((ino, attr.size));
                }
                FileKind::Symlink => {
                    let _ = fs.readlink(ino);
                }
                _ => {}
            }
        }
    }
    first_file
}

fn read_len(size: u64) -> u32 {
    u32::try_from(size.min(MAX_READ)).unwrap_or(0)
}

fn xattrs(fs: &impl Filesystem, ino: Ino) {
    if let Ok(names) = fs.listxattr(ino) {
        for name in names.into_iter().take(MAX_XATTRS) {
            let _ = fs.getxattr(ino, &name);
        }
    }
}
