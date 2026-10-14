//! Store commits racing a writer (I-CAPTURE, I-COVER).
//!
//! One thread commits single-row write transactions (one-phase inside redb,
//! no allocator state) while another calls [`Meta::commit`] over and over;
//! a transaction may run right up to a commit, or land in the gap after a
//! boundary commit, which `Meta::commit` must then repeat. After every
//! commit, a copy of the image must open without redb repair, hold a prefix
//! of the writer's rows, and hold every row whose transaction finished
//! before the commit began.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use redb::{ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

const T: TableDefinition<u64, &[u8]> = TableDefinition::new("test");
/// Transactions the writer commits.
const TXNS: u64 = 3_000;
/// Store commits the committer makes.
const COMMITS: usize = 50;

fn value(key: u64) -> Vec<u8> {
    vec![key as u8; (key as usize * 37) % 2000]
}

/// Opens a copy of the image and returns how many rows it holds, checking
/// they are exactly keys `0..n` with their values, and that redb needed no
/// repair.
fn committed_rows(image: Vec<u8>) -> u64 {
    let (store, _) = Store::open(SimDisk::from_image(image), OpenOptions::default()).unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open(), "redb needed repair");
    let n = {
        let read = meta.db().begin_read().unwrap();
        match read.open_table(T) {
            Ok(t) => {
                let n = t.len().unwrap();
                for (i, row) in t.iter().unwrap().enumerate() {
                    let (k, v) = row.unwrap();
                    assert_eq!(k.value(), i as u64, "rows aren't a prefix");
                    assert!(v.value() == value(i as u64).as_slice(), "row {i} differs");
                }
                n
            }
            Err(redb::TableError::TableDoesNotExist(_)) => 0,
            Err(e) => panic!("{e}"),
        }
    };
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    n
}

/// Lifts the writer's limit when dropped.
struct Unblock<'a>(&'a AtomicU64);

impl Drop for Unblock<'_> {
    fn drop(&mut self) {
        self.0.store(u64::MAX, Ordering::Release);
    }
}

/// Runs the race; `gap` widens the window between a boundary commit and the
/// writer slot `Meta::commit` takes next. Returns how many commits retried
/// the boundary (made more than one).
fn race(gap: Option<Duration>) -> usize {
    let disk = SimDisk::new();
    let store = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
    let mut meta = Meta::create(store).unwrap();
    if let Some(gap) = gap {
        meta.set_race_hook(move |_| thread::sleep(gap));
    }
    let per = TXNS / COMMITS as u64;
    // Transactions finished, and how far the writer may go: it stays at
    // most two windows ahead, so every commit races a running writer
    // without the committer's checks falling far behind.
    let done = AtomicU64::new(0);
    let allowed = AtomicU64::new(0);
    let retried = thread::scope(|s| {
        let writer = s.spawn(|| {
            for key in 0..TXNS {
                while key >= allowed.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                let txn = meta.begin_write().unwrap();
                txn.open_table(T)
                    .unwrap()
                    .insert(key, value(key).as_slice())
                    .unwrap();
                txn.commit().unwrap();
                done.store(key + 1, Ordering::Release);
            }
        });
        // If a check below panics, let the writer finish so the scope can
        // join it and report the panic.
        let _unblock = Unblock(&allowed);
        let (mut raced, mut retried) = (0, 0);
        for i in 0..COMMITS as u64 {
            allowed.store(TXNS.min((i + 2) * per), Ordering::Release);
            while done.load(Ordering::Acquire) < (i + 1) * per {
                assert!(!writer.is_finished(), "writer stopped early");
                thread::yield_now();
            }
            let before = done.load(Ordering::Acquire);
            let boundaries = meta.boundaries();
            meta.commit().unwrap();
            let after = done.load(Ordering::Acquire);
            raced += usize::from(after > before);
            // A commit makes no boundary when nothing began since the last
            // one, one normally, and another for every writer that slipped
            // in after one.
            retried += usize::from(meta.boundaries() - boundaries > 1);
            let rows = committed_rows(disk.image());
            assert!(
                rows >= before,
                "commit lost rows: {rows} committed, {before} finished before it"
            );
            // The writer counts a transaction just after its commit
            // returns, so one may be in but not yet counted.
            assert!(
                rows <= after + 1,
                "commit has rows not yet begun: {rows} > {after} + 1"
            );
        }
        eprintln!(
            "{raced} of {COMMITS} commits overlapped a writer transaction, \
             {retried} retried the boundary"
        );
        // A run where the writer never got in during a commit tests nothing.
        assert!(raced > 0, "no commit raced the writer");
        retried
    });
    assert_eq!(done.load(Ordering::Acquire), TXNS);
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    assert_eq!(committed_rows(disk.image()), TXNS, "close lost rows");
    retried
}

/// (c1) Default timing.
#[test]
fn commits_racing_a_writer_capture_a_prefix() {
    race(None);
}

/// (c2) A writer's commit lands in the gap after a boundary commit, so
/// `Meta::commit` must make another boundary before it flushes.
#[test]
fn commits_retry_the_boundary_when_a_writer_slips_in() {
    // A run without a retry tests nothing.
    assert!(
        race(Some(Duration::from_micros(150))) > 0,
        "no commit retried"
    );
}
