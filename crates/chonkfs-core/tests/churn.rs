//! Growth under rewrites: a file rewritten in place between timer commits.
//! The instrument measures, per commit window, how much of the space the
//! window freed was born in that same window (allocated after the previous
//! commit, so no root ever referenced it) and how big the image gets. It runs
//! through `Volume` on a `SimDisk`, with no mount and no background committer;
//! `commit_now` is the timer's path.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use chonkfs_core::Volume;
use chonkfs_core::testing::{committed_sequence, fixture_with, read_pin};
use chonkfs_format::{AllocState, BLOCK_SIZE};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::Ino;
use common::*;

const KIB: usize = 1 << 10;
/// Size of the churned file.
const F: usize = 256 * KIB;
/// One write call: a file block (`FILE_BLOCK` in `data.rs`).
const WRITE: usize = 64 * KIB;
/// Windows of the measured run.
const W: usize = 24;
/// Rewrites of the whole file per window.
const R: usize = 8;

/// What a committed image says about its allocator.
struct Snap {
    seq: u64,
    state: AllocState,
    data_end: u64,
    image_bytes: u64,
}

/// Opens a copy of the committed image read-only and reads its allocator.
fn snap(disk: &SimDisk) -> Snap {
    let image = disk.image();
    let image_bytes = image.len() as u64;
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    Snap {
        seq: store.header().unwrap().sequence,
        state: store.alloc_state().unwrap(),
        data_end: store.data_end().unwrap(),
        image_bytes,
    }
}

/// What one window freed, by where it was born.
#[derive(Debug, Default, Clone, Copy)]
struct Freed {
    /// Blocks allocated after the previous commit: no root references them.
    fresh: u64,
    /// Blocks an earlier commit already made durable.
    committed: u64,
}

impl Freed {
    fn total(self) -> u64 {
        self.fresh + self.committed
    }

    fn share(self) -> f64 {
        if self.total() == 0 {
            0.0
        } else {
            self.fresh as f64 / self.total() as f64
        }
    }
}

/// Whether the block at `at` was allocated after the commit `prev` made: it
/// lies in a gap that commit listed as free, or at or above its data end.
fn born_since(prev: &Snap, at: u64) -> bool {
    at >= prev.data_end
        || prev
            .state
            .free
            .iter()
            .any(|g| g.offset <= at && at < g.offset + g.len)
}

/// Classifies the frees the commit `now` queued, against the commit `prev`
/// before it. Only extents of exactly one file block count: metadata copies
/// are smaller, so the numbers are about file data.
fn classify(prev: &Snap, now: &Snap) -> Freed {
    let mut out = Freed::default();
    for p in now.state.pending.iter().filter(|p| p.freed_in == now.seq) {
        if p.range.len != WRITE as u64 {
            continue;
        }
        for at in (p.range.offset..p.range.offset + p.range.len).step_by(BLOCK_SIZE as usize) {
            if born_since(prev, at) {
                out.fresh += 1;
            } else {
                out.committed += 1;
            }
        }
    }
    out
}

/// One full rewrite of `ino` in `WRITE`-byte calls; `seed` makes every block
/// of every rewrite differ (no dedup, no compression).
fn rewrite(v: &Volume, ino: Ino, seed: u64) {
    for (i, off) in (0..F).step_by(WRITE).enumerate() {
        put(v, ino, off as u64, &noise(seed * 64 + i as u64, WRITE));
    }
}

struct Run {
    /// Image bytes after each window's commit.
    image: Vec<u64>,
    /// What each window freed.
    freed: Vec<Freed>,
}

/// `windows` windows of `rewrites` rewrites, each closed by `commit_now`.
fn churn(windows: usize, rewrites: usize) -> Run {
    churn_pinned(windows, rewrites, false)
}

/// [`churn`], optionally with a read pin held across each window: taken
/// after the commit that opens it, dropped after the commit that closes it.
/// Every fresh free then waits in limbo and is written as pending of the
/// closing commit, as today's allocator queued every free.
fn churn_pinned(windows: usize, rewrites: usize, pinned: bool) -> Run {
    let f = fixture_with(false, |o| o.pack_cache_bytes = 0);
    let v = &f.vol;
    let ino = touch(v, ROOT, "churned");
    rewrite(v, ino, 0);
    v.commit_now().unwrap();
    let mut prev = snap(&f.disk);
    assert_eq!(prev.seq, committed_sequence(v));
    let mut seed = 1;
    let mut run = Run {
        image: Vec::new(),
        freed: Vec::new(),
    };
    for _ in 0..windows {
        let pin = pinned.then(|| read_pin(v));
        for _ in 0..rewrites {
            rewrite(v, ino, seed);
            seed += 1;
        }
        v.commit_now().unwrap();
        drop(pin);
        let now = snap(&f.disk);
        assert_eq!(now.seq, prev.seq + 1, "one commit per window");
        run.freed.push(classify(&prev, &now));
        run.image.push(now.image_bytes);
        prev = now;
    }
    run
}

fn report(what: &str, run: &Run) {
    println!("{what}: window  image_bytes  freed_blocks  fresh_born  committed_born  share");
    for (i, (img, fr)) in run.image.iter().zip(&run.freed).enumerate() {
        println!(
            "{what}: {i:>5}  {img:>11}  {:>12}  {:>10}  {:>14}  {:.3}",
            fr.total(),
            fr.fresh,
            fr.committed,
            fr.share()
        );
    }
}

#[test]
fn a_commit_after_every_rewrite_frees_nothing_fresh() {
    let run = churn(6, 1);
    report("R=1", &run);
    for (i, fr) in run.freed.iter().enumerate() {
        assert!(fr.total() > 0, "window {i} freed file blocks");
        assert_eq!(fr.fresh, 0, "window {i}: {fr:?}");
    }
}

/// The fix at the instrument's level: of 3 rewrites per window, the second
/// and third free blocks the window itself wrote, which go straight back to
/// the free map. Only the first rewrite's frees, of the committed copy, wait
/// for the ring.
#[test]
fn three_rewrites_per_window_queue_only_the_committed_copy() {
    let run = churn(6, 3);
    report("R=3", &run);
    for (i, fr) in run.freed.iter().enumerate() {
        let blocks = (F / BLOCK_SIZE as usize) as u64;
        assert_eq!(fr.total(), blocks, "window {i}: {fr:?}");
        assert_eq!(fr.fresh, 0, "window {i}: {fr:?}");
    }
}

/// Known answer that keeps the classifier checked: with a read pin held
/// across each window, the fresh frees wait in limbo and are written as
/// pending of the commit that closes the window, so the window's pending
/// list is what today's allocator queued, and exactly 2/3 of it is
/// fresh-born. This is also the limbo-to-pending path at core level.
#[test]
fn three_rewrites_under_a_pin_free_two_thirds_fresh() {
    let run = churn_pinned(6, 3, true);
    report("R=3 pinned", &run);
    for (i, fr) in run.freed.iter().enumerate() {
        let blocks = (F / BLOCK_SIZE as usize) as u64;
        assert_eq!(fr.total(), 3 * blocks, "window {i}: {fr:?}");
        assert_eq!(fr.fresh * 3, fr.total() * 2, "window {i}: {fr:?}");
    }
}

#[test]
fn growth_and_fresh_share_of_the_measured_run() {
    let run = churn(W, R);
    report(&format!("W={W},R={R}"), &run);
    let fresh: u64 = run.freed.iter().map(|f| f.fresh).sum();
    let total: u64 = run.freed.iter().map(|f| f.total()).sum();
    let share = fresh as f64 / total as f64;
    let written = (W * R * F) as u64;
    let image = *run.image.last().unwrap();
    println!(
        "W={W},R={R}: fresh-born share {share:.4} ({fresh} of {total} blocks), image {image} for {written} written"
    );
    // Window sums: what the instrument says is internally consistent.
    for (i, fr) in run.freed.iter().enumerate() {
        assert_eq!(fr.fresh + fr.committed, fr.total(), "window {i}");
    }
    assert!(total > 0, "the run freed file blocks");
}
