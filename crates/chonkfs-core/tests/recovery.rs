//! Parity on the write side: every pack squeeze or repack stores gets one
//! `fs.recovery` row and one parity extent, written and dropped with the pack
//! (C3), never leaked or left behind (C-LEAK, I-DEFER), and an image without
//! the bit or at 0 % gets none of it.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::io::ErrorKind;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use chonkfs_core::testing::{
    Fixture, chunk_rows, fixture_configured, force_commit, has_recovery_table, mappings, pack_rows,
    put_recovery_bytes, recovery_rows, ref_problems, reopen, set_race_hook, verify_image,
};
use chonkfs_core::{CoreError, ManualClock, SqueezeOptions, SqueezeReport, Volume};
use chonkfs_format::{
    CREATE_FEATURES, FeatureSet, Level, Mapping, RO_COMPAT_RECOVERY, Settings, data_shards,
    pack_key, parity_shards,
};
use chonkfs_vfs::{Filesystem, Ino, SetAttr, VfsError};
use common::*;

const MIB: usize = 1 << 20;

fn with_bit() -> FeatureSet {
    FeatureSet {
        ro_compat: RO_COMPAT_RECOVERY,
        ..CREATE_FEATURES
    }
}

fn without_bit() -> FeatureSet {
    FeatureSet {
        ro_compat: 0,
        ..CREATE_FEATURES
    }
}

/// An image with the bit at `percent`.
fn protected(percent: u8) -> Fixture {
    fixture_configured(
        Settings {
            recovery_percent: percent,
            ..Settings::default()
        },
        with_bit(),
    )
}

fn opts(level: Level) -> SqueezeOptions {
    SqueezeOptions {
        threads: 2,
        level: Some(level),
        ..SqueezeOptions::default()
    }
}

/// Writes `data` (any length) at 0 of a new file `name`.
fn file(v: &Volume, parent: Ino, name: &str, data: &[u8]) -> Ino {
    let ino = touch(v, parent, name);
    for (i, part) in data.chunks(MIB).enumerate() {
        put(v, ino, (i * MIB) as u64, part);
    }
    ino
}

fn truncate(v: &Volume, ino: Ino, size: u64) -> Result<(), VfsError> {
    v.setattr(
        &CTX,
        ino,
        None,
        &SetAttr {
            size: Some(size),
            ..SetAttr::default()
        },
    )
    .map(|_| ())
}

fn assert_consistent(f: &Fixture, what: &str) {
    let problems = ref_problems(&f.vol);
    assert!(problems.is_empty(), "{what}: {problems:#?}");
    assert_image_clean(f, what);
}

/// Every pack has exactly one row, it binds, and no row is left over.
fn assert_rows_match_packs(v: &Volume, percent: u8) {
    let (packs, rows) = (pack_rows(v), recovery_rows(v));
    let (pack_ids, row_ids): (Vec<_>, Vec<_>) = (
        packs.iter().map(|(id, _)| *id).collect(),
        rows.iter().map(|(id, _)| *id).collect(),
    );
    assert_eq!(pack_ids, row_ids);
    for ((id, pack), (_, row)) in packs.iter().zip(&rows) {
        assert!(row.binds(&pack.extent), "pack {id}: {row:?}");
        assert_eq!(row.data, data_shards(pack.extent.len), "pack {id}");
        assert_eq!(
            row.parity_shards,
            parity_shards(row.data, percent),
            "pack {id}"
        );
        assert_eq!(row.parity.len, u32::from(row.parity_shards) * 4096);
        assert_eq!(
            row.hashes.len(),
            usize::from(row.data) + usize::from(row.parity_shards)
        );
    }
}

fn parity_total(v: &Volume) -> u64 {
    recovery_rows(v)
        .iter()
        .map(|(_, r)| u64::from(r.parity.len))
        .sum()
}

/// Runs a squeeze on another thread and, every time it reaches `point`
/// (holding no lock there), runs `at(volume, n)` on this thread before it
/// goes on.
fn squeeze_pausing(
    v: &Volume,
    o: &SqueezeOptions,
    point: &'static str,
    mut at: impl FnMut(&Volume, usize),
) -> SqueezeReport {
    enum Msg {
        Paused,
        Done(Result<SqueezeReport, CoreError>),
    }
    let (tx, rx) = mpsc::channel::<Msg>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let hook_tx = tx.clone();
    set_race_hook(v, move |p| {
        if p == point && hook_tx.send(Msg::Paused).is_ok() {
            let _ = go_rx.lock().unwrap().recv();
        }
    });
    let report = std::thread::scope(|s| {
        s.spawn(|| tx.send(Msg::Done(v.squeeze(o))).unwrap());
        let mut n = 0;
        loop {
            match rx.recv().unwrap() {
                Msg::Paused => {
                    at(v, n);
                    n += 1;
                    go_tx.send(()).unwrap();
                }
                Msg::Done(r) => break r.unwrap(),
            }
        }
    });
    set_race_hook(v, |_| {});
    report
}

// ---- squeeze ----

#[test]
fn a_squeeze_gives_every_pack_one_row_of_the_right_shape() {
    for percent in [5, 50] {
        let f = protected(percent);
        let v = &f.vol;
        // One solid pack of small files, one tiny file's worth of parity at
        // least, and a pack near the size limit that doesn't compress.
        for i in 0..6 {
            file(v, ROOT, &format!("small-{i}"), &text(i, 40_000));
        }
        file(v, ROOT, "noise", &noise(9, MIB));
        v.commit_now().unwrap();
        let r = v.squeeze(&opts(Level::Balanced)).unwrap();
        assert!(r.packs >= 2, "{r:?}");
        assert_eq!(r.packs as usize, pack_rows(v).len());
        assert_rows_match_packs(v, percent);
        assert_eq!(r.parity_bytes, parity_total(v), "{r:?}");
        let ks: Vec<u16> = recovery_rows(v).iter().map(|(_, r)| r.data).collect();
        assert!(ks.iter().any(|&k| k < 40), "a small pack: {ks:?}");
        assert!(
            ks.iter().any(|&k| (256..=257).contains(&k)),
            "a noise pack: {ks:?}"
        );
        assert_consistent(&f, "after the squeeze");
    }
}

#[test]
fn the_parity_of_a_squeezed_pack_is_what_the_encoder_gives() {
    let f = protected(10);
    let v = &f.vol;
    file(v, ROOT, "f", &text(1, 300_000));
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::Balanced)).unwrap();
    let store = v_store(&f);
    let (_, pack) = pack_rows(v)[0];
    let (_, row) = recovery_rows(v).remove(0);
    let stored = store.read_extent(&pack.extent).unwrap();
    let p = chonkfs_codec::recovery::encode(&stored, row.parity_shards).unwrap();
    assert_eq!(store.read_extent(&row.parity).unwrap(), p.parity);
    assert_eq!(row.hashes, p.hashes);
}

/// The image's store, reopened from the committed bytes (the volume's own is
/// private).
fn v_store(f: &Fixture) -> chonkfs_store::Store {
    f.vol.commit_now().unwrap();
    let (store, _) = chonkfs_store::Store::open(
        chonkfs_store::testing::SimDisk::from_image(f.disk.image()),
        chonkfs_store::OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    store
}

// ---- release ----

#[test]
fn the_last_unlink_frees_the_pack_and_its_parity() {
    let f = protected(5);
    let v = &f.vol;
    file(v, ROOT, "a", &noise(1, 100_000));
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(recovery_rows(v).len(), 1);
    v.unlink(&CTX, ROOT, b"a").unwrap();
    v.commit_now().unwrap();
    assert!(pack_rows(v).is_empty());
    assert!(recovery_rows(v).is_empty());
    assert_consistent(&f, "after the unlink");
}

#[test]
fn a_truncate_that_releases_a_pack_frees_its_parity() {
    let f = protected(5);
    let v = &f.vol;
    let ino = file(v, ROOT, "a", &noise(1, 100_000));
    let keep = file(v, ROOT, "b", &noise(2, 2 * MIB));
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::None)).unwrap();
    let before = recovery_rows(v).len();
    assert!(before >= 2, "{before}");
    truncate(v, ino, 0).unwrap();
    assert_eq!(recovery_rows(v).len(), before - 1);
    assert_rows_match_packs(v, 5);
    assert_consistent(&f, "after the truncate");
    assert_eq!(read_all(v, keep, 2 * MIB as u64), noise(2, 2 * MIB));
}

#[test]
fn a_pack_with_live_chunks_keeps_its_row() {
    let f = protected(5);
    let v = &f.vol;
    for i in 0..4 {
        file(v, ROOT, &format!("f{i}"), &text(i, 40_000));
    }
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::None)).unwrap();
    let rows = recovery_rows(v);
    assert_eq!(rows.len(), 1);
    v.unlink(&CTX, ROOT, b"f0").unwrap();
    v.commit_now().unwrap();
    assert_eq!(recovery_rows(v), rows);
    assert_consistent(&f, "one file of four gone");
}

/// A squeezed `a` of one pack, with its recovery row overwritten by bytes
/// that don't decode, and the image as committed then.
fn undecodable_row() -> (Fixture, Ino, Vec<u8>) {
    let f = protected(5);
    let v = &f.vol;
    let ino = file(v, ROOT, "a", &noise(1, 100_000));
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::None)).unwrap();
    let id = pack_rows(v)[0].0;
    put_recovery_bytes(v, pack_key(id).as_slice(), b"not a row");
    force_commit(v);
    let image = f.disk.image();
    (f, ino, image)
}

/// The rows of pack and chunk tables still name what they named.
fn assert_undisturbed(image: Vec<u8>) {
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (_, v) = reopen(image, &clock);
    assert_eq!(pack_rows(&v).len(), 1);
    assert_eq!(chunk_rows(&v).len(), 1);
    assert_eq!(read_all(&v, find_a(&v), 100_000), noise(1, 100_000));
}

fn find_a(v: &Volume) -> Ino {
    find(v, ROOT, "a").unwrap().ino
}

#[test]
fn a_row_that_does_not_decode_fails_the_purge_of_an_unlink_and_changes_nothing() {
    let (f, _, image) = undecodable_row();
    let v = &f.vol;
    // An unlink keeps the inode until the next commit purges it; that is the
    // transaction that reaches the pack. It aborts, and fails the commit.
    v.unlink(&CTX, ROOT, b"a").unwrap();
    assert!(matches!(v.commit_now(), Err(CoreError::Corrupt(_))));
    assert!(f.disk.image() == image, "the image changed");
    assert_undisturbed(f.disk.image());
}

#[test]
fn a_row_that_does_not_decode_fails_a_truncate_and_changes_nothing() {
    let (f, ino, image) = undecodable_row();
    let v = &f.vol;
    assert!(matches!(err(truncate(v, ino, 0)), VfsError::Io(_)));
    assert_eq!(attr(v, ino).size, 100_000);
    assert!(matches!(mappings(v, ino.0)[0].1, Mapping::Chunk(_)));
    assert!(f.disk.image() == image, "the image changed");
    assert_undisturbed(image);
}

// ---- repack ----

#[test]
fn repack_frees_old_rows_writes_new_ones_and_counts_each_pack_once() {
    let f = protected(5);
    let v = &f.vol;
    // Two sparse packs, one squeeze each.
    for (round, seed) in [(0, 0), (1, 100)] {
        for i in 0..6 {
            file(
                v,
                ROOT,
                &format!("r{round}-{i}"),
                &text(seed + i as u64, 40_000),
            );
        }
        v.commit_now().unwrap();
        assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    }
    let old: Vec<u64> = pack_rows(v).iter().map(|(id, _)| *id).collect();
    assert_eq!(old.len(), 2);
    for round in 0..2 {
        for i in 0..4 {
            v.unlink(&CTX, ROOT, format!("r{round}-{i}").as_bytes())
                .unwrap();
        }
    }
    v.commit_now().unwrap();

    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(r.repack_packs_freed, 2, "one per pack, not per extent");
    assert_eq!(r.repack_packs, 1, "{r:?}");
    assert_eq!(r.repacked_chunks, 4, "{r:?}");
    let ids: Vec<u64> = recovery_rows(v).iter().map(|(id, _)| *id).collect();
    assert_eq!(ids.len(), 1);
    assert!(!old.contains(&ids[0]), "{ids:?}");
    assert_rows_match_packs(v, 5);
    assert_eq!(r.parity_bytes, parity_total(v), "{r:?}");
    assert_consistent(&f, "after the repack");
}

// ---- nothing left behind ----

#[test]
fn a_swap_dropped_by_a_race_returns_pack_and_parity() {
    let f = protected(5);
    let v = &f.vol;
    file(v, ROOT, "a", &noise(1, 100_000));
    v.commit_now().unwrap();
    let r = squeeze_pausing(v, &opts(Level::None), "squeeze:before-apply", |v, n| {
        if n == 0 {
            v.unlink(&CTX, ROOT, b"a").unwrap();
            v.commit_now().unwrap();
        }
    });
    assert_eq!((r.packs, r.parity_bytes, r.skipped_changed), (0, 0, 1));
    assert!(pack_rows(v).is_empty());
    assert!(recovery_rows(v).is_empty());
    // A leaked extent is a `check` problem: the space rule sees it.
    assert_consistent(&f, "after the dropped swap");
}

#[test]
fn a_failed_write_of_pack_or_parity_leaks_neither() {
    // 0: the pack write fails; 1: it succeeds and the parity write fails.
    for skip in 0..2 {
        let f = protected(5);
        let v = &f.vol;
        let ino = file(v, ROOT, "a", &noise(1, 100_000));
        v.commit_now().unwrap();
        f.disk.fail_write(skip, ErrorKind::Other);
        let r = v.squeeze(&opts(Level::None));
        assert!(r.is_err(), "skip {skip}: {r:?}");
        assert!(pack_rows(v).is_empty(), "skip {skip}");
        assert!(recovery_rows(v).is_empty(), "skip {skip}");
        assert!(matches!(mappings(v, ino.0)[0].1, Mapping::Direct(_)));
        assert_consistent(&f, &format!("failed write, skip {skip}"));

        // The next pass does the unit.
        let r = v.squeeze(&opts(Level::None)).unwrap();
        assert_eq!(r.packs, 1, "skip {skip}: {r:?}");
        assert_rows_match_packs(v, 5);
        assert_consistent(&f, &format!("retry, skip {skip}"));
    }
}

// ---- no parity where none is wanted ----

#[test]
fn an_image_without_the_bit_has_no_table_and_no_parity() {
    // At 5 % and at 0 %: the percentage means nothing without the bit.
    for percent in [5, 0] {
        let f = fixture_configured(
            Settings {
                recovery_percent: percent,
                ..Settings::default()
            },
            without_bit(),
        );
        let v = &f.vol;
        file(v, ROOT, "a", &noise(1, 100_000));
        v.commit_now().unwrap();
        let r = v.squeeze(&opts(Level::None)).unwrap();
        assert_eq!((r.packs, r.parity_bytes), (1, 0), "{r:?}");
        assert!(!has_recovery_table(v));
        v.unlink(&CTX, ROOT, b"a").unwrap();
        v.commit_now().unwrap();
        assert!(!has_recovery_table(v));
        assert_consistent(&f, "no bit");
    }
}

#[test]
fn zero_percent_with_the_bit_writes_no_parity() {
    let f = protected(0);
    let v = &f.vol;
    file(v, ROOT, "a", &noise(1, 100_000));
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.packs, r.parity_bytes), (1, 0), "{r:?}");
    assert!(recovery_rows(v).is_empty());
    assert_consistent(&f, "0 %");
}

#[test]
fn the_image_with_parity_passes_a_full_check_after_a_reopen() {
    let f = protected(5);
    let v = &f.vol;
    file(v, ROOT, "a", &text(1, 200_000));
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::Balanced)).unwrap();
    force_commit(v);
    let report = verify_image(f.disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
    assert_eq!(report.stats.recovery_rows, 1);
    assert_eq!(report.stats.packs_unprotected, 0);
}
