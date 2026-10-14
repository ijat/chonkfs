//! `commit_relocating` and the store's `drop_history`, seen from the
//! metadata layer: rows survive, nothing leaks, and the image reopens clean.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;

use chonkfs_format::{DATA_START, MetaPageTable, ROOT_RING_LEN};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use redb::{ReadableDatabase, ReadableTableMetadata, TableDefinition};

const ROWS: TableDefinition<u64, &str> = TableDefinition::new("rows");
const DATA_EXTENTS: u64 = 20;
const DATA_LEN: usize = 64 * 1024;

fn row(k: u64) -> String {
    format!("row {k}: {}", "chonk".repeat(k as usize % 9))
}

fn add_rows(meta: &Meta, range: std::ops::Range<u64>) {
    let txn = meta.begin_write().unwrap();
    {
        let mut t = txn.open_table(ROWS).unwrap();
        for k in range {
            t.insert(k, row(k).as_str()).unwrap();
        }
    }
    txn.commit().unwrap();
}

fn check_rows(meta: &Meta, count: u64) {
    let read = meta.db().begin_read().unwrap();
    let t = read.open_table(ROWS).unwrap();
    assert_eq!(t.len().unwrap(), count);
    for k in 0..count {
        assert_eq!(t.get(k).unwrap().unwrap().value(), row(k), "row {k}");
    }
}

/// Offsets of every copy of every metadata structure the current root names:
/// blocks, the page table, the allocator state.
fn metadata_offsets(store: &Store) -> Vec<u64> {
    let root = store.header().unwrap().current_root().copied().unwrap();
    let table_root = root.meta.unwrap();
    let table = MetaPageTable::decode(&store.read_mirrored(&table_root).unwrap()).unwrap();
    table
        .blocks
        .iter()
        .flatten()
        .map(|b| &b.mirror)
        .chain([&table_root, &root.alloc])
        .flat_map(|m| m.copies.iter().map(|c| c.offset))
        .collect()
}

/// A metadata store whose blocks sit above `DATA_EXTENTS` data extents that
/// are then freed, with the ring turned over so the space is reusable.
/// Returns `(disk, meta, above)` where `above` is the end of the data area.
fn metadata_above_a_hole() -> (Arc<SimDisk>, Meta, u64) {
    let disk = SimDisk::new();
    let store = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
    let data: Vec<_> = (0..DATA_EXTENTS)
        .map(|i| store.write_extent(&vec![i as u8; DATA_LEN]).unwrap())
        .collect();
    let above = DATA_START + DATA_EXTENTS * DATA_LEN as u64;
    let meta = Meta::create(store.clone()).unwrap();
    add_rows(&meta, 0..3000);
    meta.commit().unwrap();
    for e in &data {
        store.free(e).unwrap();
    }
    for _ in 0..=ROOT_RING_LEN {
        meta.commit().unwrap();
    }
    assert!(store.free_bytes().unwrap() >= DATA_EXTENTS * DATA_LEN as u64);
    (disk, meta, above)
}

#[test]
fn commit_relocating_moves_every_metadata_copy_below_the_limit() {
    let (disk, mut meta, above) = metadata_above_a_hole();
    let before = metadata_offsets(meta.store());
    assert!(
        before.iter().filter(|&&o| o >= above).count() >= 6,
        "the setup should leave blocks above the hole: {before:?}"
    );

    meta.commit_relocating(above).unwrap();

    let after = metadata_offsets(meta.store());
    assert_eq!(after.len(), before.len(), "same structures, new places");
    assert!(
        after.iter().all(|&o| o < above),
        "copies still at or above {above}: {after:?}"
    );
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    check_rows(&meta, 3000);

    // The rows come back after a reopen, and the image still verifies.
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let (store, _) =
        Store::open(SimDisk::from_image(disk.image()), OpenOptions::default()).unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(meta.verify().unwrap().is_ok());
    check_rows(&meta, 3000);
}

#[test]
fn commit_relocating_is_a_plain_commit_when_nothing_is_that_high() {
    let (_disk, meta, _above) = metadata_above_a_hole();
    meta.commit().unwrap();
    let root = meta.store().meta_root().unwrap();
    let seq = meta.store().header().unwrap().sequence;
    meta.commit_relocating(u64::MAX).unwrap();
    assert_eq!(
        meta.store().meta_root().unwrap(),
        root,
        "no block rewritten"
    );
    assert_eq!(meta.store().header().unwrap().sequence, seq + 1);
    check_rows(&meta, 3000);
}

/// Without a gap below the limit nothing moves, and nothing breaks.
#[test]
fn commit_relocating_without_room_below_keeps_everything_valid() {
    let disk = SimDisk::new();
    let store = Arc::new(Store::create(disk, CreateOptions::default()).unwrap());
    let mut meta = Meta::create(store).unwrap();
    add_rows(&meta, 0..2000);
    meta.commit().unwrap();
    meta.commit_relocating(DATA_START).unwrap();
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    check_rows(&meta, 2000);
}

#[test]
fn drop_history_leaves_a_clean_image_and_the_space_comes_back() {
    let (disk, mut meta, _above) = metadata_above_a_hole();
    // Rewrite a lot, then delete it: the old blocks stay pinned by the ring.
    add_rows(&meta, 3000..6000);
    meta.commit().unwrap();
    let txn = meta.begin_write().unwrap();
    {
        let mut t = txn.open_table(ROWS).unwrap();
        for k in 3000..6000 {
            t.remove(k).unwrap();
        }
    }
    txn.commit().unwrap();
    meta.commit().unwrap();
    let free_before = meta.store().free_bytes().unwrap();

    let dropped = meta.store().drop_history().unwrap();
    assert!(dropped >= 2, "the ring was full: dropped {dropped}");
    assert!(meta.store().free_bytes().unwrap() > free_before);
    assert_eq!(meta.store().header().unwrap().roots.len(), 1);

    meta.commit().unwrap();
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    check_rows(&meta, 3000);
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let (store, _) =
        Store::open(SimDisk::from_image(disk.image()), OpenOptions::default()).unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(meta.verify().unwrap().is_ok());
    check_rows(&meta, 3000);
}
