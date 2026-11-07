//! Parity on the write side: every pack squeeze or repack stores gets one
//! `fs.recovery` row and one parity extent, written and dropped with the pack
//! (C3), never leaked or left behind (C-LEAK, I-DEFER), and an image without
//! the bit or at 0 % gets none of it. Backfill brings the packs of an upgraded
//! image up to that, and a pass with nothing to do changes nothing (I-IDLE).

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::ops::Range;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chonkfs_codec::{CodecError, recovery};
use chonkfs_core::testing::{
    ChainLink, Fixture, chunk_rows, committed_sequence, credit_chain, decode_pack_stored,
    edit_inode, fixture_configured, force_commit, free_unchecked, has_failed, has_recovery_table,
    image_space, is_bg_dirty, left_alone_memos, mappings, next_pack, orphans, pack_cache_stats,
    pack_rows, put_chunk_row, put_mapping_row, put_pack_row, put_recovery_bytes, put_recovery_row,
    recovery_row_for, recovery_rows, ref_problems, remove_chunk_row, reopen, reversed_chains,
    set_next_pack, set_race_hook, try_force_commit, verify_image, write_extent,
};
use chonkfs_core::{
    CoreError, ManualClock, Progress, SqueezeOptions, SqueezeReport, Volume, VolumeOptions,
};
use chonkfs_format::{
    CREATE_FEATURES, Checksum, ChunkId, ChunkMapping, ChunkRecord, CodecId, DATA_START,
    ExtentMapping, ExtentRef, FeatureSet, FileKind, HEADER_SIZE, Header, Level, Mapping,
    PackRecord, RECOVERY_SHARD_LEN, RO_COMPAT_RECOVERY, ROOT_RING_LEN, RecoveryRecord, Settings,
    TransformId, data_shards, pack_key, parity_shards,
};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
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
    at: impl FnMut(&Volume, usize),
) -> SqueezeReport {
    try_squeeze_pausing(v, o, point, at).unwrap()
}

/// [`squeeze_pausing`] for a pass that may fail.
fn try_squeeze_pausing(
    v: &Volume,
    o: &SqueezeOptions,
    point: &'static str,
    mut at: impl FnMut(&Volume, usize),
) -> Result<SqueezeReport, CoreError> {
    enum Msg {
        Paused,
        Done(Box<Result<SqueezeReport, CoreError>>),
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
        s.spawn(|| tx.send(Msg::Done(Box::new(v.squeeze(o)))).unwrap());
        let mut n = 0;
        loop {
            match rx.recv().unwrap() {
                Msg::Paused => {
                    at(v, n);
                    n += 1;
                    go_tx.send(()).unwrap();
                }
                Msg::Done(r) => break *r,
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
fn v_store(f: &Fixture) -> Store {
    f.vol.commit_now().unwrap();
    let (store, _) = Store::open(
        SimDisk::from_image(f.disk.image()),
        OpenOptions {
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

/// F12 (M2 review): an image without the bit never opens `fs.recovery`, in
/// repack either. A planted row that doesn't decode would end the pass with
/// `Corrupt` if repack read it; here the pack moves.
#[test]
fn repack_on_an_image_without_the_bit_never_opens_fs_recovery() {
    let f = fixture_configured(Settings::default(), without_bit());
    let v = &f.vol;
    for i in 0..6 {
        file(v, ROOT, &format!("r-{i}"), &text(i as u64, 40_000));
    }
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let old = pack_rows(v)[0].0;
    for i in 0..4 {
        v.unlink(&CTX, ROOT, format!("r-{i}").as_bytes()).unwrap();
    }
    v.commit_now().unwrap();
    put_recovery_bytes(v, pack_key(old).as_slice(), b"not a row");
    force_commit(v);

    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.repack_packs, r.repack_packs_freed), (1, 1), "{r:?}");
    assert_eq!(r.repacked_chunks, 2, "{r:?}");
    assert_ne!(pack_rows(v)[0].0, old);
}

// ---- nothing left behind ----

/// The swap is checked inside the transaction, before the pack is written, so
/// a dropped one costs neither extent.
#[test]
fn a_swap_dropped_by_a_race_writes_neither_pack_nor_parity() {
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

// ---- backfill ----

// ---- I-NOUPGRADE ----

/// A tree, a squeeze, edits, a repack and a compact, on an image without the
/// bit at `percent`.
fn image_without_the_bit(percent: u8) -> Vec<u8> {
    let f = fixture_configured(
        Settings {
            recovery_percent: percent,
            ..Settings::default()
        },
        without_bit(),
    );
    let v = &f.vol;
    golden_tree(v);
    let mut parity = 0;
    for (round, seed) in [(0, 0), (1, 100)] {
        for i in 0..6 {
            let name = format!("r{round}-{i}");
            file(v, ROOT, &name, &text(seed + i as u64, 40_000));
        }
        v.commit_now().unwrap();
        parity += v.squeeze(&opts(Level::None)).unwrap().parity_bytes;
    }
    let edited = find(v, ROOT, "r0-5").unwrap().ino;
    put(v, edited, 1000, b"an edit of squeezed data");
    for round in 0..2 {
        for i in 0..4 {
            v.unlink(&CTX, ROOT, format!("r{round}-{i}").as_bytes())
                .unwrap();
        }
    }
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert!(r.repack_packs > 0, "{r:?}");
    assert_eq!(parity + r.parity_bytes, 0, "{r:?}");
    assert!(!has_recovery_table(v));
    let Fixture { disk, vol, .. } = f;
    vol.compact().unwrap();
    disk.image()
}

fn header_of(image: Vec<u8>) -> Header {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    store.header().unwrap()
}

/// A writer that ignores the bit (or follows the percentage alone) leaves
/// parity, a row or a table in one of the images, and they differ.
#[test]
fn without_the_bit_the_percentage_changes_nothing_but_its_own_byte() {
    let (five, zero) = (image_without_the_bit(5), image_without_the_bit(0));
    assert_eq!(five.len(), zero.len());
    let end = image_space(five.clone()).data_end as usize;
    assert_eq!(end, image_space(zero.clone()).data_end as usize);
    assert!(five[DATA_START as usize..end] == zero[DATA_START as usize..end]);

    for image in [&five, &zero] {
        let v = open_read_only(image.clone());
        assert!(!has_recovery_table(&v));
        assert!(!pack_rows(&v).is_empty());
        assert_eq!(header_of(image.clone()).features.ro_compat, 0);
        assert!(verify_image(image.clone()).is_ok());
    }

    // Every header copy (A, B and the tail) decodes to the same fields but the
    // percentage; the checksum, which covers it, is all else that differs.
    let (h5, h0) = (header_of(five.clone()), header_of(zero.clone()));
    assert_eq!(
        (h5.settings.recovery_percent, h0.settings.recovery_percent),
        (5, 0)
    );
    assert_eq!(
        Header {
            settings: h5.settings,
            ..h0
        },
        h5
    );
    for at in [0, HEADER_SIZE, end] {
        let copy = |image: &[u8]| Header::decode(&image[at..at + HEADER_SIZE]);
        match (copy(&five), copy(&zero)) {
            (Ok(a), Ok(b)) => {
                assert_eq!(
                    Header {
                        settings: a.settings,
                        ..b
                    },
                    a,
                    "header at {at}"
                );
            }
            (a, b) => assert!(a.is_err() && b.is_err(), "header at {at}"),
        }
    }
}

/// A committed image of `build`'s packs without the bit, then upgraded the
/// real way (`enable_features`), at the default percentage: packs and no rows.
fn upgraded(build: impl FnOnce(&Volume)) -> Fixture {
    upgraded_at(Settings::default(), build)
}

/// [`upgraded`] with other settings.
fn upgraded_at(settings: Settings, build: impl FnOnce(&Volume)) -> Fixture {
    let f = fixture_configured(settings, without_bit());
    build(&f.vol);
    f.vol.commit_now().unwrap();
    let image = f.disk.image();
    drop(f);
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    store
        .enable_features(FeatureSet {
            ro_compat: RO_COMPAT_RECOVERY,
            ..FeatureSet::default()
        })
        .unwrap();
    store.close().unwrap();
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, vol) = reopen(disk.image(), &clock);
    Fixture { disk, clock, vol }
}

/// `n` files of noise, one pack each, squeezed.
fn noise_packs(v: &Volume, n: u64) {
    for i in 0..n {
        file(v, ROOT, &format!("n{i}"), &noise(i, 100_000));
    }
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(r.packs, n, "{r:?}");
}

/// A pass that must change nothing: no commit, the sequence stays.
fn assert_idle_pass(f: &Fixture, o: &SqueezeOptions) -> SqueezeReport {
    let seq = committed_sequence(&f.vol);
    let r = f.vol.squeeze(o).unwrap();
    assert_eq!((r.commits, r.backfilled_packs), (0, 0), "{r:?}");
    assert_eq!(r.parity_bytes, 0, "{r:?}");
    assert_eq!(committed_sequence(&f.vol), seq);
    assert!(!is_bg_dirty(&f.vol));
    r
}

#[test]
fn a_pack_without_a_row_gets_one_on_the_next_pass_and_a_second_pass_does_nothing() {
    let f = upgraded(|v| noise_packs(v, 3));
    let v = &f.vol;
    assert!(recovery_rows(v).is_empty());
    let tree = snapshot(v);
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.backfilled_packs, r.commits), (3, 1), "{r:?}");
    assert_rows_match_packs(v, 5);
    assert_eq!(r.parity_bytes, parity_total(v), "{r:?}");
    assert_eq!(snapshot(v), tree);
    assert_consistent(&f, "after the backfill");
    assert_idle_pass(&f, &opts(Level::None));
}

#[test]
fn a_stale_row_is_replaced_and_its_old_parity_freed() {
    let f = protected(5);
    let v = &f.vol;
    noise_packs(v, 2);
    let (id, mut row) = recovery_rows(v).remove(1);
    let old = row.parity;
    row.pack_checksum = Checksum::of(b"another pack");
    put_recovery_row(v, id, &row);
    force_commit(v);
    let report = verify_image(f.disk.image());
    assert!(!report.is_ok(), "the planted row must be a problem");

    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.backfilled_packs, r.commits), (1, 1), "{r:?}");
    assert_rows_match_packs(v, 5);
    assert_ne!(recovery_rows(v)[1].1.parity, old);
    // A parity extent left unfreed, or freed twice, is a `check` problem.
    assert_consistent(&f, "after the replacement");
    assert_idle_pass(&f, &opts(Level::None));
}

#[test]
fn a_damaged_pack_is_skipped_every_pass_without_a_commit() {
    // Bytes the disk won't return, and bytes that fail their checksum.
    let sector = upgraded(|v| noise_packs(v, 1));
    let extent = pack_rows(&sector.vol)[0].1.extent;
    let mut flipped = sector.disk.image();
    flipped[extent.offset as usize + 100] ^= 1;
    sector.disk.fail_reads(
        extent.offset..extent.offset + u64::from(extent.len),
        ErrorKind::Other,
    );
    let clock = Arc::new(ManualClock::new(chonkfs_core::testing::START));
    let (disk, vol) = reopen(flipped, &clock);
    for f in [sector, Fixture { disk, clock, vol }] {
        for pass in 0..3 {
            let r = assert_idle_pass(&f, &opts(Level::None));
            assert_eq!(r.backfill_skipped, 1, "pass {pass}: {r:?}");
        }
        assert!(recovery_rows(&f.vol).is_empty());
    }
}

#[test]
fn a_damaged_pack_does_not_stop_the_ones_after_it() {
    let f = upgraded(|v| noise_packs(v, 3));
    let extent = pack_rows(&f.vol)[0].1.extent;
    let at = extent.offset;
    f.disk
        .fail_reads(at..at + u64::from(extent.len), ErrorKind::Other);
    let r = f.vol.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.backfilled_packs, r.backfill_skipped), (2, 1), "{r:?}");
    assert_eq!(recovery_rows(&f.vol).len(), 2);
    let r = assert_idle_pass(&f, &opts(Level::None));
    assert_eq!(r.backfill_skipped, 1, "{r:?}");
    f.disk.clear_read_faults();
    let r = f.vol.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.backfilled_packs, r.backfill_skipped), (1, 0), "{r:?}");
    assert_rows_match_packs(&f.vol, 5);
    assert_consistent(&f, "after the disk healed");
}

#[test]
fn a_pack_released_between_scan_and_apply_leaves_no_row_and_no_leak() {
    let f = upgraded(|v| noise_packs(v, 1));
    let v = &f.vol;
    let r = squeeze_pausing(v, &opts(Level::None), "backfill:before-apply", |v, n| {
        if n == 0 {
            v.unlink(&CTX, ROOT, b"n0").unwrap();
            v.commit_now().unwrap();
        }
    });
    assert_eq!((r.backfilled_packs, r.parity_bytes), (0, 0), "{r:?}");
    assert!(pack_rows(v).is_empty());
    assert!(recovery_rows(v).is_empty());
    assert_consistent(&f, "after the race");
}

#[test]
fn a_row_that_appears_between_scan_and_apply_wins_and_the_parity_goes_back() {
    let f = upgraded(|v| noise_packs(v, 1));
    let v = &f.vol;
    let id = pack_rows(v)[0].0;
    let mut planted = None;
    let r = squeeze_pausing(v, &opts(Level::None), "backfill:before-apply", |v, n| {
        if n == 0 {
            let row = recovery_row_for(v, id, 1);
            put_recovery_row(v, id, &row);
            planted = Some(row);
        }
    });
    assert_eq!((r.backfilled_packs, r.parity_bytes), (0, 0), "{r:?}");
    assert_eq!(recovery_rows(v), vec![(id, planted.unwrap())]);
    assert_consistent(&f, "after the race");
}

#[test]
fn a_pack_with_other_bytes_at_apply_gets_no_row_and_the_parity_goes_back() {
    let f = upgraded(|v| noise_packs(v, 1));
    let v = &f.vol;
    let (id, pack) = pack_rows(v)[0];
    let r = squeeze_pausing(v, &opts(Level::None), "backfill:before-apply", |v, n| {
        if n == 0 {
            let mut other = pack;
            other.extent.checksum = Checksum::of(b"other bytes");
            put_pack_row(v, id, &other);
        }
    });
    assert_eq!((r.backfilled_packs, r.parity_bytes), (0, 0), "{r:?}");
    assert!(recovery_rows(v).is_empty());
    put_pack_row(v, id, &pack);
    assert_consistent(&f, "with the pack row back");
}

#[test]
fn zero_percent_leaves_a_pack_without_a_row_alone() {
    let f = protected(0);
    noise_packs(&f.vol, 1);
    assert_idle_pass(&f, &opts(Level::None));
    assert!(recovery_rows(&f.vol).is_empty());
}

#[test]
fn backfill_off_leaves_a_pack_without_a_row_alone() {
    let f = upgraded(|v| noise_packs(v, 2));
    let o = SqueezeOptions {
        backfill: false,
        ..opts(Level::None)
    };
    assert_idle_pass(&f, &o);
    assert!(recovery_rows(&f.vol).is_empty());
}

#[test]
fn a_budget_stops_backfill_and_the_next_pass_finishes_it() {
    let f = upgraded(|v| noise_packs(v, 3));
    let v = &f.vol;
    let budget = SqueezeOptions {
        input_budget: Some(1),
        ..opts(Level::None)
    };
    let r = v.squeeze(&budget).unwrap();
    assert_eq!(r.backfilled_packs, 1, "{r:?}");
    assert_eq!(recovery_rows(v).len(), 1);
    assert_consistent(&f, "after the budgeted pass");
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(r.backfilled_packs, 2, "{r:?}");
    assert_rows_match_packs(v, 5);
    assert_consistent(&f, "after the next pass");
}

#[test]
fn a_row_that_does_not_decode_ends_the_pass() {
    // On a pack's own id, and on an id past every pack.
    for at in [0, 100] {
        let f = upgraded(|v| noise_packs(v, 2));
        let v = &f.vol;
        let id = pack_rows(v)[0].0 + at;
        put_recovery_bytes(v, pack_key(id).as_slice(), b"not a row");
        force_commit(v);
        let seq = committed_sequence(v);
        let r = v.squeeze(&opts(Level::None));
        assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
        assert_eq!(committed_sequence(v), seq);
        assert!(!is_bg_dirty(v));
    }
}

/// A crafted image: many pack rows naming the one extent a real pack has, at
/// 100 %, so that each row would be read and given as much parity as the pack.
/// Honest packs never overlap, so the pass ends with `Corrupt` before it
/// writes anything.
#[test]
fn pack_rows_sharing_an_extent_end_the_pass_before_any_parity_is_written() {
    let f = upgraded_at(
        Settings {
            recovery_percent: 100,
            ..Settings::default()
        },
        |v| noise_packs(v, 1),
    );
    let v = &f.vol;
    let (id, pack) = pack_rows(v)[0];
    // Together the aliases hold far more stored bytes than the image does.
    for alias in 1..=400 {
        put_pack_row(v, id + alias, &pack);
    }
    force_commit(v);
    let (seq, size) = (committed_sequence(v), f.disk.image().len());
    for _ in 0..2 {
        let r = v.squeeze(&opts(Level::None));
        assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
        assert_eq!(committed_sequence(v), seq);
        assert_eq!(f.disk.image().len(), size, "the image grew");
        assert!(recovery_rows(v).is_empty());
        assert!(!is_bg_dirty(v));
    }
    // `chonkfs squeeze` takes the same path and reaches the same refusal.
    let r = v.squeeze(&SqueezeOptions {
        input_budget: Some(1),
        ..opts(Level::None)
    });
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
}

/// The same crafted image through repack: sparse pack rows sharing one extent,
/// each with a chunk row whose id matches the bytes it names, so each would
/// be read, moved and given parity.
#[test]
fn sparse_pack_rows_sharing_an_extent_end_the_pass_before_repack_writes_anything() {
    let f = protected(100);
    let v = &f.vol;
    let raw = noise(0, 100_000);
    file(v, ROOT, "n0", &raw);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let (id, pack) = pack_rows(v)[0];
    assert_eq!(pack.raw_len as usize, raw.len());
    let len = 40_000usize;
    for alias in 1..=100u64 {
        let skip = alias as usize;
        put_pack_row(
            v,
            id + alias,
            &PackRecord {
                live_bytes: len as u32,
                ..pack
            },
        );
        put_chunk_row(
            v,
            &ChunkId::of(&raw[skip..skip + len]),
            &ChunkRecord {
                pack: id + alias,
                skip: skip as u32,
                len: len as u32,
                refcount: 1,
            },
        );
    }
    set_next_pack(v, Some(id + 101));
    force_commit(v);
    let (seq, size) = (committed_sequence(v), f.disk.image().len());
    let (chunks, packs) = (chunk_rows(v), pack_rows(v));
    let r = v.squeeze(&opts(Level::None));
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    assert_eq!(committed_sequence(v), seq);
    assert_eq!(f.disk.image().len(), size, "the image grew");
    assert_eq!((chunk_rows(v), pack_rows(v)), (chunks, packs));
    assert!(!is_bg_dirty(v));
}

/// A pass over a crafted image must end with `Corrupt` and leave it as it was.
fn assert_refused(f: &Fixture, o: &SqueezeOptions) {
    let v = &f.vol;
    force_commit(v);
    let (seq, size) = (committed_sequence(v), f.disk.image().len());
    let (chunks, packs, rows) = (chunk_rows(v), pack_rows(v), recovery_rows(v));
    let r = v.squeeze(o);
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    assert_eq!(committed_sequence(v), seq);
    assert_eq!(f.disk.image().len(), size, "the image grew");
    assert_eq!(
        (chunk_rows(v), pack_rows(v), recovery_rows(v)),
        (chunks, packs, rows)
    );
    assert!(!is_bg_dirty(v));
}

/// As the background service runs a pass: the image's own level, the budget.
fn service_like() -> SqueezeOptions {
    SqueezeOptions {
        threads: 2,
        level: None,
        input_budget: Some(64 << 20),
        ..SqueezeOptions::default()
    }
}

/// F7/S2: rows of one byte cost one byte of any sum of stored lengths, and
/// each would still get a whole block of parity, at any percentage.
#[test]
fn one_byte_pack_rows_sharing_a_block_are_refused_at_any_percentage() {
    for percent in [5, 255] {
        let f = upgraded_at(
            Settings {
                recovery_percent: percent,
                ..Settings::default()
            },
            |v| noise_packs(v, 1),
        );
        let v = &f.vol;
        let (id, pack) = pack_rows(v)[0];
        let first = f.disk.image()[pack.extent.offset as usize];
        let tiny = PackRecord {
            extent: ExtentRef {
                len: 1,
                checksum: Checksum::of(&[first]),
                ..pack.extent
            },
            ..pack
        };
        for alias in 1..=4000 {
            put_pack_row(v, id + alias, &tiny);
        }
        assert_refused(&f, &service_like());
    }
}

/// Granularity: rows disjoint in bytes that share a block. Nothing in the
/// decoder keeps offsets on the block grid.
#[test]
fn rows_disjoint_in_bytes_inside_one_block_are_refused() {
    let f = upgraded(|v| noise_packs(v, 1));
    let v = &f.vol;
    let (id, pack) = pack_rows(v)[0];
    let end = pack.extent.offset + u64::from(pack.extent.len).next_multiple_of(4096);
    for at in 1..=2 {
        let extent = ExtentRef {
            len: 1,
            offset: end + at,
            ..pack.extent
        };
        put_pack_row(v, id + at, &PackRecord { extent, ..pack });
    }
    assert_refused(&f, &service_like());
}

/// Coverage: a pack that is no candidate counts. The protected pack isn't a
/// candidate for backfill, the alias is.
#[test]
fn a_candidate_for_backfill_sharing_a_block_with_a_protected_pack_is_refused() {
    let f = protected(5);
    let v = &f.vol;
    noise_packs(v, 1);
    let (id, pack) = pack_rows(v)[0];
    assert_eq!(recovery_rows(v).len(), 1);
    put_pack_row(v, id + 1, &pack);
    set_next_pack(v, Some(id + 2));
    assert_refused(&f, &service_like());
}

/// Coverage: a pack row over a parity extent, and rows sharing a parity
/// extent, which backfill would free once each.
#[test]
fn rows_sharing_a_parity_extent_are_refused() {
    let f = protected(5);
    let v = &f.vol;
    noise_packs(v, 2);
    let (rows, packs) = (recovery_rows(v), pack_rows(v));
    let (id, pack) = packs[1];
    let stale = PackRecord {
        extent: rows[0].1.parity,
        ..pack
    };
    put_pack_row(v, id + 1, &stale);
    set_next_pack(v, Some(id + 2));
    assert_refused(&f, &service_like());

    let f = protected(5);
    let v = &f.vol;
    noise_packs(v, 2);
    let rows = recovery_rows(v);
    let (other, row) = rows[1].clone();
    let shared = RecoveryRecord {
        parity: rows[0].1.parity,
        ..row
    };
    put_recovery_row(v, other, &shared);
    assert_refused(&f, &service_like());
}

/// Coverage for repack: the sparse alias of a full pack, the only candidate.
#[test]
fn a_sparse_pack_sharing_a_block_with_a_full_pack_is_refused() {
    let f = protected(5);
    let v = &f.vol;
    let raw = noise(0, 100_000);
    file(v, ROOT, "n0", &raw);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let (id, pack) = pack_rows(v)[0];
    let len = 40_000usize;
    let alias = PackRecord {
        live_bytes: len as u32,
        ..pack
    };
    put_pack_row(v, id + 1, &alias);
    put_chunk_row(
        v,
        &ChunkId::of(&raw[..len]),
        &ChunkRecord {
            pack: id + 1,
            skip: 0,
            len: len as u32,
            refcount: 1,
        },
    );
    set_next_pack(v, Some(id + 2));
    assert_refused(
        &f,
        &SqueezeOptions {
            backfill: false,
            ..service_like()
        },
    );
}

/// S3: what repack writes follows raw bytes. Aliases of a pack stored in a few
/// bytes, each kept from emptying by one live byte too many, at level None.
#[test]
fn aliases_of_a_small_compressed_pack_are_refused_by_repack() {
    let f = fixture_configured(
        Settings {
            level: Level::None,
            ..Settings::default()
        },
        with_bit(),
    );
    let v = &f.vol;
    let raw = vec![0x41u8; MIB];
    file(v, ROOT, "a", &raw);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::Balanced)).unwrap().packs, 1);
    let (id, pack) = pack_rows(v)[0];
    assert!(pack.extent.len < 4096, "{pack:?}");
    for i in 1..=50u32 {
        let len = 300_000 + i;
        put_pack_row(
            v,
            id + u64::from(i),
            &PackRecord {
                live_bytes: len + 1,
                ..pack
            },
        );
        put_chunk_row(
            v,
            &ChunkId::of(&raw[..len as usize]),
            &ChunkRecord {
                pack: id + u64::from(i),
                skip: 0,
                len,
                refcount: 1,
            },
        );
    }
    set_next_pack(v, Some(id + 51));
    assert_refused(&f, &service_like());
}

/// Packs that are all but dead, one per squeeze, each with its parity: the
/// first chunk of `n` packs stays live.
fn sparse_packs(v: &Volume, n: u64) {
    for p in 0..n {
        for i in 0..4 {
            file(v, ROOT, &format!("p{p}-{i}"), &noise(p * 10 + i, 40_000));
        }
        v.commit_now().unwrap();
        assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    }
    for p in 0..n {
        for i in 0..3 {
            let name = format!("p{p}-{i}");
            v.unlink(&CTX, ROOT, name.as_bytes()).unwrap();
        }
    }
    v.commit_now().unwrap();
}

/// A refused pass frees nothing, so the ring can turn and the image opens
/// writable (the lockout F8 describes needs a double free in the pending list).
fn assert_still_writable(f: &Fixture) {
    for _ in 0..=ROOT_RING_LEN {
        try_force_commit(&f.vol).unwrap();
    }
    let opened = Store::open(
        SimDisk::from_image(f.disk.image()),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    );
    assert!(opened.is_ok(), "{:?}", opened.err());
}

/// F9: repack runs first and removes the rows, so backfill's scan can't be what
/// catches sparse packs sharing a parity extent.
#[test]
fn sparse_packs_sharing_parity_are_refused_before_repack_frees_it() {
    let f = protected(5);
    let v = &f.vol;
    sparse_packs(v, 2);
    let rows = recovery_rows(v);
    let (other, row) = rows[1].clone();
    put_recovery_row(
        v,
        other,
        &RecoveryRecord {
            parity: rows[0].1.parity,
            ..row
        },
    );
    assert_refused(&f, &service_like());
    assert_still_writable(&f);
}

/// The same when only one pack is sparse, and when no backfill follows.
#[test]
fn a_sparse_pack_sharing_parity_with_a_full_pack_is_refused() {
    let f = protected(5);
    let v = &f.vol;
    file(v, ROOT, "full", &noise(99, 160_000));
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    sparse_packs(v, 1);
    let rows = recovery_rows(v);
    let (full, sparse) = (rows[0].clone(), rows[1].clone());
    put_recovery_row(
        v,
        sparse.0,
        &RecoveryRecord {
            parity: full.1.parity,
            ..sparse.1
        },
    );
    assert_refused(
        &f,
        &SqueezeOptions {
            backfill: false,
            ..service_like()
        },
    );
}

/// D9 at repack's scan: a row that doesn't decode, of a pack repack doesn't
/// touch, ends the pass before it moves anything.
#[test]
fn a_row_that_does_not_decode_ends_repack_before_it_writes() {
    let f = protected(5);
    let v = &f.vol;
    sparse_packs(v, 1);
    put_recovery_bytes(v, pack_key(1 << 40).as_slice(), b"not a row");
    force_commit(v);
    let (seq, chunks, packs) = (committed_sequence(v), chunk_rows(v), pack_rows(v));
    let r = v.squeeze(&SqueezeOptions {
        backfill: false,
        ..service_like()
    });
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    assert_eq!(committed_sequence(v), seq);
    assert_eq!((chunk_rows(v), pack_rows(v)), (chunks, packs));
    assert!(!is_bg_dirty(v));
}

/// Kind-1 rows that all name windows of one pool of blocks: `cells` 1 MiB
/// units of a file, each window with its own valid checksum, each cell different
/// so dedup finds nothing. Only the shared rows justify the packs they'd become.
fn aliased_raw_rows(v: &Volume, name: &str, cells: u64) {
    let pool = noise(11, MIB);
    let base = write_extent(v, &pool);
    let ino = touch(v, ROOT, name);
    let window = 64 * 1024;
    let mut x = 0x1234_5678_9ABC_DEF1u64;
    for cell in 0..cells {
        for j in 0..16 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let block = x % 241;
            let at = block as usize * 4096;
            let bytes = &pool[at..at + window];
            let extent = ExtentRef {
                offset: base.offset + block * 4096,
                len: window as u32,
                checksum: Checksum::of(bytes),
                ..base
            };
            put_mapping_row(
                v,
                ino.0,
                cell * MIB as u64 + j * window as u64,
                &Mapping::Direct(ExtentMapping {
                    codec: CodecId::RAW,
                    transform: TransformId::NONE,
                    logical_len: window as u32,
                    extent,
                }),
            );
        }
    }
    edit_inode(v, ino.0, |r| r.size = cells * MIB as u64);
}

/// S5: nothing but `fs.extmap` says these blocks are shared, in `chonkfs
/// squeeze`'s pass and the service's.
#[test]
fn raw_rows_sharing_blocks_are_refused_before_anything_is_written() {
    for o in [opts(Level::None), service_like()] {
        let f = protected(5);
        aliased_raw_rows(&f.vol, "pool", 64);
        assert_refused(&f, &o);
        assert_still_writable(&f);
    }
}

/// The check doesn't wait for the pass to reach the rows: honest files before
/// them aren't squeezed first, and a budget that ends the pass before them can't
/// spread the aliases over passes.
#[test]
fn raw_rows_sharing_blocks_are_refused_at_the_first_unit_of_the_pass() {
    let f = protected(5);
    let v = &f.vol;
    file(v, ROOT, "honest", &noise(3, 300_000));
    aliased_raw_rows(v, "pool", 4);
    assert_refused(&f, &opts(Level::None));
    assert_refused(
        &f,
        &SqueezeOptions {
            input_budget: Some(1),
            ..service_like()
        },
    );
}

/// A kind-1 row over a pack's blocks: the pack and the row would each free them.
#[test]
fn a_raw_row_over_a_pack_or_its_parity_is_refused() {
    for parity in [false, true] {
        let f = protected(5);
        let v = &f.vol;
        file(v, ROOT, "n", &noise(0, 40_000));
        v.commit_now().unwrap();
        assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
        let extent = if parity {
            recovery_rows(v)[0].1.parity
        } else {
            pack_rows(v)[0].1.extent
        };
        let ino = touch(v, ROOT, "over");
        put_mapping_row(
            v,
            ino.0,
            0,
            &Mapping::Direct(ExtentMapping {
                codec: CodecId::RAW,
                transform: TransformId::NONE,
                logical_len: extent.len,
                extent,
            }),
        );
        edit_inode(v, ino.0, |r| r.size = u64::from(extent.len));
        assert_refused(&f, &service_like());
    }
}

/// A row over `extent` in a file too young for the pass to read: no unit runs
/// the check, so what repack or backfill frees has to.
fn hot_raw_row_over(f: &Fixture, extent: ExtentRef) -> SqueezeOptions {
    let v = &f.vol;
    let ino = touch(v, ROOT, "over");
    put_mapping_row(
        v,
        ino.0,
        0,
        &Mapping::Direct(ExtentMapping {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            logical_len: extent.len,
            extent,
        }),
    );
    edit_inode(v, ino.0, |r| r.size = u64::from(extent.len));
    SqueezeOptions {
        cold_age: Duration::from_secs(1 << 40),
        ..service_like()
    }
}

#[test]
fn a_raw_row_over_a_sparse_pack_is_refused_by_repack() {
    let f = protected(5);
    sparse_packs(&f.vol, 1);
    let extent = pack_rows(&f.vol)[0].1.extent;
    let o = hot_raw_row_over(
        &f,
        ExtentRef {
            len: 4096,
            ..extent
        },
    );
    assert_refused(
        &f,
        &SqueezeOptions {
            backfill: false,
            ..o
        },
    );
}

/// A stale row's parity goes back when backfill replaces it.
#[test]
fn a_raw_row_over_a_stale_rows_parity_is_refused_by_backfill() {
    let f = protected(5);
    let v = &f.vol;
    noise_packs(v, 1);
    let (id, row) = recovery_rows(v)[0].clone();
    let parity = row.parity;
    put_recovery_row(
        v,
        id,
        &RecoveryRecord {
            pack_checksum: Checksum::of(b"another pack"),
            ..row
        },
    );
    let o = hot_raw_row_over(&f, parity);
    assert_refused(&f, &o);
}

/// The main path frees packs too: a unit's release empties them through its
/// kind-2 rows, before repack's scan, and with both packs full nothing else
/// would look. Pack `id + 1` names the blocks of pack `id`.
#[test]
fn packs_sharing_blocks_are_refused_before_a_unit_releases_them() {
    let f = protected(5);
    let v = &f.vol;
    let raw = noise(5, 200_000);
    let a = file(v, ROOT, "a", &raw);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let (id, pack) = pack_rows(v)[0];
    let (whole, _) = chunk_rows(v)[0];
    let len = 150_000u32;
    put_pack_row(
        v,
        id + 1,
        &PackRecord {
            live_bytes: len,
            ..pack
        },
    );
    let part = ChunkId::of(&raw[..len as usize]);
    put_chunk_row(
        v,
        &part,
        &ChunkRecord {
            pack: id + 1,
            skip: 0,
            len,
            refcount: 1,
        },
    );
    set_next_pack(v, Some(id + 2));
    // Each file: a raw block, so it has a unit, then a chunk of its pack.
    let block = 65_536u32;
    let mixed = |ino: Ino, chunk: ChunkId, end: u32, seed: u64| {
        let extent = write_extent(v, &noise(seed, block as usize));
        put_mapping_row(
            v,
            ino.0,
            0,
            &Mapping::Direct(ExtentMapping {
                codec: CodecId::RAW,
                transform: TransformId::NONE,
                logical_len: block,
                extent,
            }),
        );
        put_mapping_row(
            v,
            ino.0,
            u64::from(block),
            &Mapping::Chunk(ChunkMapping {
                chunk,
                skip: block,
                logical_len: end - block,
            }),
        );
        edit_inode(v, ino.0, |r| r.size = u64::from(end));
    };
    mixed(a, whole, raw.len() as u32, 6);
    mixed(touch(v, ROOT, "b"), part, len, 7);
    assert_refused(
        &f,
        &SqueezeOptions {
            backfill: false,
            ..service_like()
        },
    );
}

/// S4: chunk rows that don't add up to the live bytes: the pack can't go, so
/// nothing of it is read, however many rows name it.
#[test]
fn chunk_rows_that_do_not_add_up_are_left_alone_unread() {
    let f = protected(5);
    let v = &f.vol;
    let raw = noise(7, MIB);
    file(v, ROOT, "a", &raw);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let (id, pack) = pack_rows(v)[0];
    put_pack_row(
        v,
        id,
        &PackRecord {
            live_bytes: 1,
            ..pack
        },
    );
    for i in 0..200 {
        let len = 524_288 + i;
        put_chunk_row(
            v,
            &ChunkId::of(&raw[..len as usize]),
            &ChunkRecord {
                pack: id,
                skip: 0,
                len,
                refcount: 1,
            },
        );
    }
    force_commit(v);
    let (seq, misses) = (committed_sequence(v), pack_cache_stats(v).misses);
    let r = v.squeeze(&service_like()).unwrap();
    assert_eq!((r.repack_left_alone, r.repacked_chunks), (1, 0), "{r:?}");
    assert_eq!(r.poisoned_chunks, 0, "{r:?}");
    assert_eq!(pack_cache_stats(v).misses, misses, "the pack was decoded");
    assert_eq!(committed_sequence(v), seq);
    assert!(!is_bg_dirty(v));
    let r = v.squeeze(&service_like()).unwrap();
    assert_eq!(r.repack_left_alone, 0, "looked at again: {r:?}");
}

/// F10: `held` counts what read. A chunk that fails its hash keeps its pack,
/// so the chunks that could move stay too: their move would give nothing back.
#[test]
fn a_chunk_that_can_not_move_keeps_the_rest_of_its_pack_where_it_is() {
    let f = protected(5);
    let v = &f.vol;
    sparse_packs(v, 1);
    let (id, pack) = pack_rows(v)[0];
    let (good, live) = chunk_rows(v)[0];
    // Read after the good one: `skip` orders them.
    put_chunk_row(
        v,
        &ChunkId([7; 32]),
        &ChunkRecord {
            pack: id,
            skip: live.skip + live.len,
            len: 1,
            refcount: 1,
        },
    );
    put_pack_row(
        v,
        id,
        &PackRecord {
            live_bytes: pack.live_bytes + 1,
            ..pack
        },
    );
    force_commit(v);
    let (seq, size) = (committed_sequence(v), f.disk.image().len());
    let o = SqueezeOptions {
        backfill: false,
        ..service_like()
    };
    let r = v.squeeze(&o).unwrap();
    assert_eq!((r.repack_left_alone, r.repacked_chunks), (1, 0), "{r:?}");
    assert_eq!(r.poisoned_chunks, 1, "{r:?}");
    assert_eq!((committed_sequence(v), f.disk.image().len()), (seq, size));
    assert_eq!(
        chunk_rows(v).iter().find(|(c, _)| *c == good).unwrap().1,
        live
    );
    assert!(!is_bg_dirty(v));
    let r = v.squeeze(&o).unwrap();
    assert_eq!((r.repack_left_alone, r.poisoned_chunks), (0, 0), "{r:?}");
}

/// F8: an image that arrives with a double free in its pending list (`free`
/// refuses to make one now). Once the ring has turned every root holds it: no
/// writable open, but every root opens read-only, `check` lists it, and what
/// the image stores can still be read.
#[test]
fn a_double_free_keeps_every_root_readable_and_check_lists_it() {
    let f = protected(5);
    let v = &f.vol;
    let keep = noise(9, 50_000);
    let ino = file(v, ROOT, "keep", &keep);
    file(v, ROOT, "a", &noise(0, 100_000));
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::None)).unwrap();
    let rows = recovery_rows(v);
    assert_eq!(rows.len(), 2);
    let packs = pack_rows(v);
    let raw_len = |id| packs.iter().find(|(p, _)| *p == id).unwrap().1.raw_len;
    let parity = rows
        .iter()
        .find(|(id, _)| raw_len(*id) == 100_000)
        .unwrap()
        .1
        .parity;
    free_unchecked(v, &parity);
    free_unchecked(v, &parity);
    let mut commits = 0;
    while try_force_commit(v).is_ok() {
        commits += 1;
        assert!(commits < 16, "the ring turned and nothing failed");
    }
    let image = f.disk.image();
    let open = |writable, rollback| {
        Store::open(
            SimDisk::from_image(image.clone()),
            OpenOptions { writable, rollback },
        )
    };
    assert!(open(true, 0).is_err(), "a writer must stay refused");
    let roots = open(false, 0).unwrap().0.header().unwrap().roots.len();
    assert!(roots > 1);
    for rollback in 0..roots {
        assert!(open(false, rollback).is_ok(), "root {rollback}");
    }
    let report = verify_image(image.clone());
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.contains("pending free") && p.matches("pending free").count() == 2),
        "{:?}",
        report.problems
    );
    let ro = open_read_only(image);
    assert_eq!(read_all(&ro, ino, keep.len() as u64), keep);
}

/// A stretch of free space in the middle of the image, past the ring so it is
/// free and not pending, and the kind-1 row and bytes of its last 64 KiB, which
/// nothing is about to reuse. `f` must have room in front: first fit takes the
/// start of the gap.
fn free_row(f: &Fixture) -> (ExtentMapping, Vec<u8>) {
    let v = &f.vol;
    let data = noise(900, MIB);
    let ino = file(v, ROOT, "gone", &data);
    file(v, ROOT, "tail", &noise(901, 4096));
    force_commit(v);
    let rows = mappings(v, ino.0);
    let (at, m) = rows.last().unwrap();
    let Mapping::Direct(d) = *m else {
        panic!("{m:?}")
    };
    let bytes = data[*at as usize..*at as usize + d.logical_len as usize].to_vec();
    v.unlink(&CTX, ROOT, b"gone").unwrap();
    v.commit_now().unwrap();
    for _ in 0..=ROOT_RING_LEN {
        force_commit(v);
    }
    (d, bytes)
}

/// `check` lists a row over free space; no pass or preflight reads that.
fn assert_check_lists_the_row(f: &Fixture) {
    let report = verify_image(f.disk.image());
    assert!(!report.is_ok(), "check must list the row");
}

/// F13, service options, one row and no aliases: a sparse pack whose row's
/// parity names free blocks passes every row rule, and repack frees it. `free`
/// refuses, so the commits go on through the ring and the image stays writable.
#[test]
fn parity_over_free_space_is_refused_at_the_free_and_the_ring_turns() {
    let f = protected(5);
    let v = &f.vol;
    sparse_packs(v, 1);
    let (d, _) = free_row(&f);
    let (id, mut rec) = recovery_rows(v)[0].clone();
    rec.parity.offset = d.extent.offset + u64::from(d.extent.len) - u64::from(rec.parity.len);
    put_recovery_row(v, id, &rec);
    force_commit(v);
    assert_check_lists_the_row(&f);
    let r = v.squeeze(&service_like()).unwrap();
    assert_eq!(r.repack_packs_freed, 1, "{r:?}");
    assert_still_writable(&f);
}

/// A file `ghost` of one kind-1 row, `d`, of `size` bytes.
fn ghost(v: &Volume, d: ExtentMapping, size: u64) -> Ino {
    let ino = touch(v, ROOT, "ghost");
    put_mapping_row(v, ino.0, 0, &Mapping::Direct(d));
    edit_inode(v, ino.0, |r| r.size = size);
    force_commit(v);
    ino
}

/// The same for a kind-1 row over free blocks that hold the bytes it hashes
/// to: a squeeze unit reads it and frees it. Its bytes are stored already, so
/// the unit needs no pack and the growth rule has no say in it.
#[test]
fn a_raw_row_over_free_space_is_refused_at_the_free_and_the_ring_turns() {
    let f = protected(5);
    let v = &f.vol;
    let (d, bytes) = free_row(&f);
    file(v, ROOT, "copy", &bytes);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let ino = ghost(v, d, bytes.len() as u64);
    assert_check_lists_the_row(&f);
    let r = v.squeeze(&service_like()).unwrap();
    assert_eq!((r.units, r.dedup_hits, r.packs), (1, 1, 0), "{r:?}");
    assert_eq!(read_all(v, ino, bytes.len() as u64), bytes);
    assert_still_writable(&f);
}

/// A row over free blocks gives nothing back, as its free is refused: its unit
/// would write a pack that nothing pays for, and is left as it is, the tail
/// file with it, as they share a pack. The next pass writes nothing either.
#[test]
fn a_raw_row_over_free_space_earns_nothing() {
    let f = protected(5);
    let v = &f.vol;
    let (d, bytes) = free_row(&f);
    let ino = ghost(v, d, bytes.len() as u64);
    let image = f.disk.image();
    for _ in 0..2 {
        let r = v.squeeze(&service_like()).unwrap();
        assert_left_alone(&f, &r, 2);
        assert!(f.disk.image() == image, "the image changed");
    }
    assert_eq!(read_all(v, ino, bytes.len() as u64), bytes);
}

/// Nor over blocks waiting for the ring: they aren't this row's to give back,
/// and they are already on their way.
#[test]
fn a_raw_row_over_pending_space_earns_nothing() {
    let f = protected(5);
    let v = &f.vol;
    let data = noise(900, 65536);
    let gone = file(v, ROOT, "gone", &data);
    v.commit_now().unwrap();
    let Mapping::Direct(d) = mappings(v, gone.0)[0].1 else {
        panic!("a raw row")
    };
    v.unlink(&CTX, ROOT, b"gone").unwrap();
    v.commit_now().unwrap();
    let ino = ghost(v, d, data.len() as u64);
    let r = v.squeeze(&service_like()).unwrap();
    assert_left_alone(&f, &r, 1);
    assert_eq!(read_all(v, ino, data.len() as u64), data);
}

/// And for a pack row, which the last unlink of its file frees unread.
#[test]
fn a_pack_row_over_free_space_is_refused_at_the_free_and_the_ring_turns() {
    let f = protected(5);
    let v = &f.vol;
    file(v, ROOT, "a", &noise(1, 40_000));
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::None)).unwrap();
    let (d, _) = free_row(&f);
    let (id, mut rec) = pack_rows(v)[0];
    rec.extent.offset = d.extent.offset;
    put_pack_row(v, id, &rec);
    force_commit(v);
    assert_check_lists_the_row(&f);
    v.unlink(&CTX, ROOT, b"a").unwrap();
    v.commit_now().unwrap();
    assert_still_writable(&f);
}

/// Two files whose rows share an extent, committed: no pass has seen them.
fn aliased_files(f: &Fixture) -> (Ino, Ino) {
    let v = &f.vol;
    let a = file(v, ROOT, "a", &noise(1, 65536));
    let b = touch(v, ROOT, "b");
    force_commit(v);
    let (_, m) = mappings(v, a.0)[0];
    put_mapping_row(v, b.0, 0, &m);
    edit_inode(v, b.0, |r| r.size = 65536);
    force_commit(v);
    (a, b)
}

/// Every free that runs no scan, on rows that share an extent: the second free
/// is refused, whichever way it comes.
#[test]
fn a_second_free_by_any_route_leaves_the_image_writable() {
    type Route = fn(&Volume, Ino, Ino);
    let overwrite: Route = |v, a, b| {
        put(v, a, 0, &noise(2, 65536));
        put(v, b, 0, &noise(3, 65536));
    };
    let shrink: Route = |v, a, b| {
        truncate(v, a, 0).unwrap();
        truncate(v, b, 0).unwrap();
    };
    let unlink: Route = |v, _, _| {
        v.unlink(&CTX, ROOT, b"a").unwrap();
        v.unlink(&CTX, ROOT, b"b").unwrap();
    };
    let rename_onto: Route = |v, _, _| {
        file(v, ROOT, "c", b"c");
        file(v, ROOT, "d", b"d");
        rename(v, ROOT, "c", ROOT, "a").unwrap();
        rename(v, ROOT, "d", ROOT, "b").unwrap();
    };
    for route in [overwrite, shrink, unlink, rename_onto] {
        let f = protected(5);
        let (a, b) = aliased_files(&f);
        route(&f.vol, a, b);
        f.vol.commit_now().unwrap();
        assert_still_writable(&f);
        assert!(!has_failed(&f.vol));
    }
}

/// The purge at open: an orphan whose extent is already pending. A refused
/// free there must not fail the open, or every writable open would fail, as
/// the orphan comes back with the commit that didn't happen.
#[test]
fn a_refused_free_in_the_purge_at_open_does_not_fail_the_open() {
    let f = protected(5);
    let v = &f.vol;
    let (_, b) = aliased_files(&f);
    let held = v.open(&CTX, b, rw()).unwrap();
    v.unlink(&CTX, ROOT, b"b").unwrap();
    v.unlink(&CTX, ROOT, b"a").unwrap();
    v.commit_now().unwrap();
    assert_eq!(orphans(v), [b.0], "the orphan stays while it is open");
    let (disk, reopened) = reopen(f.disk.image(), &f.clock);
    assert!(orphans(&reopened).is_empty());
    for _ in 0..=ROOT_RING_LEN {
        force_commit(&reopened);
    }
    let opened = Store::open(
        SimDisk::from_image(disk.image()),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    );
    assert!(opened.is_ok(), "{:?}", opened.err());
    v.release(b, held);
}

/// A disjoint image that `check` calls clean, whose pack holds far more raw
/// bytes than it stores: text squeezed at `Balanced`, most of it deleted, on
/// an image whose own level is `None`. Moving what's left would undo the
/// compression. `settings` gets the level; `level` is the pack's.
fn sparse_compressed_pack(f: &Fixture) {
    let v = &f.vol;
    for i in 0..6 {
        file(v, ROOT, &format!("t{i}"), &text(i, 40_000));
    }
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::Balanced)).unwrap();
    assert_eq!(r.packs, 1, "{r:?}");
    for i in 0..4 {
        v.unlink(&CTX, ROOT, format!("t{i}").as_bytes()).unwrap();
    }
    v.commit_now().unwrap();
    let (_, p) = pack_rows(v)[0];
    assert_eq!((p.live_bytes, p.raw_len), (80_000, 240_000));
    assert!(p.extent.len < 4096, "{p:?}");
}

fn level_none(percent: u8) -> Settings {
    Settings {
        level: Level::None,
        recovery_percent: percent,
        ..Settings::default()
    }
}

// ---- the growth rule of the main path (F14, S6) ----

/// A file of `cells` whole 1 MiB cells, with `block(c)` at the start of cell
/// `c` and a hole after it.
fn sparse_file(v: &Volume, name: &str, cells: u64, block: impl Fn(u64) -> Vec<u8>) -> Ino {
    let ino = touch(v, ROOT, name);
    for c in 0..cells {
        put(v, ino, c * MIB as u64, &block(c));
    }
    truncate(v, ino, cells * MIB as u64).unwrap();
    ino
}

fn read_range(v: &Volume, ino: Ino, at: u64, len: u32) -> Vec<u8> {
    v.read(ino, None, at, len).unwrap()
}

/// Runs a pass and returns it with how many units it read.
fn squeeze_counting(v: &Volume, o: &SqueezeOptions) -> (SqueezeReport, usize) {
    let read = Arc::new(Mutex::new(0));
    let count = read.clone();
    set_race_hook(v, move |p| {
        if p == "squeeze:planned" {
            *count.lock().unwrap() += 1;
        }
    });
    let r = v.squeeze(o).unwrap();
    set_race_hook(v, |_| {});
    let n = *read.lock().unwrap();
    (r, n)
}

/// Nothing a pass left alone reached the image: not a block, not a commit.
fn assert_left_alone(f: &Fixture, r: &SqueezeReport, units: u64) {
    assert_eq!(r.left_alone, units, "{r:?}");
    assert_eq!(
        (r.units, r.packs, r.parity_bytes, r.commits),
        (0, 0, 0, 0),
        "{r:?}"
    );
    assert!(!is_bg_dirty(&f.vol));
}

/// F14, honest: a sparse file at level None. Read whole, each cell is 1 MiB of
/// mostly zeros that the image stores raw: 256 cells went 172x, 326x at 100 %.
/// Each pass is the first one again without the rule, so the image, the rows
/// and the commit count stay put, and the file's next pass reads nothing.
#[test]
fn a_sparse_file_at_level_none_stays_as_it_is() {
    for percent in [5, 100] {
        let f = fixture_configured(level_none(percent), with_bit());
        let v = &f.vol;
        let ino = sparse_file(v, "s", 64, |c| noise(c, 4096));
        v.commit_now().unwrap();
        let (image, seq) = (f.disk.image(), committed_sequence(v));
        let rows = mappings(v, ino.0);
        let r = v.squeeze(&SqueezeOptions::default()).unwrap();
        assert_left_alone(&f, &r, 64);
        assert_eq!(committed_sequence(v), seq);
        assert!(f.disk.image() == image, "the image changed");
        assert_eq!(mappings(v, ino.0), rows);
        for c in 0..64 {
            let at = c * MIB as u64;
            assert_eq!(read_range(v, ino, at, 4096), noise(c, 4096), "cell {c}");
        }
        let (again, read) = squeeze_counting(v, &SqueezeOptions::default());
        assert_eq!(
            (again.left_alone, again.packs, read),
            (0, 0, 0),
            "{again:?}"
        );
        assert_consistent(&f, "a sparse file left alone");
    }
}

/// A block of noise can't shrink, so a cell of one takes two blocks at any
/// level: the rule leaves it. Text does shrink, and squeezes as it always did.
#[test]
fn a_sparse_cell_is_packed_only_if_its_pack_fits_its_blocks() {
    let f = protected(5);
    let v = &f.vol;
    sparse_file(v, "noise", 4, |c| noise(c, 4096));
    v.commit_now().unwrap();
    let r = v.squeeze(&SqueezeOptions::default()).unwrap();
    assert_left_alone(&f, &r, 4);

    let f = protected(5);
    let v = &f.vol;
    let ino = sparse_file(v, "text", 4, |c| text(c, 4096));
    v.commit_now().unwrap();
    let r = v.squeeze(&SqueezeOptions::default()).unwrap();
    assert_eq!((r.left_alone, r.packs), (0, 4), "{r:?}");
    assert_eq!(read_range(v, ino, 0, 4096), text(0, 4096));
    assert_consistent(&f, "sparse cells of text");
}

/// The rule compares blocks, and dense data pays for itself exactly: a noise
/// file takes the blocks it gives back, and still gets its pack and parity.
#[test]
fn incompressible_data_still_gets_its_pack_and_its_parity() {
    for level in [Level::None, Level::Balanced, Level::Max] {
        let f = protected(5);
        let v = &f.vol;
        let data = noise(7, 3 * MIB + 5000);
        let ino = file(v, ROOT, "n", &data);
        v.commit_now().unwrap();
        let r = v.squeeze(&opts(level)).unwrap();
        assert_eq!((r.left_alone, r.units, r.packs), (0, 4, 4), "{r:?}");
        assert!(r.parity_bytes > 0, "{r:?}");
        assert_eq!(read_all(v, ino, data.len() as u64), data);
        assert_rows_match_packs(v, 5);
        assert_consistent(&f, "dense noise");
    }
}

/// One noise chunk of `MIB` bytes in its own pack, stored at level None.
fn noise_chunk(v: &Volume) -> (ChunkId, ChunkRecord) {
    file(v, ROOT, "seed", &noise(5, MIB));
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    chunk_rows(v)[0]
}

/// S6: cells of a raw block and a kind-2 row naming one shared noise chunk. No
/// two rows share a block, the refcounts are right, and `check` calls the image
/// clean. Each cell gives back its block and would write 1 MiB: 167x at any
/// level. Only comparing what is written with what is given back can see that.
#[test]
fn cells_of_a_raw_block_beside_a_shared_chunk_stay_as_they_are() {
    for level in [Level::None, Level::Balanced] {
        let f = fixture_configured(
            Settings {
                level,
                recovery_percent: 5,
                ..Settings::default()
            },
            with_bit(),
        );
        let v = &f.vol;
        let (id, rec) = noise_chunk(v);
        let ino = touch(v, ROOT, "big");
        let cells = 32u64;
        let tail = (MIB - 4096) as u32;
        for c in 0..cells {
            let at = c * MIB as u64;
            let extent = write_extent(v, &noise(100 + c, 4096));
            put_mapping_row(
                v,
                ino.0,
                at,
                &Mapping::Direct(ExtentMapping {
                    codec: CodecId::RAW,
                    transform: TransformId::NONE,
                    logical_len: 4096,
                    extent,
                }),
            );
            put_mapping_row(
                v,
                ino.0,
                at + 4096,
                &Mapping::Chunk(ChunkMapping {
                    chunk: id,
                    skip: 0,
                    logical_len: tail,
                }),
            );
        }
        put_chunk_row(
            v,
            &id,
            &ChunkRecord {
                refcount: rec.refcount + cells,
                ..rec
            },
        );
        edit_inode(v, ino.0, |r| r.size = cells * MIB as u64);
        force_commit(v);
        assert_consistent(&f, "the crafted cells are a legal image");
        let image = f.disk.image();
        let r = v.squeeze(&SqueezeOptions::default()).unwrap();
        assert_left_alone(&f, &r, cells);
        assert!(f.disk.image() == image, "the image changed");
    }
}

/// F14, crafted, any level: a raw row and three kind-2 rows at the legal
/// spacing, naming 256 KiB windows of one noise chunk (27x).
#[test]
fn windows_of_a_shared_chunk_stay_as_they_are() {
    let f = protected(5);
    let v = &f.vol;
    let (id, rec) = noise_chunk(v);
    let ino = touch(v, ROOT, "w");
    let cells = 16u64;
    let window = 256 * 1024u32;
    for c in 0..cells {
        let base = c * MIB as u64;
        put(v, ino, base, &noise(1000 + c, 4096));
        for j in 1..4u64 {
            put_mapping_row(
                v,
                ino.0,
                base + j * u64::from(window),
                &Mapping::Chunk(ChunkMapping {
                    chunk: id,
                    skip: ((c * 3 + j) % 64) as u32 * 4096,
                    logical_len: window,
                }),
            );
        }
    }
    put_chunk_row(
        v,
        &id,
        &ChunkRecord {
            refcount: rec.refcount + cells * 3,
            ..rec
        },
    );
    edit_inode(v, ino.0, |r| r.size = cells * MIB as u64);
    force_commit(v);
    assert_consistent(&f, "the windows are a legal image");
    let r = v.squeeze(&SqueezeOptions::default()).unwrap();
    assert_left_alone(&f, &r, cells);
}

/// S7: rows name chunks that don't exist yet, so each cell's chunk would die in
/// the next cell and pay for its pack: 256 cells 6,889,472 -> 289,193,984 B, 1024
/// cells 84.6x, one pass, as nothing freed comes back before the ring turns. The
/// chain starts on the real pack it is given, and ends at the first pack of this
/// pass it would have to spend. Past that, chunks stay missing.
#[test]
fn a_pack_of_this_pass_pays_for_nothing() {
    let cells = 16;
    for o in [SqueezeOptions::default(), service_like()] {
        let f = credit_chain(cells);
        let v = &f.vol;
        let (before, packs) = (f.disk.image().len(), pack_rows(v).len());
        let r = v.squeeze(&o).unwrap();
        assert_eq!((r.packs, r.left_alone), (1, 1), "{r:?}");
        assert_eq!(r.skipped_damaged, cells - 2, "{r:?}");
        assert_eq!(pack_rows(v).len(), packs, "one went, one came");
        let grew = f.disk.image().len() - before;
        assert!(grew < 2 * MIB, "grew {grew}: {r:?}");
    }
}

/// The control: one cell is not a chain, and spends a pack that was there.
#[test]
fn the_first_link_of_a_chain_is_paid_for_by_a_pack_that_was_there() {
    let r = credit_chain(1)
        .vol
        .squeeze(&SqueezeOptions::default())
        .unwrap();
    assert_eq!(
        (r.packs, r.left_alone, r.skipped_damaged),
        (1, 0, 0),
        "{r:?}"
    );
}

/// Which pass reads which cell doesn't depend on the workers: the drain before
/// each small file is what orders the chain.
#[test]
fn where_a_chain_stops_does_not_depend_on_the_thread_count() {
    let image = |threads| {
        let f = credit_chain(8);
        let r = f
            .vol
            .squeeze(&SqueezeOptions {
                threads,
                ..SqueezeOptions::default()
            })
            .unwrap();
        assert_eq!((r.packs, r.left_alone), (1, 1), "{r:?}");
        f.disk.image()
    };
    assert!(image(1) == image(4), "the images differ");
}

/// What stays, in scan order: the cell after the last pack is remembered, so a
/// mount doesn't read it again, and an open moves the chain one link, on a pack
/// that is old by then. Later cells find nothing to drain behind, so they are
/// read too early and count as damaged until the open after. The link before
/// goes each time. Laid out the other way round a chain needs no open:
/// `a_chain_laid_out_backwards_moves_a_link_a_pass_and_levels_at_the_ring`.
///
/// M2-OBS2: after a reopen the settle files are gone, so nothing drains between
/// the link that packs and the cell after it. That cell reads as damaged if the
/// worker hasn't finished the link's pack when the scan reaches it (the usual
/// case), and is left alone if the pass applied the pack first (a coordinator
/// descheduled under load). Either way it gets no pack and every table reads
/// the same, so the count asserts that each later cell is one or the other, and
/// that only that one cell can be left alone; the exact split is worker timing.
#[test]
fn a_chain_in_scan_order_moves_one_link_per_open() {
    let cells = 8;
    let f = credit_chain(cells);
    let o = SqueezeOptions::default();
    let r = f.vol.squeeze(&o).unwrap();
    assert_eq!((r.packs, r.left_alone), (1, 1), "{r:?}");
    let again = f.vol.squeeze(&o).unwrap();
    assert_eq!((again.packs, again.left_alone), (0, 0), "{again:?}");

    let packs = pack_rows(&f.vol).len();
    let mut image = f.disk.image();
    for link in 2..=4 {
        let (disk, vol) = reopen(image, &f.clock);
        let r = vol.squeeze(&o).unwrap();
        assert_eq!(r.packs, 1, "link {link}: {r:?}");
        assert!(r.left_alone <= 1, "link {link}: {r:?}");
        assert_eq!(
            r.skipped_damaged + r.left_alone,
            cells - link,
            "link {link}: {r:?}"
        );
        assert_eq!(pack_rows(&vol).len(), packs, "link {link}");
        image = disk.image();
    }
}

/// What stays, the other way round: a cell scanned before the link it needs
/// reads as damaged, and only a cell read and left alone is remembered, so the
/// next pass of the same open reads it, on a pack older than that pass. The link
/// before goes each time, and what it frees comes back with the ring, so the
/// image levels.
#[test]
fn a_chain_laid_out_backwards_moves_a_link_a_pass_and_levels_at_the_ring() {
    let links = 14;
    let f = reversed_chains(links, 1, ChainLink::Chunk);
    let v = &f.vol;
    let packs = pack_rows(v).len();
    let mut sizes = vec![f.disk.image().len()];
    for link in 1..=links {
        let r = v.squeeze(&service_like()).unwrap();
        assert_eq!((r.packs, r.left_alone), (1, 0), "link {link}: {r:?}");
        assert_eq!(r.skipped_damaged, links - link, "link {link}: {r:?}");
        assert_eq!(pack_rows(v).len(), packs, "link {link}");
        sizes.push(f.disk.image().len());
    }
    let level = sizes[ROOT_RING_LEN];
    assert!(
        sizes[ROOT_RING_LEN..].iter().all(|&s| s == level),
        "{sizes:?}"
    );
}

/// S8: a chunk row can name a pack that isn't written yet, as `next_pack` is in
/// the image. Scanned before that pack exists its cell counts as damaged, so
/// nothing remembers it; on the next pass it spends a pack and leaves it a byte,
/// so the ring gives nothing back: 512 links 6,995,968 -> 570,593,280 B in one
/// open. No writer leaves such a row, as `next_pack` moves in the transaction
/// that writes a pack and its chunks. Two links is the boundary: of its two
/// planted rows, one names `next_pack` itself.
#[test]
fn a_chunk_row_at_or_past_next_pack_ends_the_pass() {
    for (links, chains) in [(64, 1), (8, 4), (2, 1)] {
        for o in [SqueezeOptions::default(), service_like()] {
            let f = reversed_chains(links, chains, ChainLink::Planted);
            let image = f.disk.image();
            let r = f.vol.squeeze(&o);
            assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
            assert!(f.disk.image() == image, "the image changed");
        }
    }
}

/// A missing `next_pack` row reads as the first id (`claimed::next_pack`). On an
/// image with no pack yet nothing else answers: a chunk row naming pack 1 must
/// end the pass, not be written under pack 1's id.
#[test]
fn a_chunk_row_naming_pack_1_ends_a_pass_on_an_image_with_no_next_pack_row() {
    let f = protected(5);
    let v = &f.vol;
    assert_eq!((next_pack(v), pack_rows(v).len()), (None, 0));
    put_chunk_row(
        v,
        &ChunkId::of(b"planted"),
        &ChunkRecord {
            pack: 1,
            skip: 0,
            len: 1,
            refcount: 1,
        },
    );
    file(v, ROOT, "a", &text(1, 10_000));
    v.commit_now().unwrap();
    let image = f.disk.image();
    let r = v.squeeze(&opts(Level::None));
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    assert!(f.disk.image() == image, "the image changed");
    assert_eq!((next_pack(v), pack_rows(v).len()), (None, 0));
}

/// Which row of a cell names the blocks of the pack before it.
#[derive(Clone, Copy, Debug)]
enum Names {
    /// Kind-1 rows, 64 KiB at a time.
    RawRows,
    /// A chunk in a pack row with an old id.
    OldPackRow,
}

/// One cell: 16 bytes of its own, one stable chunk (so the pass drains before
/// the next cell, as `credit_chain` does), and `MIB - 32` bytes of the pack
/// before it, which is the cell before, as noise is stored raw.
fn landing_cells(n: u64, stable: &[u8]) -> Vec<Vec<u8>> {
    let mut cells: Vec<Vec<u8>> = Vec::new();
    for i in 1..=n {
        let mut c = noise(1000 + i, 16);
        c.extend_from_slice(stable);
        let rest = MIB - c.len();
        match cells.last() {
            Some(before) => c.extend_from_slice(&before[..rest]),
            None => c.extend_from_slice(&noise(77, rest)),
        }
        cells.push(c);
    }
    cells
}

/// An image whose cells name, in advance, the blocks where the pack of the cell
/// before is about to land. `first_pack` is where the pass puts its first pack.
/// Returns the end of the extent area the image ended up with.
fn landing_image(f: &Fixture, n: u64, names: Names, first_pack: u64) -> u64 {
    let v = &f.vol;
    let stable = noise(7, 16);
    file(v, ROOT, "stable", &stable);
    v.commit_now().unwrap();
    v.squeeze(&opts(Level::None)).unwrap();
    let stable_id = ChunkId::of(&stable);
    let (_, rec) = chunk_rows(v)[0];
    put_chunk_row(
        v,
        &stable_id,
        &ChunkRecord {
            refcount: rec.refcount + 2 * n,
            ..rec
        },
    );
    let direct = |extent: ExtentRef| {
        Mapping::Direct(ExtentMapping {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            logical_len: extent.len,
            extent,
        })
    };
    let chunk = |chunk, logical_len| {
        Mapping::Chunk(ChunkMapping {
            chunk,
            skip: 0,
            logical_len,
        })
    };
    let old_id = 1000;
    let cells = landing_cells(n, &stable);
    for (i, c) in cells.iter().enumerate() {
        let ino = touch(v, ROOT, &format!("cell{i:04}")).0;
        put_mapping_row(v, ino, 0, &direct(write_extent(v, &c[..16])));
        put_mapping_row(v, ino, 16, &chunk(stable_id, 16));
        let lands = first_pack + (i.max(1) as u64 - 1) * MIB as u64;
        match names {
            Names::OldPackRow if i > 0 => {
                let (id, rest) = (old_id + i as u64, (MIB - 32) as u32);
                let extent = ExtentRef {
                    slice_id: 0,
                    len: MIB as u32,
                    offset: lands,
                    checksum: Checksum::of(&cells[i - 1]),
                };
                let pack = PackRecord {
                    extent,
                    codec: CodecId::RAW,
                    transform: TransformId::NONE,
                    raw_len: MIB as u32,
                    live_bytes: rest,
                };
                put_pack_row(v, id, &pack);
                let name = ChunkId::of(&id.to_le_bytes());
                let rec = ChunkRecord {
                    pack: id,
                    skip: 0,
                    len: rest,
                    refcount: 1,
                };
                put_chunk_row(v, &name, &rec);
                put_mapping_row(v, ino, 32, &chunk(name, rest));
            }
            _ => {
                for from in (32..MIB).step_by(65536) {
                    let bytes = &c[from..(from + 65536).min(MIB)];
                    let extent = if i == 0 {
                        write_extent(v, bytes)
                    } else {
                        ExtentRef {
                            slice_id: 0,
                            len: bytes.len() as u32,
                            offset: lands + from as u64 - 32,
                            checksum: Checksum::of(bytes),
                        }
                    };
                    put_mapping_row(v, ino, from as u64, &direct(extent));
                }
            }
        }
        edit_inode(v, ino, |r| r.size = MIB as u64);
        let between = touch(v, ROOT, &format!("settle{i:04}")).0;
        put_mapping_row(v, between, 0, &direct(write_extent(v, &stable)));
        edit_inode(v, between, |r| r.size = 16);
    }
    set_next_pack(v, Some(old_id + n + 1));
    force_commit(v);
    image_space(f.disk.image()).data_end
}

/// `landing_image` with `first_pack` where the pass will really put it: the end
/// of the extent area, which moves a little with what the rows hold.
fn landing_chain(n: u64, names: Names) -> Fixture {
    let settings = Settings {
        recovery_percent: 0,
        ..Settings::default()
    };
    let mut end = 0;
    for _ in 0..8 {
        let f = fixture_configured(settings, with_bit());
        let now = landing_image(&f, n, names, end);
        if now == end {
            return f;
        }
        end = now;
    }
    panic!("the end of the extent area doesn't settle");
}

/// S7's class, past the chunk it was found on. A row can name the blocks a pack
/// of this pass is about to take: they are free or past the end when the pass
/// checks its rows, so no two rows share them, and by the time the row is read
/// it reads. `chunk.pack < first_new_pack` doesn't see either route: 64 cells of
/// kind-1 rows went 2,052,096 -> 69,365,760 B behind it. A block that wasn't in
/// use when the pass began gives nothing back, so the chain ends where it began.
#[test]
fn a_row_over_a_pack_of_this_pass_earns_nothing() {
    for names in [Names::RawRows, Names::OldPackRow] {
        let n = 6;
        let f = landing_chain(n, names);
        let before = f.disk.image().len();
        let r = f.vol.squeeze(&SqueezeOptions::default());
        let grew = f.disk.image().len() - before;
        assert!(grew < 2 * MIB, "{names:?} grew {grew}: {r:?}");
        match names {
            Names::RawRows => {
                let r = r.unwrap();
                assert_eq!((r.packs, r.left_alone), (1, 1), "{r:?}");
                assert_eq!(r.skipped_damaged, n - 2, "{r:?}");
            }
            // Its pack row now shares blocks with the pack of this pass, which
            // repack's scan sees: too late for the chain, were it not for this.
            Names::OldPackRow => assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}"),
        }
    }
}

/// And such a chain goes no further: a pass later the row and the pack it landed
/// on are two rows sharing a block, which ends that pass before it writes.
#[test]
fn a_chain_of_raw_rows_ends_at_the_next_pass() {
    let f = landing_chain(5, Names::RawRows);
    let v = &f.vol;
    let r = v.squeeze(&SqueezeOptions::default()).unwrap();
    assert_eq!(r.packs, 1, "{r:?}");
    let (image, seq) = (f.disk.image(), committed_sequence(v));
    let r = v.squeeze(&SqueezeOptions::default());
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    assert_eq!(committed_sequence(v), seq);
    assert!(f.disk.image() == image, "the image changed");
}

/// Repack's credit has the same limit: a sparse pack over free blocks, which
/// its unit could read, gives nothing back and stays.
#[test]
fn a_pack_row_over_free_space_gives_repack_nothing() {
    let f = protected(5);
    let v = &f.vol;
    let (d, bytes) = free_row(&f);
    let live = 30_000u32;
    let rec = PackRecord {
        extent: d.extent,
        codec: CodecId::RAW,
        transform: TransformId::NONE,
        raw_len: bytes.len() as u32,
        live_bytes: live,
    };
    let id = 50;
    put_pack_row(v, id, &rec);
    set_next_pack(v, Some(id + 1));
    let name = ChunkId::of(&bytes[..live as usize]);
    put_chunk_row(
        v,
        &name,
        &ChunkRecord {
            pack: id,
            skip: 0,
            len: live,
            refcount: 1,
        },
    );
    let ino = touch(v, ROOT, "ghost");
    put_mapping_row(
        v,
        ino.0,
        0,
        &Mapping::Chunk(ChunkMapping {
            chunk: name,
            skip: 0,
            logical_len: live,
        }),
    );
    edit_inode(v, ino.0, |r| r.size = u64::from(live));
    force_commit(v);
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.repack_left_alone, r.repack_packs), (1, 0), "{r:?}");
    assert_eq!(read_all(v, ino, u64::from(live)), bytes[..live as usize]);
}

/// And parity over free blocks is not part of what a pack gives back: a
/// one-block pack and its parity pay for one block and one of parity; alone,
/// its block doesn't. The control is the same pack with its parity where it is.
#[test]
fn parity_over_free_space_gives_repack_nothing() {
    let moved = |plant: bool| {
        let f = protected(5);
        let v = &f.vol;
        for i in 0..4 {
            file(v, ROOT, &format!("s{i}"), &noise(i, 500));
        }
        v.commit_now().unwrap();
        assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
        for i in 0..3 {
            v.unlink(&CTX, ROOT, format!("s{i}").as_bytes()).unwrap();
        }
        v.commit_now().unwrap();
        let (d, _) = free_row(&f);
        if plant {
            let (id, mut row) = recovery_rows(v)[0].clone();
            row.parity.offset =
                d.extent.offset + u64::from(d.extent.len) - u64::from(row.parity.len);
            put_recovery_row(v, id, &row);
            force_commit(v);
        }
        let r = v.squeeze(&opts(Level::None)).unwrap();
        (r.repacked_chunks, r.repack_left_alone)
    };
    assert_eq!(moved(false), (1, 0));
    assert_eq!(moved(true), (0, 1));
}

/// S6 without a shared chunk: a cell of a small zstd pack of its own, refcount
/// 1, and a raw row, at level None. A rule on refcounts passes it (100x): its
/// chunk goes, and gives back the one block its pack takes.
#[test]
fn a_chunk_of_its_own_gives_back_its_pack_and_no_more() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let ino = touch(v, ROOT, "big");
    let cells = 8u64;
    let tail = MIB - 65536;
    for c in 0..cells {
        let mut raw = vec![0x41u8; tail];
        raw[..8].copy_from_slice(&c.to_le_bytes());
        let enc = chonkfs_codec::encode(
            &chonkfs_codec::CodecRegistry::builtin(),
            &raw,
            chonkfs_codec::Class::Text,
            Level::Balanced,
        )
        .unwrap();
        assert!(enc.bytes.len() <= 4096, "{}", enc.bytes.len());
        let pack = 100 + c;
        let extent = write_extent(v, &enc.bytes);
        put_pack_row(
            v,
            pack,
            &PackRecord {
                extent,
                codec: enc.codec,
                transform: TransformId::NONE,
                raw_len: tail as u32,
                live_bytes: tail as u32,
            },
        );
        let id = ChunkId::of(&raw);
        put_chunk_row(
            v,
            &id,
            &ChunkRecord {
                pack,
                skip: 0,
                len: tail as u32,
                refcount: 1,
            },
        );
        let at = c * MIB as u64;
        put_mapping_row(
            v,
            ino.0,
            at,
            &Mapping::Chunk(ChunkMapping {
                chunk: id,
                skip: 0,
                logical_len: tail as u32,
            }),
        );
        let extent = write_extent(v, &noise(c + 7, 16));
        put_mapping_row(
            v,
            ino.0,
            at + tail as u64,
            &Mapping::Direct(ExtentMapping {
                codec: CodecId::RAW,
                transform: TransformId::NONE,
                logical_len: 16,
                extent,
            }),
        );
    }
    set_next_pack(v, Some(100 + cells));
    edit_inode(v, ino.0, |r| {
        r.size = (cells - 1) * MIB as u64 + tail as u64 + 16;
    });
    force_commit(v);
    let r = v
        .squeeze(&SqueezeOptions {
            backfill: false,
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert_left_alone(&f, &r, cells);
}

/// `n` files of one chunk, each cut short and appended to, by real writers
/// only: a cell of a shortened kind-2 row and a raw row of 16 bytes. Returns the
/// files and their contents.
fn appended_copies(v: &Volume, n: u64) -> Vec<(Ino, Vec<u8>)> {
    let seed = noise(5, MIB);
    let inos: Vec<Ino> = (0..n)
        .map(|i| file(v, ROOT, &format!("f{i}"), &seed))
        .collect();
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let cut = MIB - 65536;
    let out = inos
        .into_iter()
        .enumerate()
        .map(|(i, ino)| {
            truncate(v, ino, cut as u64).unwrap();
            let tail = noise(1000 + i as u64, 16);
            put(v, ino, cut as u64, &tail);
            let mut data = seed[..cut].to_vec();
            data.extend_from_slice(&tail);
            (ino, data)
        })
        .collect();
    v.commit_now().unwrap();
    out
}

/// S6 with no crafted row at all: `check` is clean before and after, and each
/// file would have written its whole cell again (2 MB of data, 252 MB of packs).
/// The stated cost of the rule: what was appended stays raw while the chunk has
/// another reference.
#[test]
fn files_sharing_a_chunk_keep_their_appended_bytes_raw() {
    let f = protected(5);
    let v = &f.vol;
    let files = appended_copies(v, 8);
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_left_alone(&f, &r, 8);
    for (ino, data) in &files {
        assert_eq!(read_all(v, *ino, data.len() as u64), *data);
    }
    assert_eq!(pack_rows(v).len(), 1);
    assert_consistent(&f, "appended copies");
}

/// F14's trap: an honest squeezed cell that was cut short and appended to is one
/// raw row of 16 bytes beside a pack with dead bytes. Compared with that row its
/// new pack is huge, and left alone the dead bytes would stay for good. Its
/// chunk goes with the swap, so its pack counts: the cell moves, and the old
/// pack and its parity go.
#[test]
fn a_cell_that_was_appended_to_replaces_its_pack_and_the_dead_bytes_go() {
    for level in [Level::None, Level::Balanced] {
        let f = protected(5);
        let v = &f.vol;
        let files = appended_copies(v, 1);
        let (ino, data) = &files[0];
        let (old, _) = pack_rows(v)[0];
        let held = u64::from(pack_rows(v)[0].1.extent.len);
        let r = v.squeeze(&opts(level)).unwrap();
        assert_eq!((r.left_alone, r.units, r.packs), (0, 1, 1), "{r:?}");
        let packs = pack_rows(v);
        assert_eq!(packs.len(), 1);
        assert_ne!(packs[0].0, old, "the old pack went");
        assert!(u64::from(packs[0].1.extent.len) < held, "{packs:?}");
        assert_rows_match_packs(v, 5);
        assert_eq!(read_all(v, *ino, data.len() as u64), *data);
        assert!(matches!(mappings(v, ino.0)[..], [(0, Mapping::Chunk(_))]));
        assert_consistent(&f, "the replaced cell");
    }
}

/// While another file keeps the chunk nothing moves. Once it goes the cell can
/// replace its pack, from the next open on: within one, a unit left alone isn't
/// looked at again until its own rows change.
#[test]
fn a_cell_left_alone_for_a_shared_chunk_moves_after_the_other_file_goes() {
    let f = protected(5);
    let v = &f.vol;
    let files = appended_copies(v, 2);
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_left_alone(&f, &r, 2);
    v.unlink(&CTX, ROOT, b"f1").unwrap();
    v.commit_now().unwrap();
    let (r, read) = squeeze_counting(v, &opts(Level::None));
    assert_eq!((r.packs, read), (0, 0), "{r:?}");

    force_commit(v);
    let (_, vol) = reopen(f.disk.image(), &f.clock);
    let r = vol.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.left_alone, r.packs), (0, 1), "{r:?}");
    let (ino, data) = &files[0];
    assert_eq!(read_all(&vol, *ino, data.len() as u64), *data);
    assert_eq!(pack_rows(&vol).len(), 1);
}

/// F17: what is gone is never planned again, so nothing took its entry out,
/// and inode numbers aren't reused: a mount that keeps making and deleting
/// sparse files grew its memo for as long as it ran. A pass prunes once the memo
/// has doubled, here at each pass, as nothing lives.
#[test]
fn a_memo_does_not_grow_with_files_that_are_gone() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let cells = 4;
    for round in 0..40 {
        sparse_file(v, "s", cells, |c| noise(round * 100 + c, 4096));
        v.commit_now().unwrap();
        let r = v.squeeze(&SqueezeOptions::default()).unwrap();
        assert_left_alone(&f, &r, cells);
        let (units, _) = left_alone_memos(v);
        assert_eq!(units as u64, cells, "round {round}");
        v.unlink(&CTX, ROOT, b"s").unwrap();
        v.commit_now().unwrap();
    }
}

/// What still stands stays remembered through a prune, which is the point of a
/// memo: a prune that dropped it would read it all again.
#[test]
fn a_prune_keeps_what_is_still_there_and_reads_nothing_again() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let o = SqueezeOptions::default;
    sparse_file(v, "live", 8, |c| noise(c, 4096));
    v.commit_now().unwrap();
    assert_left_alone(&f, &v.squeeze(&o()).unwrap(), 8);
    let (again, read) = squeeze_counting(v, &o());
    assert_eq!((again.left_alone, read), (0, 0), "{again:?}");
    assert_eq!(left_alone_memos(v).0, 8);

    // Up to twice what the last prune kept, it stays as it is.
    sparse_file(v, "gone", 8, |c| noise(100 + c, 4096));
    v.commit_now().unwrap();
    let (r, read) = squeeze_counting(v, &o());
    assert_eq!((r.left_alone, read), (8, 8), "{r:?}");
    v.unlink(&CTX, ROOT, b"gone").unwrap();
    v.commit_now().unwrap();
    let (r, read) = squeeze_counting(v, &o());
    assert_eq!((r.left_alone, read), (0, 0), "{r:?}");
    assert_eq!(left_alone_memos(v).0, 16, "not doubled yet");

    // One more makes it double, and the next pass prunes.
    sparse_file(v, "more", 1, |c| noise(200 + c, 4096));
    v.commit_now().unwrap();
    let (r, read) = squeeze_counting(v, &o());
    assert_eq!((r.left_alone, read), (1, 1), "{r:?}");
    assert_eq!(left_alone_memos(v).0, 17);
    let (r, read) = squeeze_counting(v, &o());
    assert_eq!((r.left_alone, read), (0, 0), "{r:?}");
    assert_eq!(left_alone_memos(v).0, 9, "the live file and the new one");
}

/// The cells past a truncate go; the ones before it stay.
#[test]
fn a_prune_drops_the_cells_past_a_truncate() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let o = SqueezeOptions::default;
    let ino = sparse_file(v, "s", 6, |c| noise(c, 4096));
    v.commit_now().unwrap();
    assert_left_alone(&f, &v.squeeze(&o()).unwrap(), 6);
    let (r, read) = squeeze_counting(v, &o());
    assert_eq!((r.left_alone, read), (0, 0), "{r:?}");
    assert_eq!(left_alone_memos(v).0, 6, "what the prune kept");

    truncate(v, ino, 2 * MIB as u64).unwrap();
    sparse_file(v, "t", 7, |c| noise(100 + c, 4096));
    v.commit_now().unwrap();
    assert_left_alone(&f, &v.squeeze(&o()).unwrap(), 7);
    assert_eq!(left_alone_memos(v).0, 13);
    let (r, read) = squeeze_counting(v, &o());
    assert_eq!((r.left_alone, read), (0, 0), "{r:?}");
    assert_eq!(left_alone_memos(v).0, 9, "two cells of s, seven of t");
}

/// A file an open handle keeps after its unlink is never planned again, and
/// nor is an inode that isn't a file any more.
#[test]
fn a_prune_drops_files_that_can_not_be_planned() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let held = sparse_file(v, "held", 2, |c| noise(c, 4096));
    let changed = sparse_file(v, "changed", 2, |c| noise(10 + c, 4096));
    v.commit_now().unwrap();
    assert_left_alone(&f, &v.squeeze(&SqueezeOptions::default()).unwrap(), 4);
    assert_eq!(left_alone_memos(v).0, 4);
    let fh = v.open(&CTX, held, rw()).unwrap();
    v.unlink(&CTX, ROOT, b"held").unwrap();
    edit_inode(v, changed.0, |r| r.kind = FileKind::Symlink);
    force_commit(v);
    assert_eq!(orphans(v), [held.0], "the file stays while it is open");
    v.squeeze(&SqueezeOptions::default()).unwrap();
    assert_eq!(left_alone_memos(v).0, 0);
    v.release(held, fh);
}

/// A pack left alone leaves the memo once its row has gone. One whose live
/// bytes moved is tried again, and known by them from then on.
#[test]
fn a_prune_drops_packs_that_are_gone() {
    let gone = |names: &[&str]| {
        let f = fixture_configured(level_none(5), with_bit());
        let v = &f.vol;
        sparse_compressed_pack(&f);
        let r = v.squeeze(&service_like()).unwrap();
        assert_eq!(r.repack_left_alone, 1, "{r:?}");
        assert_eq!(left_alone_memos(v).1, 1);
        for name in names {
            v.unlink(&CTX, ROOT, name.as_bytes()).unwrap();
        }
        v.commit_now().unwrap();
        let r = v.squeeze(&service_like()).unwrap();
        (r.repack_left_alone, left_alone_memos(v).1)
    };
    assert_eq!(gone(&["t4", "t5"]), (0, 0), "the pack went");
    assert_eq!(gone(&["t4"]), (1, 1), "tried again at its new live bytes");
    assert_eq!(gone(&[]), (0, 1), "it stands, and stays remembered");
}

/// The rule reads the rows the transaction sees, not the plan's: a reference
/// that goes between the two counts.
#[test]
fn the_rule_sees_a_reference_that_goes_after_the_plan() {
    let f = protected(5);
    let v = &f.vol;
    appended_copies(v, 2);
    let r = squeeze_pausing(v, &opts(Level::None), "squeeze:before-apply", |v, n| {
        if n == 0 {
            v.unlink(&CTX, ROOT, b"f1").unwrap();
            v.commit_now().unwrap();
        }
    });
    assert_eq!((r.left_alone, r.packs), (0, 1), "{r:?}");
    assert_consistent(&f, "after the other file went");
}

/// And a reference that appears takes the credit away: nothing is written,
/// though the plan saw a chunk with no other reference.
#[test]
fn the_rule_sees_a_reference_that_arrives_after_the_plan() {
    let f = protected(5);
    let v = &f.vol;
    appended_copies(v, 1);
    let other = touch(v, ROOT, "other");
    force_commit(v);
    let image_len = f.disk.image().len();
    let r = squeeze_pausing(v, &opts(Level::None), "squeeze:before-apply", |v, n| {
        if n == 0 {
            let (id, rec) = chunk_rows(v)[0];
            put_mapping_row(
                v,
                other.0,
                0,
                &Mapping::Chunk(ChunkMapping {
                    chunk: id,
                    skip: 0,
                    logical_len: 4096,
                }),
            );
            edit_inode(v, other.0, |r| r.size = 4096);
            put_chunk_row(
                v,
                &id,
                &ChunkRecord {
                    refcount: rec.refcount + 1,
                    ..rec
                },
            );
        }
    });
    assert_eq!((r.left_alone, r.packs), (1, 0), "{r:?}");
    assert_eq!(f.disk.image().len(), image_len);
    assert_eq!(pack_rows(v).len(), 1);
}

/// A row naming a chunk that went is what `release` would refuse.
#[test]
fn a_chunk_that_vanished_after_the_plan_ends_the_pass() {
    let f = protected(5);
    let v = &f.vol;
    appended_copies(v, 1);
    let r = try_squeeze_pausing(v, &opts(Level::None), "squeeze:before-apply", |v, _| {
        remove_chunk_row(v, &chunk_rows(v)[0].0);
    });
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
}

/// A pack's shares don't move as its chunks go. Two cells of half a pack each:
/// the second gets its half, not all that is left of the pack, so a cell that
/// needs more stays, where dividing by the live bytes would write past what the
/// pack gives back.
#[test]
fn a_packs_shares_add_up_to_at_most_its_blocks() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let half = MIB / 2;
    let raw = noise(3, MIB);
    let (a, b) = (&raw[..half], &raw[half..]);
    let extent = write_extent(v, &raw);
    put_pack_row(
        v,
        100,
        &PackRecord {
            extent,
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            raw_len: MIB as u32,
            live_bytes: MIB as u32,
        },
    );
    set_next_pack(v, Some(101));
    // A file of half the pack and a block right after it, then a file of the
    // other half and a block far enough on that it reads more than its half.
    for (c, (id, gap)) in [(ChunkId::of(a), 0u64), (ChunkId::of(b), 192 * 1024)]
        .into_iter()
        .enumerate()
    {
        put_chunk_row(
            v,
            &id,
            &ChunkRecord {
                pack: 100,
                skip: (c * half) as u32,
                len: half as u32,
                refcount: 1,
            },
        );
        let ino = touch(v, ROOT, &format!("half{c}"));
        put_mapping_row(
            v,
            ino.0,
            0,
            &Mapping::Chunk(ChunkMapping {
                chunk: id,
                skip: 0,
                logical_len: half as u32,
            }),
        );
        let extent = write_extent(v, &noise(50 + c as u64, 4096));
        put_mapping_row(
            v,
            ino.0,
            half as u64 + gap,
            &Mapping::Direct(ExtentMapping {
                codec: CodecId::RAW,
                transform: TransformId::NONE,
                logical_len: 4096,
                extent,
            }),
        );
        edit_inode(v, ino.0, |r| r.size = half as u64 + gap + 4096);
    }
    force_commit(v);
    let r = v
        .squeeze(&SqueezeOptions {
            backfill: false,
            ..opts(Level::None)
        })
        .unwrap();
    assert_eq!((r.packs, r.left_alone), (1, 1), "{r:?}");
}

/// A chunk too small for a whole block of its pack earns none: rounded up, each
/// of many small chunks would earn a block it doesn't give back.
#[test]
fn a_small_chunk_earns_no_block_of_its_pack() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let raw = noise(3, MIB);
    let extent = write_extent(v, &raw);
    put_pack_row(
        v,
        100,
        &PackRecord {
            extent,
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            raw_len: MIB as u32,
            live_bytes: 1000,
        },
    );
    set_next_pack(v, Some(101));
    let id = ChunkId::of(&raw[..1000]);
    put_chunk_row(
        v,
        &id,
        &ChunkRecord {
            pack: 100,
            skip: 0,
            len: 1000,
            refcount: 1,
        },
    );
    let ino = touch(v, ROOT, "f");
    put_mapping_row(
        v,
        ino.0,
        0,
        &Mapping::Chunk(ChunkMapping {
            chunk: id,
            skip: 0,
            logical_len: 1000,
        }),
    );
    let extent = write_extent(v, &noise(4, 4096));
    put_mapping_row(
        v,
        ino.0,
        4096,
        &Mapping::Direct(ExtentMapping {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            logical_len: 4096,
            extent,
        }),
    );
    edit_inode(v, ino.0, |r| r.size = 8192);
    force_commit(v);
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.packs, r.left_alone), (0, 1), "{r:?}");
}

/// The rule counts the swaps the transaction kept. A file that changed gives
/// nothing back, so its neighbour alone can't pay for their pack; it paid for
/// its own bytes, so it isn't remembered, and the next pass packs both.
#[test]
fn a_swap_dropped_by_a_race_gives_nothing_back() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let a = file(v, ROOT, "a", &noise(1, 40_960));
    file(v, ROOT, "b", &noise(2, 40_960));
    v.commit_now().unwrap();
    let r = squeeze_pausing(v, &opts(Level::None), "squeeze:before-apply", |v, n| {
        if n == 0 {
            put(v, a, 0, &noise(3, 40_960));
            v.commit_now().unwrap();
        }
    });
    assert_eq!(
        (r.skipped_changed, r.left_alone, r.packs),
        (1, 1, 0),
        "{r:?}"
    );
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.left_alone, r.packs, r.units), (0, 1, 2), "{r:?}");
    assert_consistent(&f, "after the dropped swap");
}

/// Identical cells: the first is planned with a pack, the rest name it. They
/// are left alone with it in one pass, whatever order the applies and the
/// planning run in, and none is read again.
#[test]
fn identical_cells_are_left_alone_in_one_pass() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    sparse_file(v, "s", 16, |_| noise(1, 4096));
    v.commit_now().unwrap();
    let (r, read) = squeeze_counting(v, &opts(Level::None));
    assert_eq!((r.left_alone, read), (16, 16), "{r:?}");
    assert_left_alone(&f, &r, 16);
    let (r, read) = squeeze_counting(v, &opts(Level::None));
    assert_eq!((r.left_alone, read), (0, 0), "{r:?}");
}

/// A dense copy of a sparse cell has the same bytes, so it names the sparse
/// cell's pack and is left alone with it, but it pays for itself: the next pass
/// gives it a pack, and the next open dedups the sparse one against that.
#[test]
fn a_dense_copy_of_a_cell_left_alone_gets_its_pack_on_the_next_pass() {
    let f = protected(5);
    let v = &f.vol;
    let sparse = sparse_file(v, "a", 1, |_| noise(1, 4096));
    let mut cell = noise(1, 4096);
    cell.resize(MIB, 0);
    let dense = file(v, ROOT, "b", &cell);
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::Balanced)).unwrap();
    assert_left_alone(&f, &r, 2);
    let r = v.squeeze(&opts(Level::Balanced)).unwrap();
    assert_eq!((r.left_alone, r.packs, r.units), (0, 1, 1), "{r:?}");
    force_commit(v);
    let (_, vol) = reopen(f.disk.image(), &f.clock);
    let r = vol.squeeze(&opts(Level::Balanced)).unwrap();
    assert_eq!((r.left_alone, r.packs, r.dedup_hits), (0, 0, 1), "{r:?}");
    assert_eq!(read_all(&vol, sparse, MIB as u64), cell);
    assert_eq!(read_all(&vol, dense, MIB as u64), cell);
}

/// A solid pack is decided whole. A sparse small file that makes one too big
/// must not keep its neighbours raw, on this pass's grouping, for good: only
/// what can't pay for itself is remembered, and the rest get a pack without it.
#[test]
fn a_sparse_small_file_does_not_keep_its_neighbours_out_of_a_pack() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    // Written out, the zeros the sparse file has as a hole: one class, one pack.
    let dense: Vec<(Ino, Vec<u8>)> = (0..3)
        .map(|i| {
            let mut data = noise(i, 4096);
            data.resize(16 * 1024, 0);
            (file(v, ROOT, &format!("d{i}"), &data), data)
        })
        .collect();
    let sparse = file(v, ROOT, "s", &noise(9, 4096));
    truncate(v, sparse, 60_000).unwrap();
    v.commit_now().unwrap();
    let (r, read) = squeeze_counting(v, &opts(Level::None));
    assert_left_alone(&f, &r, 4);
    assert_eq!(read, 4);

    let (r, read) = squeeze_counting(v, &opts(Level::None));
    assert_eq!(
        (r.left_alone, r.packs, r.units, read),
        (0, 1, 3, 3),
        "{r:?}"
    );
    for (ino, data) in &dense {
        assert_eq!(read_all(v, *ino, data.len() as u64), *data);
    }
    assert!(matches!(mappings(v, sparse.0)[0].1, Mapping::Direct(_)));

    let (r, read) = squeeze_counting(v, &opts(Level::None));
    assert_eq!((r.packs, read), (0, 0), "{r:?}");
    assert_consistent(&f, "a sparse neighbour");
}

/// A unit left alone is read again as soon as its rows change.
#[test]
fn a_unit_left_alone_is_looked_at_again_once_its_rows_change() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let ino = sparse_file(v, "s", 1, |c| noise(c, 4096));
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_left_alone(&f, &r, 1);
    let data = noise(2, MIB);
    put(v, ino, 0, &data);
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.left_alone, r.packs), (0, 1), "{r:?}");
    assert_eq!(read_all(v, ino, MIB as u64), data);
}

/// So is one a stronger level may make fit: what it was left alone by depends
/// on the level.
#[test]
fn a_unit_left_alone_is_looked_at_again_at_another_level() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    let ino = sparse_file(v, "s", 2, |c| text(c, 4096));
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_left_alone(&f, &r, 2);
    let r = v.squeeze(&opts(Level::Balanced)).unwrap();
    assert_eq!((r.left_alone, r.packs), (0, 2), "{r:?}");
    assert_eq!(read_range(v, ino, MIB as u64, 4096), text(1, 4096));
}

/// The rule doesn't need the recovery table.
#[test]
fn the_rule_holds_on_an_image_without_the_bit() {
    let f = fixture_configured(level_none(5), without_bit());
    let v = &f.vol;
    sparse_file(v, "s", 4, |c| noise(c, 4096));
    v.commit_now().unwrap();
    let r = v.squeeze(&SqueezeOptions::default()).unwrap();
    assert_left_alone(&f, &r, 4);
    assert!(!has_recovery_table(v));
}

/// I-DETERMINISTIC with everything the rule does in one pass: units left alone
/// alone and in solid packs, units that name their packs, units that go through.
/// Which of them a worker finishes first must not change the image.
#[test]
fn leaving_units_alone_does_not_depend_on_the_thread_count() {
    let run = |threads| {
        let f = fixture_configured(level_none(5), with_bit());
        let v = &f.vol;
        sparse_file(v, "same", 12, |_| noise(1, 4096));
        sparse_file(v, "other", 6, |c| noise(c + 2, 4096));
        let mut cell = noise(1, 4096);
        cell.resize(MIB, 0);
        file(v, ROOT, "dense", &cell);
        for i in 0..8 {
            file(v, ROOT, &format!("small{i}"), &noise(40 + i, 16 * 1024));
        }
        let sparse = file(v, ROOT, "s", &noise(9, 4096));
        truncate(v, sparse, 60_000).unwrap();
        v.commit_now().unwrap();
        let o = SqueezeOptions {
            threads,
            ..service_like()
        };
        let reports = [v.squeeze(&o).unwrap(), v.squeeze(&o).unwrap()];
        force_commit(v);
        (reports, f.disk.image())
    };
    let (one, four) = (run(1), run(4));
    assert_eq!(one.0, four.0);
    assert!(one.0[0].left_alone > 0, "{:?}", one.0);
    assert!(one.1 == four.1, "the images differ");
}

#[test]
fn repack_leaves_a_pack_alone_when_moving_it_would_make_it_bigger() {
    let f = fixture_configured(level_none(5), with_bit());
    let v = &f.vol;
    sparse_compressed_pack(&f);
    assert_consistent(&f, "the crafted image is clean");
    let (seq, size, packs) = (committed_sequence(v), f.disk.image().len(), pack_rows(v));

    let r = v.squeeze(&service_like()).unwrap();
    assert_eq!(r.repack_left_alone, 1, "{r:?}");
    assert_eq!((r.repacked_chunks, r.repack_packs), (0, 0), "{r:?}");
    assert_eq!((r.commits, r.parity_bytes), (0, 0), "{r:?}");
    assert_eq!(committed_sequence(v), seq);
    assert_eq!(f.disk.image().len(), size, "the image grew");
    assert_eq!(pack_rows(v), packs);
    assert!(!is_bg_dirty(v));

    // Not tried again: no read, nothing to report.
    let again = v.squeeze(&service_like()).unwrap();
    assert_eq!(
        again,
        SqueezeReport {
            files_seen: again.files_seen,
            ..SqueezeReport::default()
        }
    );

    // Until its live bytes change.
    v.unlink(&CTX, ROOT, b"t4").unwrap();
    v.commit_now().unwrap();
    let r = v.squeeze(&service_like()).unwrap();
    assert_eq!(r.repack_left_alone, 1, "{r:?}");
    assert_consistent(&f, "after the passes");
}

/// The control: the same pack at the level it was stored with shrinks.
#[test]
fn repack_still_moves_a_pack_that_gets_smaller() {
    let f = fixture_configured(level_none(5), with_bit());
    sparse_compressed_pack(&f);
    let r = f.vol.squeeze(&opts(Level::Balanced)).unwrap();
    assert_eq!((r.repacked_chunks, r.repack_left_alone), (2, 0), "{r:?}");
    assert_eq!(r.repack_packs_freed, 1, "{r:?}");
    assert_consistent(&f, "after the repack");
}

/// Parity counts on both sides. A pack with no row gives back one block, and
/// its replacement takes one and, at 5 %, one of parity; at 0 % it fits.
#[test]
fn the_parity_a_move_would_write_counts_as_bigger() {
    let build = |v: &Volume| {
        for i in 0..4 {
            file(v, ROOT, &format!("s{i}"), &noise(i, 500));
        }
        v.commit_now().unwrap();
        assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
        for i in 0..3 {
            v.unlink(&CTX, ROOT, format!("s{i}").as_bytes()).unwrap();
        }
        v.commit_now().unwrap();
    };
    let quiet = SqueezeOptions {
        backfill: false,
        ..opts(Level::None)
    };
    let at = |percent| {
        upgraded_at(
            Settings {
                recovery_percent: percent,
                ..Settings::default()
            },
            build,
        )
    };
    let (f, r) = {
        let f = at(5);
        let r = f.vol.squeeze(&quiet).unwrap();
        (f, r)
    };
    assert_eq!((r.repack_left_alone, r.repacked_chunks), (1, 0), "{r:?}");
    assert_consistent(&f, "left alone");
    let f = at(0);
    let r = f.vol.squeeze(&quiet).unwrap();
    assert_eq!((r.repack_left_alone, r.repacked_chunks), (0, 1), "{r:?}");
    assert_eq!(r.repack_packs_freed, 1, "{r:?}");
    assert_consistent(&f, "moved");
}

/// A pack whose chunks don't add up to its live bytes never empties, so a move
/// out of it gives nothing back (`check` lists the mismatch).
#[test]
fn a_pack_that_would_not_empty_gives_nothing_back() {
    let f = protected(5);
    let v = &f.vol;
    for i in 0..4 {
        file(v, ROOT, &format!("n{i}"), &noise(i, 40_000));
    }
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    for i in 0..3 {
        v.unlink(&CTX, ROOT, format!("n{i}").as_bytes()).unwrap();
    }
    v.commit_now().unwrap();
    let (id, p) = pack_rows(v)[0];
    put_pack_row(
        v,
        id,
        &PackRecord {
            live_bytes: p.live_bytes + 1,
            ..p
        },
    );
    force_commit(v);
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((r.repack_left_alone, r.repacked_chunks), (1, 0), "{r:?}");
}

#[test]
fn leaving_a_pack_alone_does_not_depend_on_the_thread_count() {
    let run = |threads| {
        let f = fixture_configured(level_none(5), with_bit());
        sparse_compressed_pack(&f);
        let r = f
            .vol
            .squeeze(&SqueezeOptions {
                threads,
                ..service_like()
            })
            .unwrap();
        assert_eq!(r.repack_left_alone, 1, "{r:?}");
        force_commit(&f.vol);
        f.disk.image()
    };
    assert!(run(1) == run(4), "the images differ");
}

#[test]
fn backfill_does_not_depend_on_the_thread_count() {
    let run = |threads| {
        let f = upgraded(|v| noise_packs(v, 4));
        let r = f
            .vol
            .squeeze(&SqueezeOptions {
                threads,
                ..opts(Level::None)
            })
            .unwrap();
        assert_eq!(r.backfilled_packs, 4, "{r:?}");
        f.vol.close().unwrap();
        f.disk.image()
    };
    assert!(run(1) == run(4), "images differ between 1 and 4 threads");
}

#[test]
fn the_protecting_phase_shows_only_when_there_are_candidates() {
    let phase_after = |f: &Fixture| {
        let progress = Arc::new(Progress::new());
        f.vol
            .squeeze(&SqueezeOptions {
                progress: Some(progress.clone()),
                ..opts(Level::None)
            })
            .unwrap();
        let s = progress.snapshot();
        (s.phase, s.done, s.total)
    };
    let f = upgraded(|v| noise_packs(v, 2));
    let stored: u64 = pack_rows(&f.vol)
        .iter()
        .map(|(_, p)| u64::from(p.extent.len))
        .sum();
    assert_eq!(
        phase_after(&f),
        ("protecting", stored, Some(stored)),
        "bytes read against the candidates' stored bytes"
    );
    assert_eq!(phase_after(&f).0, "repacking");
}

// ---- the round trip on the golden image (C2 is enough to repair a pack) ----

/// Small deterministic generator: the damage is the same on every run.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// `count` different numbers below `n`.
    fn distinct(&mut self, count: usize, n: usize) -> Vec<usize> {
        let mut all: Vec<usize> = (0..n).collect();
        for i in 0..count {
            let j = i + self.below(n - i);
            all.swap(i, j);
        }
        all.truncate(count);
        all
    }
}

fn golden_image() -> Vec<u8> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.4.0/fs-recovery.chonk");
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A pack of the golden image and what it must come back as.
struct Golden {
    id: u64,
    pack: PackRecord,
    row: RecoveryRecord,
    stored: Vec<u8>,
    raw: Vec<u8>,
}

impl Golden {
    fn k(&self) -> usize {
        usize::from(self.row.data)
    }

    fn m(&self) -> usize {
        usize::from(self.row.parity_shards)
    }

    /// Where block `index` lives on disk (data blocks first, then parity) and
    /// how many of its bytes count: the last data block may be short.
    fn span(&self, index: usize) -> Range<usize> {
        let block = RECOVERY_SHARD_LEN as usize;
        let (start, len) = if index < self.k() {
            let at = index * block;
            (
                self.pack.extent.offset as usize + at,
                block.min(self.pack.extent.len as usize - at),
            )
        } else {
            (
                self.row.parity.offset as usize + (index - self.k()) * block,
                block,
            )
        };
        start..start + len
    }
}

/// Every row of the golden image, read through `recovery_rows`, with the
/// pack's bytes from the undamaged image. The raw bytes are checked against
/// the chunk ids, which nothing here computed.
fn golden_packs(image: &[u8]) -> Vec<Golden> {
    let (store, _) = Store::open(
        SimDisk::from_image(image.to_vec()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let store = Arc::new(store);
    let vol = Volume::open(
        chonkfs_meta::Meta::open(store.clone()).unwrap(),
        VolumeOptions::default(),
    )
    .unwrap();
    let packs: BTreeMap<u64, PackRecord> = pack_rows(&vol).into_iter().collect();
    let chunks = chunk_rows(&vol);
    let found: Vec<Golden> = recovery_rows(&vol)
        .into_iter()
        .map(|(id, row)| {
            let pack = packs[&id];
            assert!(row.binds(&pack.extent), "pack {id}");
            let stored = store.read_extent(&pack.extent).unwrap();
            let raw = decode_pack_stored(&pack, &stored).unwrap();
            assert_eq!(raw.len(), pack.raw_len as usize, "pack {id}");
            for (chunk, c) in chunks.iter().filter(|(_, c)| c.pack == id) {
                let bytes = &raw[c.skip as usize..(c.skip + c.len) as usize];
                assert_eq!(ChunkId::of(bytes), *chunk, "pack {id}");
            }
            Golden {
                id,
                pack,
                row,
                stored,
                raw,
            }
        })
        .collect();
    assert_eq!(found.len() + 1, packs.len(), "all but the one kept pack");
    found
}

/// What is done to an image before it is reopened.
#[derive(Default)]
struct Damage {
    /// Bytes to change, as `(offset, xor mask)`.
    flips: Vec<(usize, u8)>,
    /// A span that fails to read, like a bad sector.
    failing: Option<Range<usize>>,
}

impl Damage {
    /// One bit flipped somewhere in each of `blocks`.
    fn flip(p: &Golden, blocks: &[usize], rng: &mut Seeded) -> Self {
        let flips = blocks
            .iter()
            .map(|&b| {
                let span = p.span(b);
                (span.start + rng.below(span.len()), 1 << rng.below(8))
            })
            .collect();
        Self {
            flips,
            failing: None,
        }
    }

    /// `blocks`, the first of them unreadable and the rest flipped.
    fn fail_first_flip_rest(p: &Golden, blocks: &[usize], rng: &mut Seeded) -> Self {
        Self {
            failing: Some(p.span(blocks[0])),
            ..Self::flip(p, &blocks[1..], rng)
        }
    }

    /// Blocks `from..to` of the pack unreadable: one span, as a bad patch of
    /// the disk would be.
    fn fail_run(p: &Golden, from: usize, to: usize) -> Self {
        Self {
            flips: Vec::new(),
            failing: Some(p.span(from).start..p.span(to - 1).end),
        }
    }
}

/// Damages a copy of `image`, reopens it read-only and repairs pack `p` from
/// what the copy holds: the row and the extents come from the damaged image.
fn repair(image: &[u8], p: &Golden, damage: &Damage) -> chonkfs_codec::Result<Vec<u8>> {
    let mut copy = image.to_vec();
    for &(at, mask) in &damage.flips {
        copy[at] ^= mask;
    }
    let disk = SimDisk::from_image(copy);
    if let Some(span) = &damage.failing {
        disk.fail_reads(span.start as u64..span.end as u64, ErrorKind::Other);
    }
    let (store, _) = Store::open(
        disk,
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let store = Arc::new(store);
    let vol = Volume::open(
        chonkfs_meta::Meta::open(store.clone()).unwrap(),
        VolumeOptions::default(),
    )
    .unwrap();
    let (_, row) = recovery_rows(&vol)
        .into_iter()
        .find(|(id, _)| *id == p.id)
        .unwrap();
    assert_eq!(row, p.row);
    let blocks = store.read_extent_blocks(&p.pack.extent).unwrap();
    let parity = store.read_extent_blocks(&row.parity).unwrap();
    assert_eq!((blocks.len(), parity.len()), (p.k(), p.m()));
    recovery::reconstruct(&blocks, &parity, &row.hashes, &p.pack.extent)
}

#[track_caller]
fn assert_repaired(image: &[u8], p: &Golden, damage: &Damage, what: &str) {
    let rebuilt = repair(image, p, damage)
        .unwrap_or_else(|e| panic!("pack {} (k {}, m {}), {what}: {e}", p.id, p.k(), p.m()));
    assert!(rebuilt == p.stored, "pack {}, {what}: other bytes", p.id);
    let raw = decode_pack_stored(&p.pack, &rebuilt).unwrap();
    assert!(raw == p.raw, "pack {}, {what}: other raw bytes", p.id);
}

#[test]
fn every_golden_pack_comes_back_from_m_damaged_blocks() {
    let image = golden_image();
    let packs = golden_packs(&image);
    let mut rng = Seeded(1);
    for p in &packs {
        let (k, m) = (p.k(), p.m());
        for _ in 0..3 {
            let anywhere = rng.distinct(m, k + m);
            let data = rng.distinct(m, k);
            for (what, damage) in [
                ("flips anywhere", Damage::flip(p, &anywhere, &mut rng)),
                ("flips in the pack", Damage::flip(p, &data, &mut rng)),
                (
                    "a bad block and flips anywhere",
                    Damage::fail_first_flip_rest(p, &anywhere, &mut rng),
                ),
                (
                    "a bad block and flips in the pack",
                    Damage::fail_first_flip_rest(p, &data, &mut rng),
                ),
            ] {
                assert_repaired(&image, p, &damage, what);
            }
        }
        let from = rng.below(k - m + 1);
        assert_repaired(
            &image,
            p,
            &Damage::fail_run(p, from, from + m),
            "a bad run in the pack",
        );
        assert_repaired(&image, p, &Damage::fail_run(p, k, k + m), "all the parity");
    }
}

#[test]
fn m_plus_one_damaged_blocks_are_an_error_and_never_wrong_bytes() {
    let image = golden_image();
    let packs = golden_packs(&image);
    let mut rng = Seeded(2);
    for p in &packs {
        let (k, m) = (p.k(), p.m());
        for _ in 0..3 {
            let blocks = rng.distinct(m + 1, k + m);
            for damage in [
                Damage::flip(p, &blocks, &mut rng),
                Damage::fail_first_flip_rest(p, &blocks, &mut rng),
            ] {
                let r = repair(&image, p, &damage);
                assert!(
                    matches!(
                        r,
                        Err(CodecError::RecoveryTooDamaged { found, needed })
                            if found == k - 1 && needed == k
                    ),
                    "pack {} (k {k}, m {m}): {:?}",
                    p.id,
                    r.map(|b| b.len())
                );
            }
        }
    }
}

#[test]
fn damage_in_the_padding_after_a_pack_changes_nothing() {
    let image = golden_image();
    let packs = golden_packs(&image);
    let mut rng = Seeded(3);
    let block = RECOVERY_SHARD_LEN as usize;
    let padded: Vec<&Golden> = packs
        .iter()
        .filter(|p| !(p.pack.extent.len as usize).is_multiple_of(block))
        .collect();
    assert!(!padded.is_empty());
    for p in padded {
        let end = p.pack.extent.offset as usize + p.pack.extent.len as usize;
        let flips: Vec<(usize, u8)> = (end..end.next_multiple_of(block))
            .map(|at| (at, 0xff))
            .collect();

        // With nothing else wrong, not one block counts as damaged: m more
        // can still go, and the pack comes back.
        let blocks = rng.distinct(p.m(), p.k() + p.m());
        let mut damage = Damage::flip(p, &blocks, &mut rng);
        damage.flips.extend(flips.iter().copied());
        assert_repaired(&image, p, &damage, "padding and m blocks");
        let quiet = Damage {
            flips,
            failing: None,
        };
        assert_repaired(&image, p, &quiet, "padding only");
    }
}

// ---- self-heal on read (step 7: D7, D8, roadmap D10) ----

/// One file `f` of incompressible bytes in one pack, committed: the image,
/// the file's bytes, the pack and its row. With the bit (`features`) at 10 %
/// it has a row; `row` is `None` without one.
struct Healable {
    image: Vec<u8>,
    data: Vec<u8>,
    pack: PackRecord,
    row: Option<RecoveryRecord>,
}

fn healable(features: FeatureSet, plant_row: bool) -> Healable {
    let f = fixture_configured(
        Settings {
            recovery_percent: 10,
            ..Settings::default()
        },
        features,
    );
    let v = &f.vol;
    let data = noise(4, 300_000);
    file(v, ROOT, "f", &data);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().packs, 1);
    let (id, pack) = pack_rows(v)[0];
    if plant_row {
        // A valid row with real parity, whether or not the image has the bit.
        put_recovery_row(v, id, &recovery_row_for(v, id, 8));
    }
    force_commit(v);
    let row = recovery_rows(v).into_iter().find(|(k, _)| *k == id);
    Healable {
        image: f.disk.image(),
        data,
        pack,
        row: row.map(|(_, r)| r),
    }
}

impl Healable {
    fn m(&self) -> usize {
        usize::from(self.row.as_ref().unwrap().parity_shards)
    }

    /// The image with one byte flipped in each of the pack's first `n` blocks.
    fn flipped(&self, n: usize) -> Vec<u8> {
        let mut img = self.image.clone();
        for i in 0..n {
            img[self.pack.extent.offset as usize + i * RECOVERY_SHARD_LEN as usize + 7] ^= 0x40;
        }
        img
    }
}

/// Opens `image` on its own disk, writable or not, as a mount would.
fn open_on(image: Vec<u8>, writable: bool) -> (Arc<SimDisk>, Volume) {
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = chonkfs_meta::Meta::open(Arc::new(store)).unwrap();
    (disk, Volume::open(meta, VolumeOptions::default()).unwrap())
}

/// Reads all of `f`, twice (the second from the cache).
fn read_f(v: &Volume, len: usize) -> Result<Vec<u8>, VfsError> {
    let ino = find(v, ROOT, "f")?.ino;
    let mut out = Vec::new();
    for _ in 0..2 {
        out.clear();
        while out.len() < len {
            let part = v.read(ino, None, out.len() as u64, MIB as u32)?;
            assert!(!part.is_empty());
            out.extend(part);
        }
    }
    Ok(out)
}

#[test]
fn a_pack_with_m_damaged_blocks_reads_from_its_parity_and_nothing_is_written() {
    let h = healable(with_bit(), false);
    let m = h.m();
    assert!(m >= 2, "{m}");
    // m flipped blocks; and m − 1 flipped plus one more that can't be read.
    let unreadable = {
        let at = h.pack.extent.offset + (m as u64 - 1) * u64::from(RECOVERY_SHARD_LEN);
        at..at + 1
    };
    for (what, img, failing) in [
        ("m flips", h.flipped(m), None),
        (
            "m - 1 flips, a bad block",
            h.flipped(m - 1),
            Some(unreadable),
        ),
    ] {
        for writable in [true, false] {
            let (disk, v) = open_on(img.clone(), writable);
            if let Some(span) = &failing {
                disk.fail_reads(span.clone(), ErrorKind::Other);
            }
            let (before, ops) = (disk.image(), disk.ops());
            let got = read_f(&v, h.data.len()).unwrap();
            assert!(got == h.data, "{what}, writable {writable}: other bytes");
            assert_eq!(v.healed_reads(), 1, "{what}, writable {writable}");
            assert_eq!(disk.ops(), ops, "{what}, writable {writable}: a write");
            assert!(disk.image() == before, "{what}, writable {writable}");
        }
    }
}

#[test]
fn a_pack_with_m_plus_one_damaged_blocks_fails_as_it_did_without_parity() {
    let h = healable(with_bit(), false);
    let damaged = h.flipped(h.m() + 1);
    let (_, v) = open_on(damaged.clone(), false);
    let got = read_f(&v, h.data.len());
    assert_eq!(v.healed_reads(), 0);

    // Today's error: the same damage with the row gone.
    let (_, w) = open_on(damaged, true);
    let id = pack_rows(&w)[0].0;
    chonkfs_core::testing::remove_recovery_row(&w, id);
    let today = read_f(&w, h.data.len());
    assert!(matches!(today, Err(VfsError::Io(_))), "{today:?}");
    assert_eq!(got, today);
}

/// F12's class on the read path: without the bit, a valid row with real
/// parity is never used (were `fs.recovery` opened, the pack would heal).
#[test]
fn an_image_without_the_bit_never_heals_from_a_planted_row() {
    let h = healable(without_bit(), true);
    assert!(h.row.is_some(), "the planted row is there");
    let damaged = h.flipped(1);
    let (_, v) = open_on(damaged.clone(), false);
    let got = read_f(&v, h.data.len());
    assert!(matches!(got, Err(VfsError::Io(_))), "{got:?}");
    assert_eq!(v.healed_reads(), 0);

    // The control: the same row on an image with the bit heals.
    let h = healable(with_bit(), false);
    let (_, v) = open_on(h.flipped(1), false);
    assert!(read_f(&v, h.data.len()).unwrap() == h.data);
    assert_eq!(v.healed_reads(), 1);
}
