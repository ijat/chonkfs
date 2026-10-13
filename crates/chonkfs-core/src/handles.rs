//! Open file and directory handles.
//!
//! A handle is an [`Fh`] the volume issued for `open`, `create` or `opendir`.
//! Directory handles also carry the listing snapshot of the enumeration in
//! progress (readdir offsets are positions in it).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use chonkfs_vfs::{DirEntry, Fh};

/// A directory listing frozen at the start of an enumeration.
pub(crate) type Snapshot = Arc<Vec<DirEntry>>;

#[derive(Debug)]
struct Handle {
    ino: u64,
    /// Every write on this handle goes to the end of the file.
    append: bool,
    /// `Some` for directory handles.
    dir: Option<Option<Snapshot>>,
}

#[derive(Debug)]
struct Table {
    next: u64,
    map: HashMap<u64, Handle>,
}

/// All live handles. The mutex is held only for map updates.
#[derive(Debug)]
pub(crate) struct Handles {
    table: Mutex<Table>,
}

impl Default for Handles {
    fn default() -> Self {
        Self {
            table: Mutex::new(Table {
                next: 1,
                map: HashMap::new(),
            }),
        }
    }
}

impl Handles {
    fn lock(&self) -> MutexGuard<'_, Table> {
        // The table is consistent after every statement, so a poisoned lock is usable.
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn issue(&self, handle: Handle) -> Fh {
        let mut t = self.lock();
        let fh = t.next;
        t.next += 1;
        t.map.insert(fh, handle);
        Fh(fh)
    }

    /// A handle on the file `ino`.
    pub fn open_file(&self, ino: u64, append: bool) -> Fh {
        self.issue(Handle {
            ino,
            append,
            dir: None,
        })
    }

    /// Whether `fh` is a handle opened for appending. Unknown handles (a late
    /// call after a forced unmount) are not.
    pub fn is_append(&self, fh: Fh) -> bool {
        self.lock().map.get(&fh.0).is_some_and(|h| h.append)
    }

    /// A handle on the directory `ino`, with no listing yet.
    pub fn open_dir(&self, ino: u64) -> Fh {
        self.issue(Handle {
            ino,
            append: false,
            dir: Some(None),
        })
    }

    /// Removes the handle and returns its inode; `None` if it isn't open.
    pub fn release(&self, fh: Fh) -> Option<u64> {
        self.lock().map.remove(&fh.0).map(|h| h.ino)
    }

    /// Whether `fh` is an open directory handle on `ino`.
    pub fn is_dir_handle(&self, fh: Fh, ino: u64) -> bool {
        self.lock()
            .map
            .get(&fh.0)
            .is_some_and(|h| h.ino == ino && h.dir.is_some())
    }

    /// The listing the directory handle is enumerating, if one is in progress.
    pub fn snapshot(&self, fh: Fh) -> Option<Snapshot> {
        self.lock().map.get(&fh.0)?.dir.as_ref()?.clone()
    }

    /// Replaces (or with `None` drops) the handle's listing.
    pub fn set_snapshot(&self, fh: Fh, snapshot: Option<Snapshot>) {
        if let Some(Handle {
            dir: Some(slot), ..
        }) = self.lock().map.get_mut(&fh.0)
        {
            *slot = snapshot;
        }
    }

    /// Forgets every handle: the kernel session is over.
    pub fn clear(&self) {
        self.lock().map.clear();
    }
}

#[cfg(test)]
mod tests {
    use chonkfs_vfs::{FileKind, Ino};

    use super::*;

    fn listing() -> Snapshot {
        Arc::new(vec![DirEntry {
            ino: Ino(1),
            kind: FileKind::Dir,
            name: b".".to_vec(),
            next: 1,
        }])
    }

    #[test]
    fn handles_start_at_one_and_are_not_reused() {
        let h = Handles::default();
        let a = h.open_file(10, false);
        let b = h.open_dir(11);
        assert_eq!((a, b), (Fh(1), Fh(2)));
        assert_eq!(h.release(a), Some(10));
        assert_eq!(h.release(a), None);
        assert_eq!(h.open_file(10, false), Fh(3));
    }

    #[test]
    fn snapshots_belong_to_directory_handles() {
        let h = Handles::default();
        let file = h.open_file(5, false);
        let dir = h.open_dir(6);
        assert!(h.is_dir_handle(dir, 6));
        assert!(!h.is_dir_handle(dir, 5));
        assert!(!h.is_dir_handle(file, 5));
        h.set_snapshot(file, Some(listing()));
        assert!(h.snapshot(file).is_none());
        assert!(h.snapshot(dir).is_none());
        h.set_snapshot(dir, Some(listing()));
        assert_eq!(h.snapshot(dir).map(|s| s.len()), Some(1));
        h.set_snapshot(dir, None);
        assert!(h.snapshot(dir).is_none());
    }

    #[test]
    fn append_is_a_property_of_the_handle() {
        let h = Handles::default();
        let plain = h.open_file(3, false);
        let append = h.open_file(3, true);
        assert!(!h.is_append(plain));
        assert!(h.is_append(append));
        assert!(!h.is_append(h.open_dir(3)));
        assert!(!h.is_append(Fh(99)));
    }

    #[test]
    fn clear_invalidates_handles() {
        let h = Handles::default();
        let fh = h.open_dir(2);
        h.clear();
        assert!(!h.is_dir_handle(fh, 2));
        assert_eq!(h.release(fh), None);
    }
}
