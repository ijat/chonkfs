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
//! point, and a test that makes the writer be there: the gap after a
//! boundary commit (c2: the writer lands a transaction, the boundary is
//! repeated) and the flush (c3: the writer asks for the slot and must stay
//! blocked). The hooks wait for the writer (bounded, panicking on timeout)
//! instead of sleeping, so the overlap never depends on thread scheduling.
//! Releasing the slot early makes a writer land a one-phase commit that the
//! flush then captures, and the image needs repair.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use redb::{ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

const T: TableDefinition<u64, &[u8]> = TableDefinition::new("test");
/// Transactions the writer commits.
const TXNS: u64 = 4_000;
/// Store commits the committer makes.
const COMMITS: usize = 50;
/// Transactions the writer may commit while one store commit runs, plus the
/// couple a hook lets it start. `TXNS` leaves room for all of them, so the
/// writer never runs out before the last commit.
const WINDOW: u64 = 60;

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
        let read = meta.db().unwrap().begin_read().unwrap();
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

/// Longest a test waits for the writer or a hook before it calls the run
/// stuck. Generous: waits end as soon as the condition holds, and only a
/// broken run ever reaches it.
const PATIENCE: Duration = Duration::from_secs(5);

/// Spins until `cond` holds, or panics naming `what` after [`PATIENCE`].
fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < PATIENCE, "timed out waiting for {what}");
        thread::sleep(Duration::from_micros(20));
    }
}

/// Writer progress, shared with the committer and the hooks.
#[derive(Default)]
struct Progress {
    /// Transactions finished.
    done: AtomicU64,
    /// Transactions started (the writer is about to ask for the slot).
    started: AtomicU64,
    /// How far the writer may go.
    allowed: AtomicU64,
    /// Set by the committer before each commit; (c2)'s hook consumes it.
    armed: AtomicBool,
}

impl Progress {
    /// Lets the writer start one more transaction, then waits until it has
    /// started it (it is about to ask for the slot, or has it). Returns that
    /// transaction's number, counted from 1 like `started` and `done`.
    ///
    /// Counted from `started`, not `done`: a transaction already started
    /// may have committed inside redb (before what the caller is checking)
    /// without being counted done yet. The one this waits for started after
    /// the call, so it began after whatever the caller just did.
    fn wait_for_writer(&self, what: &str) -> u64 {
        let started = self.started.load(Ordering::Acquire);
        self.allowed.fetch_max(started + 1, Ordering::AcqRel);
        wait_until(what, || self.started.load(Ordering::Acquire) > started);
        started + 1
    }
}

/// Where a run forces the writer in, instead of leaving it to scheduling.
#[derive(Clone, Copy, PartialEq)]
enum Force {
    /// Nowhere: the writer runs freely while the commits go on.
    Nothing,
    /// In the gap after a commit's first boundary commit: the writer lands a
    /// whole transaction there, so the commit has to repeat the boundary.
    GapAfterBoundary,
    /// While the pages are flushed: the writer asks for the slot and has to
    /// stay blocked until the commit is done.
    Flush,
}

/// Runs the race and returns how many commits repeated the boundary.
fn race(force: Force) -> usize {
    let disk = SimDisk::new();
    let store = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
    let mut meta = Meta::create(store).unwrap();
    let progress = Arc::new(Progress::default());
    {
        let progress = progress.clone();
        meta.set_race_hook(move |at| match (force, at) {
            (Force::GapAfterBoundary, "meta:after-boundary") => {
                // Once per commit: a hook that kept feeding the writer could
                // keep the commit retrying until the writer's window ends.
                if progress.armed.swap(false, Ordering::AcqRel) {
                    let txn = progress.wait_for_writer("the writer to ask for the slot (gap)");
                    // The slot is free: the writer takes it and finishes.
                    wait_until("the writer to finish in the gap", || {
                        progress.done.load(Ordering::Acquire) >= txn
                    });
                }
            }
            (Force::Flush, "meta:before-flush") => {
                // The slot is held here, so only a transaction that
                // committed before it was taken, and isn't counted yet, may
                // still be counted: at most one more than now.
                let done = progress.done.load(Ordering::Acquire);
                // Room for two more: a writer that isn't blocked shows.
                progress.allowed.fetch_max(done + 3, Ordering::AcqRel);
                wait_until("the writer to ask for the slot (flush)", || {
                    progress.started.load(Ordering::Acquire) > done
                });
                // Time for a writer that isn't blocked to finish.
                thread::sleep(Duration::from_micros(500));
                assert!(
                    progress.done.load(Ordering::Acquire) <= done + 1,
                    "the writer finished a transaction while the flush held the slot"
                );
            }
            _ => {}
        });
    }
    let Progress {
        done,
        started,
        allowed,
        armed,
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
            // The writer is held between commits and let go for one commit's
            // worth of transactions. The commit starts only once it has
            // finished one, so there is always something to publish, and the
            // rest of its window runs beside the commit.
            // Counted from `started` (see `wait_for_writer`): the transaction
            // waited for began after the last commit, so it is new.
            let floor = started.load(Ordering::Acquire);
            let finished = done.load(Ordering::Acquire);
            allowed.store(TXNS.min(finished + WINDOW), Ordering::Release);
            wait_until("the writer to finish a transaction", || {
                done.load(Ordering::Acquire) > floor
            });
            let before = done.load(Ordering::Acquire);
            let started_before = started.load(Ordering::Acquire);
            let boundaries = meta.boundaries();
            armed.store(true, Ordering::Release);
            meta.commit().unwrap();
            let after = done.load(Ordering::Acquire);
            allowed.store(after, Ordering::Release);
            // Only reported: without a hook, whether the writer gets in
            // during a commit is up to the scheduler.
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
        (raced, retried)
    });
    eprintln!(
        "{raced} of {COMMITS} commits had the writer start a transaction, \
         {retried} repeated the boundary"
    );
    assert_eq!(done.load(Ordering::Acquire), TXNS);
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    assert_eq!(committed_rows(disk.image()), TXNS, "close lost rows");
    retried
}

/// (c1) Natural timing: a writer running beside the commits.
#[test]
fn commits_racing_a_writer_capture_a_prefix() {
    race(Force::Nothing);
}

/// (c2) A writer's whole transaction lands in the gap after a boundary
/// commit, in every commit, so `Meta::commit` must make another boundary
/// before it flushes.
#[test]
fn commits_retry_the_boundary_when_a_writer_slips_in() {
    assert_eq!(
        race(Force::GapAfterBoundary),
        COMMITS,
        "a commit didn't repeat the boundary"
    );
}

/// (c3) A writer wants the slot while the pages are flushed, in every
/// commit, so `Meta::commit` must still hold it then: the writer stays
/// blocked (asserted in the hook), and the flush captures the boundary.
#[test]
fn commits_hold_the_writer_slot_through_the_flush() {
    race(Force::Flush);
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
