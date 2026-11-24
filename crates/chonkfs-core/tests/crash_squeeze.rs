//! Power loss at every write and sync of every M4 operation: squeeze (two
//! threads, one commit or several), a pass that repacks, a pass that backfills
//! parity, a relocation pass, `drop_history`, `compact` (also of an image
//! upgraded to compressed metadata, which rewrites its raw blocks compressed,
//! and of one whose parity moves), and writes, truncates and unlinks into
//! packed files. Images get `compressed-meta`
//! as `create` makes them, so every flush stores compressed blocks.
//!
//! Each scenario starts from a closed base image, opens it writable on a
//! `SimDisk`, and cuts power at the n-th mutating call of the operation (D21:
//! crash tests never crash a mounted daemon). Every image the cut can leave
//! behind must:
//! - open read-only and writable, with fsck clean and refcounts exact
//!   (`ref_problems`);
//! - show exactly the tree of one commit boundary: squeeze, repack, relocation
//!   and compaction change no file, so for them that is the base tree; user
//!   operations follow the one-commit-boundary rule of `crash.rs`;
//! - hold every root still in its ring (an older root may only ever show a
//!   state the image has been in): each opens, passes fsck, reads back (step
//!   3b: a root's extents must survive the freeing and the trimming that
//!   follow it);
//! - accept more work: a squeeze pass over the recovered volume changes
//!   nothing visible, and new files commit.
//!
//! Default runs sample crash points and images to stay near a minute;
//! `CHONKFS_FULL_CRASH=1` checks every one. The harness itself is checked
//! against broken variants at the bottom (a squeeze that lets replaced
//! extents be reused before its commit, an older root with damaged data).

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::any::Any;
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use chonkfs_core::testing::{
    Fixture, drop_history, fixture, fixture_configured, fixture_featured, force_commit, mappings,
    orphans, pack_file_as, pack_rows, recovery_rows, ref_problems, reopen, set_race_hook,
    try_force_commit, verify_image,
};
use chonkfs_core::{ManualClock, SqueezeOptions, Volume, fsck};
use chonkfs_format::{
    CREATE_FEATURES, CodecId, FeatureSet, INCOMPAT_PACKED, Level, Mapping, RO_COMPAT_RECOVERY,
    ROOT_RING_LEN, Settings,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{Backing, OpenOptions, Store};
use chonkfs_vfs::{Filesystem, Ino, SetAttr, VfsError};
use common::*;

const MIB: usize = 1 << 20;
/// Crash points and images per point a default run checks, per scenario.
const SAMPLED_POINTS: u64 = 64;
const SAMPLED_IMAGES: usize = 12;

fn full() -> bool {
    std::env::var_os("CHONKFS_FULL_CRASH").is_some()
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(chonkfs_core::testing::START))
}

// ---- scenarios ----

/// What an operation sees besides its volume.
struct Ctx<'a> {
    disk: &'a Arc<SimDisk>,
    /// A clean run records the tree after every round the operation commits.
    states: Option<&'a mut Vec<Tree>>,
}

impl Ctx<'_> {
    /// The operation finished a round and its commit returned.
    fn round(&mut self, vol: &Volume) {
        if let Some(s) = self.states.as_deref_mut() {
            s.push(snapshot(vol));
        }
    }
}

/// The operation under test. Returns how many rounds committed (0 for
/// operations that change no file).
type OpFn = dyn Fn(Volume, &mut Ctx<'_>) -> usize + Sync;

struct Scenario {
    name: &'static str,
    /// The closed base image the operation starts from.
    base: Vec<u8>,
    /// `states[0]` is the base tree; a clean run of a rolling scenario adds
    /// the tree after each round.
    states: Vec<Tree>,
    /// Trees a root in the ring may show: everything the image has been.
    known: Vec<Tree>,
    /// Whether the operation changes files, round by round (else only
    /// `states[0]` is acceptable).
    rolling: bool,
    /// Mutating calls the operation makes on a clean run.
    total: u64,
}

impl Scenario {
    /// Builds the base image with `setup`, then runs `op` once without a
    /// crash to learn its length and (if `rolling`) its states.
    fn new(
        name: &'static str,
        rolling: bool,
        setup: impl FnOnce(&Volume, &mut Vec<Tree>),
        op: &OpFn,
    ) -> Self {
        Self::on(name, rolling, fixture(false), |img| img, setup, op)
    }

    /// Like [`new`](Self::new), on `f` instead of a new image, with
    /// `finish` applied to the base image (an upgrade, say) before anything
    /// runs on it.
    fn on(
        name: &'static str,
        rolling: bool,
        f: Fixture,
        finish: impl FnOnce(Vec<u8>) -> Vec<u8>,
        setup: impl FnOnce(&Volume, &mut Vec<Tree>),
        op: &OpFn,
    ) -> Self {
        let mut known = vec![snapshot(&f.vol)];
        setup(&f.vol, &mut known);
        f.vol.commit_now().unwrap();
        let tree = snapshot(&f.vol);
        known.push(tree.clone());
        // Not closed: the base is the image of a committed volume, as a
        // crash or a copy leaves it (a close would also rewrite metadata at
        // the top of the file, where it blocks trimming).
        let mut sc = Self {
            name,
            base: finish(f.disk.image()),
            states: vec![tree],
            known,
            rolling,
            total: 0,
        };
        let mut states = std::mem::take(&mut sc.states);
        let (disk, progress, total) = sc.run(None, op, Some(&mut states));
        assert!(!disk.crashed());
        sc.total = total;
        sc.states = states;
        if rolling {
            assert_eq!(progress, sc.states.len() - 1, "{name}: every round commits");
            assert!(
                sc.states.windows(2).all(|w| w[0] != w[1]),
                "{name}: every round must change the tree"
            );
            sc.known.extend(sc.states.iter().cloned());
        } else {
            assert_eq!(progress, 0);
        }
        // The finished image is itself a crash image, with nothing in flight.
        check_image(&disk.image(), progress, &sc);
        assert!(total > 20, "{name}: too small to be interesting: {total}");
        sc
    }

    /// Opens the base writable and runs `op` on it, cutting power at the
    /// `crash`-th mutating call after the open. Returns the disk, the rounds
    /// that committed, and the calls the operation made.
    fn run(
        &self,
        crash: Option<u64>,
        op: &OpFn,
        states: Option<&mut Vec<Tree>>,
    ) -> (Arc<SimDisk>, usize, u64) {
        let (disk, vol) = reopen(self.base.clone(), &clock());
        let start = disk.ops();
        if let Some(n) = crash {
            disk.crash_at(start + n);
        }
        let progress = op(
            vol,
            &mut Ctx {
                disk: &disk,
                states,
            },
        );
        let used = disk.ops() - start;
        (disk, progress, used)
    }

    /// The trees an opened newest root may show after `progress` rounds.
    fn allowed(&self, progress: usize) -> Vec<&Tree> {
        if self.rolling {
            let last = (progress + 1).min(self.states.len() - 1);
            vec![&self.states[progress], &self.states[last]]
        } else {
            vec![&self.states[0]]
        }
    }
}

fn panic_text(e: &(dyn Any + Send)) -> String {
    e.downcast_ref::<String>()
        .cloned()
        .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "panic".into())
}

/// What a sweep checked and found.
#[derive(Default)]
struct Sweep {
    failures: Vec<String>,
    images: usize,
    /// Lengths of the root rings the images held.
    rings: BTreeSet<usize>,
    /// Images whose newest root was the earlier / the later allowed state.
    stayed: usize,
    advanced: usize,
}

/// Cuts power at sampled (or all) points of `op` and checks every image.
fn explore(sc: &Scenario, op: &OpFn, points: u64) -> Sweep {
    let stride = if full() {
        1
    } else {
        (sc.total / points).max(1)
    };
    let cuts: Vec<u64> = (0..sc.total).filter(|n| n % stride == 0).collect();
    let next = AtomicUsize::new(0);
    let sweep = Mutex::new(Sweep::default());
    // Each crash point holds ~3 images per unsynced write in memory.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&n) = cuts.get(i) else { break };
                    let (disk, progress, _) = sc.run(Some(n), op, None);
                    let mut all = disk.crash_images();
                    if !full() && all.len() > SAMPLED_IMAGES {
                        // Evenly spread, always the first and the last.
                        let len = all.len();
                        all = (0..SAMPLED_IMAGES)
                            .map(|k| std::mem::take(&mut all[k * (len - 1) / (SAMPLED_IMAGES - 1)]))
                            .collect();
                    }
                    for img in all {
                        let checked =
                            catch_unwind(AssertUnwindSafe(|| check_image(&img, progress, sc)));
                        let mut sweep = sweep.lock().unwrap();
                        sweep.images += 1;
                        match checked {
                            Ok(seen) => {
                                sweep.rings.insert(seen.ring);
                                if seen.newest == 0 {
                                    sweep.stayed += 1;
                                } else {
                                    sweep.advanced += 1;
                                }
                            }
                            Err(e) => sweep.failures.push(format!(
                                "{}: power cut at call {n} (after {progress} rounds): {}",
                                sc.name,
                                panic_text(&*e)
                            )),
                        }
                    }
                }
            });
        }
    });
    let sweep = sweep.into_inner().unwrap();
    eprintln!(
        "{}: checked {} crash images over {} of {} crash points (stride {stride}, {workers} workers); rings {:?}, newest root earlier/later state {}/{}, {} failed",
        sc.name,
        sweep.images,
        cuts.len(),
        sc.total,
        sweep.rings,
        sweep.stayed,
        sweep.advanced,
        sweep.failures.len()
    );
    sweep
}

fn assert_survives(sc: &Scenario, op: &OpFn) -> Sweep {
    assert_survives_at(sc, op, SAMPLED_POINTS)
}

/// [`assert_survives`] over `points` crash points (`sc.total` is every one).
fn assert_survives_at(sc: &Scenario, op: &OpFn, points: u64) -> Sweep {
    let sweep = explore(sc, op, points);
    assert!(
        sweep.failures.is_empty(),
        "{} of {} crash images failed; the first few:\n{:#?}",
        sweep.failures.len(),
        sweep.images,
        &sweep.failures[..sweep.failures.len().min(5)]
    );
    // The cuts must land on both sides of the commits, or the sweep proves
    // nothing about them.
    if sc.rolling {
        assert!(sweep.stayed > 0 && sweep.advanced > 0, "one side only");
    }
    sweep
}

// ---- the checks ----

fn is_one_of(tree: &Tree, set: &[&Tree]) -> bool {
    set.contains(&tree)
}

/// Every root of the ring opens and passes fsck, with refcounts exact; the
/// newest shows one of `allowed`, an older one a tree the image has had.
fn check_roots(img: &[u8], allowed: &[&Tree], sc: &Scenario) -> Seen {
    let known: Vec<&Tree> = sc.known.iter().collect();
    check_ring(
        &|rollback| {
            Store::open(
                SimDisk::from_image(img.to_vec()),
                OpenOptions {
                    writable: false,
                    rollback,
                },
            )
            .map(|(store, _)| store)
        },
        allowed,
        &known,
    )
}

/// A writable open recovers, shows the same tree, and carries on: a squeeze
/// pass over it changes nothing visible, new work commits, the image stays
/// clean.
fn check_recovery(img: &[u8], allowed: &[&Tree]) {
    let (disk, vol) = reopen(img.to_vec(), &clock());
    assert!(orphans(&vol).is_empty(), "orphans survive a writable open");
    let tree = snapshot(&vol);
    assert!(is_one_of(&tree, allowed), "recovery changed the tree");
    vol.commit_now().unwrap();
    let problems = ref_problems(&vol);
    assert!(problems.is_empty(), "recovered: refcounts: {problems:#?}");
    let r = verify_image(disk.image());
    assert!(r.is_ok(), "fsck after recovery: {:#?}", r.problems);

    let report = vol
        .squeeze(&SqueezeOptions {
            threads: 1,
            level: Some(Level::None),
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert_eq!(snapshot(&vol), tree, "squeeze changed a file: {report:?}");
    vol.commit_now().unwrap();
    let r = verify_image(disk.image());
    assert!(r.is_ok(), "fsck after a squeeze: {:#?}", r.problems);

    let dir = mkdir(&vol, ROOT, "after-crash");
    file_with(&vol, dir, "new", &pattern(9, 70_000));
    vol.commit_now().unwrap();
    let problems = ref_problems(&vol);
    assert!(problems.is_empty(), "after new work: {problems:#?}");
    vol.close().unwrap();
    let r = verify_image(disk.image());
    assert!(r.is_ok(), "fsck after a clean close: {:#?}", r.problems);
}

fn check_image(img: &[u8], progress: usize, sc: &Scenario) -> Seen {
    let allowed = sc.allowed(progress);
    let seen = check_roots(img, &allowed, sc);
    check_recovery(img, &allowed);
    seen
}

// ---- trees ----

fn put_all(v: &Volume, ino: Ino, data: &[u8]) {
    for (i, part) in data.chunks(MIB).enumerate() {
        put(v, ino, (i * MIB) as u64, part);
    }
}

fn commit(v: &Volume, known: &mut Vec<Tree>) {
    v.commit_now().unwrap();
    known.push(snapshot(v));
}

/// Small files (some identical, so dedup has something to find) and one big
/// file of two 1 MiB cells.
fn small_tree(v: &Volume, known: &mut Vec<Tree>) {
    let docs = mkdir(v, ROOT, "docs");
    for i in 0..12usize {
        file_with(
            v,
            docs,
            &format!("t{i}"),
            &text(i as u64 % 4, 5000 + 600 * i),
        );
    }
    for i in 0..3 {
        file_with(v, docs, &format!("dup{i}"), &text(1, 6000));
    }
    let big = touch(v, ROOT, "big");
    put_all(v, big, &[text(9, MIB), noise(5, 150_000)].concat());
    set_xattr(v, big, "user.k", b"v");
    commit(v, known);
}

/// Fifty small files: squeeze puts them into a few solid packs.
fn many_small(v: &Volume, known: &mut Vec<Tree>) -> Vec<Ino> {
    let dir = mkdir(v, ROOT, "many");
    let inos = (0..50u64)
        .map(|i| file_with(v, dir, &format!("f{i}"), &text(i, 10_000)))
        .collect();
    commit(v, known);
    inos
}

fn squeeze_opts(threads: usize, commit_every: u64) -> SqueezeOptions {
    SqueezeOptions {
        threads,
        level: Some(Level::Balanced),
        commit_every,
        ..SqueezeOptions::default()
    }
}

/// `squeeze` as an operation: a clean run must really have squeezed.
fn squeeze_op(threads: usize, commit_every: u64) -> impl Fn(Volume, &mut Ctx<'_>) -> usize + Sync {
    move |vol, ctx| {
        let r = vol.squeeze(&squeeze_opts(threads, commit_every));
        if !ctx.disk.crashed() {
            let r = r.unwrap();
            assert!(r.units >= 4 && r.packs >= 2 && r.dedup_hits >= 2, "{r:?}");
            assert!(commit_every == u64::MAX || r.commits > 1, "{r:?}");
            assert_eq!(recovery_rows(&vol).len(), pack_rows(&vol).len(), "{r:?}");
            assert!(r.parity_bytes > 0, "{r:?}");
        }
        0
    }
}

// ---- the scenarios ----

#[test]
fn squeeze_with_two_threads_survives_power_loss_at_every_write() {
    let op = squeeze_op(2, u64::MAX);
    let sc = Scenario::new("squeeze", false, small_tree, &op);
    assert_survives(&sc, &op);
}

#[test]
fn squeeze_that_commits_several_times_survives_power_loss_at_every_write() {
    let op = squeeze_op(2, 150_000);
    let sc = Scenario::new("squeeze, several commits", false, small_tree, &op);
    assert_survives(&sc, &op);
}

#[test]
fn a_pass_that_repacks_survives_power_loss_at_every_write() {
    let setup = |v: &Volume, known: &mut Vec<Tree>| {
        let inos = many_small(v, known);
        let r = v.squeeze(&squeeze_opts(2, u64::MAX)).unwrap();
        assert!(r.packs >= 2, "{r:?}");
        commit(v, known);
        // Two thirds of every pack's files go: each pack is under half live.
        let dir = find(v, ROOT, "many").unwrap().ino;
        for (i, _) in inos.iter().enumerate().filter(|(i, _)| i % 3 != 0) {
            v.unlink(&CTX, dir, format!("f{i}").as_bytes()).unwrap();
        }
        commit(v, known);
    };
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let r = vol.squeeze(&squeeze_opts(2, u64::MAX));
        if !ctx.disk.crashed() {
            let r = r.unwrap();
            assert!(
                r.repack_packs >= 1 && r.repack_packs_freed >= 2 && r.repacked_chunks >= 10,
                "the pass should repack: {r:?}"
            );
        }
        0
    };
    let sc = Scenario::new("repack", false, setup, &op);
    assert_survives(&sc, &op);
}

/// The growth rule in one pass: sparse cells of noise stay as they are, and a
/// squeezed cell that was cut short and appended to replaces its pack, whose
/// write now sits inside the transaction.
#[test]
fn a_pass_that_leaves_units_alone_survives_power_loss_at_every_write() {
    let setup = |v: &Volume, known: &mut Vec<Tree>| {
        let sparse = touch(v, ROOT, "sparse");
        for c in 0..3u64 {
            put(v, sparse, c << 20, &noise(c, 4096));
        }
        truncate(v, sparse, 3 << 20).unwrap();
        let cell = file_with(v, ROOT, "cell", &noise(9, 300_000));
        commit(v, known);
        let r = v.squeeze(&squeeze_opts(2, u64::MAX)).unwrap();
        assert_eq!((r.packs, r.left_alone), (1, 3), "{r:?}");
        commit(v, known);
        truncate(v, cell, 196_608).unwrap();
        put(v, cell, 196_608, &noise(10, 100));
        commit(v, known);
    };
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let r = vol.squeeze(&squeeze_opts(2, u64::MAX));
        if !ctx.disk.crashed() {
            let r = r.unwrap();
            assert_eq!((r.packs, r.left_alone), (1, 3), "{r:?}");
        }
        0
    };
    let sc = Scenario::new("left alone", false, setup, &op);
    assert_survives(&sc, &op);
}

/// `CREATE_FEATURES` with the recovery bit, or without it, whatever it holds.
fn recovery_bit(on: bool) -> FeatureSet {
    FeatureSet {
        ro_compat: if on { RO_COMPAT_RECOVERY } else { 0 },
        ..CREATE_FEATURES
    }
}

#[test]
fn a_pass_that_backfills_survives_power_loss_at_every_write() {
    let setup = |v: &Volume, known: &mut Vec<Tree>| {
        for i in 0..6u64 {
            file_with(v, ROOT, &format!("n{i}"), &noise(i, 100_000));
        }
        commit(v, known);
        let r = v.squeeze(&squeeze_opts(2, u64::MAX)).unwrap();
        assert_eq!(r.packs, 6, "{r:?}");
        commit(v, known);
        assert!(recovery_rows(v).is_empty());
    };
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let r = vol.squeeze(&squeeze_opts(2, 150_000));
        if !ctx.disk.crashed() {
            let r = r.unwrap();
            assert_eq!(r.backfilled_packs, 6, "{r:?}");
            assert!(r.commits > 1, "{r:?}");
            assert_eq!(recovery_rows(&vol).len(), pack_rows(&vol).len());
        }
        0
    };
    let sc = Scenario::on(
        "backfill",
        false,
        fixture_configured(Settings::default(), recovery_bit(false)),
        |image| enable(image, recovery_bit(true)),
        setup,
        &op,
    );
    assert_survives(&sc, &op);
}

/// The two ends of the tail-layout of `compact.rs`: a file whose space is
/// free and reusable again, and above it kind-1 blocks and packed files.
fn tail_layout(v: &Volume, known: &mut Vec<Tree>) {
    let low = touch(v, ROOT, "low");
    put_all(v, low, &noise(1, 700_000));
    file_with(v, ROOT, "high", &noise(2, 300_000));
    let small = [
        file_with(v, ROOT, "small-0", &text(3, 20_000)),
        file_with(v, ROOT, "small-1", &text(4, 30_000)),
    ];
    for ino in small {
        pack_file_as(v, ino.0, Some(CodecId::RAW));
    }
    force_commit(v);
    v.unlink(&CTX, ROOT, b"low").unwrap();
    commit(v, known);
    for _ in 0..=ROOT_RING_LEN {
        force_commit(v);
    }
}

#[test]
fn a_relocation_pass_survives_power_loss_at_every_write_and_the_trimming_after_it() {
    let setup = |v: &Volume, known: &mut Vec<Tree>| tail_layout(v, known);
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let r = vol.relocate();
        if !ctx.disk.crashed() {
            let r = r.unwrap();
            assert!(r.extents_moved >= 5, "{r:?}");
        }
        // Once the ring lets go of the moved-from space, plain commits cut
        // the file short; every root must stay readable on the way.
        for _ in 0..=ROOT_RING_LEN {
            if try_force_commit(&vol).is_err() {
                break;
            }
        }
        0
    };
    let sc = Scenario::new("relocate", false, setup, &op);
    let end = verify_len(&sc, &op);
    assert!(
        end < sc.base.len(),
        "the file should shrink: {end} vs {}",
        sc.base.len()
    );
    assert_survives(&sc, &op);
}

/// The length of the image after a clean run of `op`.
fn verify_len(sc: &Scenario, op: &OpFn) -> usize {
    sc.run(None, op, None).0.image().len()
}

#[test]
fn drop_history_survives_power_loss_and_so_do_the_writes_right_after_it() {
    let setup = |v: &Volume, known: &mut Vec<Tree>| {
        file_with(v, ROOT, "a", &noise(1, 300_000));
        file_with(v, ROOT, "b", &noise(2, 200_000));
        file_with(v, ROOT, "c", &text(3, 9_000));
        commit(v, known);
        v.unlink(&CTX, ROOT, b"a").unwrap();
        commit(v, known);
    };
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let mut done = 0;
        for r in 1..=3 {
            if drop_round(&vol, r).is_err() {
                return done;
            }
            done = r;
            ctx.round(&vol);
        }
        done
    };
    let sc = Scenario::new("drop_history", true, setup, &op);
    assert_survives(&sc, &op);
}

/// Rounds of the `drop_history` test: history goes, and the very next writes
/// may take the space it held.
fn drop_round(v: &Volume, round: usize) -> Result<(), VfsError> {
    let new_file = |name: &[u8], data: &[u8]| -> Result<(), VfsError> {
        let (e, fh) = v.create(&CTX, ROOT, name, 0o644, rw(), true)?;
        v.write(e.attr.ino, Some(fh), 0, data)?;
        v.release(e.attr.ino, fh);
        v.forget(e.attr.ino, 1);
        Ok(())
    };
    match round {
        1 => {
            // The ring still holds the roots that had "a": dropped, its
            // space is free at once, and this file can take it.
            let dropped = drop_history(v).map_err(|e| VfsError::Io(e.to_string()))?;
            assert!(dropped >= 1);
            new_file(b"n1", &noise(11, 300_000))?;
        }
        2 => {
            v.unlink(&CTX, ROOT, b"b")?;
        }
        3 => {
            new_file(b"n2", &noise(12, 200_000))?;
        }
        _ => unreachable!(),
    }
    v.commit_now()?;
    if round == 2 {
        // Right after the commit, as `compact` does it.
        drop_history(v).map_err(|e| VfsError::Io(e.to_string()))?;
    }
    Ok(())
}

/// Rewrites of the whole churned file per window of the overwrite scenario.
const CHURN_REWRITES: u64 = 3;
/// Blocks of the churned file (one 64 KiB file block each).
const CHURN_BLOCKS: u64 = 4;

/// One full rewrite of `ino`, every block different from every earlier one;
/// an error once power is cut.
fn churn_rewrite(v: &Volume, ino: Ino, seed: u64) -> Result<(), VfsError> {
    for i in 0..CHURN_BLOCKS {
        v.write(
            ino,
            None,
            i * 65_536,
            &noise(seed * CHURN_BLOCKS + i, 65_536),
        )?;
    }
    Ok(())
}

/// A file rewritten in place between commits hands the space of its own
/// uncommitted copies back at once (M3). No root ever referenced those
/// copies, so every root of the ring must still open and show a committed
/// tree, whenever power goes: the ring is full (9 commits of one rewrite each)
/// and the two windows below each rewrite the file three times before their
/// commit, so most of what they free is reused within the window.
#[test]
fn overwrite_churn_between_commits_survives_power_loss_at_every_write() {
    let setup = |v: &Volume, known: &mut Vec<Tree>| {
        let ino = touch(v, ROOT, "churned");
        for seed in 0..=ROOT_RING_LEN as u64 {
            churn_rewrite(v, ino, seed).unwrap();
            commit(v, known);
        }
    };
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let ino = find(&vol, ROOT, "churned").unwrap().ino;
        let mut done = 0;
        for window in 0..2u64 {
            for r in 0..CHURN_REWRITES {
                if churn_rewrite(&vol, ino, 100 + window * CHURN_REWRITES + r).is_err() {
                    return done;
                }
            }
            if vol.commit_now().is_err() {
                return done;
            }
            done += 1;
            ctx.round(&vol);
        }
        done
    };
    let sc = Scenario::new("overwrite_churn", true, setup, &op);
    // Every write of the two windows, not a sample.
    assert_survives_at(&sc, &op, sc.total);
}

/// Golden tree, forty small files and a big one, squeezed, then half of it
/// deleted: compaction has a lot to move, drop and cut.
fn compactable(v: &Volume, known: &mut Vec<Tree>) {
    golden_tree(v);
    let more = mkdir(v, ROOT, "more");
    for i in 0..20u64 {
        file_with(
            v,
            more,
            &format!("t{i}"),
            &text(i % 7, 3000 + 500 * i as usize),
        );
    }
    let big = touch(v, more, "big");
    put_all(v, big, &[text(9, 700_000), noise(5, 250_000)].concat());
    commit(v, known);
    let r = v.squeeze(&squeeze_opts(2, u64::MAX)).unwrap();
    assert!(r.packs > 0, "{r:?}");
    commit(v, known);
    v.unlink(&CTX, more, b"big").unwrap();
    for i in (0..20).step_by(2) {
        v.unlink(&CTX, more, format!("t{i}").as_bytes()).unwrap();
    }
    commit(v, known);
}

#[test]
fn compact_survives_power_loss_at_every_write_including_between_its_commits() {
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        // As after `squeeze --compact`'s squeeze: the last redb commit is a
        // boundary with nothing begun since (the open's orphan purge begins
        // a transaction), so only `Meta::compact`'s own boundary covers
        // redb's compaction commits, which record no allocator state.
        let _ = try_force_commit(&vol);
        let r = vol.compact();
        if !ctx.disk.crashed() {
            let r = r.unwrap();
            assert!(
                r.passes >= 2 && r.extents_moved > 0 && r.roots_discarded > 0,
                "{r:?}"
            );
            // redb's own compaction ran and shrank its file, so the sweep
            // covers its writes and the boundary commit after them.
            assert!(r.meta_len_after < r.meta_len_before, "{r:?}");
        }
        0
    };
    let sc = Scenario::new("compact", false, compactable, &op);
    let sweep = assert_survives(&sc, &op);
    // The cuts saw both the old ring and the one-root ring after the drops.
    assert!(
        sweep.rings.contains(&1) && sweep.rings.iter().any(|&r| r > 1),
        "rings seen: {:?}",
        sweep.rings
    );
}

#[test]
fn a_compact_that_relocates_parity_survives_power_loss_at_every_write() {
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let _ = try_force_commit(&vol);
        let before = recovery_rows(&vol);
        let r = vol.compact();
        if !ctx.disk.crashed() {
            let r = r.unwrap();
            assert!(r.extents_moved > 0, "{r:?}");
            let now = recovery_rows(&open_read_only(ctx.disk.image()));
            assert_eq!(now.len(), before.len());
            assert!(
                now.iter()
                    .zip(&before)
                    .any(|((_, a), (_, b))| a.parity.offset < b.parity.offset),
                "no parity moved: {r:?}"
            );
        }
        0
    };
    let sc = Scenario::on(
        "compact-parity",
        false,
        fixture_configured(Settings::default(), recovery_bit(true)),
        |image| image,
        compactable,
        &op,
    );
    assert_survives(&sc, &op);
}

/// Sets the bits a new image gets on a committed image (what `chonkfs
/// upgrade` does).
fn upgrade(image: Vec<u8>) -> Vec<u8> {
    enable(image, CREATE_FEATURES)
}

/// Sets `features` on a committed image.
fn enable(image: Vec<u8>, features: FeatureSet) -> Vec<u8> {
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
        .enable_features(features.difference(&store.features().unwrap()))
        .unwrap();
    store.close().unwrap();
    disk.image()
}

/// Compressed blocks of the image's newest root, and raw blocks a compact
/// would still rewrite compressed.
fn metadata_compression(image: Vec<u8>) -> (usize, usize) {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    let coded = meta.verify_with(&[]).unwrap().coded_blocks;
    (coded, meta.recompress().unwrap())
}

/// Golden tree and a few hundred small files in a few directories,
/// squeezed, nothing deleted: redb's own compaction has little to move, so
/// most raw blocks reach the compact unchanged and only the recompression
/// rewrites them.
fn kept_tree(v: &Volume, known: &mut Vec<Tree>) {
    golden_tree(v);
    for d in 0..6u64 {
        let dir = mkdir(v, ROOT, &format!("k{d}"));
        for i in 0..50u64 {
            file_with(
                v,
                dir,
                &format!("f{i}"),
                &text(i % 7, 200 + 37 * i as usize),
            );
        }
    }
    commit(v, known);
    let r = v.squeeze(&squeeze_opts(2, u64::MAX)).unwrap();
    assert!(r.packs > 0, "{r:?}");
    commit(v, known);
}

#[test]
fn compact_of_an_upgraded_image_survives_power_loss_while_it_recompresses() {
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let _ = try_force_commit(&vol);
        let r = vol.compact();
        if !ctx.disk.crashed() {
            r.unwrap();
            let (coded, raw) = metadata_compression(ctx.disk.image());
            assert!(coded > 0 && raw == 0, "{coded} compressed, {raw} left");
        }
        0
    };
    let packed_only = FeatureSet {
        incompat: INCOMPAT_PACKED,
        ..FeatureSet::default()
    };
    let sc = Scenario::on(
        "compact-upgraded",
        false,
        fixture_featured(false, packed_only),
        upgrade,
        kept_tree,
        &op,
    );
    let (coded, raw) = metadata_compression(sc.base.clone());
    assert!(coded == 0 && raw > 0, "base: {coded} compressed, {raw} raw");
    assert_survives(&sc, &op);
}

// ---- user operations on packed files ----

fn ino_of(v: &Volume, parent: Ino, name: &str) -> Result<Ino, VfsError> {
    let e = v.lookup(parent, name.as_bytes())?;
    v.forget(e.attr.ino, 1);
    Ok(e.attr.ino)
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

/// One round of changes to the squeezed `small_tree`: writes into shared and
/// unshared chunks, truncates through and across chunks, unlinks of last and
/// non-last references, a rename over a packed file, an unlinked file kept
/// open across a commit.
fn user_round(
    v: &Volume,
    r: usize,
    open: &mut Option<(Ino, chonkfs_vfs::Fh)>,
) -> Result<(), VfsError> {
    let docs = ino_of(v, ROOT, "docs")?;
    match r {
        1 => {
            v.write(ino_of(v, docs, "t3")?, None, 100, &pattern(1, 200))?;
            v.write(ino_of(v, docs, "dup0")?, None, 0, &pattern(2, 50))?;
            truncate(v, ino_of(v, ROOT, "big")?, MIB as u64 + 4000)?;
        }
        2 => {
            v.unlink(&CTX, docs, b"dup1")?;
            truncate(v, ino_of(v, docs, "t5")?, 100)?;
            // Across the cell boundary: both chunks are rewritten as blocks.
            v.write(
                ino_of(v, ROOT, "big")?,
                None,
                MIB as u64 - 10,
                &pattern(3, 50_000),
            )?;
        }
        3 => {
            let big = ino_of(v, ROOT, "big")?;
            *open = Some((big, v.open(&CTX, big, rw())?));
            v.unlink(&CTX, ROOT, b"big")?;
            v.unlink(&CTX, docs, b"dup2")?;
            v.rename(&CTX, docs, b"t1", docs, b"t2", Default::default())?;
        }
        4 => {
            if let Some((ino, fh)) = open.take() {
                v.release(ino, fh);
            }
            let (e, fh) = v.create(&CTX, ROOT, b"n", 0o644, rw(), true)?;
            v.write(e.attr.ino, Some(fh), 0, &pattern(4, 70_000))?;
            v.release(e.attr.ino, fh);
            v.unlink(&CTX, docs, b"t0")?;
        }
        5 => {
            for i in 4..12 {
                v.unlink(&CTX, docs, format!("t{i}").as_bytes())?;
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

#[test]
fn writes_truncates_and_unlinks_into_packed_files_survive_power_loss_at_every_write() {
    let setup = |v: &Volume, known: &mut Vec<Tree>| {
        small_tree(v, known);
        let r = v.squeeze(&squeeze_opts(2, u64::MAX)).unwrap();
        assert!(r.packs >= 2 && r.dedup_hits >= 2, "{r:?}");
        commit(v, known);
    };
    let op = |vol: Volume, ctx: &mut Ctx<'_>| {
        let mut done = 0;
        let mut open = None;
        for r in 1..=5 {
            if user_round(&vol, r, &mut open).is_err() || vol.commit_now().is_err() {
                return done;
            }
            done = r;
            ctx.round(&vol);
        }
        done
    };
    let sc = Scenario::new("user operations", true, setup, &op);
    assert_survives(&sc, &op);
}

// ---- the harness checked against broken variants ----

/// A squeeze that lets the space of the extents it replaced be reused (here:
/// overwritten) before the commit that makes the replacement durable, which
/// is what freeing them before the transaction commits would allow once a
/// later write took the gap. The old root, still the durable one until the
/// commit, then points at garbage.
fn broken_squeeze(
    disk: Arc<SimDisk>,
    victim: Vec<(u64, u32)>,
) -> impl Fn(Volume, &mut Ctx<'_>) -> usize + Sync {
    move |vol, _| {
        let seen = AtomicUsize::new(0);
        let (disk, victim) = (disk.clone(), victim.clone());
        set_race_hook(&vol, move |at| {
            // After the first unit's transaction: its files' old extents are
            // "free".
            if at == "squeeze:before-apply" && seen.fetch_add(1, Ordering::Relaxed) == 1 {
                for (offset, len) in &victim {
                    let _ = disk.write_at(*offset, &vec![0xEE; *len as usize]);
                }
            }
        });
        let _ = vol.squeeze(&squeeze_opts(2, u64::MAX));
        0
    }
}

#[test]
fn the_harness_catches_extents_reused_before_the_commit() {
    // The same scenario as the first test, with the correct operation, passes
    // (above); this variant must not.
    let good = squeeze_op(2, u64::MAX);
    let sc = Scenario::new("squeeze (broken variant)", false, small_tree, &good);
    // The first small file is in the first unit; its blocks are what the
    // variant lets be reused.
    let (_, vol) = reopen(sc.base.clone(), &clock());
    let docs = find(&vol, ROOT, "docs").unwrap().ino;
    let t0 = find(&vol, docs, "t0").unwrap().ino;
    let victim: Vec<(u64, u32)> = mappings(&vol, t0.0)
        .into_iter()
        .filter_map(|(_, m)| match m {
            Mapping::Direct(d) => Some((d.extent.offset, d.extent.len)),
            Mapping::Chunk(_) => None,
        })
        .collect();
    drop(vol);
    assert!(!victim.is_empty());

    // The disk under a run is the one `reopen` makes; the op finds it in its
    // context.
    let op = move |vol: Volume, ctx: &mut Ctx<'_>| {
        broken_squeeze(ctx.disk.clone(), victim.clone())(vol, ctx)
    };
    let sweep = explore(&sc, &op, SAMPLED_POINTS);
    assert!(
        !sweep.failures.is_empty(),
        "no crash image noticed that replaced extents were reused before the commit"
    );
}

#[test]
fn the_ring_check_catches_a_root_whose_data_was_reused() {
    let f = fixture(false);
    let v = &f.vol;
    let mut known = vec![snapshot(v)];
    let victim = file_with(v, ROOT, "victim", &noise(1, 100_000));
    file_with(v, ROOT, "keep", &noise(2, 50_000));
    commit(v, &mut known);
    let extents: Vec<(u64, u32)> = mappings(v, victim.0)
        .into_iter()
        .filter_map(|(_, m)| match m {
            Mapping::Direct(d) => Some((d.extent.offset, d.extent.len)),
            Mapping::Chunk(_) => None,
        })
        .collect();
    v.unlink(&CTX, ROOT, b"victim").unwrap();
    commit(v, &mut known);
    let tree = snapshot(v);
    let disk = f.disk.clone();
    let Fixture { vol, .. } = f;
    vol.close().unwrap();
    let sc = Scenario {
        name: "ring",
        base: Vec::new(),
        states: vec![tree],
        known,
        rolling: false,
        total: 0,
    };

    // Control: the image as it is passes every check.
    let img = disk.image();
    check_image(&img, 0, &sc);

    // The space of a file only the older roots know is reused: the newest
    // root is fine, an older one is not.
    let damaged = SimDisk::from_image(img);
    for (offset, len) in extents {
        damaged.write_at(offset, &vec![0xEE; len as usize]).unwrap();
    }
    let img = damaged.image();
    let err = catch_unwind(AssertUnwindSafe(|| check_image(&img, 0, &sc)))
        .expect_err("a root with reused data must fail the ring check");
    let why = panic_text(&*err);
    assert!(why.contains("root 1") || why.contains("root 2"), "{why}");
    // And the newest root alone looks fine, so only the ring check can see it.
    let (store, _) = Store::open(
        SimDisk::from_image(img.clone()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(fsck(&mut meta).unwrap().is_ok());
}
