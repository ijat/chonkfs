//! What a store commit costs on a real file, next to plain-file controls.
//!
//! This is a measurement, not a regression test: it is `#[ignore]` and
//! needs `CHONKFS_MEASURE=1`, and it fails (rather than passing quietly) when
//! it can't produce a trustworthy number. It informs the durability decision
//! D17 (DECISIONS.md → Milestone 3): a commit costs at least two
//! `F_FULLFSYNC` barriers (`Store::commit`), and the question is how that
//! compares with an FSKit round trip.
//!
//! ```text
//! CHONKFS_MEASURE=1 cargo test -p chonkfs-store --test commit_cost -- --ignored --nocapture
//! ```
//!
//! Instruments (wall clock, `std::time::Instant`, per call, 200 rounds each,
//! in `std::env::temp_dir()`):
//! 1. one 4 KiB `Store::write_extent` plus `Store::commit` on a `FileBacking`;
//! 2. one 4 KiB `pwrite` plus `fcntl(F_FULLFSYNC)` on a plain file;
//! 3. control: one 4 KiB `pwrite` plus plain `fsync`.
//!
//! If (2) isn't clearly slower than (3), the volume doesn't honour
//! `F_FULLFSYNC` as a stronger barrier and the numbers mean nothing.

// only-on: unix: it compares F_FULLFSYNC with fsync and writes with pwrite (rustix, FileExt); Windows has one flush, FlushFileBuffers
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::fs::OpenOptions;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use chonkfs_store::{CreateOptions, FileBacking, Store};

const ROUNDS: usize = 200;
const PAYLOAD: usize = 4096;

struct Stats {
    median: Duration,
    p90: Duration,
    max: Duration,
}

fn stats(mut samples: Vec<Duration>) -> Stats {
    assert_eq!(samples.len(), ROUNDS);
    samples.sort();
    Stats {
        median: samples[ROUNDS / 2],
        p90: samples[ROUNDS * 9 / 10],
        max: samples[ROUNDS - 1],
    }
}

fn report(name: &str, s: &Stats) {
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    println!(
        "{name:<48} median {:>9.1} us   p90 {:>9.1} us   max {:>9.1} us",
        us(s.median),
        us(s.p90),
        us(s.max)
    );
}

fn full_barrier(file: &std::fs::File) {
    #[cfg(target_vendor = "apple")]
    rustix::fs::fcntl_fullfsync(file).unwrap();
    #[cfg(not(target_vendor = "apple"))]
    file.sync_all().unwrap();
}

/// `pwrite` + `sync` per round at a growing offset, like an appending writer.
fn pwrite_sync(path: &std::path::Path, sync: impl Fn(&std::fs::File)) -> Stats {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    let buf = vec![0xA5u8; PAYLOAD];
    let samples = (0..ROUNDS)
        .map(|i| {
            let t = Instant::now();
            file.write_all_at(&buf, (i * PAYLOAD) as u64).unwrap();
            sync(&file);
            t.elapsed()
        })
        .collect();
    stats(samples)
}

#[test]
#[ignore = "measurement; run with CHONKFS_MEASURE=1 -- --ignored"]
fn commit_cost() {
    assert!(
        std::env::var_os("CHONKFS_MEASURE").is_some(),
        "set CHONKFS_MEASURE=1 to run this measurement"
    );
    let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    println!("directory: {}", dir.path().display());

    let backing = FileBacking::create(&dir.path().join("a.chonk")).unwrap();
    let store = Store::create(backing, CreateOptions::default()).unwrap();
    let payload = vec![0x5Au8; PAYLOAD];
    let samples = (0..ROUNDS)
        .map(|_| {
            let t = Instant::now();
            store.write_extent(&payload).unwrap();
            store.commit(None).unwrap();
            t.elapsed()
        })
        .collect();
    let commit = stats(samples);

    let full = pwrite_sync(&dir.path().join("full"), full_barrier);
    let plain = pwrite_sync(&dir.path().join("plain"), |f| {
        rustix::fs::fsync(f).unwrap();
    });

    report("(1) write_extent 4 KiB + Store::commit", &commit);
    report("(2) pwrite 4 KiB + F_FULLFSYNC", &full);
    report("(3) control: pwrite 4 KiB + fsync", &plain);

    // F_FULLFSYNC must visibly cost more than fsync, or the instrument is
    // suspect (a volume that ignores the difference, or a failed call).
    assert!(
        full.median.as_secs_f64() > 1.5 * plain.median.as_secs_f64(),
        "F_FULLFSYNC median {:?} is not clearly slower than fsync {:?}: \
         don't quote the commit numbers",
        full.median,
        plain.median
    );
    assert!(
        commit.median > full.median,
        "a commit does at least two barriers plus writes; {:?} is not above one barrier {:?}",
        commit.median,
        full.median
    );
}
