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
    let read = meta.db().unwrap().begin_read().unwrap();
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

// ---- compressed metadata: copies of different sizes ----

const VALUES: TableDefinition<u64, &[u8]> = TableDefinition::new("values");
/// Rows per run: 50 × 300 bytes is about one 16 KiB block.
const RUN_ROWS: u64 = 50;

/// Row `k` of a run whose rows are `noise` quarters random bytes, the rest
/// a repeated pattern: a block of such rows compresses to about `noise`
/// quarters of a page, so its copies are 4, 8, 12 or 16 KiB.
fn value(k: u64, noise: u8) -> Vec<u8> {
    let random: Vec<u8> = (0..10u64)
        .flat_map(|i| chonkfs_format::Checksum::of(&(k * 16 + i).to_le_bytes()).0)
        .collect();
    let cut = 300 * usize::from(noise) / 4;
    let mut v = random[..cut].to_vec();
    v.resize(300, b'a' + (k % 3) as u8);
    v
}

fn coded_store(disk: Arc<SimDisk>) -> Arc<Store> {
    let opts = CreateOptions {
        features: chonkfs_format::FeatureSet {
            incompat: chonkfs_format::INCOMPAT_COMPRESSED_META,
            ..chonkfs_format::FeatureSet::default()
        },
        ..CreateOptions::default()
    };
    Arc::new(Store::create(disk, opts).unwrap())
}

/// A coded image whose metadata blocks (of mixed stored sizes) are
/// interleaved with data extents of `fillers` sizes (in 4 KiB blocks), of
/// which those with `free` set are freed and released. Returns the disk,
/// the metadata, every row and the data extents still live.
fn mixed_layout(runs: &[(u8, u8, bool)]) -> Layout {
    let disk = SimDisk::new();
    let store = coded_store(disk.clone());
    let meta = Meta::create(store.clone()).unwrap();
    let mut rows = Vec::new();
    let (mut freed, mut kept) = (Vec::new(), Vec::new());
    for (run, &(noise, filler, free)) in runs.iter().enumerate() {
        let e = store
            .write_extent(&vec![run as u8; usize::from(filler) * 4096])
            .unwrap();
        if free {
            freed.push(e)
        } else {
            kept.push(("data", e))
        }
        let txn = meta.begin_write().unwrap();
        {
            let mut t = txn.open_table(VALUES).unwrap();
            for k in run as u64 * RUN_ROWS..(run as u64 + 1) * RUN_ROWS {
                let v = value(k, noise);
                t.insert(k, v.as_slice()).unwrap();
                rows.push((k, v));
            }
        }
        txn.commit().unwrap();
        meta.commit().unwrap();
    }
    for e in &freed {
        store.free(e).unwrap();
    }
    store.drop_history().unwrap();
    meta.commit().unwrap();
    Layout {
        disk,
        meta,
        rows,
        data: kept,
    }
}

struct Layout {
    disk: Arc<SimDisk>,
    meta: Meta,
    rows: Vec<(u64, Vec<u8>)>,
    data: Vec<(&'static str, chonkfs_format::ExtentRef)>,
}

fn check_values(meta: &Meta, rows: &[(u64, Vec<u8>)]) {
    let read = meta.db().unwrap().begin_read().unwrap();
    let t = read.open_table(VALUES).unwrap();
    assert_eq!(t.len().unwrap(), rows.len() as u64);
    for (k, v) in rows {
        assert_eq!(t.get(*k).unwrap().unwrap().value(), v.as_slice(), "row {k}");
    }
}

fn top(m: &chonkfs_format::MirrorRef) -> u64 {
    m.copies.iter().map(|c| c.offset).max().unwrap()
}

/// I-DOWN with copies of different sizes: whatever the layout and the
/// limit, `commit_relocating` moves a block only below the limit and only
/// if it had a copy at or above it; every other block keeps its copies.
/// Contents, the deep check and a reopen without repair hold throughout.
fn relocation_only_moves_down(runs: &[(u8, u8, bool)], pick: usize) {
    let Layout {
        disk,
        mut meta,
        rows,
        data,
    } = mixed_layout(runs);
    let before = meta.block_mirrors().unwrap();
    let mut tops: Vec<u64> = before.iter().flatten().map(top).collect();
    tops.sort_unstable();
    let above = tops[pick % tops.len()];

    meta.commit_relocating(above).unwrap();

    let after = meta.block_mirrors().unwrap();
    assert_eq!(before.len(), after.len());
    for (idx, (old, new)) in before.iter().zip(&after).enumerate() {
        let (Some(old), Some(new)) = (old, new) else {
            assert_eq!(old, new, "block {idx}: a hole stays a hole");
            continue;
        };
        if old == new {
            continue;
        }
        assert!(top(old) >= above, "block {idx} moved without being high");
        assert!(
            new.copies
                .iter()
                .all(|c| c.offset + u64::from(c.len) <= above),
            "block {idx} moved to {new:?}, not below {above}"
        );
        assert!(top(new) < top(old), "block {idx} went up");
        assert_eq!(
            new.copies.map(|c| (c.len, c.checksum)),
            old.copies.map(|c| (c.len, c.checksum)),
            "block {idx}: the stored bytes are copied, not re-encoded"
        );
    }
    check_values(&meta, &rows);
    let report = meta.verify_with(&data).unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let (store, _) =
        Store::open(SimDisk::from_image(disk.image()), OpenOptions::default()).unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    assert!(meta.verify_with(&data).unwrap().is_ok());
    check_values(&meta, &rows);
}

/// The generator does make the mix the property is about.
#[test]
fn the_mixed_layout_has_copies_of_every_size() {
    let runs: Vec<(u8, u8, bool)> = (0..24u8).map(|i| (i % 5, 1 + i % 4, i % 2 == 0)).collect();
    let meta = mixed_layout(&runs).meta;
    let sizes: std::collections::BTreeSet<u64> = meta
        .block_mirrors()
        .unwrap()
        .iter()
        .flatten()
        .map(|m| u64::from(m.copies[0].len).div_ceil(4096))
        .collect();
    assert!(
        [1, 2, 3, 4].iter().all(|s| sizes.contains(s)),
        "copy sizes in 4 KiB blocks: {sizes:?}"
    );
    relocation_only_moves_down(&runs, 7);
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

    #[test]
    fn relocating_mixed_sizes_only_moves_down(
        runs in proptest::collection::vec((0u8..=4, 1u8..=8, proptest::prelude::any::<bool>()), 4..24),
        pick in 0usize..1000,
    ) {
        relocation_only_moves_down(&runs, pick);
    }
}
