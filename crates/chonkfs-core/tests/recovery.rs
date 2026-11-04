//! Parity on the write side: every pack squeeze or repack stores gets one
//! `fs.recovery` row and one parity extent, written and dropped with the pack
//! (C3), never leaked or left behind (C-LEAK, I-DEFER), and an image without
//! the bit or at 0 % gets none of it. Backfill brings the packs of an upgraded
//! image up to that, and a pass with nothing to do changes nothing (I-IDLE).

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::io::ErrorKind;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use chonkfs_core::testing::{
    Fixture, chunk_rows, committed_sequence, fixture_configured, force_commit, has_recovery_table,
    image_space, is_bg_dirty, mappings, pack_rows, put_pack_row, put_recovery_bytes,
    put_recovery_row, recovery_row_for, recovery_rows, ref_problems, reopen, set_race_hook,
    verify_image,
};
use chonkfs_core::{CoreError, ManualClock, Progress, SqueezeOptions, SqueezeReport, Volume};
use chonkfs_format::{
    CREATE_FEATURES, Checksum, DATA_START, FeatureSet, HEADER_SIZE, Header, Level, Mapping,
    RO_COMPAT_RECOVERY, Settings, data_shards, pack_key, parity_shards,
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
    let f = fixture_configured(Settings::default(), without_bit());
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
