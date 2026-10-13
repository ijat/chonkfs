//! The file-system golden image: every released format must stay readable
//! forever (DECISIONS.md → Versioning & upgrades). The 0.1.0 image holds one
//! of everything the file system can store; this test opens it read-only,
//! checks it with fsck, reads it back, and opens it writable.
//!
//! Regenerate the current version's fixture (only when FORMAT.md changes in
//! the same commit): `CHONKFS_REGEN_FIXTURES=1 cargo test -p chonkfs-core --test golden`.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use chonkfs_core::testing::{fixture, reopen};
use chonkfs_core::{ManualClock, Volume, fsck};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::{FileKind, Filesystem, Ino, SetAttr};
use common::*;
use redb::{ReadableDatabase, TableHandle};

const UUID: [u8; 16] = [7; 16];

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.1.0")
        .join("fs-basic.chonk")
}

/// Builds the 0.1.0 "fs-basic" image: [`golden_tree`] on a case-insensitive
/// volume owned by 501:20, with a fixed UUID and a fixed clock.
fn build_golden() -> Vec<u8> {
    let f = fixture(false);
    golden_tree(&f.vol);
    let chonkfs_core::testing::Fixture { disk, vol, .. } = f;
    vol.close().unwrap();
    disk.image()
}

#[test]
fn image_creation_is_deterministic() {
    assert!(build_golden() == build_golden());
}

fn lookup(v: &Volume, parent: Ino, name: &str) -> chonkfs_vfs::Attr {
    find(v, parent, name).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

#[test]
fn reads_0_1_0_fs_basic() {
    let path = fixture_path();
    if std::env::var_os("CHONKFS_REGEN_FIXTURES").is_some() && env!("CARGO_PKG_VERSION") == "0.1.0"
    {
        std::fs::write(&path, build_golden()).unwrap();
    }
    let img = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    // Header: written by 0.1.0, case-insensitive, closed cleanly.
    let (store, report) = Store::open(
        SimDisk::from_image(img.clone()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    assert!(report.was_clean);
    let h = store.header().unwrap();
    assert_eq!(h.image_uuid, UUID);
    assert!(!h.settings.case_sensitive);
    assert_eq!(h.creator_version, "0.1.0");

    // fsck: clean, with exactly the counts of the tree.
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    let r = fsck(&mut meta).unwrap();
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    assert_eq!((s.files, s.dirs, s.symlinks, s.specials), (8, 5, 1, 1));
    assert_eq!((s.orphans, s.xattrs), (0, 3));
    assert_eq!(s.extents, 12);
    assert_eq!(
        s.file_bytes,
        33 + 18 + 1 + 65536 + 65537 + 200 * 1024 + (SPARSE_TAIL + 100)
    );
    drop(meta);

    // Read back through the VFS.
    let v = open_read_only(img.clone());
    let docs = lookup(&v, ROOT, "docs");
    let data = lookup(&v, ROOT, "data");
    let links = lookup(&v, ROOT, "links");
    assert_eq!((docs.kind, docs.nlink, docs.size), (FileKind::Dir, 3, 2));
    assert_eq!(data.size, 6);
    assert_eq!((docs.uid, docs.gid), (501, 20));

    // Case-insensitive, normalization-insensitive lookups find the same files.
    let readme = lookup(&v, docs.ino, "Readme.md");
    assert_eq!(lookup(&v, docs.ino, "README.MD").ino, readme.ino);
    let guide = lookup(&v, docs.ino, "guide");
    let cafe = lookup(&v, guide.ino, "caf\u{e9}");
    assert_eq!(lookup(&v, guide.ino, "cafe\u{301}").ino, cafe.ino);
    assert_eq!(
        read_all(&v, cafe.ino, cafe.size),
        "coffee, d\u{e9}j\u{e0} vu\n".as_bytes()
    );
    assert_eq!(
        read_all(&v, readme.ino, readme.size),
        b"# chonkfs\n\nA compressing volume.\n"
    );
    // Names keep the case they were created with.
    let mut names = Vec::new();
    v.readdir(docs.ino, None, 0, &mut |e| {
        names.push(String::from_utf8(e.name.clone()).unwrap());
        true
    })
    .unwrap();
    assert_eq!(names, [".", "..", "guide", "Readme.md"]);

    // File sizes and contents.
    let empty = lookup(&v, data.ino, "empty");
    assert_eq!(empty.size, 0);
    let one = lookup(&v, data.ino, "one-byte");
    assert_eq!(read_all(&v, one.ino, one.size), b"x");
    for (name, seed, len) in [
        ("block-64k", 1, 65536),
        ("block-64k-plus-1", 2, 65537),
        ("file-200k", 3, 200 * 1024),
    ] {
        let a = lookup(&v, data.ino, name);
        assert_eq!(a.size, len as u64, "{name}");
        assert!(read_all(&v, a.ino, a.size) == pattern(seed, len), "{name}");
    }

    // Sparse: data at 0 and at 1 MiB, zeros between.
    let sparse = lookup(&v, data.ino, "sparse");
    assert_eq!(sparse.size, SPARSE_TAIL + 100);
    let all = read_all(&v, sparse.ino, sparse.size);
    assert_eq!(all[..100], pattern(4, 100)[..]);
    assert!(all[100..SPARSE_TAIL as usize].iter().all(|b| *b == 0));
    assert_eq!(all[SPARSE_TAIL as usize..], pattern(5, 100)[..]);

    // Symlink, hard link, FIFO, extended attributes.
    let sym = lookup(&v, links.ino, "sym");
    assert_eq!((sym.kind, sym.size), (FileKind::Symlink, 16));
    assert_eq!(v.readlink(sym.ino).unwrap(), b"../data/one-byte");
    let hard = lookup(&v, links.ino, "hard");
    assert_eq!((hard.ino, hard.nlink), (one.ino, 2));
    assert_eq!(lookup(&v, ROOT, "pipe").kind, FileKind::Fifo);
    assert_eq!(v.getxattr(one.ino, b"user.note").unwrap(), b"hello");
    assert_eq!(v.getxattr(one.ino, b"user.empty").unwrap(), b"");
    assert_eq!(v.getxattr(docs.ino, b"user.kind").unwrap(), b"directory");
    assert_eq!(
        v.listxattr(one.ino).unwrap(),
        [b"user.empty".to_vec(), b"user.note".to_vec()]
    );

    // The whole tree equals a fresh build of the same recipe.
    let fresh = fixture(false);
    golden_tree(&fresh.vol);
    assert!(snapshot(&v) == snapshot(&fresh.vol));
    drop(v);

    // Opens writable and keeps working: new file, commit, fsck, reopen.
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    let data = lookup(&v, ROOT, "data");
    file_with(&v, data.ino, "added", &pattern(8, 70_000));
    v.close().unwrap();
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(r.stats.files, 9);
}

/// I-NOUPGRADE: a 0.1.0 image that is mounted, written, truncated, unlinked
/// and closed by this build gains no feature bit, no packed table and no
/// `next_pack` row.
#[test]
fn working_on_a_0_1_0_image_adds_nothing_packed() {
    let img = std::fs::read(fixture_path()).unwrap();
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    let data = lookup(&v, ROOT, "data");
    let new = file_with(&v, data.ino, "added", &pattern(8, 70_000));
    put(&v, new, 70_000, &pattern(9, 5000));
    let big = lookup(&v, data.ino, "file-200k");
    v.setattr(
        &CTX,
        big.ino,
        None,
        &SetAttr {
            size: Some(1000),
            ..SetAttr::default()
        },
    )
    .unwrap();
    let one = lookup(&v, data.ino, "one-byte");
    v.unlink(&CTX, data.ino, b"one-byte").unwrap();
    v.forget(one.ino, 1);
    v.commit_now().unwrap();
    v.close().unwrap();

    let (store, _) = Store::open(
        SimDisk::from_image(disk.image()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    assert!(store.features().unwrap().is_empty());
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    let tables: Vec<String> = meta
        .db()
        .begin_read()
        .unwrap()
        .list_tables()
        .unwrap()
        .map(|t| t.name().to_owned())
        .collect();
    assert!(tables.iter().any(|t| t == "fs.extmap"), "{tables:?}");
    assert!(
        !tables.iter().any(|t| t == "fs.chunk" || t == "fs.pack"),
        "{tables:?}"
    );
    let r = fsck(&mut meta).unwrap();
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(
        (r.stats.chunks, r.stats.packs, r.stats.chunk_mappings),
        (0, 0, 0)
    );
}

/// The same operations on a fresh (packed) image do create the tables, so the
/// test above would notice a regression that creates them unconditionally.
#[test]
fn a_new_image_has_the_packed_tables() {
    let f = fixture(false);
    file_with(&f.vol, ROOT, "f", b"x");
    f.vol.commit_now().unwrap();
    let (store, _) = Store::open(
        SimDisk::from_image(f.disk.image()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    assert!(store.features().unwrap().is_packed());
    let meta = Meta::open(Arc::new(store)).unwrap();
    let tables: Vec<String> = meta
        .db()
        .begin_read()
        .unwrap()
        .list_tables()
        .unwrap()
        .map(|t| t.name().to_owned())
        .collect();
    assert!(tables.iter().any(|t| t == "fs.chunk"), "{tables:?}");
    assert!(tables.iter().any(|t| t == "fs.pack"), "{tables:?}");
}
