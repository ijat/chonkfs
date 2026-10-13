//! fsck: a clean image passes, and every invariant class it guards is
//! reported when broken (mutation checks against hand-corrupted rows), and it
//! survives garbage.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;

use chonkfs_core::testing::{fixture, verify_image};
use chonkfs_core::{FsckReport, fsck};
use chonkfs_format::{
    CodecId, DIRENT_TABLE, DirentRecord, EXTMAP_TABLE, ExtentMapping, FileKind, INODE_TABLE,
    InodeRecord, NEXT_INO_KEY, ORPHAN_TABLE, SUPER_TABLE, SYMLINK_TABLE, TransformId, XATTR_TABLE,
    dirent_key, extmap_key, inode_key, name_key, xattr_key,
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
        chonkfs_core::testing::mappings(&v, b.g)[0].1.extent.offset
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
