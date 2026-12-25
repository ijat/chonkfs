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
//! The 0.3.0 image (`fs-meta.chonk`) is the 0.2.0 recipe on an image with
//! `compressed-meta`: compressed metadata blocks in a kind-3 page table. A
//! copy of the 0.2.0 image stays kind 2 and raw when written (I-NOUPGRADE),
//! and converts fully after `chonkfs upgrade` and one `squeeze --compact`.
//!
//! The 0.4.0 image (`fs-recovery.chonk`) is that recipe on an image with
//! `recovery`, after a real upgrade, with one pack from before it: every pack
//! has a parity extent and an `fs.recovery` row but that one, which the next
//! squeeze backfills. `tests/recovery.rs` damages it and rebuilds every pack.
//!
//! The 0.6.0 image (`fs-encrypted.chonk`) is the 0.2.0 recipe on an encrypted
//! image with `recovery`, made with a public seed so that it is reproducible.
//! It has a key file (`test.key`), a recovery code (`recovery-code.txt`) and a
//! slot of a kind no build knows. All of them are test-only.
//!
//! Regenerate the current version's fixture (only when FORMAT.md changes in
//! the same commit): `CHONKFS_REGEN_FIXTURES=1 cargo test -p chonkfs-core --test golden`.
//! Each fixture regenerates only at the version that made it.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use chonkfs_core::testing::{
    Fixture, fixture, fixture_featured, pack_rows, recovery_rows, ref_problems, reopen,
};
use chonkfs_core::{
    ManualClock, ScrubOptions, SqueezeOptions, Volume, VolumeOptions, fsck, scrub_with,
};
use chonkfs_crypt::{KeyFile, Label, NewKeys, RecoveryCode, Slot, SlotKind, Unlock};
use chonkfs_format::{
    CREATE_FEATURES, CodecId, FeatureSet, INCOMPAT_COMPRESSED_META, INCOMPAT_PACKED, Level,
    Mapping, MetaPageTable, Settings, TransformId, create_features,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store, StoreError};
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
        .unwrap()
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
        .unwrap()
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

/// The features 0.2.0 gave every image it created.
const PACKED_ONLY: FeatureSet = FeatureSet {
    compat: 0,
    ro_compat: 0,
    incompat: INCOMPAT_PACKED,
};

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

/// [`packed_tree_on`] on a new image.
fn build_packed(squeezed: bool) -> Vec<u8> {
    packed_tree_on(fixture(false), squeezed, true)
}

/// [`golden_tree`] plus the packed-data files on `f`, then (when `squeezed`)
/// one squeeze pass (backfilling if `backfill`) and the user's edits of
/// squeezed data. With `squeezed` false the same edits run on raw data, giving
/// the tree the fixture must hold.
fn packed_tree_on(f: Fixture, squeezed: bool, backfill: bool) -> Vec<u8> {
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
                backfill,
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
    let Fixture { disk, vol, .. } = f;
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
    assert_eq!(store.features().unwrap(), PACKED_ONLY);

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

// ---- 0.3.0: fs-meta ----

fn meta_fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.3.0")
        .join("fs-meta.chonk")
}

/// How an image stores its metadata: the page table's kind (2 or 3), the
/// blocks holding data and how many of them are compressed. Also checks
/// that it opens without redb repair and verifies clean.
fn metadata_shape(image: Vec<u8>) -> (u16, usize, usize) {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let store = Arc::new(store);
    let mut meta = Meta::open(store.clone()).unwrap();
    assert!(!meta.repaired_on_open());
    let table = meta.page_table().unwrap().unwrap();
    let table = MetaPageTable::decode(&store.read_mirrored(&table).unwrap()).unwrap();
    let r = meta.verify_with(&[]).unwrap();
    // Only metadata is known here: file data shows up as unreferenced.
    assert!(
        r.problems
            .iter()
            .all(|p| p.contains("referenced by nothing")),
        "{:#?}",
        r.problems
    );
    (if table.coded { 3 } else { 2 }, r.blocks, r.coded_blocks)
}

/// Opens `image` writable as `Meta` and asks how many raw blocks a compact
/// would still rewrite compressed (none on a converted image).
fn raw_blocks_left_to_compress(image: Vec<u8>) -> usize {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    meta.recompress().unwrap()
}

#[test]
fn reads_0_3_0_fs_meta() {
    let path = meta_fixture_path();
    if std::env::var_os("CHONKFS_REGEN_FIXTURES").is_some() && env!("CARGO_PKG_VERSION") == "0.3.0"
    {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, build_packed(true)).unwrap();
    }
    let img = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    // Header: written by 0.3.0 with both bits, closed cleanly.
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
    assert_eq!(h.creator_version, "0.3.0");
    assert_eq!(
        store.features().unwrap(),
        FeatureSet {
            incompat: INCOMPAT_PACKED | INCOMPAT_COMPRESSED_META,
            ..FeatureSet::default()
        }
    );

    // fsck: clean, with the counts of the 0.2.0 recipe it shares.
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    let r = fsck(&mut meta).unwrap();
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    assert_eq!(
        (s.files, s.dirs, s.symlinks, s.specials),
        PACKED_FILES_DIRS_LINKS_SPECIALS
    );
    assert_eq!(
        (s.extents, s.chunk_mappings, s.chunks, s.chunk_refs),
        PACKED_MAPPINGS_CHUNKS
    );
    assert_eq!(s.packs, PACKED_PACKS);
    assert_eq!(s.dedup_saved_bytes, PACKED_DEDUP_SAVED);
    assert_eq!(s.file_bytes, PACKED_FILE_BYTES);
    // Compressed metadata: a kind-3 table, at least one compressed block,
    // and every block that would compress is (the compact converted it).
    assert!(r.metadata.coded_blocks > 0, "{:?}", r.metadata);
    drop(meta);
    let (kind, blocks, coded) = metadata_shape(img.clone());
    assert_eq!(kind, 3);
    assert!(coded > 0 && coded <= blocks, "{coded} of {blocks}");
    assert_eq!(raw_blocks_left_to_compress(img.clone()), 0);

    // The tree equals a fresh build of the same recipe that never squeezed.
    let v = open_read_only(img.clone());
    let plain = open_read_only(build_packed(false));
    assert!(snapshot(&v) == snapshot(&plain));
    assert!(ref_problems(&v).is_empty());
    drop(v);

    // Opens writable and keeps working: a new file, close, fsck.
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    let data = lookup(&v, ROOT, "data");
    file_with(&v, data.ino, "added", &pattern(8, 70_000));
    v.close().unwrap();
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(r.stats.files, PACKED_FILES_DIRS_LINKS_SPECIALS.0 + 1);
    assert_eq!(metadata_shape(disk.image()).0, 3);
}

/// Writes to `img` the way a user would (a new file, an edit, a delete)
/// and closes it; returns the image.
fn write_and_close(img: Vec<u8>) -> Vec<u8> {
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    let data = lookup(&v, ROOT, "data");
    let new = file_with(&v, data.ino, "added", &pattern(8, 70_000));
    put(&v, new, 70_000, &pattern(9, 5000));
    let dups = lookup(&v, ROOT, "dups");
    let c = lookup(&v, dups.ino, "c");
    v.unlink(&CTX, dups.ino, b"c").unwrap();
    v.forget(c.ino, 1);
    v.commit_now().unwrap();
    v.close().unwrap();
    disk.image()
}

/// I-NOUPGRADE: a 0.2.0 image written and closed by this build keeps its
/// features, a kind-2 page table and raw blocks: 0.2.0 can still open it.
#[test]
fn working_on_a_0_2_0_image_keeps_its_metadata_raw() {
    let img = std::fs::read(packed_fixture_path()).unwrap();
    assert_eq!(metadata_shape(img.clone()).0, 2);
    let img = write_and_close(img);
    let (store, _) = Store::open(
        SimDisk::from_image(img.clone()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    assert_eq!(store.features().unwrap(), PACKED_ONLY);
    drop(store);
    let (kind, blocks, coded) = metadata_shape(img.clone());
    assert_eq!((kind, coded), (2, 0), "{blocks} blocks");
    // Even a compact (which recompresses on images with the bit) leaves it so.
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    v.compact().unwrap();
    assert_eq!(metadata_shape(disk.image()).0, 2);
    assert_eq!(metadata_shape(disk.image()).2, 0);
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "{:#?}", r.problems);
}

/// Upgrade path: a copy of the 0.2.0 image gains `compressed-meta` (what
/// `chonkfs upgrade` does), is written to, and one compact converts every
/// block that compresses; the tree is unchanged and fsck is clean.
#[test]
fn an_upgraded_0_2_0_image_compresses_its_metadata_in_one_compact() {
    let img = std::fs::read(packed_fixture_path()).unwrap();
    let disk = SimDisk::from_image(img);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    store
        .enable_features(CREATE_FEATURES.difference(&store.features().unwrap()))
        .unwrap();
    store.close().unwrap();
    // Upgraded, not yet written: the kind-2 table still loads.
    let (kind, blocks, coded) = metadata_shape(disk.image());
    assert_eq!((kind, coded), (2, 0));
    assert!(raw_blocks_left_to_compress(disk.image()) > 0);

    let img = write_and_close(disk.image());
    // Written: blocks the writes changed are compressed, the rest not yet.
    let (kind, _, coded_before) = metadata_shape(img.clone());
    assert_eq!(kind, 3);
    let raw_left = raw_blocks_left_to_compress(img.clone());
    assert!(
        coded_before > 0 && raw_left > 0,
        "{coded_before} {raw_left}"
    );
    let tree = snapshot(&open_read_only(img.clone()));

    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    v.compact().unwrap();
    let img = disk.image();
    let (kind, after_blocks, coded) = metadata_shape(img.clone());
    assert_eq!(kind, 3);
    println!(
        "compressed blocks {coded_before} + {raw_left} raw -> {coded} of {after_blocks} (was {blocks})"
    );
    assert!(coded > 0);
    assert_eq!(raw_blocks_left_to_compress(img.clone()), 0);
    assert!(snapshot(&open_read_only(img.clone())) == tree);
    let r = chonkfs_core::testing::verify_image(img);
    assert!(r.is_ok(), "{:#?}", r.problems);
}

// ---- 0.4.0: fs-recovery ----

fn recovery_fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.4.0")
        .join("fs-recovery.chonk")
}

/// The file squeezed before the upgrade: fully live, so its pack outlives
/// everything that follows without a row.
fn kept() -> Vec<u8> {
    text(5, 20_000)
}

/// The recovery fixture, all of it from real writers: `kept` on an image
/// without the bit (squeezed if `squeezed`), the upgrade, then the packed
/// recipe with backfill off, so that one pack stays as the upgrade found it.
fn build_recovery(squeezed: bool) -> Vec<u8> {
    let f = fixture_featured(false, create_features(0));
    file_with(&f.vol, ROOT, "kept", &kept());
    if squeezed {
        let report = f
            .vol
            .squeeze(&SqueezeOptions {
                threads: 2,
                level: Some(Level::Max),
                ..SqueezeOptions::default()
            })
            .unwrap();
        assert_eq!((report.packs, report.parity_bytes), (1, 0), "{report:?}");
    }
    let Fixture { disk, clock, vol } = f;
    vol.close().unwrap();

    // What `chonkfs upgrade` does.
    let disk = SimDisk::from_image(disk.image());
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let percent = store.header().unwrap().settings.recovery_percent;
    store
        .enable_features(create_features(percent).difference(&store.features().unwrap()))
        .unwrap();
    store.close().unwrap();

    let (disk, vol) = reopen(disk.image(), &clock);
    packed_tree_on(Fixture { disk, clock, vol }, squeezed, false)
}

#[test]
fn the_recovery_image_is_deterministic() {
    assert!(build_recovery(true) == build_recovery(true));
}

#[test]
fn reads_0_4_0_fs_recovery() {
    let path = recovery_fixture_path();
    if std::env::var_os("CHONKFS_REGEN_FIXTURES").is_some() && env!("CARGO_PKG_VERSION") == "0.4.0"
    {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, build_recovery(true)).unwrap();
    }
    let img = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    // Header: written by 0.4.0 with all three bits, closed cleanly.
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
    assert_eq!(h.creator_version, "0.4.0");
    assert_eq!(h.settings.recovery_percent, 5);
    assert_eq!(
        store.features().unwrap().describe(),
        "packed, compressed-meta, recovery"
    );

    // fsck: clean, with the 0.2.0 recipe's counts plus `kept`, which is one
    // file, one mapping, one chunk and one pack, with no row.
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    let r = fsck(&mut meta).unwrap();
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    let (files, dirs, links, specials) = PACKED_FILES_DIRS_LINKS_SPECIALS;
    assert_eq!(
        (s.files, s.dirs, s.symlinks, s.specials),
        (files + 1, dirs, links, specials)
    );
    let (extents, mappings, chunks, refs) = PACKED_MAPPINGS_CHUNKS;
    assert_eq!(
        (s.extents, s.chunk_mappings, s.chunks, s.chunk_refs),
        (extents, mappings + 1, chunks + 1, refs + 1)
    );
    assert_eq!(s.packs, PACKED_PACKS + 1);
    assert_eq!(s.dedup_saved_bytes, PACKED_DEDUP_SAVED);
    assert_eq!(s.file_bytes, PACKED_FILE_BYTES + kept().len() as u64);
    assert_eq!((s.recovery_rows, s.packs_unprotected), (PACKED_PACKS, 1));
    assert!(r.metadata.coded_blocks > 0, "{:?}", r.metadata);
    drop(meta);
    assert_eq!(raw_blocks_left_to_compress(img.clone()), 0);

    // The tree equals a fresh build of the same recipe that never squeezed.
    let v = open_read_only(img.clone());
    assert!(snapshot(&v) == snapshot(&open_read_only(build_recovery(false))));
    assert!(ref_problems(&v).is_empty());
    let file = lookup(&v, ROOT, "kept");
    assert!(read_all(&v, file.ino, file.size) == kept());

    // One small row and one of a full-size pack, so the shapes at both ends
    // of the code are in the image. The row-less pack is the first one made.
    let rows = recovery_rows(&v);
    let shards: Vec<u16> = rows.iter().map(|(_, row)| row.data).collect();
    assert!(shards.iter().any(|&k| k <= 2), "{shards:?}");
    assert!(shards.iter().any(|&k| k >= 100), "{shards:?}");
    assert!(rows.iter().all(|(id, _)| *id != pack_rows(&v)[0].0));
    drop(v);

    // Opens writable and keeps working: a new file, close, fsck.
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    let data = lookup(&v, ROOT, "data");
    file_with(&v, data.ino, "added", &pattern(8, 70_000));
    v.close().unwrap();
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(r.stats.files, files + 2);
    assert_eq!(metadata_shape(disk.image()).0, 3);
}

/// The next squeeze of the image protects the pack the upgrade found, and
/// nothing else changes in what fsck sees.
#[test]
fn squeezing_the_0_4_0_image_backfills_its_one_pack() {
    let img = std::fs::read(recovery_fixture_path()).unwrap();
    let before = snapshot(&open_read_only(img.clone()));
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(img, &clock);
    let report = v
        .squeeze(&SqueezeOptions {
            threads: 2,
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert_eq!(report.backfilled_packs, 1, "{report:?}");
    assert_eq!(report.backfill_skipped, 0, "{report:?}");
    assert!(snapshot(&v) == before);
    v.close().unwrap();
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(r.stats.packs_unprotected, 0);
    assert_eq!(r.stats.recovery_rows, r.stats.packs);
}

// ---- 0.6.0: fs-encrypted ----

/// The seed of the encrypted fixture: the master key, `crypt_id`, slot ids,
/// salts and nonces all follow from it. `chonkfs-fuzz` (`targets/sealed.rs`)
/// repeats it, and the three values below.
const ENCRYPTION_SEED: [u8; 32] = *b"chonkfs 0.6.0 test seed, public.";
/// The secrets of the fixture's two ways in. Public, and they say so.
const KEY_SECRET: [u8; 32] = *b"chonkfs TEST ONLY key - public!!";
const CODE_SECRET: [u8; 18] = *b"TEST-ONLY: public!";
/// A slot kind no build knows.
const UNKNOWN_KIND: u16 = 0x7e57;

fn encrypted_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/images/0.6.0")
}

fn key_way() -> Unlock {
    Unlock::from_secret(SlotKind::KEY_FILE, &KEY_SECRET).unwrap()
}

fn code_way() -> Unlock {
    Unlock::from_secret(SlotKind::RECOVERY_CODE, &CODE_SECRET).unwrap()
}

/// A slot of [`UNKNOWN_KIND`], longer than the 226 bytes of the known kinds.
fn unknown_slot() -> Vec<u8> {
    let mut slot = vec![0x5a; 8];
    slot.extend(UNKNOWN_KIND.to_le_bytes());
    slot.extend([0, 0]);
    slot.extend(pattern(9, 288));
    slot
}

/// The encrypted fixture: the packed recipe, squeezed, on a new image with
/// `recovery` and three key slots.
fn build_encrypted() -> Vec<u8> {
    let disk = SimDisk::new();
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let mut keys = NewKeys::seeded(ENCRYPTION_SEED).unwrap();
    let made = chonkfs_core::testing::START.secs as u64;
    keys.add(key_way(), Label::new("test key file", made).unwrap());
    keys.add(code_way(), Label::new("test recovery code", made).unwrap());
    let settings = Settings::default();
    let options = CreateOptions {
        settings,
        features: create_features(settings.recovery_percent),
        image_uuid: Some(UUID),
    };
    let store = Store::create_encrypted(disk.clone(), options, keys).unwrap();
    let unknown = Slot::decode(&unknown_slot()).unwrap();
    store.edit_slots(|slots| slots.push(unknown)).unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    Volume::format(&meta, chonkfs_core::testing::OWNER, clock.as_ref()).unwrap();
    let opts = VolumeOptions {
        clock: clock.clone(),
        ..VolumeOptions::default()
    };
    let vol = Volume::open(meta, opts).unwrap();
    packed_tree_on(Fixture { disk, clock, vol }, true, true)
}

#[test]
fn the_encrypted_image_is_deterministic() {
    assert!(build_encrypted() == build_encrypted());
}

/// Writes the fixture, its key file and its recovery code.
fn write_encrypted_fixture() {
    let dir = encrypted_dir();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("fs-encrypted.chonk"), build_encrypted()).unwrap();
    let key_path = dir.join("test.key");
    if key_path.exists() {
        std::fs::remove_file(&key_path).unwrap();
    }
    let Unlock::KeyFile(key) = key_way() else {
        unreachable!("a key file secret");
    };
    key.create(&key_path, |path| std::fs::File::create_new(path))
        .unwrap();
    let Unlock::RecoveryCode(code) = code_way() else {
        unreachable!("a recovery code secret");
    };
    let mut text = String::from_utf8(code.to_text().expose_secret().to_vec()).unwrap();
    text.push_str(
        "\nTEST ONLY: opens tests/fixtures/images/0.6.0/fs-encrypted.chonk, nothing else.\n",
    );
    std::fs::write(dir.join("recovery-code.txt"), text).unwrap();
}

fn open_encrypted(image: Vec<u8>, writable: bool, way: &Unlock) -> (Arc<SimDisk>, Store, bool) {
    let disk = SimDisk::from_image(image);
    let opts = OpenOptions {
        writable,
        rollback: 0,
    };
    let (store, report) = Store::open_with(disk.clone(), opts, way).unwrap();
    (disk, store, report.was_clean)
}

#[test]
fn reads_0_6_0_fs_encrypted() {
    if std::env::var_os("CHONKFS_REGEN_FIXTURES").is_some() && env!("CARGO_PKG_VERSION") == "0.6.0"
    {
        write_encrypted_fixture();
    }
    let dir = encrypted_dir();
    let path = dir.join("fs-encrypted.chonk");
    let img = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    // The two files as a user would give them.
    let key = Unlock::KeyFile(KeyFile::read(&dir.join("test.key")).unwrap());
    let code_file = std::fs::read_to_string(dir.join("recovery-code.txt")).unwrap();
    let first_line = code_file.lines().next().unwrap();
    let code = Unlock::RecoveryCode(RecoveryCode::parse(first_line.as_bytes()).unwrap());

    // Refused without a key, and nothing of the tree is readable.
    let keyless = Store::open(SimDisk::from_image(img.clone()), OpenOptions::default());
    assert!(matches!(keyless.map(|_| ()), Err(StoreError::KeyNeeded)));
    for clear in [&b"A compressing volume."[..], b"three-mib", b"user.note"] {
        assert!(!img.windows(clear.len()).any(|w| w == clear), "{clear:?}");
    }

    let expected = snapshot(&open_read_only(build_packed(false)));
    for way in [&key, &code] {
        // Header: written by 0.6.0, closed cleanly, three slots of which one
        // is of a kind this build doesn't know.
        let (_, store, was_clean) = open_encrypted(img.clone(), false, way);
        assert!(was_clean);
        let h = store.header().unwrap();
        assert_eq!(h.image_uuid, UUID);
        assert_eq!(h.creator_version, "0.6.0");
        assert_eq!(
            store.features().unwrap().describe(),
            "packed, compressed-meta, encrypted, recovery"
        );
        let slots = store.slots().unwrap();
        let kinds: Vec<u16> = slots.iter().map(|s| s.kind().0).collect();
        assert_eq!(kinds, [1, 2, UNKNOWN_KIND]);
        assert_eq!(slots[2].as_bytes(), unknown_slot());
        let keys = store.keys().unwrap();
        for (slot, text) in slots.iter().zip(["test key file", "test recovery code"]) {
            assert_eq!(keys.slot_label(&UUID, slot).unwrap().text(), text);
        }

        // Check: clean, with the 0.2.0 recipe's counts and a row per pack.
        let mut meta = Meta::open(Arc::new(store)).unwrap();
        assert!(!meta.repaired_on_open());
        let r = fsck(&mut meta).unwrap();
        assert!(r.is_ok(), "{:#?}", r.problems);
        let s = &r.stats;
        assert_eq!(
            (s.files, s.dirs, s.symlinks, s.specials),
            PACKED_FILES_DIRS_LINKS_SPECIALS
        );
        assert_eq!(
            (s.extents, s.chunk_mappings, s.chunks, s.chunk_refs),
            PACKED_MAPPINGS_CHUNKS
        );
        assert_eq!(s.file_bytes, PACKED_FILE_BYTES);
        assert_eq!(s.packs, PACKED_PACKS);
        assert_eq!((s.recovery_rows, s.packs_unprotected), (PACKED_PACKS, 0));

        // Read: the same tree as the recipe on a plain image, from sealed
        // pieces.
        let v = Volume::open(meta, VolumeOptions::default()).unwrap();
        assert!(snapshot(&v) == expected);
        assert!(ref_problems(&v).is_empty());
        for (id, pack) in pack_rows(&v) {
            assert_eq!(pack.transform, TransformId::SEALED, "pack {id}");
        }
        drop(v);

        // Scrub: nothing to repair.
        let disk = SimDisk::from_image(img.clone());
        let report = scrub_with(
            Box::new(disk.clone()),
            ScrubOptions { dry_run: false },
            way,
            None,
        )
        .unwrap();
        assert!(report.repairs.is_empty(), "{report:?}");
        assert!(report.unrepairable.is_empty(), "{report:?}");
    }

    // Writable with one way: the other still opens it, with the new file and
    // the unknown slot as it was.
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, store, _) = open_encrypted(img, true, &key);
    let opts = VolumeOptions {
        clock,
        ..VolumeOptions::default()
    };
    let v = Volume::open(Meta::open(Arc::new(store)).unwrap(), opts).unwrap();
    let data = lookup(&v, ROOT, "data");
    file_with(&v, data.ino, "added", &pattern(8, 70_000));
    v.close().unwrap();
    let (_, store, was_clean) = open_encrypted(disk.image(), false, &code);
    assert!(was_clean);
    assert_eq!(store.slots().unwrap()[2].as_bytes(), unknown_slot());
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    let r = fsck(&mut meta).unwrap();
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(r.stats.files, PACKED_FILES_DIRS_LINKS_SPECIALS.0 + 1);
}
