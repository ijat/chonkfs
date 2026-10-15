//! Risk R3: redb inside the image survives a power cut at every write.
//!
//! The workload commits redb transactions and store commits; every crash
//! image must open with redb at a store commit the workload made (or the one
//! in flight), with the exact table contents of that round, no redb repair,
//! and every rollback root intact. Two shapes: two transactions per round,
//! and 150 per round, one-phase commits inside redb that each store commit
//! must capture through its quick-repair boundary. The TWO shape runs once
//! more on an image with `compressed-meta`, whose blocks are compressed.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use chonkfs_format::{FeatureSet, INCOMPAT_COMPRESSED_META};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store, StoreError};
use redb::{ReadableDatabase, ReadableTable, TableDefinition};

const T: TableDefinition<u64, &[u8]> = TableDefinition::new("test");
const ROUND: TableDefinition<&str, u32> = TableDefinition::new("round");
const ROUNDS: u32 = 6;

/// How a round is cut into transactions.
#[derive(Clone, Copy)]
struct Shape {
    /// Keys a round inserts.
    keys: u64,
    /// Keys per insert transaction.
    per_txn: u64,
    /// Key of a round's first insert is `round × stride`.
    stride: u64,
    /// Values are shorter than this.
    max_len: usize,
}

/// Two transactions per round: 20 inserts, then the deletes.
const TWO: Shape = Shape {
    keys: 20,
    per_txn: 20,
    stride: 100,
    max_len: 3000,
};

/// 150 transactions per round: 149 single-key inserts, then the deletes.
const MANY: Shape = Shape {
    keys: 149,
    per_txn: 1,
    stride: 1000,
    max_len: 300,
};

fn value(shape: Shape, key: u64) -> Vec<u8> {
    vec![key as u8; (key as usize * 37) % shape.max_len]
}

fn keys(shape: Shape, r: u32) -> impl Iterator<Item = u64> {
    (0..shape.keys).map(move |i| u64::from(r) * shape.stride + i)
}

/// Table contents after `round`: `shape.keys` keys per round, rounds older
/// than three back deleted.
fn model(shape: Shape, round: u32) -> BTreeMap<u64, Vec<u8>> {
    let first = round.saturating_sub(2).max(1);
    (first..=round)
        .flat_map(|r| keys(shape, r))
        .map(|k| (k, value(shape, k)))
        .collect()
}

/// One round: the inserts in transactions of `shape.per_txn` keys, then one
/// transaction of deletes, then one store commit.
fn round(meta: &Meta, shape: Shape, r: u32) -> chonkfs_meta::Result<()> {
    let all: Vec<u64> = keys(shape, r).collect();
    for part in all.chunks(shape.per_txn as usize) {
        let txn = meta.begin_write()?;
        {
            let mut t = txn.open_table(T).map_err(redb::Error::from)?;
            for &k in part {
                t.insert(k, value(shape, k).as_slice())
                    .map_err(redb::Error::from)?;
            }
        }
        txn.commit().map_err(redb::Error::from)?;
    }
    let txn = meta.begin_write()?;
    {
        let mut t = txn.open_table(T).map_err(redb::Error::from)?;
        if r > 3 {
            for k in keys(shape, r - 3) {
                t.remove(k).map_err(redb::Error::from)?;
            }
        }
        txn.open_table(ROUND)
            .map_err(redb::Error::from)?
            .insert("round", r)
            .map_err(redb::Error::from)?;
    }
    txn.commit().map_err(redb::Error::from)?;
    meta.commit()?;
    Ok(())
}

/// Returns the last round whose store commit succeeded (0 = created).
fn workload(disk: &Arc<SimDisk>, shape: Shape, features: FeatureSet) -> Option<u32> {
    let opts = CreateOptions {
        features,
        ..CreateOptions::default()
    };
    let store = Arc::new(Store::create(disk.clone(), opts).ok()?);
    let meta = Meta::create(store).ok()?;
    let mut committed = 0;
    for r in 1..=ROUNDS {
        if round(&meta, shape, r).is_err() {
            return Some(committed);
        }
        committed = r;
    }
    if let Ok(store) = meta.close() {
        let _ = Arc::into_inner(store).map(Store::close);
    }
    Some(committed)
}

/// Checks contents; returns the round found.
fn verify(meta: &mut Meta, shape: Shape) -> u32 {
    assert!(!meta.repaired_on_open(), "redb needed repair");
    let read = meta.db().unwrap().begin_read().unwrap();
    let r = match read.open_table(ROUND) {
        Ok(t) => t.get("round").unwrap().map_or(0, |v| v.value()),
        Err(redb::TableError::TableDoesNotExist(_)) => 0,
        Err(e) => panic!("{e}"),
    };
    let got: BTreeMap<u64, Vec<u8>> = match read.open_table(T) {
        Ok(t) => t
            .iter()
            .unwrap()
            .map(|e| {
                let (k, v) = e.unwrap();
                (k.value(), v.value().to_vec())
            })
            .collect(),
        Err(redb::TableError::TableDoesNotExist(_)) => BTreeMap::new(),
        Err(e) => panic!("{e}"),
    };
    drop(read);
    let want = if r == 0 {
        BTreeMap::new()
    } else {
        model(shape, r)
    };
    assert!(got == want, "round {r}: table contents differ");
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    r
}

/// `Ok(None)`: the store committed before its metadata did (power cut
/// inside `Meta::create`).
fn open_meta(img: &[u8], opts: OpenOptions) -> Result<Option<(Meta, Arc<SimDisk>)>, StoreError> {
    let disk = SimDisk::from_image(img.to_vec());
    let (store, _) = Store::open(disk.clone(), opts)?;
    if store.meta_root()?.is_none() {
        return Ok(None);
    }
    Ok(Some((Meta::open(Arc::new(store)).unwrap(), disk)))
}

fn check_image(img: &[u8], shape: Shape, committed: Option<u32>) {
    let (mut meta, _) = match (open_meta(img, OpenOptions::default()), committed) {
        (Ok(Some(m)), _) => m,
        (Ok(None) | Err(StoreError::NoValidHeader), None) => return,
        (Ok(None), c) => panic!("metadata missing after round {c:?}"),
        (Err(e), c) => panic!("image after round {c:?} doesn't open: {e}"),
    };
    let got = verify(&mut meta, shape);
    let last = committed.unwrap_or(0);
    assert!(
        got == last || got == last + 1,
        "found round {got}, last commit {last}"
    );

    let ring = meta.store().header().unwrap().roots.len();
    let mut prev = got;
    for k in 1..ring {
        let opts = OpenOptions {
            writable: false,
            rollback: k,
        };
        let disk = SimDisk::from_image(img.to_vec());
        let (store, _) = Store::open(disk, opts).unwrap();
        if store.meta_root().unwrap().is_none() {
            break; // older than Meta::create
        }
        let mut old = Meta::open(Arc::new(store)).unwrap();
        let r = verify(&mut old, shape);
        assert!(r <= prev, "rollback {k} went forward");
        prev = r;
    }

    let (meta, disk) = open_meta(
        img,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap()
    .unwrap();
    round(&meta, shape, got + 1).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let (mut meta, _) = open_meta(&disk.image(), OpenOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(verify(&mut meta, shape), got + 1);
}

fn power_cut_at_every_write(shape: Shape, features: FeatureSet) {
    let clean = SimDisk::new();
    assert_eq!(workload(&clean, shape, features), Some(ROUNDS));
    if features.has_compressed_meta() {
        let (mut meta, _) = open_meta(&clean.image(), OpenOptions::default())
            .unwrap()
            .unwrap();
        let report = meta.verify().unwrap();
        assert!(report.coded_blocks > 0, "nothing was compressed");
        eprintln!(
            "{} of {} blocks compressed, {} bytes stored (both copies)",
            report.coded_blocks, report.blocks, report.stored_len
        );
    }
    let total = clean.ops();
    let mut images = 0;
    for n in 0..total {
        let disk = SimDisk::new();
        disk.crash_at(n);
        let committed = workload(&disk, shape, features);
        for img in disk.crash_images() {
            check_image(&img, shape, committed);
            images += 1;
        }
    }
    eprintln!("checked {images} crash images over {total} crash points");
}

#[test]
fn redb_survives_power_cut_at_every_write() {
    power_cut_at_every_write(TWO, FeatureSet::default());
}

/// Compressed metadata blocks and kind-3 page tables: same guarantees.
#[test]
fn redb_survives_power_cut_with_compressed_metadata() {
    let features = FeatureSet {
        incompat: INCOMPAT_COMPRESSED_META,
        ..FeatureSet::default()
    };
    power_cut_at_every_write(TWO, features);
}

/// Many one-phase transactions per store commit; each store commit must
/// still capture all of them (the boundary commit) and nothing else.
#[test]
fn redb_survives_power_cut_with_many_transactions_per_commit() {
    power_cut_at_every_write(MANY, FeatureSet::default());
}
