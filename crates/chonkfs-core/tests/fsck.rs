//! fsck: a clean image passes, and every invariant class it guards is
//! reported when broken (mutation checks against hand-corrupted rows), and it
//! survives garbage.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;

use chonkfs_core::testing::{
    START, chunk_rows, fixture, fixture_configured, fixture_featured, fixture_v1, force_commit,
    mappings, next_pack, pack_file, pack_file_as, pack_rows, put_chunk_row, put_mapping_row,
    put_pack_row, put_recovery_bytes, put_recovery_row, recovery_row_for, recovery_rows,
    remove_chunk_row, remove_pack_row, remove_recovery_row, reopen, set_next_pack, verify_image,
    write_extent,
};
use chonkfs_core::{
    AffectedFiles, FsDamage, FsckReport, MAX_LISTED_FILES, MAX_PATH_BYTES, ManualClock, Volume,
    files_of, fsck,
};
use chonkfs_format::{
    CREATE_FEATURES, Checksum, ChunkId, ChunkMapping, ChunkRecord, CodecId, DIRENT_TABLE,
    DirentRecord, EXTMAP_TABLE, ExtentMapping, FileKind, INODE_TABLE, InodeRecord,
    MAX_PACK_RAW_LEN, MAX_PACK_STORED_LEN, Mapping, NEXT_INO_KEY, ORPHAN_TABLE, PackRecord,
    RO_COMPAT_RECOVERY, RecoveryRecord, SUPER_TABLE, SYMLINK_TABLE, Settings, TransformId,
    XATTR_TABLE, dirent_key, extmap_key, inode_key, name_key, xattr_key,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::Filesystem;
use common::*;
use redb::{ReadableTable, Table, TableDefinition};

type Bytes = &'static [u8];
type Raw<'t> = Table<'t, Bytes, Bytes>;

fn def(name: &'static str) -> TableDefinition<'static, Bytes, Bytes> {
    TableDefinition::new(name)
}

/// Every table of an image, open for raw edits.
struct Tables<'t> {
    sup: Table<'t, &'static str, u64>,
    inode: Raw<'t>,
    dirent: Raw<'t>,
    extmap: Raw<'t>,
    xattr: Raw<'t>,
    symlink: Raw<'t>,
    orphan: Raw<'t>,
}

impl Tables<'_> {
    fn inode(&self, ino: u64) -> InodeRecord {
        let row = self.inode.get(inode_key(ino).as_slice()).unwrap().unwrap();
        InodeRecord::decode(row.value()).unwrap()
    }

    fn set_inode(&mut self, ino: u64, rec: &InodeRecord) {
        self.inode
            .insert(inode_key(ino).as_slice(), rec.encode().as_slice())
            .unwrap();
    }

    fn edit_inode(&mut self, ino: u64, f: impl FnOnce(&mut InodeRecord)) {
        let mut rec = self.inode(ino);
        f(&mut rec);
        self.set_inode(ino, &rec);
    }

    fn mapping(&self, ino: u64, offset: u64) -> ExtentMapping {
        let row = self
            .extmap
            .get(extmap_key(ino, offset).as_slice())
            .unwrap()
            .unwrap();
        ExtentMapping::decode(row.value()).unwrap()
    }

    fn set_mapping(&mut self, ino: u64, offset: u64, m: &ExtentMapping) {
        self.extmap
            .insert(extmap_key(ino, offset).as_slice(), m.encode().as_slice())
            .unwrap();
    }

    fn add_dirent(&mut self, parent: u64, name: &str, ino: u64, kind: FileKind) {
        let key = dirent_key(parent, &name_key(name, false));
        let rec = DirentRecord {
            ino,
            kind,
            name: name.to_owned(),
        };
        self.dirent
            .insert(key.as_slice(), rec.encode().as_slice())
            .unwrap();
    }
}

/// Applies `f` to the tables of `image` (opened writable) and returns the
/// resulting image.
fn edit(image: &[u8], f: impl FnOnce(&mut Tables<'_>)) -> Vec<u8> {
    let disk = SimDisk::from_image(image.to_vec());
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let txn = meta.begin_write().unwrap();
    {
        let mut t = Tables {
            sup: txn.open_table(TableDefinition::new(SUPER_TABLE)).unwrap(),
            inode: txn.open_table(def(INODE_TABLE)).unwrap(),
            dirent: txn.open_table(def(DIRENT_TABLE)).unwrap(),
            extmap: txn.open_table(def(EXTMAP_TABLE)).unwrap(),
            xattr: txn.open_table(def(XATTR_TABLE)).unwrap(),
            symlink: txn.open_table(def(SYMLINK_TABLE)).unwrap(),
            orphan: txn.open_table(def(ORPHAN_TABLE)).unwrap(),
        };
        f(&mut t);
    }
    txn.commit().unwrap();
    meta.commit().unwrap();
    disk.image()
}

struct Base {
    image: Vec<u8>,
    a: u64,
    b: u64,
    f: u64,
    g: u64,
    s: u64,
    p: u64,
}

/// A small tree with every kind of row, closed cleanly:
/// `/a/b/`, `/a/f` (3 bytes, hard-linked as `/a/h`, xattr), `/g` (two
/// mappings), `/s` -> `x`, `/p` (fifo).
fn base() -> Base {
    let f = fixture(false);
    let v = &f.vol;
    let a = mkdir(v, ROOT, "a");
    let b = mkdir(v, a, "b");
    let file = file_with(v, a, "f", b"abc");
    let e = v.link(&CTX, file, a, b"h").unwrap();
    v.forget(e.attr.ino, 1);
    set_xattr(v, file, "user.k", b"v");
    let g = file_with(v, ROOT, "g", &pattern(1, 70000));
    let s = {
        let e = v.symlink(&CTX, ROOT, b"s", b"x").unwrap();
        v.forget(e.attr.ino, 1);
        e.attr.ino
    };
    let p = {
        let e = v
            .mknod(&CTX, ROOT, b"p", chonkfs_vfs::FileKind::Fifo, 0o600, 0)
            .unwrap();
        v.forget(e.attr.ino, 1);
        e.attr.ino
    };
    let chonkfs_core::testing::Fixture { disk, vol, .. } = f;
    vol.close().unwrap();
    Base {
        image: disk.image(),
        a: a.0,
        b: b.0,
        f: file.0,
        g: g.0,
        s: s.0,
        p: p.0,
    }
}

fn report(image: &[u8]) -> FsckReport {
    verify_image(image.to_vec())
}

#[track_caller]
fn expect_problem(image: &[u8], needle: &str) {
    let r = report(image);
    assert!(
        r.problems.iter().any(|p| p.contains(needle)),
        "no problem mentioning {needle:?}; got {:#?}",
        r.problems
    );
}

#[test]
fn a_clean_image_passes_and_is_counted() {
    let b = base();
    let r = report(&b.image);
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    assert!(s.has_file_system);
    assert_eq!((s.files, s.dirs, s.symlinks, s.specials), (2, 3, 1, 1));
    assert_eq!((s.orphans, s.xattrs), (0, 1));
    assert_eq!(s.file_bytes, 3 + 70000);
    assert_eq!(s.extents, 3, "f has one mapping, g two");
    assert!(r.metadata.copies_checked > 0);
}

#[test]
fn an_image_without_a_file_system_is_a_problem() {
    let store = Store::create(SimDisk::new(), chonkfs_store::CreateOptions::default()).unwrap();
    let mut meta = Meta::create(Arc::new(store)).unwrap();
    let r = fsck(&mut meta).unwrap();
    assert!(!r.stats.has_file_system);
    assert_eq!(r.problems, ["image has no file system"]);
}

// ---- namespace (I-NS) ----

#[test]
fn a_dirent_naming_a_missing_inode_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.inode.remove(inode_key(b.s).as_slice()).unwrap();
    });
    expect_problem(&img, "doesn't exist");
}

#[test]
fn a_dirent_with_the_wrong_kind_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.edit_inode(b.p, |r| r.kind = FileKind::Socket)
    });
    expect_problem(&img, "says Fifo but inode");
}

#[test]
fn a_wrong_link_count_on_a_file_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.edit_inode(b.f, |r| r.nlink = 3));
    expect_problem(&img, "link count 3 but 2 entries name it");
}

#[test]
fn a_wrong_link_count_on_a_directory_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.edit_inode(b.a, |r| r.nlink = 2));
    expect_problem(&img, "2 + 1 subdirectories = 3");
}

#[test]
fn a_file_with_a_parent_field_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.edit_inode(b.f, |r| r.parent = b.a));
    expect_problem(&img, "File with a parent");
}

#[test]
fn a_wrong_directory_size_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.edit_inode(b.a, |r| r.size = 9));
    expect_problem(&img, "size 9 but 3 entries");
}

#[test]
fn a_wrong_parent_field_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.edit_inode(b.b, |r| r.parent = 1));
    expect_problem(&img, "parent field is 1");
}

#[test]
fn a_directory_with_two_names_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.add_dirent(1, "b2", b.b, FileKind::Dir));
    expect_problem(&img, "named by 2 entries");
}

#[test]
fn a_directory_cycle_cut_off_from_the_root_is_found() {
    let b = base();
    let (x, y) = (900, 901);
    let img = edit(&b.image, |t| {
        let template = t.inode(b.b);
        for (me, other) in [(x, y), (y, x)] {
            let mut rec = template.clone();
            rec.parent = other;
            rec.nlink = 3;
            rec.size = 1;
            t.set_inode(me, &rec);
            t.add_dirent(other, "loop", me, FileKind::Dir);
        }
        t.sup.insert(NEXT_INO_KEY, 1000).unwrap();
    });
    expect_problem(&img, "not reachable from the root");
}

#[test]
fn an_unlinked_inode_missing_from_the_orphan_table_is_found() {
    let b = base();
    // Remove both names: nlink 0, but nothing lists the inode as an orphan.
    let img = edit(&b.image, |t| {
        t.dirent
            .remove(dirent_key(b.a, &name_key("f", false)).as_slice())
            .unwrap();
        t.dirent
            .remove(dirent_key(b.a, &name_key("h", false)).as_slice())
            .unwrap();
        t.edit_inode(b.a, |r| r.size = 1);
        t.edit_inode(b.f, |r| r.nlink = 0);
    });
    expect_problem(&img, "link count 0 but not in fs.orphan");
}

#[test]
fn a_listed_orphan_that_is_still_linked_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.orphan
            .insert(inode_key(b.g).as_slice(), [].as_slice())
            .unwrap();
    });
    expect_problem(&img, "listed in fs.orphan");
}

#[test]
fn an_orphan_row_for_a_missing_inode_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.orphan
            .insert(inode_key(777).as_slice(), [].as_slice())
            .unwrap();
    });
    expect_problem(&img, "lists inode 777, which doesn't exist");
}

#[test]
fn a_dirent_under_the_wrong_name_key_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        let old = dirent_key(b.a, &name_key("f", false));
        let row = t.dirent.remove(old.as_slice()).unwrap().unwrap();
        let bytes = row.value().to_vec();
        drop(row);
        t.dirent
            .insert(dirent_key(b.a, b"not-the-key").as_slice(), bytes.as_slice())
            .unwrap();
    });
    expect_problem(&img, "wrong name key");
}

#[test]
fn a_dirent_in_a_file_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.add_dirent(b.g, "x", b.p, FileKind::Fifo));
    expect_problem(&img, "is not a directory");
}

#[test]
fn a_dirent_in_a_missing_directory_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.add_dirent(555, "x", b.p, FileKind::Fifo));
    expect_problem(&img, "directory 555 doesn't exist");
}

#[test]
fn symlink_rows_are_checked_both_ways() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.symlink.remove(inode_key(b.s).as_slice()).unwrap();
    });
    expect_problem(&img, "has no target row");
    let img = edit(&b.image, |t| {
        t.symlink
            .insert(inode_key(b.s).as_slice(), b"longer".as_slice())
            .unwrap();
    });
    expect_problem(&img, "size 1 but target is 6 bytes");
    let img = edit(&b.image, |t| {
        t.symlink
            .insert(inode_key(b.g).as_slice(), b"x".as_slice())
            .unwrap();
    });
    expect_problem(&img, "but has a symlink target");
}

#[test]
fn a_next_ino_that_is_too_small_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.sup.insert(NEXT_INO_KEY, 2).unwrap();
    });
    expect_problem(&img, "next_ino is only 2");
}

#[test]
fn a_missing_root_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.inode.remove(inode_key(1).as_slice()).unwrap();
    });
    expect_problem(&img, "root directory");
}

#[test]
fn xattr_rows_are_checked() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.xattr
            .insert(xattr_key(888, b"user.x").as_slice(), [1, 1].as_slice())
            .unwrap();
    });
    expect_problem(&img, "extended attribute of missing inode 888");
    let img = edit(&b.image, |t| {
        t.xattr
            .insert(xattr_key(b.f, b"user.k").as_slice(), [9, 1].as_slice())
            .unwrap();
    });
    expect_problem(&img, "attribute");
}

// ---- data mappings (I-DATA) and space (I-SPACE) ----

#[test]
fn overlapping_mappings_are_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        // g's second mapping now starts inside the first (offset 65536 - 1).
        let m = t.mapping(b.g, 65536);
        t.extmap.remove(extmap_key(b.g, 65536).as_slice()).unwrap();
        t.set_mapping(b.g, 65535, &m);
    });
    expect_problem(&img, "overlaps the previous mapping");
}

/// S1: mapping starts closer than `MIN_MAPPING_SPACING` break the format
/// rule the reader's per-read budget relies on.
#[test]
fn mappings_starting_too_close_together_are_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        // A second mapping for f, 1000 bytes after its first (it borrows
        // g's extent, which fsck reports too).
        let mut second = t.mapping(b.g, 0);
        second.logical_len = 3;
        t.set_mapping(b.f, 1000, &second);
        t.edit_inode(b.f, |r| r.size = 2000);
    });
    expect_problem(&img, "starts 1000 bytes after the previous mapping");
}

/// S3: inode numbers and sizes beyond the format's limits are problems.
#[test]
fn inode_numbers_and_sizes_beyond_the_limits_are_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.add_dirent(b.a, "big", chonkfs_format::MAX_INO + 1, FileKind::File)
    });
    expect_problem(&img, "can't have a directory entry");
    let img = edit(&b.image, |t| t.edit_inode(b.g, |r| r.size = u64::MAX));
    expect_problem(&img, "size 18446744073709551615 above the maximum");
    let img = edit(&b.image, |t| t.edit_inode(b.b, |r| r.parent = u64::MAX));
    expect_problem(&img, "parent inode 18446744073709551615 above the maximum");
}

#[test]
fn a_mapping_past_the_file_size_is_found() {
    let b = base();
    let img = edit(&b.image, |t| t.edit_inode(b.g, |r| r.size = 100));
    expect_problem(&img, "past the file size 100");
}

#[test]
fn a_mapping_on_a_non_file_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        let m = t.mapping(b.f, 0);
        t.set_mapping(b.a, 0, &m);
    });
    expect_problem(&img, "not a file");
}

#[test]
fn a_mapping_on_a_missing_inode_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        let m = t.mapping(b.f, 0);
        t.set_mapping(4242, 0, &m);
    });
    expect_problem(&img, "inode doesn't exist");
}

#[test]
fn unknown_codec_and_transform_ids_are_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut m = t.mapping(b.f, 0);
        m.codec = CodecId(77);
        t.set_mapping(b.f, 0, &m);
    });
    expect_problem(&img, "codec 77");
    let img = edit(&b.image, |t| {
        let mut m = t.mapping(b.f, 0);
        m.transform = TransformId(5);
        t.set_mapping(b.f, 0, &m);
    });
    expect_problem(&img, "transform 5");
}

#[test]
fn a_mapping_longer_than_its_extent_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut m = t.mapping(b.f, 0);
        m.logical_len = m.extent.len + 1;
        t.set_mapping(b.f, 0, &m);
        t.edit_inode(b.f, |r| r.size = 4);
    });
    expect_problem(&img, "covers 4 bytes but its extent holds 3");
}

#[test]
fn an_extent_outside_the_image_is_reported_without_reading_it() {
    let b = base();
    // 4 GiB - 1 bytes: the reader must never allocate this; the mapping
    // decoder already refuses it (S1).
    for (offset, len, problem) in [
        (65536u64, u32::MAX, "above the maximum"),
        (u64::MAX - 5, 10, "outside the extent area"),
        (4097, 10, "outside the extent area"),
        (0, 10, "outside the extent area"),
    ] {
        let img = edit(&b.image, |t| {
            let mut m = t.mapping(b.f, 0);
            m.extent.offset = offset;
            m.extent.len = len;
            m.logical_len = 3;
            t.set_mapping(b.f, 0, &m);
        });
        expect_problem(&img, problem);
    }
    let img = edit(&b.image, |t| {
        let mut m = t.mapping(b.f, 0);
        m.extent.slice_id = 9;
        t.set_mapping(b.f, 0, &m);
    });
    expect_problem(&img, "outside the extent area");
}

#[test]
fn a_flipped_data_byte_is_a_checksum_problem() {
    let b = base();
    let offset = {
        let v = open_read_only(b.image.clone());
        chonkfs_core::testing::mappings(&v, b.g)[0]
            .1
            .direct()
            .unwrap()
            .extent
            .offset
    };
    let mut img = b.image.clone();
    img[offset as usize + 5] ^= 0x40;
    expect_problem(&img, "checksum mismatch");
}

#[test]
fn an_extent_shared_by_two_files_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        let m = t.mapping(b.f, 0);
        t.set_mapping(b.g, 0, &m);
    });
    let r = report(&img);
    assert!(!r.is_ok(), "{:#?}", r.problems);
}

#[test]
fn a_leaked_extent_is_found() {
    let b = base();
    let img = edit(&b.image, |t| {
        t.extmap.remove(extmap_key(b.f, 0).as_slice()).unwrap();
    });
    expect_problem(&img, "referenced by nothing");
}

// ---- hostile input ----

#[test]
fn garbage_rows_and_keys_are_problems_not_panics() {
    let b = base();
    let junk: [&[u8]; 4] = [&[], &[0xff; 3], &[1; 200], &[0; 11]];
    for (i, bytes) in junk.iter().enumerate() {
        let img = edit(&b.image, |t| {
            for ino in [b.a, b.f, b.g, b.s] {
                t.inode.insert(inode_key(ino).as_slice(), *bytes).unwrap();
            }
            t.dirent
                .insert(dirent_key(1, b"zz").as_slice(), *bytes)
                .unwrap();
            t.extmap
                .insert(extmap_key(b.g, 0).as_slice(), *bytes)
                .unwrap();
            t.xattr
                .insert(xattr_key(b.f, b"user.k").as_slice(), *bytes)
                .unwrap();
        });
        let r = report(&img);
        assert!(!r.is_ok(), "case {i}");
    }
    // Keys of the wrong shape in every table.
    let img = edit(&b.image, |t| {
        for table in [
            &mut t.inode,
            &mut t.dirent,
            &mut t.extmap,
            &mut t.xattr,
            &mut t.symlink,
            &mut t.orphan,
        ] {
            table.insert([1u8].as_slice(), [2u8].as_slice()).unwrap();
            table.insert([1u8; 20].as_slice(), [].as_slice()).unwrap();
        }
    });
    let r = report(&img);
    for table in [
        "fs.inode",
        "fs.dirent",
        "fs.extmap",
        "fs.xattr",
        "fs.symlink",
        "fs.orphan",
    ] {
        assert!(
            r.problems
                .iter()
                .any(|p| p.starts_with(table) && p.contains("bad key")),
            "{table}: {:#?}",
            r.problems
        );
    }
}

/// xorshift: deterministic, no dependencies.
fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn random_row_corruption_never_panics_and_is_mostly_noticed() {
    let b = base();
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut noticed = 0;
    let rounds = 150;
    for _ in 0..rounds {
        let seed = next(&mut state);
        let img = edit(&b.image, |t| {
            let mut s = seed | 1;
            // Flip 1-3 bytes inside random rows of random tables.
            for _ in 0..=(next(&mut s) % 3) {
                let table = match next(&mut s) % 6 {
                    0 => &mut t.inode,
                    1 => &mut t.dirent,
                    2 => &mut t.extmap,
                    3 => &mut t.xattr,
                    4 => &mut t.symlink,
                    _ => &mut t.orphan,
                };
                let rows: Vec<(Vec<u8>, Vec<u8>)> = table
                    .iter()
                    .unwrap()
                    .map(|r| {
                        let (k, v) = r.unwrap();
                        (k.value().to_vec(), v.value().to_vec())
                    })
                    .collect();
                if rows.is_empty() {
                    continue;
                }
                let (k, mut v) = rows[next(&mut s) as usize % rows.len()].clone();
                if v.is_empty() {
                    continue;
                }
                let at = next(&mut s) as usize % v.len();
                v[at] ^= 1 << (next(&mut s) % 8);
                table.insert(k.as_slice(), v.as_slice()).unwrap();
            }
        });
        let r = report(&img);
        if !r.is_ok() {
            noticed += 1;
        }
    }
    // Flips in timestamps, reserved bytes, file contents of names or perms
    // legitimately go unnoticed; a checker that sees almost nothing is broken.
    assert!(noticed * 3 > rounds, "only {noticed} of {rounds} noticed");
}

#[test]
fn the_problem_list_is_capped() {
    let b = base();
    let img = edit(&b.image, |t| {
        for i in 0..300u64 {
            t.orphan
                .insert(inode_key(10_000 + i).as_slice(), [].as_slice())
                .unwrap();
        }
    });
    let r = report(&img);
    assert_eq!(r.problems.len(), 101);
    assert!(r.problems[100].contains("more problems"));
}

// ---- packed data: kind-2 mapping -> chunk -> pack (I-REF) ----

const MIB: usize = 1 << 20;

/// An image with the `packed` feature and kind-2 data: `/one` and `/dup` hold
/// the same 3000 bytes (one shared chunk), `/big` is three grid cells.
struct PackedBase {
    image: Vec<u8>,
    one: u64,
    dup: u64,
    big: u64,
}

fn packed_base() -> PackedBase {
    let f = fixture(false);
    let v = &f.vol;
    let small = pattern(2, 3000);
    let one = file_with(v, ROOT, "one", &small);
    let dup = file_with(v, ROOT, "dup", &small);
    let big = touch(v, ROOT, "big");
    put(v, big, 0, &pattern(3, MIB));
    put(v, big, MIB as u64, &pattern(4, MIB));
    put(v, big, 2 * MIB as u64, &pattern(5, 5000));
    for ino in [one, dup, big] {
        pack_file(v, ino.0);
    }
    force_commit(v);
    let chonkfs_core::testing::Fixture { disk, vol, .. } = f;
    vol.close().unwrap();
    let b = PackedBase {
        image: disk.image(),
        one: one.0,
        dup: dup.0,
        big: big.0,
    };
    let r = report(&b.image);
    assert!(
        r.is_ok(),
        "the control image must be clean: {:#?}",
        r.problems
    );
    b
}

/// Reopens the control image, lets `f` plant rows, commits and returns the image.
fn mutate(b: &PackedBase, f: impl FnOnce(&Volume)) -> Vec<u8> {
    let clock = Arc::new(ManualClock::new(START));
    let (disk, vol) = reopen(b.image.clone(), &clock);
    f(&vol);
    force_commit(&vol);
    disk.image()
}

#[track_caller]
fn packed_problem(b: &PackedBase, needle: &str, f: impl FnOnce(&Volume)) {
    expect_problem(&mutate(b, f), needle);
}

fn chunk_of(vol: &Volume, ino: u64, offset: u64) -> ChunkMapping {
    match mappings(vol, ino).into_iter().find(|(o, _)| *o == offset) {
        Some((_, Mapping::Chunk(c))) => c,
        other => panic!("no kind-2 mapping at {offset} of {ino}: {other:?}"),
    }
}

fn chunk_row(vol: &Volume, id: &ChunkId) -> ChunkRecord {
    chunk_rows(vol)
        .into_iter()
        .find(|(k, _)| k == id)
        .unwrap()
        .1
}

fn pack_row(vol: &Volume, id: u64) -> PackRecord {
    pack_rows(vol)
        .into_iter()
        .find(|(k, _)| *k == id)
        .unwrap()
        .1
}

#[test]
fn a_packed_image_passes_and_is_counted() {
    let b = packed_base();
    let r = report(&b.image);
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    assert_eq!(s.files, 3);
    assert_eq!(s.extents, 0, "no kind-1 mapping is left");
    assert_eq!(s.chunk_mappings, 5);
    assert_eq!((s.chunks, s.packs), (4, 4));
    assert_eq!(s.chunk_refs, 5, "the shared chunk is named twice");
    assert_eq!(s.dedup_saved_bytes, 3000);
    assert_eq!(s.pack_raw_bytes, 3000 + 2 * MIB as u64 + 5000);
    assert_eq!(s.pack_live_bytes, s.pack_raw_bytes);
    assert!(
        s.pack_stored_bytes < s.pack_raw_bytes / 10,
        "patterned data compresses: {s:?}"
    );
    assert_eq!(s.file_bytes, 2 * 3000 + 2 * MIB as u64 + 5000);
}

#[test]
fn an_image_with_both_kinds_of_data_passes() {
    let f = fixture(false);
    let v = &f.vol;
    let packed = file_with(v, ROOT, "packed", &pattern(1, 100_000));
    let direct = file_with(v, ROOT, "direct", &pattern(2, 100_000));
    pack_file(v, packed.0);
    force_commit(v);
    let r = verify_image(f.disk.image());
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!((r.stats.extents, r.stats.chunk_mappings), (2, 1));
    assert!(
        mappings(v, direct.0)
            .iter()
            .all(|(_, m)| m.direct().is_some())
    );
}

#[test]
fn a_kind_2_row_naming_a_missing_chunk_is_found() {
    let b = packed_base();
    packed_problem(&b, "which doesn't exist", |v| {
        remove_chunk_row(v, &chunk_of(v, b.big, 0).chunk);
    });
}

#[test]
fn a_chunk_naming_a_missing_pack_is_found() {
    let b = packed_base();
    packed_problem(&b, "pack 1 doesn't exist", |v| remove_pack_row(v, 1));
}

#[test]
fn a_mapping_reaching_past_its_chunk_is_found() {
    let b = packed_base();
    packed_problem(&b, "lie beyond its chunk", |v| {
        let c = chunk_of(v, b.one, 0);
        let m = ChunkMapping {
            skip: 1,
            logical_len: 3000,
            ..c
        };
        put_mapping_row(v, b.one, 0, &Mapping::Chunk(m));
    });
}

#[test]
fn a_chunk_reaching_past_its_pack_is_found() {
    let b = packed_base();
    packed_problem(&b, "lie beyond pack", |v| {
        let id = chunk_of(v, b.one, 0).chunk;
        let rec = chunk_row(v, &id);
        let raw_len = pack_row(v, rec.pack).raw_len;
        put_chunk_row(
            v,
            &id,
            &ChunkRecord {
                skip: raw_len - 1,
                ..rec
            },
        );
    });
}

#[test]
fn a_reference_count_that_is_too_high_or_too_low_is_found() {
    let b = packed_base();
    for (id_of, delta, up) in [(b.big, 1i64, true), (b.one, -1, false)] {
        let img = mutate(&b, |v| {
            let id = chunk_of(v, id_of, 0).chunk;
            let rec = chunk_row(v, &id);
            let refcount = rec.refcount.checked_add_signed(delta).unwrap();
            put_chunk_row(v, &id, &ChunkRecord { refcount, ..rec });
        });
        let r = report(&img);
        let want = if up {
            "reference count 2 but 1 mappings"
        } else {
            "reference count 1 but 2 mappings"
        };
        assert!(
            r.problems.iter().any(|p| p.contains(want)),
            "{want}: {:#?}",
            r.problems
        );
    }
}

#[test]
fn a_chunk_with_reference_count_zero_is_found() {
    let b = packed_base();
    packed_problem(&b, "reference count 0", |v| {
        let id = chunk_of(v, b.big, 0).chunk;
        let rec = chunk_row(v, &id);
        put_chunk_row(v, &id, &ChunkRecord { refcount: 0, ..rec });
    });
}

#[test]
fn a_pack_with_live_bytes_that_disagree_with_its_chunks_is_found() {
    let b = packed_base();
    packed_problem(&b, "live bytes 2999 but its chunks hold 3000", |v| {
        let pack = chunk_row(v, &chunk_of(v, b.one, 0).chunk).pack;
        let rec = pack_row(v, pack);
        put_pack_row(
            v,
            pack,
            &PackRecord {
                live_bytes: rec.live_bytes - 1,
                ..rec
            },
        );
    });
}

#[test]
fn a_pack_with_no_live_bytes_is_found() {
    let b = packed_base();
    packed_problem(&b, "live bytes 0 outside", |v| {
        let pack = chunk_row(v, &chunk_of(v, b.one, 0).chunk).pack;
        let rec = pack_row(v, pack);
        put_pack_row(
            v,
            pack,
            &PackRecord {
                live_bytes: 0,
                ..rec
            },
        );
    });
}

#[test]
fn a_pack_extent_outside_the_extent_area_is_found() {
    let b = packed_base();
    packed_problem(&b, "outside the extent area", |v| {
        let rec = pack_row(v, 1);
        let mut extent = rec.extent;
        extent.offset += 1 << 40;
        put_pack_row(v, 1, &PackRecord { extent, ..rec });
    });
}

#[test]
fn two_packs_sharing_an_extent_are_found() {
    let b = packed_base();
    packed_problem(&b, "both start at", |v| {
        let first = pack_row(v, 1);
        let second = pack_row(v, 2);
        put_pack_row(
            v,
            2,
            &PackRecord {
                extent: first.extent,
                ..second
            },
        );
    });
}

#[test]
fn a_pack_extent_shared_with_a_direct_extent_is_found() {
    let b = packed_base();
    packed_problem(&b, "both start at", |v| {
        // A new file's kind-1 extent, which pack 1 then also claims.
        let ino = file_with(v, ROOT, "direct", b"x");
        let direct = mappings(v, ino.0)[0].1.direct().unwrap();
        let rec = pack_row(v, 1);
        put_pack_row(
            v,
            1,
            &PackRecord {
                extent: direct.extent,
                ..rec
            },
        );
    });
}

/// A pack whose extent holds `body` (checksum valid), replacing pack `id`'s.
fn repoint(v: &Volume, id: u64, body: &[u8], edit: impl FnOnce(&mut PackRecord)) {
    let mut rec = pack_row(v, id);
    rec.extent = write_extent(v, body);
    edit(&mut rec);
    put_pack_row(v, id, &rec);
}

#[test]
fn a_chunk_whose_bytes_hash_to_another_id_is_found() {
    let b = packed_base();
    packed_problem(&b, "hash to a different id", |v| {
        // Chunk `one` now points at the first 3000 bytes of /big's first pack.
        let id = chunk_of(v, b.one, 0).chunk;
        let big_pack = chunk_row(v, &chunk_of(v, b.big, 0).chunk).pack;
        let rec = chunk_row(v, &id);
        put_chunk_row(
            v,
            &id,
            &ChunkRecord {
                pack: big_pack,
                ..rec
            },
        );
    });
}

#[test]
fn a_pack_that_does_not_decode_is_found() {
    let b = packed_base();
    for body in [vec![0x5a; 777], vec![0u8; 10]] {
        let img = mutate(&b, |v| repoint(v, 1, &body, |_| {}));
        expect_problem(&img, "pack 1: file system is damaged: pack: corrupt data");
    }
}

#[test]
fn a_pack_with_the_wrong_raw_length_is_found() {
    let b = packed_base();
    for delta in [-1i64, 1] {
        let img = mutate(&b, |v| {
            let rec = pack_row(v, 1);
            let raw_len = rec.raw_len.checked_add_signed(delta as i32).unwrap();
            put_pack_row(
                v,
                1,
                &PackRecord {
                    raw_len,
                    live_bytes: rec.live_bytes.min(raw_len),
                    ..rec
                },
            );
        });
        expect_problem(&img, "pack 1: file system is damaged: pack: corrupt data");
    }
}

#[test]
fn a_pack_with_an_unknown_codec_or_transform_is_found() {
    let b = packed_base();
    packed_problem(&b, "codec 9", |v| {
        let rec = pack_row(v, 1);
        put_pack_row(
            v,
            1,
            &PackRecord {
                codec: CodecId(9),
                ..rec
            },
        );
    });
    packed_problem(&b, "transform 4", |v| {
        let rec = pack_row(v, 1);
        put_pack_row(
            v,
            1,
            &PackRecord {
                transform: TransformId(4),
                ..rec
            },
        );
    });
}

#[test]
fn a_flipped_byte_in_a_pack_is_a_checksum_problem() {
    let b = packed_base();
    let offset = {
        let clock = Arc::new(ManualClock::new(START));
        let (_, v) = reopen(b.image.clone(), &clock);
        pack_row(&v, 1).extent.offset
    };
    let mut img = b.image.clone();
    img[offset as usize + 3] ^= 0x10;
    expect_problem(&img, "checksum mismatch");
}

#[test]
fn a_pack_extent_over_the_stored_cap_is_found() {
    let b = packed_base();
    packed_problem(&b, "outside 1..=1052672", |v| {
        let mut rec = pack_row(v, 1);
        rec.extent.len = MAX_PACK_STORED_LEN + 1;
        put_pack_row(v, 1, &rec);
    });
}

#[test]
fn a_raw_pack_of_the_wrong_length_is_found() {
    let b = packed_base();
    packed_problem(&b, "raw pack holds", |v| {
        let rec = pack_row(v, 1);
        let body = vec![1u8; rec.raw_len as usize + 1];
        repoint(v, 1, &body, |r| r.codec = CodecId::RAW);
    });
}

#[test]
fn kind_2_mappings_too_close_together_are_found() {
    let b = packed_base();
    packed_problem(&b, "previous kind-2 mapping", |v| {
        let c = chunk_of(v, b.one, 0);
        // Two kind-2 mappings 4096 apart: spacing rule 1 (4096) holds, rule 2 doesn't.
        let first = ChunkMapping {
            skip: 0,
            logical_len: 3000,
            ..c
        };
        put_mapping_row(v, b.dup, 0, &Mapping::Chunk(first));
        put_mapping_row(v, b.dup, 4096, &Mapping::Chunk(first));
    });
    // The control for the same shape: exactly 262,144 apart is fine.
    let img = mutate(&b, |v| {
        let c = chunk_of(v, b.one, 0);
        put_mapping_row(v, b.dup, 262_144, &Mapping::Chunk(c));
        chonkfs_core::testing::edit_inode(v, b.dup, |r| r.size = 262_144 + 3000);
        let id = c.chunk;
        let rec = chunk_row(v, &id);
        put_chunk_row(
            v,
            &id,
            &ChunkRecord {
                refcount: rec.refcount + 1,
                ..rec
            },
        );
    });
    let r = report(&img);
    assert!(r.is_ok(), "{:#?}", r.problems);
}

#[test]
fn next_pack_must_exceed_every_pack_id() {
    let b = packed_base();
    let highest = {
        let clock = Arc::new(ManualClock::new(START));
        let (_, v) = reopen(b.image.clone(), &clock);
        assert_eq!(next_pack(&v), Some(5));
        pack_rows(&v).last().unwrap().0
    };
    assert_eq!(highest, 4);
    packed_problem(&b, "next_pack is 4 but pack 4 exists", |v| {
        set_next_pack(v, Some(4))
    });
    packed_problem(&b, "next_pack is 1 but pack 4 exists", |v| {
        set_next_pack(v, Some(1))
    });
    packed_problem(&b, "no next_pack row", |v| set_next_pack(v, None));
}

#[test]
fn a_chunk_row_that_does_not_decode_is_one_problem() {
    let b = packed_base();
    let img = mutate(&b, |v| {
        // 24 bytes, but a pack id of 0.
        let id = chunk_of(v, b.one, 0).chunk;
        put_chunk_row(
            v,
            &id,
            &ChunkRecord {
                pack: 0,
                skip: 0,
                len: 3000,
                refcount: 2,
            },
        );
    });
    let r = report(&img);
    let about = |needle: &str| r.problems.iter().filter(|p| p.contains(needle)).count();
    assert_eq!(about("pack id 0 below 1"), 1, "{:#?}", r.problems);
    assert_eq!(
        about("doesn't exist"),
        0,
        "no second report for the broken row: {:#?}",
        r.problems
    );
}

// ---- packed data on an image without the feature (I-NOUPGRADE) ----

#[test]
fn packed_state_on_an_image_without_the_bit_is_found() {
    // A 0.1.0-style image: no bit, no packed tables.
    let f = fixture_v1(false);
    let ino = file_with(&f.vol, ROOT, "f", &pattern(1, 5000));
    force_commit(&f.vol);
    assert!(verify_image(f.disk.image()).is_ok());

    // A kind-2 mapping row.
    let id = ChunkId::of(b"x");
    put_mapping_row(
        &f.vol,
        ino.0,
        0,
        &Mapping::Chunk(ChunkMapping {
            chunk: id,
            skip: 0,
            logical_len: 5000,
        }),
    );
    force_commit(&f.vol);
    expect_problem(
        &f.disk.image(),
        "kind-2 mapping on an image without the packed feature",
    );

    // The tables, and the next_pack row.
    put_chunk_row(
        &f.vol,
        &id,
        &ChunkRecord {
            pack: 1,
            skip: 0,
            len: 1,
            refcount: 1,
        },
    );
    put_pack_row(
        &f.vol,
        1,
        &PackRecord {
            extent: chonkfs_format::ExtentRef {
                slice_id: 0,
                len: 1,
                offset: 8192,
                checksum: Checksum([0; 32]),
            },
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            raw_len: 1,
            live_bytes: 1,
        },
    );
    set_next_pack(&f.vol, Some(2));
    force_commit(&f.vol);
    let r = verify_image(f.disk.image());
    for needle in [
        "fs.chunk exists but the image lacks the packed feature",
        "fs.pack exists but the image lacks the packed feature",
        "next_pack row but the image lacks the packed feature",
    ] {
        assert!(
            r.problems.iter().any(|p| p.contains(needle)),
            "{needle}: {:#?}",
            r.problems
        );
    }
}

#[test]
fn a_chunk_mapping_larger_than_the_pack_cap_never_reaches_a_decoder() {
    // The record caps live in the decoders; fsck reports a row they refuse
    // and decodes nothing it can't bound.
    let b = packed_base();
    packed_problem(&b, "raw length", |v| {
        let rec = pack_row(v, 1);
        put_pack_row(
            v,
            1,
            &PackRecord {
                raw_len: MAX_PACK_RAW_LEN + 1,
                ..rec
            },
        );
    });
}

// ---- recovery rows: fs.recovery against fs.pack and the parity extents ----

/// An image with the `recovery` bit and two packs: pack 1 (3000 bytes of
/// pattern, one block, k = 1) and pack 2 (10000 raw bytes, k = 3), each given
/// one parity shard by the real encoder.
struct RecBase {
    image: Vec<u8>,
}

fn recovery_features() -> chonkfs_format::FeatureSet {
    chonkfs_format::FeatureSet {
        ro_compat: RO_COMPAT_RECOVERY,
        ..CREATE_FEATURES
    }
}

/// The base image; `protect` lists the packs that get a row. At 0 % packing
/// makes no rows of its own, so these are all there are.
fn recovery_base(protect: &[u64]) -> RecBase {
    let settings = Settings {
        recovery_percent: 0,
        ..Settings::default()
    };
    let f = fixture_configured(settings, recovery_features());
    let v = &f.vol;
    let small = file_with(v, ROOT, "small", &pattern(2, 3000));
    let raw = file_with(v, ROOT, "raw", &noise(1, 10_000));
    pack_file(v, small.0);
    pack_file_as(v, raw.0, Some(CodecId::RAW));
    let ids: Vec<u64> = pack_rows(v).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, [1, 2]);
    for &id in protect {
        let row = recovery_row_for(v, id, 1);
        put_recovery_row(v, id, &row);
    }
    force_commit(v);
    let chonkfs_core::testing::Fixture { disk, vol, .. } = f;
    vol.close().unwrap();
    RecBase {
        image: disk.image(),
    }
}

/// The control image: both packs protected, and clean.
fn protected_base() -> RecBase {
    let b = recovery_base(&[1, 2]);
    let r = report(&b.image);
    assert!(
        r.is_ok(),
        "the control image must be clean: {:#?}",
        r.problems
    );
    b
}

fn recovery_mutate(b: &RecBase, f: impl FnOnce(&Volume)) -> Vec<u8> {
    let clock = Arc::new(ManualClock::new(START));
    let (disk, vol) = reopen(b.image.clone(), &clock);
    f(&vol);
    force_commit(&vol);
    disk.image()
}

#[track_caller]
fn recovery_problem(b: &RecBase, needle: &str, f: impl FnOnce(&Volume)) -> FsckReport {
    let r = report(&recovery_mutate(b, f));
    assert!(
        r.problems.iter().any(|p| p.contains(needle)),
        "no problem mentioning {needle:?}; got {:#?}",
        r.problems
    );
    r
}

fn row_of(vol: &Volume, id: u64) -> RecoveryRecord {
    recovery_rows(vol)
        .into_iter()
        .find(|(k, _)| *k == id)
        .unwrap()
        .1
}

#[test]
fn good_recovery_rows_pass_and_are_counted() {
    let r = report(&protected_base().image);
    assert!(r.is_ok(), "{:#?}", r.problems);
    let s = &r.stats;
    assert_eq!((s.packs, s.recovery_rows, s.packs_unprotected), (2, 2, 0));
    assert_eq!(s.recovery_parity_bytes, 2 * 4096);
    // 88 + 8 (k + m) per row, twice: (88 + 16) + (88 + 32) = 224.
    assert_eq!(s.recovery_row_bytes, 2 * 224);
}

#[test]
fn a_pack_without_a_row_is_unprotected_not_a_problem() {
    let r = report(&recovery_base(&[1]).image);
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!(r.stats.recovery_rows, 1);
    assert_eq!(r.stats.packs_unprotected, 1);
}

#[test]
fn an_image_with_the_bit_and_no_rows_counts_every_pack_unprotected() {
    let r = report(&recovery_base(&[]).image);
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert_eq!((r.stats.recovery_rows, r.stats.packs_unprotected), (0, 2));
}

#[test]
fn a_recovery_key_of_the_wrong_shape_is_found() {
    let b = protected_base();
    recovery_problem(&b, "fs.recovery: bad key", |v| {
        put_recovery_bytes(v, &[1, 2, 3], &row_of(v, 1).encode());
    });
}

#[test]
fn a_recovery_row_that_does_not_decode_is_found() {
    let b = protected_base();
    let r = recovery_problem(&b, "recovery row of pack 1:", |v| {
        put_recovery_bytes(v, &chonkfs_format::pack_key(1), &[0; 10]);
    });
    // Its parity extent is now named by no row, which is also true.
    assert!(
        r.problems.iter().any(|p| p.contains("leak")),
        "{:#?}",
        r.problems
    );
}

#[test]
fn a_recovery_row_of_a_missing_pack_is_found_and_its_parity_is_not_a_leak() {
    let b = protected_base();
    let r = recovery_problem(&b, "recovery row of pack 99: the pack doesn't exist", |v| {
        let row = recovery_row_for(v, 1, 1);
        put_recovery_row(v, 99, &row);
    });
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
}

#[test]
fn a_stale_recovery_row_is_found_and_its_parity_is_not_a_leak() {
    let b = protected_base();
    let r = recovery_problem(&b, "recovery row of pack 1 is stale", |v| {
        let mut row = row_of(v, 1);
        row.pack_checksum = Checksum([9; 32]);
        put_recovery_row(v, 1, &row);
    });
    assert_eq!(r.problems.len(), 1, "{:#?}", r.problems);
    assert_eq!(r.stats.packs_unprotected, 1, "a stale row protects nothing");
}

#[test]
fn a_row_for_a_pack_of_another_length_is_stale() {
    let b = protected_base();
    // Pack 2 is 10000 bytes (k = 3); a row made for one of 4 blocks no longer
    // binds, whatever its checksum says.
    recovery_problem(&b, "recovery row of pack 2 is stale", |v| {
        let mut row = row_of(v, 2);
        row.data = 4;
        row.hashes.push([0; 8]);
        put_recovery_row(v, 2, &row);
    });
}

#[test]
fn a_parity_extent_outside_the_extent_area_is_found() {
    let b = protected_base();
    recovery_problem(&b, "pack 1: parity: extent", |v| {
        let mut row = row_of(v, 1);
        row.parity.offset += 1 << 40;
        put_recovery_row(v, 1, &row);
    });
}

#[test]
fn a_parity_extent_over_a_pack_is_an_overlap() {
    let b = protected_base();
    recovery_problem(&b, "overlaps", |v| {
        let pack = pack_rows(v)[1].1.extent;
        let mut row = row_of(v, 1);
        row.parity.offset = pack.offset + 4096;
        put_recovery_row(v, 1, &row);
    });
}

#[test]
fn a_parity_extent_no_row_names_is_a_leak() {
    let b = protected_base();
    recovery_problem(&b, "referenced by nothing (leak)", |v| {
        remove_recovery_row(v, 2);
    });
}

#[test]
fn hashes_or_parity_that_differ_from_the_pack_are_found() {
    let b = protected_base();
    recovery_problem(&b, "differ from what the pack makes", |v| {
        let mut row = row_of(v, 2);
        row.hashes[0][0] ^= 1;
        put_recovery_row(v, 2, &row);
    });
    // Parity that is a valid extent but the wrong bytes: the checksum agrees
    // with the row, so only the recomputation can tell.
    recovery_problem(&b, "differ from what the pack makes", |v| {
        let mut row = row_of(v, 2);
        row.parity = write_extent(v, &[0x5a; 4096]);
        put_recovery_row(v, 2, &row);
        // The old parity extent is now a leak; that is not what is tested.
    });
}

#[test]
fn damaged_parity_or_pack_blocks_are_checksum_problems_and_nothing_else() {
    let b = protected_base();
    let clock = Arc::new(ManualClock::new(START));
    let (_disk, vol) = reopen(b.image.clone(), &clock);
    let parity = row_of(&vol, 2).parity.offset as usize;
    let pack = pack_rows(&vol)[1].1.extent.offset as usize;
    vol.close().unwrap();
    for (what, at) in [("parity", parity + 5), ("pack", pack + 5)] {
        let mut img = b.image.clone();
        img[at] ^= 0x10;
        let r = report(&img);
        assert!(
            r.problems.iter().any(|p| p.contains("checksum mismatch")),
            "{what}: {:#?}",
            r.problems
        );
        assert!(
            !r.problems.iter().any(|p| p.contains("differ from")),
            "{what}: a failed read skips the comparison: {:#?}",
            r.problems
        );
    }
}

#[test]
fn recovery_rows_on_an_image_without_the_bit_are_found() {
    let f = fixture_featured(
        false,
        chonkfs_format::FeatureSet {
            incompat: chonkfs_format::INCOMPAT_PACKED,
            ..Default::default()
        },
    );
    let ino = file_with(&f.vol, ROOT, "f", &pattern(1, 3000));
    pack_file(&f.vol, ino.0);
    let row = recovery_row_for(&f.vol, 1, 1);
    put_recovery_row(&f.vol, 1, &row);
    force_commit(&f.vol);
    let r = verify_image(f.disk.image());
    assert!(
        r.problems
            .iter()
            .any(|p| p.contains("fs.recovery exists but the image lacks the recovery feature")),
        "{:#?}",
        r.problems
    );
    assert_eq!(r.stats.recovery_rows, 0, "an unwanted table isn't scanned");
}

#[test]
fn recovery_rows_on_an_image_without_packs_are_found() {
    let f = fixture_featured(
        false,
        chonkfs_format::FeatureSet {
            ro_compat: RO_COMPAT_RECOVERY,
            ..Default::default()
        },
    );
    put_recovery_bytes(&f.vol, &chonkfs_format::pack_key(1), &[0; 4]);
    force_commit(&f.vol);
    let r = verify_image(f.disk.image());
    assert!(
        r.problems
            .iter()
            .any(|p| p.contains("fs.recovery has 1 rows but the image lacks the packed feature")),
        "{:#?}",
        r.problems
    );
}

// ---- the damage list: which extents, whose, and where the right bytes are ----

fn golden_recovery() -> Vec<u8> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.4.0/fs-recovery.chonk");
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn open_meta(image: Vec<u8>) -> Meta {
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

/// fsck of `image`, with the metadata it ran on (for `files_of`).
fn check(image: &[u8]) -> (Meta, FsckReport) {
    let mut meta = open_meta(image.to_vec());
    let r = fsck(&mut meta).unwrap();
    (meta, r)
}

/// Flips one bit `at` bytes into the extent.
fn flip(image: &mut [u8], e: &chonkfs_format::ExtentRef, at: usize) {
    image[e.offset as usize + at] ^= 0x10;
}

/// What a golden image's volume says about its packs.
struct Golden {
    packs: Vec<(u64, PackRecord)>,
    rows: Vec<(u64, RecoveryRecord)>,
}

fn golden_facts(image: &[u8]) -> Golden {
    let v = open_read_only(image.to_vec());
    Golden {
        packs: pack_rows(&v),
        rows: recovery_rows(&v),
    }
}

#[test]
fn a_clean_image_has_no_damage_and_no_overlap() {
    let (_, r) = check(&golden_recovery());
    assert!(r.is_ok(), "{:#?}", r.problems);
    assert!(r.damage.is_empty(), "{:#?}", r.damage);
    assert!(!r.overlap);
}

#[test]
fn a_flipped_pack_block_is_a_pack_with_its_row() {
    let img = golden_recovery();
    let g = golden_facts(&img);
    let (id, rec) = g
        .packs
        .iter()
        .find(|(id, _)| g.rows.iter().any(|(r, _)| r == id))
        .unwrap();
    let row = &g.rows.iter().find(|(r, _)| r == id).unwrap().1;
    let mut bad = img.clone();
    flip(&mut bad, &rec.extent, 5);
    let (_, r) = check(&bad);
    assert_eq!(
        r.damage,
        [FsDamage::Pack {
            id: *id,
            extent: rec.extent,
            row: Some(row.clone()),
        }]
    );
    assert!(!r.overlap);
}

#[test]
fn a_flipped_block_of_a_pack_without_a_row_has_none() {
    let img = golden_recovery();
    let g = golden_facts(&img);
    let (id, rec) = g
        .packs
        .iter()
        .find(|(id, _)| !g.rows.iter().any(|(r, _)| r == id))
        .unwrap();
    let mut bad = img.clone();
    flip(&mut bad, &rec.extent, 5);
    let (_, r) = check(&bad);
    assert_eq!(
        r.damage,
        [FsDamage::Pack {
            id: *id,
            extent: rec.extent,
            row: None,
        }]
    );
}

#[test]
fn a_flipped_parity_block_is_parity_with_its_pack_and_row() {
    let img = golden_recovery();
    let g = golden_facts(&img);
    let (id, row) = &g.rows[0];
    let pack = g.packs.iter().find(|(p, _)| p == id).unwrap().1.extent;
    let mut bad = img.clone();
    flip(&mut bad, &row.parity, 5);
    let (_, r) = check(&bad);
    assert_eq!(
        r.damage,
        [FsDamage::Parity {
            pack: *id,
            pack_extent: pack,
            row: row.clone(),
        }]
    );
}

#[test]
fn parity_of_a_stale_row_is_unowned() {
    let b = protected_base();
    let mut img = recovery_mutate(&b, |v| {
        let mut row = row_of(v, 1);
        row.pack_checksum = Checksum([9; 32]);
        put_recovery_row(v, 1, &row);
    });
    let parity = {
        let v = open_read_only(img.clone());
        row_of(&v, 1).parity
    };
    flip(&mut img, &parity, 5);
    let (_, r) = check(&img);
    assert_eq!(
        r.damage,
        [FsDamage::Unowned {
            what: "parity",
            extent: parity
        }]
    );
}

#[test]
fn a_flipped_kind_1_block_names_its_mapping_and_its_file() {
    let img = golden_recovery();
    let v = open_read_only(img.clone());
    let big = find(&v, ROOT, "big").unwrap().ino;
    let three = find(&v, big, "three-mib").unwrap().ino;
    let (offset, extent) = mappings(&v, three.0)
        .into_iter()
        .find_map(|(o, m)| match m {
            Mapping::Direct(d) => Some((o, d.extent)),
            Mapping::Chunk(_) => None,
        })
        .unwrap();
    drop(v);
    let mut bad = img.clone();
    flip(&mut bad, &extent, 5);
    let (meta, r) = check(&bad);
    assert_eq!(
        r.damage,
        [FsDamage::Kind1 {
            ino: three.0,
            offset,
            extent,
        }]
    );
    let files = files_of(&meta, &r.damage).unwrap();
    assert_eq!(
        files,
        AffectedFiles {
            listed: vec![(three.0, Some("/big/three-mib".into()))],
            more: 0,
        }
    );
}

#[test]
fn a_flipped_metadata_copy_names_the_other_copy() {
    let img = golden_recovery();
    let meta = open_meta(img.clone());
    let header = meta.store().header().unwrap();
    let root = header.current_root().unwrap();
    let block = chonkfs_meta::root_mirrors(meta.store(), root)
        .unwrap()
        .blocks[0];
    drop(meta);
    for (bad, good) in [
        (block.copies[0], block.copies[1]),
        (block.copies[1], block.copies[0]),
    ] {
        let mut broken = img.clone();
        flip(&mut broken, &bad, 5);
        let (_, r) = check(&broken);
        assert_eq!(
            r.damage,
            [FsDamage::MetaCopy {
                what: "metadata block",
                bad,
                good
            }]
        );
    }
}

#[test]
fn a_row_that_differs_from_its_pack_is_a_mismatch() {
    let b = protected_base();
    let r = recovery_problem(&b, "differ from what the pack makes", |v| {
        let mut row = row_of(v, 2);
        row.hashes[0][0] ^= 1;
        put_recovery_row(v, 2, &row);
    });
    assert_eq!(r.damage, [FsDamage::RowMismatch { pack: 2 }]);
}

#[test]
fn a_parity_extent_planted_over_a_pack_sets_overlap() {
    let b = protected_base();
    let r = recovery_problem(&b, "overlaps", |v| {
        let pack = pack_rows(v)[1].1.extent;
        let mut row = row_of(v, 1);
        row.parity.offset = pack.offset + 4096;
        put_recovery_row(v, 1, &row);
    });
    assert!(r.overlap);
    assert!(r.metadata.overlap);
}

/// The inodes whose kind-2 mappings name a chunk of pack `id`, by walking the
/// tree through the file-system API: an answer independent of `files_of`.
fn readers_of_pack(v: &Volume, id: u64) -> Vec<u64> {
    let chunks: Vec<ChunkId> = chunk_rows(v)
        .into_iter()
        .filter(|(_, c)| c.pack == id)
        .map(|(k, _)| k)
        .collect();
    let mut out = Vec::new();
    for ino in attrs(v).keys() {
        let hit = mappings(v, *ino)
            .into_iter()
            .any(|(_, m)| matches!(m, Mapping::Chunk(c) if chunks.contains(&c.chunk)));
        if hit {
            out.push(*ino);
        }
    }
    out
}

/// Resolves an absolute path through lookups.
fn resolve(v: &Volume, path: &str) -> u64 {
    path.split('/')
        .filter(|p| !p.is_empty())
        .fold(ROOT, |dir, name| find(v, dir, name).unwrap().ino)
        .0
}

#[test]
fn a_damaged_pack_names_every_file_with_a_chunk_in_it_and_its_path() {
    let img = golden_recovery();
    let v = open_read_only(img.clone());
    let g = golden_facts(&img);
    let mut tried = 0;
    let mut any_readers = false;
    for (id, rec) in &g.packs {
        let readers = readers_of_pack(&v, *id);
        any_readers |= !readers.is_empty();
        let mut bad = img.clone();
        flip(&mut bad, &rec.extent, 5);
        let (meta, r) = check(&bad);
        let files = files_of(&meta, &r.damage).unwrap();
        assert_eq!(files.more, 0);
        let got: Vec<u64> = files.listed.iter().map(|(i, _)| *i).collect();
        assert_eq!(got, readers, "pack {id}");
        for (ino, path) in &files.listed {
            let path = path.as_deref().unwrap();
            assert_eq!(resolve(&v, path), *ino, "{path}");
        }
        tried += 1;
    }
    assert!(tried >= 2, "the golden must hold several packs");
    assert!(
        any_readers,
        "some pack must have a reader, or the loop proves nothing"
    );
}

#[test]
fn damage_that_breaks_no_file_names_none() {
    let img = golden_recovery();
    let g = golden_facts(&img);
    let mut bad = img.clone();
    flip(&mut bad, &g.rows[0].1.parity, 5);
    let (meta, r) = check(&bad);
    assert_eq!(
        files_of(&meta, &r.damage).unwrap(),
        AffectedFiles::default()
    );
}

#[test]
fn files_of_lists_a_bounded_number_and_counts_the_rest() {
    let total = MAX_LISTED_FILES + 5;
    let f = fixture(false);
    let v = &f.vol;
    let dir = mkdir(v, ROOT, "d");
    let inos: Vec<u64> = (0..total)
        .map(|i| file_with(v, dir, &format!("f{i:02}"), &pattern(i as u8, 5000)).0)
        .collect();
    let chonkfs_core::testing::Fixture { disk, vol, .. } = f;
    vol.close().unwrap();
    let mut img = disk.image();
    let v = open_read_only(img.clone());
    for ino in &inos {
        let extent = match mappings(&v, *ino)[0].1 {
            Mapping::Direct(d) => d.extent,
            Mapping::Chunk(_) => panic!("fresh data is kind 1"),
        };
        flip(&mut img, &extent, 7);
    }
    drop(v);
    let (meta, r) = check(&img);
    assert_eq!(r.damage.len(), total, "the damage list is not capped");
    let files = files_of(&meta, &r.damage).unwrap();
    assert_eq!(files.listed.len(), MAX_LISTED_FILES);
    assert_eq!(files.more, 5);
    let got: Vec<u64> = files.listed.iter().map(|(i, _)| *i).collect();
    assert_eq!(got, inos[..MAX_LISTED_FILES], "in inode order");
    assert_eq!(files.listed[3].1.as_deref(), Some("/d/f03"));
}

/// A kind-1 damage entry for `ino`, as `check` would have listed it.
fn kind1_of(ino: u64) -> FsDamage {
    FsDamage::Kind1 {
        ino,
        offset: 0,
        extent: Default::default(),
    }
}

#[test]
fn files_of_gives_no_path_to_an_inode_nothing_names_and_breaks_loops() {
    let b = base();
    let meta = open_meta(b.image.clone());
    let files = files_of(&meta, &[kind1_of(b.f)]).unwrap();
    assert_eq!(
        files.listed,
        [(b.f, Some("/a/f".into()))],
        "first entry wins"
    );

    // No entry names the file.
    let orphan = edit(&b.image, |t| {
        for name in ["f", "h"] {
            let key = dirent_key(b.a, &name_key(name, false));
            t.dirent.remove(key.as_slice()).unwrap();
        }
    });
    let meta = open_meta(orphan);
    let files = files_of(&meta, &[kind1_of(b.f)]).unwrap();
    assert_eq!(files.listed, [(b.f, None)]);

    // `a` and `b` name each other: the chain never reaches the root.
    let looped = edit(&b.image, |t| {
        t.dirent
            .remove(dirent_key(ROOT.0, &name_key("a", false)).as_slice())
            .unwrap();
        t.add_dirent(b.b, "a", b.a, FileKind::Dir);
    });
    let meta = open_meta(looped);
    let files = files_of(&meta, &[kind1_of(b.f)]).unwrap();
    assert_eq!(files.listed, [(b.f, None)]);
}

#[test]
fn files_of_shows_control_characters_in_names_as_question_marks() {
    let b = base();
    let img = edit(&b.image, |t| {
        for name in ["f", "h"] {
            let key = dirent_key(b.a, &name_key(name, false));
            t.dirent.remove(key.as_slice()).unwrap();
        }
        t.add_dirent(b.a, "x\ny\x1b[0m", b.f, FileKind::File);
    });
    let meta = open_meta(img);
    let files = files_of(&meta, &[kind1_of(b.f)]).unwrap();
    assert_eq!(files.listed, [(b.f, Some("/a/x?y?[0m".into()))]);
}

/// Moves the file `b.f` under a chain of `depth` directories named `name(i)`
/// (their inodes are made up: paths come from the entries alone), and returns
/// the path `files_of` gives it.
fn deep_path(b: &Base, depth: u64, name: impl Fn(u64) -> String) -> String {
    let img = edit(&b.image, |t| {
        for n in ["f", "h"] {
            let key = dirent_key(b.a, &name_key(n, false));
            t.dirent.remove(key.as_slice()).unwrap();
        }
        let mut parent = ROOT.0;
        for i in 0..depth {
            let ino = 1_000_000 + i;
            t.add_dirent(parent, &name(i), ino, FileKind::Dir);
            parent = ino;
        }
        t.add_dirent(parent, "the-file", b.f, FileKind::File);
    });
    let meta = open_meta(img);
    let files = files_of(&meta, &[kind1_of(b.f)]).unwrap();
    files.listed[0].1.clone().unwrap()
}

#[test]
fn files_of_caps_the_path_at_its_last_components() {
    let b = base();
    // 60 levels of 255-byte names: about 15 KB of path uncapped.
    let path = deep_path(&b, 60, |i| format!("{i:02}{}", "d".repeat(253)));
    assert!(path.len() <= MAX_PATH_BYTES, "{} bytes", path.len());
    assert!(path.starts_with("\u{2026}/"), "{path}");
    assert!(path.ends_with(&format!("/59{}/the-file", "d".repeat(253))));
    assert!(path.len() > MAX_PATH_BYTES - 256, "keeps what fits");

    // A path just under the cap is unchanged.
    let path = deep_path(&b, 3, |i| format!("{i}{}", "d".repeat(253)));
    assert!(!path.starts_with('\u{2026}'), "{path}");
    assert_eq!(path.matches('/').count(), 4);

    // The boundary: room for the `…/` prefix is kept back, so a path of
    // `MAX_PATH_BYTES - 4` bytes stays whole and one byte more is cut. Four
    // directories (252, 252, 252 and `last` bytes) plus `/the-file`.
    let boundary = |last: usize| {
        deep_path(&b, 4, |i| {
            let len = if i == 3 { last } else { 252 };
            format!("{i}{}", "d".repeat(len - 1))
        })
    };
    let whole = boundary(251);
    assert_eq!(whole.len(), MAX_PATH_BYTES - 4, "{whole}");
    assert!(whole.starts_with("/0d"), "{whole}");
    let cut = boundary(252);
    assert!(cut.starts_with("\u{2026}/"), "{cut}");
    assert!(cut.len() <= MAX_PATH_BYTES, "{} bytes", cut.len());
    assert!(cut.ends_with("/the-file"), "{cut}");
}

/// The problem lines `chonkfs check` prints are the build's before the damage
/// list existed (recorded from that build, then compared here).
#[test]
fn check_strings_are_what_they_were() {
    for (v, n) in [
        ("0.1.0", "fs-basic.chonk"),
        ("0.2.0", "fs-packed.chonk"),
        ("0.3.0", "fs-meta.chonk"),
        ("0.4.0", "fs-recovery.chonk"),
    ] {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/images")
            .join(v)
            .join(n);
        let r = report(&std::fs::read(path).unwrap());
        assert!(r.problems.is_empty(), "{v}/{n}: {:#?}", r.problems);
    }
    let img = golden_recovery();
    let g = golden_facts(&img);
    let with_row = g
        .packs
        .iter()
        .find(|(id, _)| g.rows.iter().any(|(r, _)| r == id))
        .unwrap();
    let no_row = g
        .packs
        .iter()
        .find(|(id, _)| !g.rows.iter().any(|(r, _)| r == id))
        .unwrap();
    for (at, want) in [
        (
            with_row.1.extent,
            [
                "pack 2: extent 2326528+277 in slice 0: checksum mismatch",
                "pack: extent 2326528+277 in slice 0: checksum mismatch",
            ]
            .as_slice(),
        ),
        (
            no_row.1.extent,
            [
                "pack 1: extent 151552+69 in slice 0: checksum mismatch",
                "pack: extent 151552+69 in slice 0: checksum mismatch",
            ]
            .as_slice(),
        ),
        (
            g.rows[0].1.parity,
            ["parity: extent 2322432+4096 in slice 0: checksum mismatch"].as_slice(),
        ),
    ] {
        let mut bad = img.clone();
        flip(&mut bad, &at, 5);
        assert_eq!(report(&bad).problems, want);
    }
}
