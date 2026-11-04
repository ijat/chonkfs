//! Deleting unlinked inodes once nothing refers to them.
//!
//! An inode whose link count reached 0 is listed in `fs.orphan` and keeps all
//! its rows until the kernel has forgotten it and no handle is open. Purging
//! deletes the rows in one transaction, releasing every mapping (see
//! `release.rs`: kind-1 extents, and chunk references that may free packs),
//! and only then frees the space (I-DEFER): freed before the transaction
//! commits, a crash could leave a committed inode pointing at reusable space.

use chonkfs_format::{ExtentRef, FileKind, inode_key, inode_range};

use crate::checked::drain;
use crate::data::drain_mappings;
use crate::error::{CoreError, Result};
use crate::release::release;
use crate::schema::{Tables, bounds, find_inode, list_orphans};
use crate::volume::Shared;

impl Shared {
    /// Deletes every orphan nothing refers to; returns how many.
    ///
    /// The caller must have exclusive use of the volume (the epoch write lock,
    /// or sole ownership during open and close): a purge racing a mutation of
    /// the same inode would lose the mutation.
    pub(crate) fn purge_orphans(&self) -> Result<usize> {
        let txn = self.meta.begin_write()?;
        let mut extents: Vec<ExtentRef> = Vec::new();
        let purged = {
            let mut t = Tables::open(&txn, self.packed, self.recovery)?;
            let candidates: Vec<u64> = list_orphans(&t.orphan)?
                .into_iter()
                .filter(|ino| !self.refs.is_referenced(*ino))
                .collect();
            for ino in &candidates {
                purge_one(&mut t, *ino, &mut extents)?;
            }
            candidates.len()
        };
        if purged == 0 {
            txn.abort()?;
            return Ok(0);
        }
        txn.commit()?;
        self.dirty.store(true, std::sync::atomic::Ordering::Release);
        let mut first_failure = None;
        for e in &extents {
            if let Err(err) = self.meta.store().free(e) {
                tracing::error!(error = %err, "freeing a purged extent failed");
                first_failure.get_or_insert(err);
            }
        }
        match first_failure {
            None => Ok(purged),
            Some(err) => Err(CoreError::Store(err)),
        }
    }
}

/// Removes every row of `ino` and releases its mappings; the space that frees
/// is appended to `extents`.
///
/// The rows come from the image, so they are drained through checked scans
/// (see `checked.rs`): a regular file's mappings must start inside its size
/// and be spaced as the format requires (`drain_mappings`); an inode that is
/// missing or not a regular file has no mappings at all, and a missing one no
/// extended attributes. Anything else is corruption, which fails the purge
/// transaction and with it a writable open (D3: skipping such rows would free
/// or keep the wrong space); a read-only open never purges.
fn purge_one(t: &mut Tables<'_>, ino: u64, extents: &mut Vec<ExtentRef>) -> Result<()> {
    let key = inode_key(ino);
    // Read before the row goes: it bounds what the drains below may meet.
    let rec = find_inode(&t.inode, ino)?;
    t.inode.remove(key.as_slice())?;
    t.symlink.remove(key.as_slice())?;
    t.orphan.remove(key.as_slice())?;
    let range = inode_range(ino);
    let mappings = match &rec {
        Some(r) if r.kind == FileKind::File => drain_mappings(&mut t.extmap, ino, 0, r.size)?,
        _ => {
            let what = if rec.is_some() {
                "not a regular file"
            } else {
                "missing"
            };
            drain(
                &mut t.extmap,
                format!("orphan {ino} ({what}): extent map rows"),
                bounds(&range),
                Some(0),
                |_, _| Ok(()),
            )?;
            Vec::new()
        }
    };
    drain(
        &mut t.xattr,
        format!("orphan {ino}: extended attribute rows"),
        bounds(&range),
        rec.is_none().then_some(0),
        |_, _| Ok(()),
    )?;
    for m in &mappings {
        release(t, m, extents)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use chonkfs_format::{CodecId, ExtentMapping, TransformId, extmap_key};
    use chonkfs_meta::Meta;
    use chonkfs_store::OpenOptions;
    use chonkfs_store::Store;
    use chonkfs_store::testing::SimDisk;
    use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};
    use std::sync::Arc;

    use crate::schema::EXTMAP;
    use crate::testing::{fixture, orphans, reopen};

    const CTX: Ctx = Ctx {
        uid: 1,
        gid: 1,
        pid: 0,
    };

    fn rw() -> OpenFlags {
        OpenFlags {
            read: true,
            write: true,
            ..OpenFlags::default()
        }
    }

    fn counts(vol: &crate::Volume, ino: Ino) -> (u64, u64) {
        vol.shared.refs.counts(ino.0)
    }

    #[test]
    fn every_call_that_returns_an_entry_adds_one_lookup_reference() {
        let f = fixture(false);
        let v = &f.vol;
        let root = Ino::ROOT;
        let dir = v.mkdir(&CTX, root, b"d", 0o755).unwrap().attr.ino;
        assert_eq!(counts(v, dir), (1, 0));
        v.lookup(root, b"d").unwrap();
        v.lookup(dir, b"..").unwrap();
        v.lookup(dir, b".").unwrap();
        assert_eq!(counts(v, dir), (3, 0));
        assert_eq!(
            counts(v, root),
            (1, 0),
            "'..' of a child counts as a lookup of the root"
        );

        let (e, fh) = v.create(&CTX, root, b"f", 0o644, rw(), true).unwrap();
        let file = e.attr.ino;
        assert_eq!(
            counts(v, file),
            (1, 1),
            "create: one lookup reference, one open"
        );
        v.link(&CTX, file, root, b"l").unwrap();
        assert_eq!(counts(v, file), (2, 1));
        let sym = v.symlink(&CTX, root, b"s", b"t").unwrap().attr.ino;
        let node = v
            .mknod(&CTX, root, b"n", chonkfs_vfs::FileKind::Fifo, 0o600, 0)
            .unwrap()
            .attr
            .ino;
        assert_eq!((counts(v, sym), counts(v, node)), ((1, 0), (1, 0)));

        // A create that finds the file already there still hands out a reference.
        let (_, fh2) = v.create(&CTX, root, b"f", 0o644, rw(), false).unwrap();
        assert_eq!(counts(v, file), (3, 2));
        v.release(file, fh);
        v.release(file, fh2);
        v.forget(file, 3);
        assert_eq!(counts(v, file), (0, 0));
        // Failed calls hand out nothing.
        assert!(v.lookup(root, b"nope").is_err());
        assert!(v.mkdir(&CTX, root, b"d", 0o755).is_err());
        assert_eq!(counts(v, dir), (3, 0));
    }

    #[test]
    fn open_and_opendir_count_until_released() {
        let f = fixture(false);
        let v = &f.vol;
        let file = v.create(&CTX, Ino::ROOT, b"f", 0o644, rw(), true).unwrap();
        let (file_ino, create_fh) = (file.0.attr.ino, file.1);
        v.release(file_ino, create_fh);
        let a = v.open(&CTX, file_ino, rw()).unwrap();
        let b = v.open(&CTX, file_ino, rw()).unwrap();
        assert_eq!(counts(v, file_ino), (1, 2));
        v.release(file_ino, a);
        assert_eq!(counts(v, file_ino), (1, 1));
        v.release(file_ino, b);
        v.release(file_ino, b);
        assert_eq!(counts(v, file_ino), (1, 0));
        let d = v.opendir(&CTX, Ino::ROOT).unwrap();
        assert_eq!(counts(v, Ino::ROOT), (0, 1));
        v.releasedir(Ino::ROOT, d);
        assert_eq!(counts(v, Ino::ROOT), (0, 0));
    }

    #[test]
    fn purge_waits_for_lookups_and_opens() {
        let f = fixture(false);
        let v = &f.vol;
        let (e, fh) = v.create(&CTX, Ino::ROOT, b"f", 0o644, rw(), true).unwrap();
        let ino = e.attr.ino;
        v.unlink(&CTX, Ino::ROOT, b"f").unwrap();
        assert_eq!(v.shared.purge_orphans().unwrap(), 0, "referenced and open");
        v.forget(ino, 1);
        assert_eq!(v.shared.purge_orphans().unwrap(), 0, "still open");
        v.release(ino, fh);
        assert_eq!(v.shared.purge_orphans().unwrap(), 1);
        assert!(orphans(v).is_empty());
        assert_eq!(v.shared.purge_orphans().unwrap(), 0);
    }

    #[test]
    fn destroy_forgets_references_and_handles_so_close_can_purge() {
        let f = fixture(false);
        let v = &f.vol;
        let (e, fh) = v.create(&CTX, Ino::ROOT, b"f", 0o644, rw(), true).unwrap();
        let dir_fh = v.opendir(&CTX, Ino::ROOT).unwrap();
        v.unlink(&CTX, Ino::ROOT, b"f").unwrap();
        v.destroy();
        assert_eq!(counts(v, e.attr.ino), (0, 0));
        // A late release (after a forced unmount) is harmless.
        v.release(e.attr.ino, fh);
        v.releasedir(Ino::ROOT, dir_fh);
        assert_eq!(v.shared.purge_orphans().unwrap(), 1);
    }

    /// Writes a data extent and maps it into `ino` as its 5000 bytes of data,
    /// bypassing the data path.
    fn attach_extent(vol: &crate::Volume, ino: Ino) -> chonkfs_format::ExtentRef {
        let extent = vol.shared.meta.store().write_extent(&[9u8; 5000]).unwrap();
        let txn = vol.shared.meta.begin_write().unwrap();
        {
            let mut t = txn.open_table(EXTMAP).unwrap();
            let mapping = ExtentMapping {
                codec: CodecId::RAW,
                transform: TransformId::NONE,
                logical_len: 5000,
                extent,
            };
            t.insert(extmap_key(ino.0, 0).as_slice(), mapping.encode().as_slice())
                .unwrap();
        }
        txn.commit().unwrap();
        // A mapping lies inside its file's size (a purge refuses one past it).
        crate::testing::edit_inode(vol, ino.0, |r| r.size = 5000);
        extent
    }

    fn reopened_meta(image: Vec<u8>) -> Meta {
        let (store, _) = Store::open(
            SimDisk::from_image(image),
            OpenOptions {
                writable: false,
                rollback: 0,
            },
        )
        .unwrap();
        Meta::open(Arc::new(store)).unwrap()
    }

    #[test]
    fn purging_deletes_mapping_rows_and_frees_the_extents() {
        let f = fixture(false);
        let v = &f.vol;
        let ino = v
            .create(&CTX, Ino::ROOT, b"f", 0o644, rw(), true)
            .unwrap()
            .0
            .attr
            .ino;
        v.forget(ino, 1);
        attach_extent(v, ino);
        v.commit_now().unwrap();
        // Control: with the file alive, the extent shows up in a leak check
        // (verify() doesn't know file data), so a clean report after the
        // purge means the space really went back.
        let mut before = reopened_meta(f.disk.image());
        assert!(!before.verify().unwrap().is_ok());

        v.unlink(&CTX, Ino::ROOT, b"f").unwrap();
        // No handle is open: the create handle belongs to this test's fixture.
        v.destroy();
        assert_eq!(v.shared.purge_orphans().unwrap(), 1);
        v.commit_now().unwrap();
        let mut after = reopened_meta(f.disk.image());
        let report = after.verify().unwrap();
        assert!(report.is_ok(), "{:?}", report.problems);
    }

    #[test]
    fn reopen_purges_data_of_a_crashed_session() {
        let f = fixture(false);
        let v = &f.vol;
        let ino = v
            .create(&CTX, Ino::ROOT, b"f", 0o644, rw(), true)
            .unwrap()
            .0
            .attr
            .ino;
        attach_extent(v, ino);
        v.unlink(&CTX, Ino::ROOT, b"f").unwrap();
        v.commit_now().unwrap();
        let (disk, reopened) = reopen(f.disk.image(), &f.clock);
        assert!(orphans(&reopened).is_empty());
        reopened.close().unwrap();
        let mut meta = reopened_meta(disk.image());
        let report = meta.verify().unwrap();
        assert!(report.is_ok(), "{:?}", report.problems);
    }
}
