//! The file-system golden image: every released format must stay readable
//! forever (DECISIONS.md → Versioning & upgrades). The 0.1.0 image holds one
//! of everything the file system can store; this test opens it read-only,
//! checks it with fsck, reads it back, and opens it writable.
//!
//! The 0.2.0 image (`fs-packed.chonk`) holds the same tree plus everything
//! squeeze makes (packs of three codecs, shared chunks, a hole) and the three
//! ways a user then changes squeezed data (write, truncate, unlink); a copy of
//! the 0.1.0 image is upgraded in place and squeezed.
//!
//! Regenerate the current version's fixture (only when FORMAT.md changes in
//! the same commit): `CHONKFS_REGEN_FIXTURES=1 cargo test -p chonkfs-core --test golden`.
//! Each fixture regenerates only at the version that made it.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use chonkfs_core::testing::{fixture, ref_problems, reopen};
use chonkfs_core::{ManualClock, SqueezeOptions, Volume, fsck};
use chonkfs_format::{CREATE_FEATURES, CodecId, Level, Mapping};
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

// ---- 0.2.0: fs-packed ----

fn packed_fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.2.0")
        .join("fs-packed.chonk")
}

const MIB: usize = 1 << 20;

/// fsck's counts of the packed fixture, checked by hand against the recipe:
/// 15 files (8 of the golden tree, `b` and `c` of `dups`, five in `big`), 7
/// directories; 16 kind-1 extents (the rewritten first MiB of `three-mib`),
/// 16 kind-2 mappings onto 15 chunks (`shared-a` and `shared-b` share one 1
/// MiB chunk, which is also all the dedup saves); file bytes are the sum of
/// the sizes after the truncate.
const PACKED_FILES_DIRS_LINKS_SPECIALS: (u64, u64, u64, u64) = (15, 7, 1, 1);
/// Kind-1 extents, kind-2 mappings, chunks, chunk references.
const PACKED_MAPPINGS_CHUNKS: (u64, u64, u64, u64) = (16, 16, 15, 16);
const PACKED_PACKS: u64 = 11;
const PACKED_DEDUP_SAVED: u64 = 1_048_576;
const PACKED_FILE_BYTES: u64 = 6_496_585;

/// An arm64 Mach-O header followed by instruction-like words, so detection
/// picks the machine-code class.
fn macho_like(len: usize) -> Vec<u8> {
    let mut b = vec![0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01];
    let mut x = 0x9000_0000u32;
    while b.len() < len {
        b.extend_from_slice(&x.to_le_bytes());
        x = x.wrapping_add(0x0000_0400 + (b.len() as u32 & 0xff));
    }
    b.truncate(len);
    b
}

/// What the packed fixture's files hold before the user's edits.
struct PackedRecipe {
    /// Squeezed units: a 3 MiB file `big` whose middle MiB is zeros.
    big: Vec<u8>,
    /// The shared 1 MiB unit `shared-a` and `shared-b` start with.
    shared: Vec<u8>,
    dup: Vec<u8>,
}

fn packed_recipe() -> PackedRecipe {
    let shared = noise(10, MIB);
    let mut big = noise(11, MIB);
    big.extend(vec![0u8; MIB]);
    big.extend(text(3, MIB));
    PackedRecipe {
        big,
        shared,
        dup: text(1, 3000),
    }
}

/// Creates `name` with `data` written in 1 MiB requests (one request may not
/// be larger).
fn big_file(v: &Volume, parent: Ino, name: &str, data: &[u8]) -> Ino {
    let ino = touch(v, parent, name);
    for (i, part) in data.chunks(MIB).enumerate() {
        put(v, ino, (i * MIB) as u64, part);
    }
    ino
}

/// [`golden_tree`] plus the packed-data files, then (when `squeezed`) one
/// squeeze pass and the user's edits of squeezed data. With `squeezed` false
/// the same edits run on raw data, giving the tree the fixture must hold.
fn build_packed(squeezed: bool) -> Vec<u8> {
    let f = fixture(false);
    let v = &f.vol;
    golden_tree(v);
    let r = packed_recipe();
    let dups = mkdir(v, ROOT, "dups");
    file_with(v, dups, "a", &r.dup);
    file_with(v, dups, "b", &r.dup);
    file_with(v, dups, "c", &text(2, 3000));
    let big = mkdir(v, ROOT, "big");
    big_file(v, big, "shared-a", &r.shared);
    let mut shared_b = r.shared.clone();
    shared_b.extend(text(4, 300_000));
    big_file(v, big, "shared-b", &shared_b);
    let three = big_file(v, big, "three-mib", &r.big);
    file_with(v, big, "incompressible", &noise(12, 70 * 1024));
    file_with(v, big, "macho", &macho_like(40_000));

    if squeezed {
        let report = v
            .squeeze(&SqueezeOptions {
                threads: 2,
                level: Some(Level::Max),
                ..SqueezeOptions::default()
            })
            .unwrap();
        assert!(report.packs > 0 && report.dedup_hits > 0 && report.zero_units == 1);
    }
    // A write into a chunk, a truncate through the last chunk's mapping, and
    // the deletion of one copy of a shared chunk.
    put(v, three, 1000, b"edited inside the first chunk");
    v.setattr(
        &CTX,
        three,
        None,
        &SetAttr {
            size: Some(2 * MIB as u64 + 500_000),
            ..SetAttr::default()
        },
    )
    .unwrap();
    let a = find(v, dups, "a").unwrap();
    v.unlink(&CTX, dups, b"a").unwrap();
    v.forget(a.ino, 1);
    // `chonkfs squeeze --compact` as a user would run it: the raw extents the
    // squeeze replaced are released and the file shrinks (it would be 10 MB
    // otherwise), at the price of the rollback ring: one root is kept.
    let chonkfs_core::testing::Fixture { disk, vol, .. } = f;
    vol.compact().unwrap();
    disk.image()
}

#[test]
fn the_packed_image_is_deterministic() {
    assert!(build_packed(true) == build_packed(true));
}

#[test]
fn reads_0_2_0_fs_packed() {
    let path = packed_fixture_path();
    if std::env::var_os("CHONKFS_REGEN_FIXTURES").is_some() && env!("CARGO_PKG_VERSION") == "0.2.0"
    {
        std::fs::write(&path, build_packed(true)).unwrap();
    }
    let img = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    // Header: written by 0.2.0 with the packed bit, closed cleanly.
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
    assert_eq!(h.creator_version, "0.2.0");
    assert_eq!(store.features().unwrap(), CREATE_FEATURES);
    assert!(store.features().unwrap().is_packed());

    // fsck: clean, with the counts of this exact image.
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    let r = fsck(&mut meta).unwrap();
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    assert_eq!(
        (s.files, s.dirs, s.symlinks, s.specials),
        PACKED_FILES_DIRS_LINKS_SPECIALS
    );
    assert_eq!(s.orphans, 0);
    assert_eq!(
        (s.extents, s.chunk_mappings, s.chunks, s.chunk_refs),
        PACKED_MAPPINGS_CHUNKS
    );
    assert_eq!(s.packs, PACKED_PACKS);
    assert_eq!(s.dedup_saved_bytes, PACKED_DEDUP_SAVED);
    assert_eq!(s.file_bytes, PACKED_FILE_BYTES);
    drop(meta);

    // The tree equals a fresh build of the same recipe that never squeezed.
    let v = open_read_only(img.clone());
    let fresh = build_packed(false);
    let plain = open_read_only(fresh);
    assert!(snapshot(&v) == snapshot(&plain));

    // Spot checks against the recipe, independent of that comparison.
    let rec = packed_recipe();
    let big = lookup(&v, ROOT, "big");
    let three = lookup(&v, big.ino, "three-mib");
    assert_eq!(three.size, 2 * MIB as u64 + 500_000);
    let mut want = rec.big.clone();
    want[1000..1000 + 29].copy_from_slice(b"edited inside the first chunk");
    want.truncate(three.size as usize);
    assert!(read_all(&v, three.ino, three.size) == want);
    let shared = lookup(&v, big.ino, "shared-a");
    assert!(read_all(&v, shared.ino, shared.size) == rec.shared);
    let dups = lookup(&v, ROOT, "dups");
    assert_eq!(names(&v, dups.ino), ["b", "c"]);
    let b = lookup(&v, dups.ino, "b");
    assert!(read_all(&v, b.ino, b.size) == rec.dup);
    let macho = lookup(&v, big.ino, "macho");
    assert!(read_all(&v, macho.ino, macho.size) == macho_like(40_000));

    // The squeeze left what it should: kind-2 mappings, a hole, all codecs.
    let mapped = chonkfs_core::testing::mappings(&v, three.ino.0);
    assert!(mapped.iter().any(|(_, m)| matches!(m, Mapping::Chunk(_))));
    assert!(
        !mapped.iter().any(|(at, _)| *at == MIB as u64),
        "the all-zero unit is a hole"
    );
    let codecs: std::collections::BTreeSet<u16> = chonkfs_core::testing::pack_rows(&v)
        .into_iter()
        .map(|(_, p)| p.codec.0)
        .collect();
    assert_eq!(
        codecs,
        [CodecId::RAW.0, CodecId::ZSTD.0, CodecId::XZ.0].into()
    );
    assert!(ref_problems(&v).is_empty());
    drop(v);

    // Opens writable and keeps working: squeeze again (nothing left to gain
    // but the pass must be clean), a new file, commit, fsck.
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    let before = snapshot(&v);
    v.squeeze(&SqueezeOptions {
        threads: 2,
        ..SqueezeOptions::default()
    })
    .unwrap();
    assert!(snapshot(&v) == before);
    let data = lookup(&v, ROOT, "data");
    file_with(&v, data.ino, "added", &pattern(8, 70_000));
    v.close().unwrap();
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(r.stats.files, PACKED_FILES_DIRS_LINKS_SPECIALS.0 + 1);
}

/// Upgrade path: a 0.1.0 image gets the feature bits through
/// `enable_features` (what `chonkfs upgrade` calls), is squeezed, and still
/// holds exactly the 0.1.0 tree.
#[test]
fn an_upgraded_0_1_0_image_squeezes_clean() {
    let img = std::fs::read(fixture_path()).unwrap();
    let before = snapshot(&open_read_only(img.clone()));

    let disk = SimDisk::from_image(img);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    assert!(store.features().unwrap().is_empty());
    store.enable_features(CREATE_FEATURES).unwrap();
    store.close().unwrap();

    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(disk.image(), &clock);
    assert!(snapshot(&v) == before);
    let report = v
        .squeeze(&SqueezeOptions {
            threads: 2,
            level: Some(Level::Balanced),
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert!(report.packs > 0 && report.commits == 1, "{report:?}");
    assert!(snapshot(&v) == before);
    assert!(ref_problems(&v).is_empty());
    v.close().unwrap();

    let (store, _) = Store::open(
        SimDisk::from_image(disk.image()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    assert_eq!(store.features().unwrap(), CREATE_FEATURES);
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    let r = fsck(&mut meta).unwrap();
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    assert_eq!((s.files, s.dirs, s.symlinks, s.specials), (8, 5, 1, 1));
    assert_eq!(
        s.file_bytes,
        33 + 18 + 1 + 65536 + 65537 + 200 * 1024 + (SPARSE_TAIL + 100)
    );
    assert!(s.chunk_mappings > 0 && s.packs > 0);
}
