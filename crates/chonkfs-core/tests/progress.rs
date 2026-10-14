//! Live progress and status: what squeeze, compact and fsck publish for a
//! progress display, and what the background squeeze service reports about
//! itself. Background tests wait on polled conditions with a bound, never on
//! a fixed sleep.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chonkfs_core::testing::{background_stats, fixture_with, force_commit};
use chonkfs_core::{
    BackgroundSqueeze, BackgroundState, Progress, SqueezeOptions, Unit, Volume, fsck_with,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::{Filesystem, Ino};
use common::*;

const MIB: usize = 1 << 20;
const PATIENCE: Duration = Duration::from_secs(20);

fn file(v: &Volume, parent: Ino, name: &str, data: &[u8]) -> Ino {
    let ino = touch(v, parent, name);
    for (i, part) in data.chunks(MIB).enumerate() {
        put(v, ino, (i * MIB) as u64, part);
    }
    ino
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < PATIENCE, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn squeeze_publishes_its_running_report_and_ends_in_repacking() {
    let f = fixture_with(false, |_| {});
    let v = &f.vol;
    file(v, ROOT, "big", &text(1, 3 * MIB));
    file(v, ROOT, "small", &text(2, 5000));
    v.commit_now().unwrap();

    let progress = Arc::new(Progress::new());
    let report = v
        .squeeze(&SqueezeOptions {
            threads: 2,
            progress: Some(progress.clone()),
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert!(report.bytes_in > 0, "{report:?}");
    let s = progress.snapshot();
    assert_eq!((s.phase, s.unit), ("repacking", Unit::Bytes));
    let published = s.squeeze.unwrap();
    assert_eq!(published.bytes_in, report.bytes_in);
    assert_eq!(published.bytes_stored, report.bytes_stored);
    assert_eq!(published.packs, report.packs);
}

#[test]
fn fsck_reports_every_byte_it_reads() {
    let f = fixture_with(false, |_| {});
    file(&f.vol, ROOT, "a", &noise(3, 300_000));
    force_commit(&f.vol);
    let (store, _) = Store::open(
        SimDisk::from_image(f.disk.image()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    let progress = Progress::new();
    let report = fsck_with(&mut meta, Some(&progress)).unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    let s = progress.snapshot();
    assert_eq!(s.phase, "reading data");
    let total = s.total.unwrap();
    // At least the file's data, and everything read is counted.
    assert!(total >= 300_000, "{total}");
    assert_eq!(s.done, total);
}

#[test]
fn compact_counts_its_passes() {
    let f = fixture_with(false, |o| o.pack_cache_bytes = 0);
    file(&f.vol, ROOT, "a", &text(4, 2 * MIB));
    f.vol.commit_now().unwrap();
    f.vol.squeeze(&SqueezeOptions::default()).unwrap();
    let progress = Progress::new();
    let report = f.vol.compact_with(Some(&progress)).unwrap();
    let s = progress.snapshot();
    assert_eq!((s.phase, s.unit), ("compacting", Unit::Items));
    assert_eq!(s.done, u64::from(report.passes));
    assert!(
        s.note
            .unwrap()
            .starts_with(&format!("pass {}", report.passes))
    );
}

#[test]
fn background_status_says_why_it_is_off() {
    let f = fixture_with(false, |_| {});
    assert_eq!(
        f.vol.background_squeeze().state,
        BackgroundState::Off("not started")
    );
    f.vol.init().unwrap();
    let s = f.vol.background_squeeze();
    assert_eq!(s.state, BackgroundState::Off("turned off for this mount"));
    assert_eq!((s.passes, s.config), (0, None));
    f.vol.destroy();
}

#[test]
fn background_status_follows_the_service() {
    let config = BackgroundSqueeze {
        idle: Duration::from_millis(30),
        cold_age: Duration::ZERO,
        threads: 2,
        pass_budget: 64 << 20,
    };
    let f = fixture_with(false, |o| o.background_squeeze = Some(config.clone()));
    let v = &f.vol;
    file(v, ROOT, "big", &text(5, 2 * MIB));
    v.commit_now().unwrap();
    v.init().unwrap();

    wait_until("a committed pass", || background_stats(v).commits == 1);
    let s = v.background_squeeze();
    assert_eq!(s.config, Some(config));
    assert!(s.passes >= 1 && s.commits == 1, "{s:?}");
    assert!(s.totals.bytes_in >= 2 * MIB as u64, "{s:?}");
    assert!(s.totals.bytes_stored > 0, "{s:?}");
    assert!(s.since_last_pass.is_some(), "{s:?}");
    assert!(
        matches!(
            s.state,
            BackgroundState::Waiting { .. } | BackgroundState::Running
        ),
        "{s:?}"
    );

    // The next pass waits for `idle` after the latest request, and at least
    // the service's minimum gap (100 ms) after the last pass.
    v.getattr(ROOT, None).unwrap();
    let s = v.background_squeeze();
    if let BackgroundState::Waiting { ready_in } = s.state {
        assert!(ready_in <= Duration::from_millis(100), "{s:?}");
    }
    assert!(s.idle_for < Duration::from_secs(5), "{s:?}");
    v.destroy();
}

#[test]
fn a_position_names_the_last_commit_and_the_data_end() {
    let f = fixture_with(false, |_| {});
    let (seq, end) = f.vol.image_position().unwrap();
    file(&f.vol, ROOT, "a", &noise(6, 200_000));
    f.vol.commit_now().unwrap();
    let (seq2, end2) = f.vol.image_position().unwrap();
    assert_eq!(seq2, seq + 1);
    assert!(end2 > end, "{end} -> {end2}");
}
