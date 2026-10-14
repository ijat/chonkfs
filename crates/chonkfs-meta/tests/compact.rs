//! `Meta::compact`: redb's own compaction shrinks its file, the image it
//! leaves needs no repair at any power cut (the boundary after redb's
//! compaction commits, which carry no allocator state), and a refusal
//! changes nothing.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;

use chonkfs_format::{MetaPageTable, MirrorRef};
use chonkfs_meta::{Meta, MetaError};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store, StoreError};
use redb::{ReadableDatabase, ReadableTableMetadata, TableDefinition};

const ROWS: TableDefinition<u64, &str> = TableDefinition::new("rows");
const ALL: u64 = 4000;
/// Rows left after the deletes; the low ones go, so redb's high pages free up.
const KEEP: std::ops::Range<u64> = 3500..4000;

fn row(k: u64) -> String {
    format!("row {k}: {}", "chonk".repeat(k as usize % 13))
}

fn check_rows(meta: &Meta) {
    let read = meta.db().begin_read().unwrap();
    let t = read.open_table(ROWS).unwrap();
    assert_eq!(t.len().unwrap(), KEEP.end - KEEP.start);
    for k in KEEP {
        assert_eq!(t.get(k).unwrap().unwrap().value(), row(k), "row {k}");
    }
}

/// A closed image whose metadata held `ALL` rows and now keeps `KEEP`:
/// redb's file has a lot of free pages for compaction to give back.
fn thinned_image() -> Vec<u8> {
    let disk = SimDisk::new();
    let store = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
    let meta = Meta::create(store).unwrap();
    for chunk in (0..ALL).collect::<Vec<_>>().chunks(500) {
        let txn = meta.begin_write().unwrap();
        {
            let mut t = txn.open_table(ROWS).unwrap();
            for &k in chunk {
                t.insert(k, row(k).as_str()).unwrap();
            }
        }
        txn.commit().unwrap();
    }
    meta.commit().unwrap();
    for k in 0..KEEP.start {
        let txn = meta.begin_write().unwrap();
        txn.open_table(ROWS).unwrap().remove(k).unwrap();
        txn.commit().unwrap();
    }
    meta.commit().unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    disk.image()
}

/// Where every metadata block of the current root is stored.
fn block_copies(store: &Store) -> Vec<Option<MirrorRef>> {
    let root = store.meta_root().unwrap().unwrap();
    MetaPageTable::decode(&store.read_mirrored(&root).unwrap())
        .unwrap()
        .blocks
        .into_iter()
        .map(|b| b.map(|b| b.mirror))
        .collect()
}

fn open(image: Vec<u8>, writable: bool) -> (Arc<SimDisk>, Meta) {
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open(), "the base needs no repair");
    (disk, meta)
}

#[test]
fn compact_shrinks_redb_and_the_next_commit_needs_no_repair() {
    let (disk, mut meta) = open(thinned_image(), true);
    let before = meta.logical_len().unwrap();
    let boundaries = meta.boundaries();

    assert!(meta.compact().unwrap(), "redb had pages to move");
    let after = meta.logical_len().unwrap();
    assert!(after < before / 2, "redb file {before} -> {after}");
    assert_eq!(meta.boundaries(), boundaries + 1, "one boundary, always");
    check_rows(&meta);

    // The boundary is the last redb commit, so the store commit makes none.
    meta.commit().unwrap();
    assert_eq!(meta.boundaries(), boundaries + 1);
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);

    // Not closed: the committed image as a crash would leave it.
    let (_, mut again) = open(disk.image(), false);
    check_rows(&again);
    assert_eq!(again.logical_len().unwrap(), after);
    assert!(again.verify().unwrap().is_ok());
}

#[test]
fn compact_with_nothing_to_move_still_makes_its_boundary() {
    let (disk, mut meta) = open(thinned_image(), true);
    meta.compact().unwrap();
    meta.commit().unwrap();
    let len = meta.logical_len().unwrap();
    let boundaries = meta.boundaries();
    assert!(!meta.compact().unwrap(), "nothing left to move");
    assert_eq!(meta.logical_len().unwrap(), len);
    assert_eq!(meta.boundaries(), boundaries + 1);
    meta.commit().unwrap();
    let (_, again) = open(disk.image(), false);
    check_rows(&again);
}

#[test]
fn compact_is_refused_while_a_read_transaction_lives_and_changes_nothing() {
    let (_disk, mut meta) = open(thinned_image(), true);
    // redb marks its header at a writable open; get that committed first.
    meta.commit().unwrap();
    let before = meta.logical_len().unwrap();
    let boundaries = meta.boundaries();
    let blocks = block_copies(meta.store());
    let read = meta.db().begin_read().unwrap();
    let r = meta.compact();
    assert!(
        matches!(r, Err(MetaError::Db(redb::Error::TransactionInProgress))),
        "{r:?}"
    );
    drop(read);
    assert_eq!(meta.logical_len().unwrap(), before);
    assert_eq!(meta.boundaries(), boundaries, "no boundary after a refusal");
    // Nothing began, nothing was compacted: a commit rewrites no block (the
    // page table is placed again by every commit).
    meta.commit().unwrap();
    assert_eq!(block_copies(meta.store()), blocks);
    // And it works once the reader is gone.
    assert!(meta.compact().unwrap());
}

#[test]
fn compact_is_refused_on_a_read_only_image() {
    let (_, mut meta) = open(thinned_image(), false);
    let before = meta.logical_len().unwrap();
    let r = meta.compact();
    assert!(
        matches!(r, Err(MetaError::Store(StoreError::ReadOnly))),
        "{r:?}"
    );
    assert_eq!(meta.logical_len().unwrap(), before);
}

/// Power cut at every write of compact + commit: every image the cut can
/// leave opens without repair and holds the same rows.
#[test]
fn compact_then_commit_survives_power_loss_at_every_write() {
    let base = thinned_image();
    let run = |crash: Option<u64>| {
        let (disk, mut meta) = open(base.clone(), true);
        let start = disk.ops();
        if let Some(n) = crash {
            disk.crash_at(start + n);
        }
        let done = meta.compact().and_then(|_| meta.commit());
        assert!(done.is_ok() || disk.crashed(), "{done:?}");
        (disk.clone(), disk.ops() - start)
    };
    let (_, total) = run(None);
    assert!(total > 10, "too few writes to be interesting: {total}");
    let mut images = 0;
    for n in 0..total {
        let (disk, _) = run(Some(n));
        for img in disk.crash_images() {
            let disk = SimDisk::from_image(img);
            let (store, _) = Store::open(
                disk,
                OpenOptions {
                    writable: false,
                    ..OpenOptions::default()
                },
            )
            .unwrap();
            let meta = Meta::open(Arc::new(store)).unwrap();
            assert!(
                !meta.repaired_on_open(),
                "power cut at write {n}: redb needed repair"
            );
            check_rows(&meta);
            images += 1;
        }
    }
    eprintln!("compact: {images} crash images over {total} crash points");
}

fn enable_compressed_meta(image: Vec<u8>) -> Vec<u8> {
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    store
        .enable_features(chonkfs_format::FeatureSet {
            incompat: chonkfs_format::INCOMPAT_COMPRESSED_META,
            ..chonkfs_format::FeatureSet::default()
        })
        .unwrap();
    store.close().unwrap();
    disk.image()
}

/// `Meta::recompress` on an upgraded image (raw blocks in a kind-2 table,
/// the bit set since): the next commit stores every block that compresses
/// compressed, and a second call finds nothing. Images without the bit are
/// left alone (I-NOUPGRADE).
#[test]
fn recompress_converts_an_upgraded_image_in_one_commit() {
    let img = thinned_image();
    let (_, mut meta) = open(img.clone(), true);
    assert_eq!(meta.recompress().unwrap(), 0, "no bit, no recompression");
    drop(meta);

    let (disk, mut meta) = open(enable_compressed_meta(img), true);
    let before = meta.block_mirrors().unwrap();
    let blocks = before.iter().flatten().count();
    assert!(
        before
            .iter()
            .flatten()
            .all(|m| m.copies[0].len == 16 * 1024),
        "raw before"
    );
    let marked = meta.recompress().unwrap();
    // The rows are text: nearly every block compresses.
    assert!(marked > blocks / 2, "{marked} of {blocks}");
    meta.commit().unwrap();
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    // At least those (the commit's own boundary may rewrite one more).
    let coded = report.coded_blocks;
    assert!(coded >= marked, "{coded} < {marked}");
    assert_eq!(meta.recompress().unwrap(), 0, "nothing left");
    check_rows(&meta);

    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let (_, mut meta) = open(disk.image(), false);
    assert!(!meta.repaired_on_open());
    assert_eq!(meta.verify().unwrap().coded_blocks, coded);
    check_rows(&meta);
}

/// Level `none` keeps metadata raw, so there is nothing to recompress.
#[test]
fn recompress_leaves_level_none_images_raw() {
    let opts = CreateOptions {
        features: chonkfs_format::FeatureSet {
            incompat: chonkfs_format::INCOMPAT_COMPRESSED_META,
            ..chonkfs_format::FeatureSet::default()
        },
        settings: chonkfs_format::Settings {
            level: chonkfs_format::Level::None,
            ..chonkfs_format::Settings::default()
        },
        ..CreateOptions::default()
    };
    let store = Arc::new(Store::create(SimDisk::new(), opts).unwrap());
    let mut meta = Meta::create(store).unwrap();
    let txn = meta.begin_write().unwrap();
    {
        let mut t = txn.open_table(ROWS).unwrap();
        for k in 0..ALL {
            t.insert(k, row(k).as_str()).unwrap();
        }
    }
    txn.commit().unwrap();
    meta.commit().unwrap();
    assert_eq!(meta.recompress().unwrap(), 0);
    assert_eq!(meta.verify().unwrap().coded_blocks, 0);
}
