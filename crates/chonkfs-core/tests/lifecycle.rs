//! Directory enumeration, handles, and the life of unlinked inodes across
//! close, crash and reopen.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use chonkfs_core::testing::{
    committed_sequence, fixture_v1, has_listing, orphans, reopen, stored_inode,
};
use chonkfs_format::{CREATE_FEATURES, FeatureSet};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::{DirEntry, Fh, Filesystem, Ino, OpenFlags, VfsError};
use common::*;

fn list(f: &Fixture, dir: Ino, fh: Option<Fh>, offset: u64, take: usize) -> Vec<DirEntry> {
    let mut out = Vec::new();
    f.vol
        .readdir(dir, fh, offset, &mut |e| {
            if out.len() == take {
                return false;
            }
            out.push(e.clone());
            true
        })
        .unwrap();
    out
}

fn name_of(e: &DirEntry) -> String {
    String::from_utf8(e.name.clone()).unwrap()
}

#[test]
fn readdir_starts_with_dot_entries_and_lists_in_name_key_order() {
    let f = fixture(false);
    let v = &f.vol;
    let sub = mkdir(v, ROOT, "sub");
    touch(v, sub, "inner");
    touch(v, ROOT, "b");
    touch(v, ROOT, "A");
    touch(v, ROOT, "c");
    let all = list(&f, sub, None, 0, usize::MAX);
    assert_eq!(all.len(), 3);
    assert_eq!((name_of(&all[0]), all[0].ino), (".".into(), sub));
    assert_eq!((name_of(&all[1]), all[1].ino), ("..".into(), ROOT));
    let root = list(&f, ROOT, None, 0, usize::MAX);
    let listed: Vec<_> = root.iter().map(name_of).collect();
    assert_eq!(listed, [".", "..", "A", "b", "c", "sub"]);
    assert_eq!(root[1].ino, ROOT);
    assert_eq!(
        root.iter().map(|e| e.next).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6]
    );
    assert!(root.iter().all(|e| e.next != 0));
}

#[test]
fn readdir_resumes_after_the_last_consumed_entry() {
    let f = fixture(false);
    for n in ["a", "b", "c", "d"] {
        touch(&f.vol, ROOT, n);
    }
    // The sink refuses the third entry: it was not consumed.
    let first = list(&f, ROOT, None, 0, 2);
    assert_eq!(first.iter().map(name_of).collect::<Vec<_>>(), [".", ".."]);
    let rest = list(&f, ROOT, None, first.last().unwrap().next, usize::MAX);
    assert_eq!(
        rest.iter().map(name_of).collect::<Vec<_>>(),
        ["a", "b", "c", "d"]
    );
    let tail = list(&f, ROOT, None, rest[1].next, usize::MAX);
    assert_eq!(tail.iter().map(name_of).collect::<Vec<_>>(), ["c", "d"]);
    assert!(list(&f, ROOT, None, rest.last().unwrap().next, usize::MAX).is_empty());
    assert!(list(&f, ROOT, None, 1_000, usize::MAX).is_empty());
}

#[test]
fn a_handle_serves_one_enumeration_from_a_snapshot() {
    let f = fixture(false);
    let v = &f.vol;
    touch(v, ROOT, "a");
    touch(v, ROOT, "b");
    let fh = v.opendir(&CTX, ROOT).unwrap();
    assert!(!has_listing(v, fh), "opendir takes no snapshot");

    let first = list(&f, ROOT, Some(fh), 0, 3);
    assert_eq!(first.len(), 3);
    assert!(has_listing(v, fh));
    // A new name appears mid-enumeration; the enumeration doesn't see it.
    touch(v, ROOT, "c");
    let rest = list(&f, ROOT, Some(fh), first.last().unwrap().next, usize::MAX);
    assert_eq!(rest.iter().map(name_of).collect::<Vec<_>>(), ["b"]);
    // Everything was handed out, but the consumer may not have taken it all:
    // the snapshot stays until a call resumes at its end.
    assert!(has_listing(v, fh));
    assert!(list(&f, ROOT, Some(fh), rest.last().unwrap().next, usize::MAX).is_empty());
    assert!(
        !has_listing(v, fh),
        "the snapshot is gone after the end-of-listing call"
    );

    // The next enumeration through the same handle (offset 0) sees it.
    let again = list(&f, ROOT, Some(fh), 0, usize::MAX);
    assert_eq!(
        again.iter().map(name_of).collect::<Vec<_>>(),
        [".", "..", "a", "b", "c"]
    );
    touch(v, ROOT, "d");
    let third = list(&f, ROOT, Some(fh), 0, usize::MAX);
    assert_eq!(
        third.len(),
        6,
        "a repeat from offset 0 takes a fresh snapshot"
    );
    v.releasedir(ROOT, fh);
}

/// Found by the POSIX suite (10,000 entries, deleting while listing): FSKit
/// takes about 204 of the 256 entries a batch offers and re-requests from the
/// last one it took, so after the batch that handed out the final entry the
/// consumer still comes back for the tail. By then the program had deleted
/// the entries it saw, so the directory was shorter than the resume offset
/// and the call returned nothing: the last entries were never listed.
#[test]
fn entries_the_consumer_did_not_take_are_still_listed_after_deletions() {
    let f = fixture(false);
    let v = &f.vol;
    let total = 40;
    for i in 0..total {
        touch(v, ROOT, &format!("e{i:02}"));
    }
    let fh = v.opendir(&CTX, ROOT).unwrap();
    // One batch carries everything; the consumer takes the first 30 entries
    // (". .." + e00..e27) and the program deletes what it has seen.
    let batch = list(&f, ROOT, Some(fh), 0, usize::MAX);
    assert_eq!(batch.len(), total + 2);
    let taken = &batch[..30];
    for e in taken.iter().skip(2) {
        v.unlink(&CTX, ROOT, &e.name).unwrap();
    }
    let rest = list(&f, ROOT, Some(fh), taken.last().unwrap().next, usize::MAX);
    assert_eq!(
        rest.iter().map(name_of).collect::<Vec<_>>(),
        (28..total).map(|i| format!("e{i:02}")).collect::<Vec<_>>(),
        "the tail the consumer had not taken must still be listed"
    );
    assert!(list(&f, ROOT, Some(fh), rest.last().unwrap().next, usize::MAX).is_empty());
    v.releasedir(ROOT, fh);
}

#[test]
fn an_abandoned_enumeration_is_replaced_by_the_next_offset_zero() {
    let f = fixture(false);
    let v = &f.vol;
    touch(v, ROOT, "a");
    let fh = v.opendir(&CTX, ROOT).unwrap();
    list(&f, ROOT, Some(fh), 0, 1);
    assert!(has_listing(v, fh));
    touch(v, ROOT, "b");
    let again = list(&f, ROOT, Some(fh), 0, usize::MAX);
    assert_eq!(again.len(), 4);
}

#[test]
fn readdir_resumes_without_a_snapshot_when_the_handle_has_none() {
    let f = fixture(false);
    let v = &f.vol;
    for n in ["a", "b", "c"] {
        touch(v, ROOT, n);
    }
    let fh = v.opendir(&CTX, ROOT).unwrap();
    let from_three = list(&f, ROOT, Some(fh), 3, usize::MAX);
    assert_eq!(
        from_three.iter().map(name_of).collect::<Vec<_>>(),
        ["a", "b", "c"][1..]
    );
}

#[test]
fn bad_handles_and_kinds_are_rejected() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "f");
    let other = mkdir(v, ROOT, "d");
    let file_fh = v.open(&CTX, file, rw()).unwrap();
    let dir_fh = v.opendir(&CTX, ROOT).unwrap();
    let noop = &mut |_: &DirEntry| true;
    assert_eq!(
        err(v.readdir(ROOT, Some(file_fh), 0, noop)),
        VfsError::BadHandle
    );
    assert_eq!(
        err(v.readdir(other, Some(dir_fh), 0, noop)),
        VfsError::BadHandle
    );
    assert_eq!(
        err(v.readdir(ROOT, Some(Fh(9999)), 0, noop)),
        VfsError::BadHandle
    );
    assert_eq!(err(v.readdir(file, None, 0, noop)), VfsError::NotDir);
    assert_eq!(err(v.opendir(&CTX, file)), VfsError::NotDir);
    assert_eq!(err(v.open(&CTX, other, rw())), VfsError::IsDir);
    assert_eq!(err(v.open(&CTX, Ino(999), rw())), VfsError::NotFound);
    assert_eq!(err(v.opendir(&CTX, Ino(999))), VfsError::NotFound);
    // Releasing twice, or something never issued, is harmless.
    v.release(file, file_fh);
    v.release(file, file_fh);
    v.releasedir(ROOT, Fh(4242));
    assert_eq!(
        err(v.readdir(ROOT, Some(file_fh), 0, noop)),
        VfsError::BadHandle
    );
}

#[test]
fn handles_are_numbered_from_one_and_never_zero() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "f");
    let a = v.open(&CTX, file, OpenFlags::default()).unwrap();
    let b = v.opendir(&CTX, ROOT).unwrap();
    let (_, c) = v.create(&CTX, ROOT, b"g", 0o644, rw(), true).unwrap();
    assert!([a, b, c].iter().all(|h| h.0 >= 1));
    assert!(a != b && b != c && a != c);
}

// ---- orphans across close, reopen and crash ---------------------------------------

fn reload(f: Fixture) -> chonkfs_core::Volume {
    f.vol.commit_now().unwrap();
    let image = f.disk.image();
    drop(f.vol);
    reopen(image, &f.clock).1
}

#[test]
fn an_unlinked_inode_with_a_reference_survives_until_close() {
    let Fixture {
        disk,
        clock,
        vol: v,
    } = fixture(false);
    let held = v
        .create(&CTX, ROOT, b"f", 0o644, rw(), true)
        .unwrap()
        .0
        .attr
        .ino;
    v.setxattr(&CTX, held, b"n", b"v", chonkfs_vfs::XattrMode::Upsert)
        .unwrap();
    v.unlink(&CTX, ROOT, b"f").unwrap();
    assert_eq!(orphans(&v), [held.0]);
    v.forget(held, 1);
    assert_eq!(
        orphans(&v),
        [held.0],
        "nothing purges on forget; commit or close does"
    );
    assert!(stored_inode(&v, held.0).is_some());

    v.close().unwrap();
    let (_, reopened) = reopen(disk.image(), &clock);
    assert!(orphans(&reopened).is_empty());
    assert!(stored_inode(&reopened, held.0).is_none());
    assert_eq!(err(reopened.getxattr(held, b"n")), VfsError::NotFound);
    assert!(names(&reopened, ROOT).is_empty());
}

#[test]
fn opening_a_dropped_volume_purges_its_orphans() {
    let f = fixture(false);
    let v = &f.vol;
    let gone = v
        .create(&CTX, ROOT, b"f", 0o644, rw(), true)
        .unwrap()
        .0
        .attr
        .ino;
    let link = v.symlink(&CTX, ROOT, b"l", b"target").unwrap().attr.ino;
    let dir = v.mkdir(&CTX, ROOT, b"d", 0o755).unwrap().attr.ino;
    let keep = touch(v, ROOT, "keep");
    v.unlink(&CTX, ROOT, b"f").unwrap();
    v.unlink(&CTX, ROOT, b"l").unwrap();
    v.rmdir(&CTX, ROOT, b"d").unwrap();
    assert_eq!(orphans(v).len(), 3);

    let reopened = reload(f);
    for ino in [gone, link, dir] {
        assert!(stored_inode(&reopened, ino.0).is_none(), "inode {ino:?}");
    }
    assert!(orphans(&reopened).is_empty());
    assert!(stored_inode(&reopened, keep.0).is_some());
    assert_eq!(names(&reopened, ROOT), ["keep"]);
}

#[test]
fn state_survives_a_commit_and_reopen() {
    let f = fixture(false);
    let v = &f.vol;
    let d = mkdir(v, ROOT, "d");
    let file = touch(v, d, "f");
    v.link(&CTX, file, ROOT, b"hard").unwrap();
    v.symlink(&CTX, ROOT, b"s", b"d/f").unwrap();
    v.setxattr(&CTX, file, b"user.x", b"1", chonkfs_vfs::XattrMode::Upsert)
        .unwrap();
    let before = (attr(v, ROOT), attr(v, d), attr(v, file));

    let r = reload(f);
    assert_eq!(names(&r, ROOT), ["d", "hard", "s"]);
    assert_eq!((attr(&r, ROOT), attr(&r, d), attr(&r, file)), before);
    assert_eq!(r.getxattr(file, b"user.x").unwrap(), b"1");
    assert_eq!(
        r.readlink(find(&r, ROOT, "s").unwrap().ino).unwrap(),
        b"d/f"
    );
    // Inode numbers keep counting upward after the reopen.
    let fresh = touch(&r, ROOT, "new");
    assert!(fresh.0 > file.0 && fresh.0 > d.0);
}

#[test]
fn clean_volumes_do_not_commit() {
    let f = fixture(false);
    let start = committed_sequence(&f.vol);
    f.vol.commit_now().unwrap();
    f.vol.commit_now().unwrap();
    assert_eq!(
        committed_sequence(&f.vol),
        start,
        "nothing changed, so no commit rotates the roots"
    );
    touch(&f.vol, ROOT, "x");
    f.vol.commit_now().unwrap();
    assert_eq!(committed_sequence(&f.vol), start + 1);
    f.vol.commit_now().unwrap();
    assert_eq!(committed_sequence(&f.vol), start + 1);
}

/// The feature bits recorded in an image.
fn features_of(image: &[u8]) -> FeatureSet {
    let (store, _) =
        Store::open(SimDisk::from_image(image.to_vec()), OpenOptions::default()).unwrap();
    store.features().unwrap()
}

/// I-NOUPGRADE: opening an image (read-only, writable, after a crash) and
/// closing it never changes its feature bits, with or without changes in
/// between; `fixture` images carry `CREATE_FEATURES`, `fixture_v1` images
/// none, and each keeps what it had.
#[test]
fn opening_and_closing_never_change_feature_bits() {
    for (want, f) in [
        (FeatureSet::default(), fixture_v1(false)),
        (CREATE_FEATURES, fixture(false)),
    ] {
        let clock = f.clock.clone();
        touch(&f.vol, ROOT, "a");
        f.vol.close().unwrap();
        let mut image = f.disk.image();
        assert_eq!(features_of(&image), want);

        // Read-only: serves, writes nothing, bits unchanged.
        let ro = open_read_only(image.clone());
        assert_eq!(names(&ro, ROOT), ["a"]);
        drop(ro);

        // Writable with changes, closed cleanly, three times over.
        for n in 0..3 {
            let (disk, vol) = reopen(image.clone(), &clock);
            touch(&vol, ROOT, &format!("file{n}"));
            vol.close().unwrap();
            image = disk.image();
            assert_eq!(features_of(&image), want, "after reopen {n}");
        }

        // Writable and abandoned without close, as after a crash.
        let (disk, vol) = reopen(image.clone(), &clock);
        touch(&vol, ROOT, "unsaved");
        vol.commit_now().unwrap();
        let crashed = disk.image();
        drop(vol);
        assert_eq!(features_of(&crashed), want);
        let (disk, vol) = reopen(crashed, &clock);
        vol.close().unwrap();
        assert_eq!(features_of(&disk.image()), want);
    }
}
