//! `verify` / `verify_with`: extra live extents, leak detection, and the
//! store's failed-write paths seen from the metadata layer.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::ErrorKind;
use std::sync::Arc;

use chonkfs_format::{ExtentRef, FeatureSet, INCOMPAT_COMPRESSED_META};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{Backing, CreateOptions, Store};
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
