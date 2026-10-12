//! Risk R3: redb inside the image survives a power cut at every write.
//!
//! The workload commits redb transactions and store commits; every crash
//! image must open with redb at a store commit the workload made (or the one
//! in flight), with the exact table contents of that round, no redb repair,
//! and every rollback root intact.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store, StoreError};
use redb::{ReadableDatabase, ReadableTable, TableDefinition};

const T: TableDefinition<u64, &[u8]> = TableDefinition::new("test");
const ROUND: TableDefinition<&str, u32> = TableDefinition::new("round");
const ROUNDS: u32 = 6;

fn value(key: u64) -> Vec<u8> {
    vec![key as u8; (key as usize * 37) % 3000]
}

/// Table contents after `round`: 20 keys per round, rounds older than
/// three back deleted.
fn model(round: u32) -> BTreeMap<u64, Vec<u8>> {
    let first = round.saturating_sub(2).max(1);
    (first..=round)
        .flat_map(|r| (0..20).map(move |i| u64::from(r) * 100 + i))
        .map(|k| (k, value(k)))
        .collect()
}

/// One round, split over two redb transactions, then one store commit.
fn round(meta: &Meta, r: u32) -> chonkfs_meta::Result<()> {
    let txn = meta.begin_write()?;
    {
        let mut t = txn.open_table(T).map_err(redb::Error::from)?;
        for i in 0..20 {
            let k = u64::from(r) * 100 + i;
            t.insert(k, value(k).as_slice())
                .map_err(redb::Error::from)?;
        }
    }
    txn.commit().map_err(redb::Error::from)?;
    let txn = meta.begin_write()?;
    {
        let mut t = txn.open_table(T).map_err(redb::Error::from)?;
        if r > 3 {
            for i in 0..20 {
                t.remove(u64::from(r - 3) * 100 + i)
                    .map_err(redb::Error::from)?;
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
fn workload(disk: &Arc<SimDisk>) -> Option<u32> {
    let store = Arc::new(Store::create(disk.clone(), CreateOptions::default()).ok()?);
    let meta = Meta::create(store).ok()?;
    let mut committed = 0;
    for r in 1..=ROUNDS {
        if round(&meta, r).is_err() {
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
fn verify(meta: &mut Meta) -> u32 {
    assert!(!meta.repaired_on_open(), "redb needed repair");
    let read = meta.db().begin_read().unwrap();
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
    let want = if r == 0 { BTreeMap::new() } else { model(r) };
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

fn check_image(img: &[u8], committed: Option<u32>) {
    let (mut meta, _) = match (open_meta(img, OpenOptions::default()), committed) {
        (Ok(Some(m)), _) => m,
        (Ok(None) | Err(StoreError::NoValidHeader), None) => return,
        (Ok(None), c) => panic!("metadata missing after round {c:?}"),
        (Err(e), c) => panic!("image after round {c:?} doesn't open: {e}"),
    };
    let got = verify(&mut meta);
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
        let r = verify(&mut old);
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
    round(&meta, got + 1).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let (mut meta, _) = open_meta(&disk.image(), OpenOptions::default())
        .unwrap()
        .unwrap();
    assert_eq!(verify(&mut meta), got + 1);
}

#[test]
fn redb_survives_power_cut_at_every_write() {
    let clean = SimDisk::new();
    assert_eq!(workload(&clean), Some(ROUNDS));
    let total = clean.ops();
    let mut images = 0;
    for n in 0..total {
        let disk = SimDisk::new();
        disk.crash_at(n);
        let committed = workload(&disk);
        for img in disk.crash_images() {
            check_image(&img, committed);
            images += 1;
        }
    }
    eprintln!("checked {images} crash images over {total} crash points");
}
