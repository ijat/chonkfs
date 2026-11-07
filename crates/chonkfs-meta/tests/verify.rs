//! `verify` / `verify_with`: extra live extents, leak detection, and the
//! store's failed-write paths seen from the metadata layer.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;

use chonkfs_codec::Zstd;
use chonkfs_format::{
    CodecId, ExtentRef, FeatureSet, INCOMPAT_COMPRESSED_META, MetaBlock, MetaPageTable, TransformId,
};
use chonkfs_meta::{DamageSource, Damaged, Meta, root_mirrors};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{Backing, CreateOptions, OpenOptions, Store};
use redb::TableDefinition;

const T: TableDefinition<u64, u64> = TableDefinition::new("t");

fn new_meta() -> (Arc<SimDisk>, Meta) {
    let disk = SimDisk::new();
    let store = Store::create(disk.clone(), CreateOptions::default()).unwrap();
    (disk, Meta::create(Arc::new(store)).unwrap())
}

/// One redb transaction plus a store commit.
fn churn(meta: &Meta, n: u64) {
    let txn = meta.begin_write().unwrap();
    {
        let mut t = txn.open_table(T).unwrap();
        for k in n * 100..n * 100 + 100 {
            t.insert(k, k).unwrap();
        }
    }
    txn.commit().unwrap();
    meta.commit().unwrap();
}

#[test]
fn verify_is_clean_across_commits_and_frees() {
    let (_disk, mut meta) = new_meta();
    for n in 0..12 {
        churn(&meta, n);
        let report = meta.verify().unwrap();
        assert!(report.is_ok(), "round {n}: {:?}", report.problems);
    }
}

/// `check_integrity` is redb's verdict alone: true on a healthy database,
/// with no extent reads beyond the metadata's own.
#[test]
fn check_integrity_passes_on_a_healthy_database() {
    let (_disk, mut meta) = new_meta();
    for n in 0..4 {
        churn(&meta, n);
    }
    assert!(meta.check_integrity().unwrap());
}

/// With `compressed-meta`, blocks are stored compressed, every one decodes,
/// and the stored size counts their real copy lengths.
#[test]
fn verify_decodes_compressed_blocks_across_commits() {
    let disk = SimDisk::new();
    let opts = CreateOptions {
        features: FeatureSet {
            incompat: INCOMPAT_COMPRESSED_META,
            ..FeatureSet::default()
        },
        ..CreateOptions::default()
    };
    let store = Store::create(disk, opts).unwrap();
    let mut meta = Meta::create(Arc::new(store)).unwrap();
    for n in 0..12 {
        churn(&meta, n);
        let report = meta.verify().unwrap();
        assert!(report.is_ok(), "round {n}: {:?}", report.problems);
        assert!(report.coded_blocks > 0 && report.coded_blocks <= report.blocks);
        assert!(report.stored_len < 2 * 16384 * report.blocks as u64);
    }
}

#[test]
fn data_extents_are_a_leak_until_passed_as_extra() {
    let (_disk, mut meta) = new_meta();
    let e = meta.store().write_extent(&[5; 10_000]).unwrap();
    meta.commit().unwrap();

    let report = meta.verify().unwrap();
    assert_eq!(report.problems.len(), 1, "{:?}", report.problems);
    assert!(
        report.problems[0].contains("12288 bytes are allocated but referenced by nothing"),
        "{}",
        report.problems[0]
    );
    assert!(report.problems[0].contains(&format!("{}+12288", e.offset)));

    let report = meta.verify_with(&[("file data", e)]).unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    assert_eq!(
        report.copies_checked,
        meta.verify().unwrap().copies_checked + 1
    );
}

#[test]
fn freed_data_extents_are_not_leaks_while_pending() {
    let (_disk, mut meta) = new_meta();
    let e = meta.store().write_extent(&[5; 100]).unwrap();
    meta.commit().unwrap();
    meta.store().free(&e).unwrap();
    meta.commit().unwrap();
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
}

#[test]
fn an_extent_referenced_twice_is_reported() {
    let (_disk, mut meta) = new_meta();
    let e = meta.store().write_extent(&[5; 100]).unwrap();
    meta.commit().unwrap();
    let report = meta
        .verify_with(&[("file data", e), ("other file data", e)])
        .unwrap();
    assert!(!report.is_ok());
}

#[test]
fn a_corrupt_extra_extent_is_reported() {
    let (disk, mut meta) = new_meta();
    let e = meta.store().write_extent(&[5; 100]).unwrap();
    meta.commit().unwrap();
    disk.write_at(e.offset + 3, &[6]).unwrap();
    let report = meta.verify_with(&[("file data", e)]).unwrap();
    assert!(
        report.problems.iter().any(|p| p.starts_with("file data:")),
        "{:?}",
        report.problems
    );
}

#[test]
fn a_bogus_extra_extent_is_reported() {
    let (_disk, mut meta) = new_meta();
    let e = meta.store().write_extent(&[5; 100]).unwrap();
    meta.commit().unwrap();
    // Claims more space than was allocated.
    let bogus = ExtentRef { len: 9000, ..e };
    let report = meta.verify_with(&[("file data", bogus)]).unwrap();
    assert!(!report.is_ok());
}

#[test]
fn a_failed_data_write_leaves_no_leak_after_the_next_commit() {
    let (disk, mut meta) = new_meta();
    let keep = meta.store().write_extent(&[1; 5000]).unwrap();
    disk.fail_write(0, ErrorKind::StorageFull);
    meta.store().write_extent(&[2; 20_000]).unwrap_err();
    let keep2 = meta.store().write_extent(&[3; 100]).unwrap();
    churn(&meta, 0);
    let report = meta
        .verify_with(&[("file data", keep), ("file data", keep2)])
        .unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
}

#[test]
fn a_failed_mirrored_write_leaves_no_leak() {
    let (disk, mut meta) = new_meta();
    disk.fail_write(1, ErrorKind::StorageFull);
    meta.store().write_mirrored(&[2; 7000]).unwrap_err();
    churn(&meta, 0);
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
}

/// A failed flush used to lose its dirty pages, which then read as zeros.
/// redb's close commits and reads them: `unreachable!` on a page that is
/// neither leaf nor branch. Only in release: redb's debug build reads every
/// page at the reopen, so its cache already holds them.
#[test]
fn closing_after_a_failed_flush_reads_redbs_own_pages() {
    let (disk, mut meta) = new_meta();
    for n in 0..4 {
        churn(&meta, n);
    }
    // The reopen leaves redb's read cache cold, and the pages dirty here.
    meta.compact().unwrap();
    disk.fail_write(0, ErrorKind::StorageFull);
    meta.commit().unwrap_err();
    drop(meta);
}

// ---- the problem strings `check` prints stay what they were ----

fn fixture(version: &str, name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images")
        .join(version)
        .join(name)
}

fn open_image(disk: &Arc<SimDisk>) -> Meta {
    let (store, _) = Store::open(disk.clone(), OpenOptions::default()).unwrap();
    Meta::open(Arc::new(store)).unwrap()
}

fn golden_disk(version: &str, name: &str) -> Arc<SimDisk> {
    SimDisk::from_image(std::fs::read(fixture(version, name)).unwrap())
}

/// A coded image whose last block holds a frame that passes its checksum
/// but doesn't decode (one byte short of a page).
fn undecodable_image() -> Arc<SimDisk> {
    let disk = SimDisk::new();
    let opts = CreateOptions {
        features: FeatureSet {
            incompat: INCOMPAT_COMPRESSED_META,
            ..FeatureSet::default()
        },
        ..CreateOptions::default()
    };
    let meta = Meta::create(Arc::new(Store::create(disk.clone(), opts).unwrap())).unwrap();
    let rows: TableDefinition<u64, &str> = TableDefinition::new("rows");
    let txn = meta.begin_write().unwrap();
    {
        let mut t = txn.open_table(rows).unwrap();
        for k in 0..3000u64 {
            let text = format!("row {k}: {}", "chonk".repeat(k as usize % 13));
            t.insert(k, text.as_str()).unwrap();
        }
    }
    txn.commit().unwrap();
    meta.commit().unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();

    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let old = store.meta_root().unwrap().unwrap();
    let mut table = MetaPageTable::decode(&store.read_mirrored(&old).unwrap()).unwrap();
    let i = table.blocks.iter().rposition(Option::is_some).unwrap();
    let page: Vec<u8> = (0..16383).map(|i| (i % 251) as u8).collect();
    let frame = Zstd.compress_fast(&page).unwrap();
    store
        .free_mirrored(&table.blocks[i].unwrap().mirror)
        .unwrap();
    table.blocks[i] = Some(MetaBlock {
        codec: CodecId::ZSTD,
        transform: TransformId::NONE,
        mirror: store.write_mirrored(&frame).unwrap(),
    });
    let root = store.write_mirrored(&table.encode().unwrap()).unwrap();
    store.free_mirrored(&old).unwrap();
    store.commit(Some(root)).unwrap();
    store.close().unwrap();
    disk
}

/// Both damaged copies' halves of a basic image: one metadata block copy
/// and one page-table copy rotten, plus an `extra` that repeats the page
/// table and one the allocator never handed out.
fn damaged_basic() -> (Arc<SimDisk>, [(&'static str, ExtentRef); 2]) {
    let disk = golden_disk("0.1.0", "basic.chonk");
    let meta = open_image(&disk);
    let block = meta
        .block_mirrors()
        .unwrap()
        .into_iter()
        .flatten()
        .next()
        .unwrap();
    let table = meta.page_table().unwrap().unwrap();
    drop(meta);
    disk.write_at(block.copies[0].offset + 5, &[0xEE]).unwrap();
    disk.write_at(table.copies[1].offset + 5, &[0xEE]).unwrap();
    let bogus = ExtentRef {
        len: 9000,
        ..block.copies[1]
    };
    (disk, [("dup", table.copies[0]), ("bogus", bogus)])
}

/// The strings and counters `chonkfs check` shows, as the build before the
/// structured damage list printed them (recorded, then compared here).
#[test]
fn check_strings_are_what_they_were() {
    let leak = |n: u64, at: &str| {
        format!("{n} bytes are allocated but referenced by nothing (leak); unreferenced at {at}")
    };
    // image; [copies_checked, blocks, coded_blocks, stored_len,
    // blocks_stored_len, logical_len]; problems
    type Row = ((&'static str, &'static str), [u64; 6], Vec<String>);
    let want: [Row; 5] = [
        (
            ("0.1.0", "basic.chonk"),
            [18, 7, 0, 237_568, 229_376, 102_400],
            vec![],
        ),
        (
            ("0.1.0", "fs-basic.chonk"),
            [20, 8, 0, 270_336, 262_144, 565_248],
            vec![leak(360_448, "294912+360448")],
        ),
        (
            ("0.2.0", "fs-packed.chonk"),
            [26, 11, 0, 368_640, 360_448, 577_536],
            vec![leak(2_224_128, "8192+2224128")],
        ),
        (
            ("0.3.0", "fs-meta.chonk"),
            [16, 6, 6, 57_344, 49_152, 94_208],
            vec![leak(2_224_128, "8192+2224128")],
        ),
        (
            ("0.4.0", "fs-recovery.chonk"),
            [16, 6, 6, 65_536, 57_344, 90_112],
            vec![leak(2_322_432, "8192+2322432")],
        ),
    ];
    for ((v, n), counters, problems) in want {
        let mut meta = open_image(&golden_disk(v, n));
        let r = meta.verify().unwrap();
        let got = [
            r.copies_checked as u64,
            r.blocks as u64,
            r.coded_blocks as u64,
            r.stored_len,
            r.blocks_stored_len,
            r.logical_len,
        ];
        assert_eq!(got, counters, "{v}/{n}");
        assert_eq!(r.problems, problems, "{v}/{n}");
    }

    let (disk, extra) = damaged_basic();
    let r = open_image(&disk).verify_with(&extra).unwrap();
    assert_eq!(
        r.problems,
        [
            "page table: extent 905216+700 in slice 0: checksum mismatch",
            "metadata block: extent 737280+16384 in slice 0: checksum mismatch",
            "bogus: extent 753664+9000 in slice 0: checksum mismatch",
            "dup at 901120 and page table at 901120 both start at 901120 (ends 901820)",
            "bogus at 753664 and metadata block at 753664 both start at 753664 (ends 770048)",
            "16384 bytes more are referenced than allocated",
        ]
    );

    let r = open_image(&undecodable_image()).verify().unwrap();
    let frame = "doesn't decode: corrupt data: zstd frame decodes to 16383 bytes, expected 16384";
    assert_eq!(
        r.problems,
        [
            format!("copy at 253952: metadata block 64 {frame}"),
            format!("copy at 258048: metadata block 64 {frame}"),
            "redb integrity check skipped: metadata blocks don't decode".to_string(),
        ]
    );
}

// ---- the structured damage list ----

/// Flips one stored byte of the copy at `e`.
fn rot(disk: &SimDisk, e: &ExtentRef) {
    let at = e.offset + 3;
    let mut b = [0u8];
    disk.read_at(at, &mut b).unwrap();
    disk.write_at(at, &[!b[0]]).unwrap();
}

/// A multi-block image after several commits.
fn churned() -> (Arc<SimDisk>, Meta) {
    let (disk, meta) = new_meta();
    for n in 0..12 {
        churn(&meta, n);
    }
    (disk, meta)
}

/// One rotten copy of each structure kind: one entry naming the copy and its
/// sibling, and the strings still carry the same story.
#[test]
fn a_rotten_copy_of_each_structure_names_its_sibling() {
    let (disk, mut meta) = churned();
    let table = meta.page_table().unwrap().unwrap();
    let block = meta
        .block_mirrors()
        .unwrap()
        .into_iter()
        .flatten()
        .nth(1)
        .unwrap();
    let alloc = meta.store().header().unwrap().roots[0].alloc;
    for (what, m, i) in [
        ("page table", table, 0),
        ("metadata block", block, 1),
        ("allocator state", alloc, 0),
    ] {
        rot(&disk, &m.copies[i]);
        let report = meta.verify().unwrap();
        assert_eq!(
            report.damage,
            [Damaged {
                what,
                extent: m.copies[i],
                source: DamageSource::Mirror {
                    other: m.copies[1 - i]
                },
                undecodable: false,
            }],
            "{what}: {:?}",
            report.problems
        );
        assert_eq!(report.problems.len(), 1, "{what}: {:?}", report.problems);
        assert!(!report.overlap);
        rot(&disk, &m.copies[i]);
        assert!(meta.verify().unwrap().damage.is_empty(), "{what}");
    }
}

/// Both copies rotten: two entries, each pointing at the other.
#[test]
fn both_copies_rotten_are_two_entries() {
    let (disk, mut meta) = churned();
    let m = meta.page_table().unwrap().unwrap();
    rot(&disk, &m.copies[0]);
    rot(&disk, &m.copies[1]);
    let report = meta.verify().unwrap();
    assert_eq!(report.damage.len(), 2);
    for (d, i) in report.damage.iter().zip(0..2) {
        assert_eq!(d.extent, m.copies[i]);
        assert_eq!(
            d.source,
            DamageSource::Mirror {
                other: m.copies[1 - i]
            }
        );
    }
}

#[test]
fn a_rotten_extra_is_named_by_its_index() {
    let (disk, mut meta) = new_meta();
    let a = meta.store().write_extent(&[5; 100]).unwrap();
    let b = meta.store().write_extent(&[6; 5000]).unwrap();
    meta.commit().unwrap();
    rot(&disk, &b);
    let report = meta
        .verify_with(&[("file data", a), ("file data", b)])
        .unwrap();
    assert_eq!(
        report.damage,
        [Damaged {
            what: "file data",
            extent: b,
            source: DamageSource::Extra(1),
            undecodable: false,
        }]
    );
    assert!(!report.overlap);
}

/// A copy that passes its checksum but doesn't decode is not restorable from
/// its sibling, which holds the same bytes.
#[test]
fn an_undecodable_copy_is_marked_not_restorable() {
    let disk = undecodable_image();
    let mut meta = open_image(&disk);
    let report = meta.verify().unwrap();
    assert_eq!(report.damage.len(), 2);
    for d in &report.damage {
        assert_eq!(d.what, "metadata block");
        assert!(d.undecodable);
        let DamageSource::Mirror { other } = d.source else {
            panic!("{d:?}");
        };
        assert_ne!(other, d.extent);
    }
    assert!(!report.overlap);
}

#[test]
fn an_overlapping_extra_sets_overlap() {
    let (_disk, mut meta) = new_meta();
    let e = meta.store().write_extent(&[5; 10_000]).unwrap();
    meta.commit().unwrap();
    assert!(!meta.verify_with(&[("file data", e)]).unwrap().overlap);
    // Twice: "both start at".
    let report = meta
        .verify_with(&[("file data", e), ("other file data", e)])
        .unwrap();
    assert!(report.overlap, "{:?}", report.problems);
    // Inside another extent, starting elsewhere: "overlaps".
    let inner = ExtentRef {
        offset: e.offset + 4096,
        len: 10,
        ..e
    };
    let report = meta
        .verify_with(&[("file data", e), ("inner", inner)])
        .unwrap();
    assert!(
        report.problems.iter().any(|p| p.contains("overlaps")),
        "{:?}",
        report.problems
    );
    assert!(report.overlap);
    // Past the extent area.
    let past = ExtentRef {
        offset: meta.store().data_end().unwrap() + 4096,
        ..e
    };
    let report = meta.verify_with(&[("file data", past)]).unwrap();
    assert!(report.overlap, "{:?}", report.problems);
}

// ---- older roots ----

/// For every root in the ring, `root_mirrors` lists the blocks and the
/// tables a read-only open at that root reads.
#[test]
fn root_mirrors_matches_a_read_only_open_at_each_root() {
    let (disk, meta) = churned();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();

    let (store, _) = Store::open(disk.clone(), OpenOptions::default()).unwrap();
    let store = Arc::new(store);
    let roots = store.header().unwrap().roots;
    assert!(roots.len() >= 4, "{} roots", roots.len());
    let mut seen_different = false;
    for (k, root) in roots.iter().enumerate() {
        let listed = root_mirrors(&store, root).unwrap();
        let (at_k, _) = Store::open(
            disk.clone(),
            OpenOptions {
                writable: false,
                rollback: k,
            },
        )
        .unwrap();
        let at_k = Arc::new(at_k);
        let opened = Meta::open(at_k.clone()).unwrap();
        assert_eq!(
            listed.alloc,
            at_k.header().unwrap().roots[0].alloc,
            "root {k}"
        );
        assert_eq!(listed.page_table, opened.page_table().unwrap(), "root {k}");
        let read: Vec<_> = opened
            .block_mirrors()
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(listed.blocks, read, "root {k}");
        seen_different |= listed.blocks != root_mirrors(&store, &roots[0]).unwrap().blocks;
    }
    assert!(
        seen_different,
        "every root lists the same blocks: the test shows nothing"
    );
}

/// A page table that breaks the open's limits is an error, not a listing.
#[test]
fn root_mirrors_refuses_what_an_open_refuses() {
    let (disk, meta) = churned();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let old = store.meta_root().unwrap().unwrap();
    let mut table = MetaPageTable::decode(&store.read_mirrored(&old).unwrap()).unwrap();
    let i = table.blocks.iter().rposition(Option::is_some).unwrap();
    table.blocks[i].as_mut().unwrap().mirror.copies[0].len = 16385;
    let bad = store.write_mirrored(&table.encode().unwrap()).unwrap();
    store.commit(Some(bad)).unwrap();
    store.close().unwrap();

    let (store, _) = Store::open(disk, OpenOptions::default()).unwrap();
    let store = Arc::new(store);
    let roots = store.header().unwrap().roots;
    assert!(root_mirrors(&store, &roots[0]).is_err());
    assert!(root_mirrors(&store, &roots[1]).is_ok());
}
