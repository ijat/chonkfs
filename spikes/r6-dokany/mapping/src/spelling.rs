//! The stored spelling of a path (D4): what a case-insensitive volume has stored, for a path a
//! program opened with different letters.
//!
//! No `Filesystem` call returns an inode's name, so each component is found by `lookup` and then
//! by a `readdir` of its parent for the entry with that inode. The scan is paid only under v2 on a
//! case-insensitive volume, once per component of each path a layer asks about.

use std::sync::atomic::Ordering::Relaxed;

use chonkfs_format::name_key;
use chonkfs_vfs::{FileKind, Filesystem, Ino, VfsError};

use crate::mapper::{Mapper, Node, components};
use crate::open::Mapping;
use crate::status::{
    STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND, St, status_of, vfs,
};

impl Mapper {
    /// The path as the volume stored it: every component spelled as its directory entry spells it.
    ///
    /// Under v1, or on a case-sensitive volume, the given spelling is the stored one: `path` comes
    /// back as it is and the core is not asked. Otherwise each component is looked up and its
    /// parent listed for the entry with the same inode; with several names for one inode in one
    /// directory (hard links) the entry the lookup resolved to wins, else the first in `readdir`
    /// order. A missing component is the walk's error (`STATUS_OBJECT_NAME_NOT_FOUND` for the last,
    /// `STATUS_OBJECT_PATH_NOT_FOUND` before it), never a partial path.
    pub fn stored_path(&self, path: &[u16]) -> St<Vec<u16>> {
        if self.mapping() != Mapping::V2 || self.case_sensitive {
            return Ok(path.to_vec());
        }
        let r = self.stored_walk(path);
        self.logged("stored_path", Some(path), r)
    }

    /// [`stored_path`](Self::stored_path), or `None` when it is not wanted or must not be used: a
    /// layer with room for `cap_units` UTF-16 units asks for it on `Open`. A driver may accept a
    /// normalized name only when it differs from the requested one in case (one driver's `create.c`: a different
    /// length, as an NFD spelling of an NFC name has, fails the open with `STATUS_OBJECT_NAME_INVALID`),
    /// so a stored path of another length than `path`, one that does not fit, or a failed walk is
    /// logged and leaves the layer's own answer.
    pub fn stored_path_fitting(&self, path: &[u16], cap_units: usize) -> Option<Vec<u16>> {
        if self.mapping() != Mapping::V2 || self.case_sensitive {
            return None;
        }
        let stored = self.stored_path(path).ok()?;
        if stored.len() > cap_units {
            eprintln!("cb stored_path: {} units do not fit {cap_units}; name left unset", stored.len());
            return None;
        }
        if stored.len() != path.len() {
            eprintln!(
                "cb stored_path {:?}: stored spelling has another length ({} vs {} units); name left unset",
                String::from_utf16_lossy(path),
                stored.len(),
                path.len()
            );
            return None;
        }
        Some(stored)
    }

    fn stored_walk(&self, path: &[u16]) -> St<Vec<u16>> {
        let comps = components(path)?;
        if comps.is_empty() {
            return Ok(vec![u16::from(b'\\')]);
        }
        let mut out = Vec::with_capacity(path.len());
        let mut cur = self.root()?;
        for (i, c) in comps.iter().enumerate() {
            if cur.attr.kind != FileKind::Dir {
                return Err(STATUS_NOT_A_DIRECTORY);
            }
            let is_last = i + 1 == comps.len();
            let e = self.lookup(cur.ino, c).map_err(|e| {
                if matches!(e, VfsError::NotFound) && !is_last {
                    STATUS_OBJECT_PATH_NOT_FOUND
                } else {
                    status_of(&e)
                }
            })?;
            // The old node is dropped (its reference forgotten) once the next one is held.
            let child = Node { m: self, ino: e.attr.ino, attr: e.attr, owned: true };
            let name = self.entry_name(cur.ino, c, child.ino)?;
            out.push(u16::from(b'\\'));
            out.extend(String::from_utf8_lossy(&name).encode_utf16());
            cur = child;
        }
        Ok(out)
    }

    /// The name `parent` stores for `target`, which `given` resolved to. Names are counted into
    /// `Counts::spelling_scanned`.
    fn entry_name(&self, parent: Ino, given: &[u8], target: Ino) -> St<Vec<u8>> {
        let given_key = std::str::from_utf8(given).map(|g| name_key(g, false)).ok();
        let mut first: Option<Vec<u8>> = None;
        let mut hit: Option<Vec<u8>> = None;
        let mut scanned = 0u64;
        let r = vfs(self.fs.readdir(parent, None, 0, &mut |e| {
            scanned += 1;
            if e.ino != target || e.name == b"." || e.name == b".." {
                return true;
            }
            let same_key = given_key
                .as_ref()
                .zip(std::str::from_utf8(&e.name).ok())
                .is_some_and(|(k, n)| *k == name_key(n, false));
            if e.name == given || same_key {
                hit = Some(e.name.clone());
                return false; // found: stop listing
            }
            first.get_or_insert_with(|| e.name.clone());
            true
        }));
        self.counts.spelling_scanned.fetch_add(scanned, Relaxed);
        r?;
        // Not listed under any name: removed (or renamed away) since the lookup.
        hit.or(first).ok_or(STATUS_OBJECT_NAME_NOT_FOUND)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering::Relaxed;

    use chonkfs_core::testing::fixture;
    use chonkfs_vfs::{Ctx, Filesystem, Ino};

    use crate::mapper::Mapper;
    use crate::open::Mapping;
    use crate::status::{STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND};
    use crate::attrs::FILE_DIRECTORY_FILE;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn mapper(case_sensitive: bool, mapping: Mapping) -> Mapper {
        Mapper::new(Arc::new(fixture(case_sensitive).vol), false, mapping)
    }

    fn make(m: &Mapper, path: &str, dir: bool) {
        let (f, _) = m.create(&w(path), if dir { FILE_DIRECTORY_FILE } else { 0 }, 0).unwrap();
        let h = m.publish(f, &w(path));
        // SAFETY: just published, retired once.
        unsafe { m.retire(h) };
    }

    fn stored(m: &Mapper, path: &str) -> String {
        String::from_utf16(&m.stored_path(&w(path)).unwrap()).unwrap()
    }

    #[test]
    fn case_only_differences_come_back_as_stored() {
        let m = mapper(false, Mapping::V2);
        make(&m, "\\fileFILE", false);
        assert_eq!(stored(&m, "\\FILEfile"), "\\fileFILE");
        make(&m, "\\Dir", true);
        make(&m, "\\Dir\\Sub", true);
        make(&m, "\\Dir\\Sub\\f", false);
        assert_eq!(stored(&m, "\\dIR\\sUB\\F"), "\\Dir\\Sub\\f");
        assert_eq!(stored(&m, "\\"), "\\");
        assert!(m.counts.spelling_scanned.load(Relaxed) > 0);
        assert_eq!(m.counts.held.load(Relaxed), 0, "every lookup reference is given back");
    }

    #[test]
    fn nfd_spelling_returns_the_stored_nfc_name() {
        let m = mapper(false, Mapping::V2);
        make(&m, "\\\u{e9}.txt", false);
        assert_eq!(stored(&m, "\\e\u{301}.txt"), "\\\u{e9}.txt");
    }

    #[test]
    fn case_sensitive_volume_and_v1_do_not_scan() {
        let m = mapper(true, Mapping::V2);
        make(&m, "\\a", false);
        assert_eq!(stored(&m, "\\A"), "\\A"); // the input, even for a name that does not exist
        assert_eq!(m.counts.spelling_scanned.load(Relaxed), 0);
        let m = mapper(false, Mapping::V1);
        make(&m, "\\a", false);
        assert_eq!(stored(&m, "\\A"), "\\A");
        assert_eq!(m.counts.spelling_scanned.load(Relaxed), 0);
        assert_eq!(m.stored_path_fitting(&w("\\A"), 100), None);
    }

    #[test]
    fn hard_links_in_one_directory_answer_with_the_entry_the_lookup_hit() {
        let m = mapper(false, Mapping::V2);
        make(&m, "\\a", false);
        let a = m.fs.lookup(Ino::ROOT, b"a").unwrap();
        let b = m.fs.link(&Ctx::default(), a.attr.ino, Ino::ROOT, b"B").unwrap();
        m.fs.forget(a.attr.ino, 1);
        m.fs.forget(b.attr.ino, 1);
        assert_eq!(stored(&m, "\\b"), "\\B");
        assert_eq!(stored(&m, "\\A"), "\\a");
        assert_eq!(stored(&m, "\\B"), "\\B");
    }

    #[test]
    fn a_missing_component_is_the_walks_error() {
        let m = mapper(false, Mapping::V2);
        make(&m, "\\d", true);
        assert_eq!(m.stored_path(&w("\\D\\x")).err(), Some(STATUS_OBJECT_NAME_NOT_FOUND));
        assert_eq!(m.stored_path(&w("\\x\\y")).err(), Some(STATUS_OBJECT_PATH_NOT_FOUND));
        assert_eq!(m.counts.held.load(Relaxed), 0);
    }

    #[test]
    fn fitting_leaves_a_path_that_does_not_fit_unset() {
        let m = mapper(false, Mapping::V2);
        make(&m, "\\Name", false);
        assert_eq!(m.stored_path_fitting(&w("\\NAME"), 5).map(|p| String::from_utf16(&p).unwrap()), Some("\\Name".into()));
        assert_eq!(m.stored_path_fitting(&w("\\NAME"), 4), None);
        assert_eq!(m.stored_path_fitting(&w("\\missing"), 100), None);
        // An NFD spelling of an NFC name has another length: the driver would refuse the open.
        make(&m, "\\\u{e9}", false);
        assert_eq!(stored(&m, "\\e\u{301}"), "\\\u{e9}");
        assert_eq!(m.stored_path_fitting(&w("\\e\u{301}"), 100), None);
    }
}
