//! Store commits racing a writer (I-CAPTURE, I-COVER).
//!
//! One thread commits single-row write transactions (one-phase inside redb,
//! no allocator state) while another calls [`Meta::commit`] over and over;
//! a transaction may run right up to a commit, or land in the gap after a
//! boundary commit, which `Meta::commit` must then repeat. After every
//! commit, a copy of the image must open without redb repair, hold a prefix
//! of the writer's rows, and hold every row whose transaction finished
//! before the commit began.
//!
//! Every window in which `Meta` must hold redb's writer slot has a race-hook
//! point, and a test that sleeps there with a writer waiting: the gap after
//! a boundary commit (c2: the boundary is repeated) and the flush (c3: the
//! slot is held until the flush is done). Releasing the slot early makes a
//! writer land a one-phase commit that the flush then captures, and the
//! image needs repair.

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
/// Transactions the writer may commit while one store commit runs.
const WINDOW: u64 = TXNS / COMMITS as u64;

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

/// Writer progress shared with the hooks.
#[derive(Default)]
struct Progress {
    /// Transactions finished.
    done: AtomicU64,
    /// Transactions started (the writer is about to ask for the slot).
    started: AtomicU64,
    /// How far the writer may go.
    allowed: AtomicU64,
}

/// Where a race sleeps, and for how long.
type Widen = (&'static str, Duration);

/// What a run saw.
struct Outcome {
    /// Commits that retried the boundary.
    retried: usize,
    /// Times the hook woke to find the writer waiting inside a transaction.
    contended: usize,
}

/// Runs the race; `widen` makes the hook sleep at one point of
/// `Meta::commit`, widening that window.
fn race(widen: Option<Widen>) -> Outcome {
    let disk = SimDisk::new();
    let store = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
    let mut meta = Meta::create(store).unwrap();
    let progress = Arc::new(Progress::default());
    let contended = Arc::new(AtomicU64::new(0));
    if let Some((point, gap)) = widen {
        let (progress, contended) = (progress.clone(), contended.clone());
        meta.set_race_hook(move |at| {
            if at == point {
                thread::sleep(gap);
                // A writer that started a transaction and hasn't finished it
                // after the gap is waiting for the slot.
                if progress.started.load(Ordering::Acquire) > progress.done.load(Ordering::Acquire)
                {
                    contended.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    }
    let Progress {
        done,
        started,
        allowed,
    } = &*progress;
    let (raced, retried) = thread::scope(|s| {
        let writer = s.spawn(|| {
            for key in 0..TXNS {
                while key >= allowed.load(Ordering::Acquire) {
                    thread::yield_now();
                }
                started.store(key + 1, Ordering::Release);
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
        let _unblock = Unblock(allowed);
        let (mut raced, mut retried) = (0, 0);
        for _ in 0..COMMITS {
            assert!(!writer.is_finished(), "writer stopped early");
            // The writer is held between commits and let go as one starts,
            // for a window of transactions that outlasts the commit, so every
            // commit races a running writer.
            let before = done.load(Ordering::Acquire);
            let started_before = started.load(Ordering::Acquire);
            allowed.store(TXNS.min(before + WINDOW), Ordering::Release);
            let boundaries = meta.boundaries();
            meta.commit().unwrap();
            let after = done.load(Ordering::Acquire);
            allowed.store(after, Ordering::Release);
            // The writer asked for the slot during the commit.
            raced += usize::from(started.load(Ordering::Acquire) > started_before);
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
        // A run where the writer never got in during a commit tests nothing.
        assert!(raced > 0, "no commit raced the writer");
        (raced, retried)
    });
    let contended = contended.load(Ordering::Relaxed) as usize;
    eprintln!(
        "{raced} of {COMMITS} commits had the writer start a transaction, \
         {retried} retried the boundary, the writer waited in {contended} hook calls"
    );
    assert_eq!(done.load(Ordering::Acquire), TXNS);
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    assert_eq!(committed_rows(disk.image()), TXNS, "close lost rows");
    Outcome { retried, contended }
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
    let out = race(Some(("meta:after-boundary", Duration::from_micros(150))));
    assert!(out.retried > 0, "no commit retried");
}

/// (c3) A writer wants the slot while the pages are flushed, so `Meta::commit`
/// must still hold it then: the writer waits, and the flush captures the
/// boundary.
#[test]
fn commits_hold_the_writer_slot_through_the_flush() {
    let out = race(Some(("meta:before-flush", Duration::from_micros(500))));
    // A run where no writer waited at the hook tests nothing.
    assert!(out.contended > 0, "no writer waited for the slot");
}

/// After an open that repaired redb, the first commit makes a boundary even
/// with nothing begun: the flushed repair commit has no allocator state.
#[test]
fn first_commit_after_a_repaired_open_makes_a_boundary() {
    let disk = SimDisk::new();
    let store = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
    let meta = Meta::create(store).unwrap();
    let txn = meta.begin_write().unwrap();
    txn.open_table(T)
        .unwrap()
        .insert(0, value(0).as_slice())
        .unwrap();
    txn.commit().unwrap();
    // The image holds a one-phase commit: redb has to repair it.
    meta.commit_without_boundary().unwrap();
    let image = disk.image();
    drop(meta);

    let repaired_disk = SimDisk::from_image(image);
    let opts = OpenOptions {
        writable: true,
        ..OpenOptions::default()
    };
    let (store, _) = Store::open(repaired_disk.clone(), opts).unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    assert!(meta.repaired_on_open(), "the image should need repair");
    // Nothing begun since the open, yet this must make a boundary.
    meta.commit().unwrap();
    assert_eq!(meta.boundaries(), 1, "no boundary after a repaired open");
    assert_eq!(committed_rows(repaired_disk.image()), 1);
}
