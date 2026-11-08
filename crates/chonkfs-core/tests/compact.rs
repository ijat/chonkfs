//! Relocation and compaction: live extents only ever move down, nothing
//! visible changes (I-COHERENT), refcounts stay exact (I-REF), a row the
//! user changes first wins (C-CAS), and `compact` leaves one root and a file
//! cut to its live data.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use chonkfs_core::testing::{
    Fixture, committed_sequence, fixture_configured, fixture_featured, fixture_with, force_commit,
    image_space, is_bg_dirty, is_dirty, mappings, namespace_rows, pack_file_as, pack_rows,
    put_mapping_row, recovery_rows, ref_problems, reopen, set_race_hook, verify_image,
    while_squeezing,
};
use chonkfs_core::{CompactReport, CoreError, SqueezeOptions, Volume};
use chonkfs_format::{
    CREATE_FEATURES, CodecId, FeatureSet, INCOMPAT_PACKED, Level, Mapping, RO_COMPAT_RECOVERY,
    ROOT_RING_LEN, RecoveryRecord, Settings,
};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store, StoreError};
use chonkfs_vfs::{Filesystem, Ino, VfsError};
use common::*;

const MIB: usize = 1 << 20;
/// Free or pinned bytes a compacted image may keep besides its live data.
const SLACK: u64 = 16 * 4096;
/// And the metadata blocks redb rewrites as it closes, after the last
/// compaction pass (their old copies become gaps): up to 8 blocks, both
/// copies (measured: 4.5 on the tree below).
const METADATA_SLACK: u64 = 8 * 2 * 16 * 1024;

/// A volume without a pack cache, so every read goes to the extents.
fn quiet() -> Fixture {
    fixture_with(false, |o| o.pack_cache_bytes = 0)
}

/// Writes `data` (any length) to a new file `name`.
fn file(v: &Volume, parent: Ino, name: &str, data: &[u8]) -> Ino {
    let ino = touch(v, parent, name);
    for (i, part) in data.chunks(MIB).enumerate() {
        put(v, ino, (i * MIB) as u64, part);
    }
    ino
}

/// Offsets of every kind-1 extent of `ino`, by file offset.
fn block_offsets(v: &Volume, ino: Ino) -> BTreeMap<u64, u64> {
    mappings(v, ino.0)
        .into_iter()
        .filter_map(|(at, m)| match m {
            Mapping::Direct(d) => Some((at, d.extent.offset)),
            Mapping::Chunk(_) => None,
        })
        .collect()
}

fn pack_offsets(v: &Volume) -> BTreeMap<u64, u64> {
    pack_rows(v)
        .into_iter()
        .map(|(id, p)| (id, p.extent.offset))
        .collect()
}

/// Commits a full ring's worth, so space freed before is reusable.
fn turn_the_ring(v: &Volume) {
    for _ in 0..=ROOT_RING_LEN {
        force_commit(v);
    }
}

fn assert_consistent(f: &Fixture, what: &str) {
    let problems = ref_problems(&f.vol);
    assert!(problems.is_empty(), "{what}: {problems:#?}");
    assert_image_clean(f, what);
}

/// A file of kind-1 blocks low down whose space is free again, and above it
/// `high` (kind-1 blocks) and two small files packed into packs of their own.
struct Layout {
    high: Ino,
    small: [Ino; 2],
}

fn tail_layout(f: &Fixture) -> Layout {
    let v = &f.vol;
    file(v, ROOT, "low", &noise(1, 2 * MIB));
    let high = file_with(v, ROOT, "high", &noise(2, 300_000));
    let small = [
        file_with(v, ROOT, "small-0", &text(3, 20_000)),
        file_with(v, ROOT, "small-1", &text(4, 30_000)),
    ];
    for ino in small {
        pack_file_as(v, ino.0, Some(CodecId::RAW));
    }
    force_commit(v);
    v.unlink(&CTX, ROOT, b"low").unwrap();
    v.commit_now().unwrap();
    turn_the_ring(v);
    Layout { high, small }
}

#[test]
fn relocation_moves_tail_extents_down_and_changes_nothing_visible() {
    let f = quiet();
    let v = &f.vol;
    let l = tail_layout(&f);
    let (rows, tree, stats) = (namespace_rows(v), snapshot(v), attrs(v));
    let (blocks, packs) = (block_offsets(v, l.high), pack_offsets(v));
    assert_eq!((blocks.len(), packs.len()), (5, 2));
    let roots = image_space(f.disk.image()).roots;
    let end = image_space(f.disk.image()).data_end;

    let seq = committed_sequence(v);
    let r = v.relocate().unwrap();
    // Five blocks of `high`, two packs and their two parity extents.
    assert_eq!(r.extents_moved, 9, "{r:?}");
    assert_eq!(committed_sequence(v), seq + 1, "one commit for the pass");
    assert!(!is_dirty(v) && !is_bg_dirty(v));
    assert_eq!((r.skipped, r.no_room), (0, 0), "{r:?}");

    // Every moved extent went down; the mappings and packs are the same.
    let (blocks_now, packs_now) = (block_offsets(v, l.high), pack_offsets(v));
    for (at, off) in &blocks {
        assert!(
            blocks_now[at] < *off,
            "block at {at}: {} >= {off}",
            blocks_now[at]
        );
    }
    for (id, off) in &packs {
        assert!(
            packs_now[id] < *off,
            "pack {id}: {} >= {off}",
            packs_now[id]
        );
    }
    assert_eq!(
        namespace_rows(v),
        rows,
        "an inode, dirent, xattr or symlink row changed"
    );
    assert_eq!(snapshot(v), tree);
    assert_eq!(attrs(v), stats, "a getattr result changed");
    assert_consistent(&f, "after relocation");
    let space = image_space(f.disk.image());
    assert_eq!(space.roots, roots, "relocation keeps every root");
    assert_eq!(
        space.data_end, end,
        "the moved-from space waits for the ring"
    );

    // Nothing left to move: a second pass does nothing, and commits nothing.
    let seq = committed_sequence(v);
    assert_eq!(v.relocate().unwrap().extents_moved, 0);
    assert_eq!(committed_sequence(v), seq);

    // Once the ring lets go, plain commits trim the file.
    turn_the_ring(v);
    let space = image_space(f.disk.image());
    assert!(space.data_end < end, "{} >= {end}", space.data_end);
    let (_, again) = reopen(f.disk.image(), &f.clock);
    assert_eq!(snapshot(&again), tree);
    let _ = l.small;
}

#[test]
fn nothing_moves_up_when_no_gap_below_fits() {
    let f = quiet();
    let v = &f.vol;
    file(v, ROOT, "low", &noise(1, MIB));
    file(v, ROOT, "high", &noise(2, MIB));
    force_commit(v);
    v.unlink(&CTX, ROOT, b"low").unwrap();
    v.commit_now().unwrap();
    turn_the_ring(v);
    // A filler takes every gap a 64 KiB block fits in, and then some at the
    // end: the blocks at the top of the image have nowhere lower to go.
    let (store, _) =
        Store::open(SimDisk::from_image(f.disk.image()), OpenOptions::default()).unwrap();
    let slots: u64 = store
        .alloc_state()
        .unwrap()
        .free
        .iter()
        .map(|g| g.len / 65536)
        .sum();
    assert!(slots >= 16, "the deleted file left room: {slots}");
    let filler = file(v, ROOT, "filler", &noise(3, (slots as usize + 8) * 65536));
    let blocks = block_offsets(v, filler);
    let end = store.data_end().unwrap();

    let r = v.relocate().unwrap();
    assert_eq!(r.extents_moved, 0, "{r:?}");
    assert!(r.no_room >= 1, "{r:?}");
    assert_eq!(
        block_offsets(v, filler),
        blocks,
        "nothing moved, up or down"
    );
    assert_consistent(&f, "after relocation without room");
    assert!(image_space(f.disk.image()).data_end >= end);
}

/// Runs `op` on another thread and, each time it reaches `point` (holding no
/// lock there), runs `at(volume, n)` on this thread before it goes on.
fn pausing<T: Send>(
    v: &Volume,
    point: &'static str,
    op: impl FnOnce(&Volume) -> T + Send,
    mut at: impl FnMut(&Volume, usize),
) -> T {
    // `true`: paused at the point; `false`: `op` returned.
    let (tx, rx) = mpsc::channel::<bool>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let hook_tx = Mutex::new(tx.clone());
    set_race_hook(v, move |p| {
        if p == point && hook_tx.lock().unwrap().send(true).is_ok() {
            let _ = go_rx.lock().unwrap().recv();
        }
    });
    let out = std::thread::scope(|s| {
        let worker = s.spawn(|| {
            let out = op(v);
            let _ = tx.send(false);
            out
        });
        let mut n = 0;
        while rx.recv().unwrap() {
            at(v, n);
            n += 1;
            go_tx.send(()).unwrap();
        }
        worker.join().unwrap()
    });
    set_race_hook(v, |_| {});
    out
}

#[test]
fn a_row_the_user_changes_before_the_move_wins() {
    let f = quiet();
    let v = &f.vol;
    let l = tail_layout(&f);
    let mut model = noise(2, 300_000);
    let r = pausing(
        v,
        "relocate:before-apply",
        |v| v.relocate().unwrap(),
        |v, n| {
            if n != 0 {
                return;
            }
            // A write replaces a block's row; a deleted file takes its pack.
            put(v, l.high, 70_000, b"user bytes");
            model[70_000..70_010].copy_from_slice(b"user bytes");
            v.unlink(&CTX, ROOT, b"small-1").unwrap();
            v.commit_now().unwrap();
        },
    );
    // The rewritten block, `small-1`'s pack and its parity went from under the
    // pass; four blocks, `small-0`'s pack and its parity moved.
    assert_eq!(r.skipped, 3, "{r:?}");
    assert_eq!(r.extents_moved, 6, "{r:?}");
    assert_eq!(read_all(v, l.high, 300_000), model);
    assert_eq!(read_all(v, l.small[0], 20_000), text(3, 20_000));
    assert!(find(v, ROOT, "small-1").is_err());
    assert_eq!(pack_rows(v).len(), 1);
    assert_consistent(&f, "after the race");
}

/// A volume with parity on every pack it squeezes.
fn protected() -> Fixture {
    fixture_configured(
        Settings::default(),
        FeatureSet {
            ro_compat: RO_COMPAT_RECOVERY,
            ..CREATE_FEATURES
        },
    )
}

/// Squeezed `high` and `small` with parity, above the freed space of `low`.
fn protected_tail(f: &Fixture) {
    let v = &f.vol;
    file(v, ROOT, "low", &noise(1, 2 * MIB));
    file(v, ROOT, "high", &noise(2, 300_000));
    file(v, ROOT, "small", &text(3, 90_000));
    v.commit_now().unwrap();
    let r = v
        .squeeze(&SqueezeOptions {
            threads: 2,
            level: Some(Level::Balanced),
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert!(r.parity_bytes > 0, "{r:?}");
    v.unlink(&CTX, ROOT, b"low").unwrap();
    v.commit_now().unwrap();
    turn_the_ring(v);
}

/// `row` with its parity extent taken from `moved`: what a move may change.
fn with_parity_of(row: &RecoveryRecord, moved: &RecoveryRecord) -> RecoveryRecord {
    RecoveryRecord {
        parity: moved.parity,
        ..row.clone()
    }
}

#[test]
fn relocation_moves_parity_down_and_changes_nothing_else_in_its_row() {
    let f = protected();
    let v = &f.vol;
    protected_tail(&f);
    let rows = recovery_rows(v);
    assert!(rows.len() >= 2, "{rows:?}");
    let (tree, packs) = (snapshot(v), pack_rows(v));

    let r = v.relocate().unwrap();
    assert!(r.extents_moved >= 2 * rows.len() as u64, "{r:?}");
    assert_eq!((r.skipped, r.no_room), (0, 0), "{r:?}");

    let now = recovery_rows(v);
    assert_eq!(now.len(), rows.len());
    for ((id, was), (id_now, is)) in rows.iter().zip(&now) {
        assert_eq!(id, id_now);
        assert!(is.parity.offset < was.parity.offset, "pack {id}");
        assert_eq!(is, &with_parity_of(was, is), "pack {id}");
        assert_eq!(
            (is.parity.len, is.parity.checksum),
            (was.parity.len, was.parity.checksum),
            "pack {id}"
        );
    }
    // A pack that moved keeps its row, and the row still binds.
    for ((id, was), (_, is)) in packs.iter().zip(&pack_rows(v)) {
        assert!(is.extent.offset < was.extent.offset, "pack {id}");
    }
    for ((_, pack), (_, row)) in pack_rows(v).iter().zip(&now) {
        assert!(row.binds(&pack.extent));
    }
    assert_eq!(snapshot(v), tree);
    // `check` recomputes the parity from the moved pack and compares.
    assert_consistent(&f, "after relocation");
}

#[test]
fn parity_whose_row_went_before_the_move_is_skipped_and_the_copy_returned() {
    let f = protected();
    let v = &f.vol;
    protected_tail(&f);
    let rows = recovery_rows(v).len();
    let r = pausing(
        v,
        "relocate:before-apply",
        |v| v.relocate().unwrap(),
        |v, n| {
            if n == 0 {
                // The topmost extent is the last pack's parity.
                v.unlink(&CTX, ROOT, b"small").unwrap();
                v.commit_now().unwrap();
            }
        },
    );
    assert_eq!(r.skipped, 2, "the parity and its pack: {r:?}");
    assert_eq!(recovery_rows(v).len(), rows - 1);
    assert_eq!(
        read_all(v, find(v, ROOT, "high").unwrap().ino, 300_000),
        noise(2, 300_000)
    );
    // An unreturned copy would be a leak.
    assert_consistent(&f, "after the race");
}

/// A move frees the old extent. Two rows naming one would each free it, from
/// a background pass that no squeeze unit or repack candidate led to (the
/// file isn't cold yet, say), and the ring would then lock the image.
#[test]
fn rows_sharing_a_block_end_a_relocation_pass_before_anything_moves() {
    let f = quiet();
    let v = &f.vol;
    let l = tail_layout(&f);
    let rows = mappings(v, l.high.0);
    put_mapping_row(v, l.small[0].0, 1 << 20, &rows[0].1);
    force_commit(v);
    let (seq, blocks) = (committed_sequence(v), block_offsets(v, l.high));
    let r = v.relocate();
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    assert_eq!(committed_sequence(v), seq);
    assert_eq!(block_offsets(v, l.high), blocks);
    assert!(!is_bg_dirty(v));
}

#[test]
fn compact_cuts_a_protected_image_as_far_as_one_without_parity() {
    let f = protected();
    squeezed_tree(&f);
    force_commit(&f.vol);
    let rows = recovery_rows(&f.vol);
    assert!(!rows.is_empty());
    let tree = snapshot(&f.vol);
    let clock = f.clock.clone();

    let (report, disk, checked) = compact_checked(f);
    assert_eq!(checked, report.passes, "every pass was checked");
    assert!(report.extents_moved > 0, "{report:?}");
    let after = image_space(disk.image());
    // `data` counts parity, so the slack is what a no-parity image may keep.
    assert!(
        after.slack() <= SLACK + METADATA_SLACK,
        "{after:?}, {report:?}"
    );
    let check = verify_image(disk.image());
    assert!(check.is_ok(), "{:?}", check.problems);
    let (_, v) = reopen(disk.image(), &clock);
    assert_eq!(snapshot(&v), tree);
    let now = recovery_rows(&v);
    assert_eq!(now.len(), rows.len());
    let mut moved = 0;
    for ((id, was), (id_now, is)) in rows.iter().zip(&now) {
        assert_eq!(id, id_now);
        assert_eq!(is, &with_parity_of(was, is), "pack {id}");
        moved += u32::from(is.parity.offset != was.parity.offset);
    }
    assert!(moved > 0, "no parity moved: {report:?}");
}

#[test]
fn relocation_refuses_while_a_squeeze_runs_and_on_a_read_only_volume() {
    let f = quiet();
    let r = while_squeezing(&f.vol, || f.vol.relocate());
    assert!(matches!(r, Err(CoreError::Vfs(VfsError::Busy))), "{r:?}");
    f.vol.commit_now().unwrap();
    let ro = open_read_only(f.disk.image());
    assert!(matches!(
        ro.relocate(),
        Err(CoreError::Vfs(VfsError::ReadOnly))
    ));
    assert!(matches!(
        ro.compact(),
        Err(CoreError::Vfs(VfsError::ReadOnly))
    ));
}

/// A tree that squeeze shrinks a lot, squeezed: the image keeps the raw
/// extents it replaced for the ring.
fn squeezed_tree(f: &Fixture) {
    let v = &f.vol;
    golden_tree(v);
    let more = mkdir(v, ROOT, "more");
    for i in 0..40 {
        file_with(
            v,
            more,
            &format!("t{i}"),
            &text(i % 7, 3000 + 500 * i as usize),
        );
    }
    file(
        v,
        more,
        "big",
        &[text(9, 2 * MIB), noise(5, 400_000)].concat(),
    );
    file_with(v, more, "dup", &text(9, MIB));
    v.commit_now().unwrap();
    let opts = SqueezeOptions {
        threads: 2,
        level: Some(Level::Balanced),
        ..SqueezeOptions::default()
    };
    let r = v.squeeze(&opts).unwrap();
    assert!(r.packs > 0 && r.dedup_hits > 0, "{r:?}");
}

/// Compacts `f`'s volume, checking the committed image after every pass:
/// clean, and the same tree. Returns the report and the disk.
fn compact_checked(f: Fixture) -> (CompactReport, Arc<SimDisk>, u32) {
    let tree = snapshot(&f.vol);
    let disk = f.disk.clone();
    let checked = Arc::new(AtomicU32::new(0));
    {
        let (disk, checked) = (disk.clone(), checked.clone());
        set_race_hook(&f.vol, move |p| {
            if p != "compact:pass" {
                return;
            }
            let report = verify_image(disk.image());
            assert!(report.is_ok(), "after a pass: {:?}", report.problems);
            assert!(
                snapshot(&open_read_only(disk.image())) == tree,
                "after a pass"
            );
            checked.fetch_add(1, Ordering::Relaxed);
        });
    }
    let report = f.vol.compact().unwrap();
    (report, disk, checked.load(Ordering::Relaxed))
}

#[test]
fn compact_cuts_the_file_to_its_live_data_and_keeps_one_root() {
    let f = quiet();
    squeezed_tree(&f);
    force_commit(&f.vol);
    let (rows, tree, stats) = (namespace_rows(&f.vol), snapshot(&f.vol), attrs(&f.vol));
    let before = image_space(f.disk.image());
    let len_before = f.disk.image().len() as u64;
    assert!(
        before.slack() > 4 * MIB as u64,
        "squeeze left raw extents: {before:?}"
    );
    let clock = f.clock.clone();

    let (report, disk, checked) = compact_checked(f);
    assert_eq!(checked, report.passes, "every pass was checked");
    assert!(report.passes >= 1 && report.extents_moved > 0, "{report:?}");
    assert_eq!(report.len_before, len_before);
    assert_eq!(report.roots_discarded, before.roots as u64 - 1);
    let after = image_space(disk.image());
    assert_eq!(report.len_after, disk.image().len() as u64);
    assert_eq!(after.roots, 1, "{after:?}");
    assert!(
        after.slack() <= SLACK + METADATA_SLACK,
        "{after:?} (before {before:?}), {report:?}"
    );
    assert!(report.len_after < report.len_before, "{report:?}");
    println!("compact: {before:?} -> {after:?}; {report:?}");

    // Nothing to roll back to.
    let r = Store::open(
        SimDisk::from_image(disk.image()),
        OpenOptions {
            writable: false,
            rollback: 1,
        },
    );
    assert!(
        matches!(r, Err(StoreError::NoSuchRoot { .. })),
        "{:?}",
        r.err()
    );

    // The same volume, cleanly closed.
    let report = verify_image(disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
    let (_, v) = reopen(disk.image(), &clock);
    assert_eq!(namespace_rows(&v), rows);
    assert_eq!(snapshot(&v), tree);
    assert_eq!(attrs(&v), stats);
    assert!(ref_problems(&v).is_empty());
}

#[test]
fn compact_after_deleting_everything_gives_the_space_back() {
    let empty = quiet();
    force_commit(&empty.vol);
    let empty_len = empty.disk.image().len() as u64;
    let empty_space = image_space(empty.disk.image());

    let f = quiet();
    squeezed_tree(&f);
    let v = &f.vol;
    for name in names(v, ROOT) {
        remove_tree(v, ROOT, &name);
    }
    assert_eq!(names(v, ROOT), Vec::<String>::new());
    v.commit_now().unwrap();
    let before = image_space(f.disk.image());
    let (report, disk, _) = compact_checked(f);
    let after = image_space(disk.image());
    println!("compact after rm: empty {empty_space:?}, {before:?} -> {after:?}; {report:?}");
    assert_eq!(after.data, 0, "{after:?}");
    assert!(after.slack() <= SLACK + METADATA_SLACK, "{after:?}");
    // What stays is metadata: redb keeps the pages the deleted rows used
    // (free inside its file, not zeroed), so the metadata doesn't fall back
    // to an empty volume's. It can still end below the uncompacted empty
    // fixture's (one-phase commits reclaim as they go), so no residue then.
    let residue = after.metadata.saturating_sub(empty_space.metadata);
    assert!(
        report.len_after <= empty_len + residue + SLACK + METADATA_SLACK,
        "{} > {empty_len} + metadata residue {residue}",
        report.len_after,
    );
}

/// Removes `name` in `parent` and everything under it.
fn remove_tree(v: &Volume, parent: Ino, name: &str) {
    let a = find(v, parent, name).unwrap();
    if a.kind == chonkfs_vfs::FileKind::Dir {
        for child in names(v, a.ino) {
            remove_tree(v, a.ino, &child);
        }
        v.rmdir(&CTX, parent, name.as_bytes()).unwrap();
    } else {
        v.unlink(&CTX, parent, name.as_bytes()).unwrap();
    }
}

#[test]
fn compact_refuses_a_volume_that_served_a_session() {
    let f = quiet();
    file_with(&f.vol, ROOT, "a", b"bytes");
    f.vol.init().unwrap();
    let disk = f.disk.clone();
    let r = f.vol.compact();
    assert!(matches!(r, Err(CoreError::InUse)), "{r:?}");
    // Closed, not left looking crashed, and nothing discarded.
    let (store, open) =
        Store::open(SimDisk::from_image(disk.image()), OpenOptions::default()).unwrap();
    assert!(open.was_clean);
    assert!(store.header().unwrap().roots.len() > 1);
}

// ---- the compaction fixed point (I-COMPACT-FIX) ----

/// How far a second `compact` right after the first may move the file.
const FIXED_POINT: u64 = 64 * 1024;
const TREE_DIRS: u64 = 200;
const TREE_FILES_PER_DIR: u64 = 15;

/// A tree big enough that redb has a lot to shrink once it is deleted:
/// `TREE_DIRS` directories of small text files, squeezed and committed.
fn wide_squeezed_tree(v: &Volume) {
    for d in 0..TREE_DIRS {
        let dir = mkdir(v, ROOT, &format!("d{d}"));
        for f in 0..TREE_FILES_PER_DIR {
            let seed = d * TREE_FILES_PER_DIR + f;
            file_with(
                v,
                dir,
                &format!("f{f}.txt"),
                &text(seed % 50, 200 + (seed as usize * 131) % 6000),
            );
        }
        if d % 20 == 19 {
            v.commit_now().unwrap();
        }
    }
    v.commit_now().unwrap();
    let r = v
        .squeeze(&SqueezeOptions {
            threads: 2,
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert!(r.packs > 0, "{r:?}");
}

/// Compacts the closed or committed `image` again; returns the report and
/// the compacted image.
fn compact_image(image: Vec<u8>) -> (CompactReport, Vec<u8>) {
    let clock = Arc::new(chonkfs_core::ManualClock::new(chonkfs_core::testing::START));
    let (disk, v) = reopen(image, &clock);
    let report = v.compact().unwrap();
    let image = disk.image();
    assert_eq!(report.len_after, image.len() as u64);
    let verified = verify_image(image.clone());
    assert!(verified.is_ok(), "{:?}", verified.problems);
    (report, image)
}

/// Non-hole metadata blocks of a committed image, checking that it opens
/// without redb repair.
fn metadata_blocks(image: Vec<u8>) -> u64 {
    metadata_shape(image).0
}

/// Non-hole metadata blocks and redb's logical length in a committed
/// image, checking that it opens without redb repair.
fn metadata_shape(image: Vec<u8>) -> (u64, u64) {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let mut meta = chonkfs_meta::Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open(), "redb needed repair");
    let r = meta.verify().unwrap();
    (r.blocks as u64, r.logical_len)
}

/// The report's `meta_len_after` is redb's length in the closed image,
/// and that file is no longer than its non-hole blocks plus a few pages:
/// the passes' transactions regrow redb's file after its compaction (it
/// has no free page left, so redb doubles it), and the second compaction
/// at the close must trim that again.
fn assert_meta_trimmed(report: &CompactReport, image: Vec<u8>, what: &str) {
    let (blocks, len) = metadata_shape(image);
    assert_eq!(report.meta_len_after, len, "{what}: report vs closed image");
    assert!(
        len <= blocks * chonkfs_meta::BLOCK_SIZE as u64 + 4 * chonkfs_meta::BLOCK_SIZE as u64,
        "{what}: closed redb file {len} B for {blocks} non-hole blocks: regrown with holes"
    );
}

fn assert_fixed_point(first: &CompactReport, second: &CompactReport, what: &str) {
    println!("{what}: first {first:?}, second {second:?}");
    assert_eq!(second.len_before, first.len_after, "{what}");
    assert!(
        first.len_after.abs_diff(second.len_after) <= FIXED_POINT,
        "{what}: a second compact moved the file {} -> {} (more than {FIXED_POINT})",
        first.len_after,
        second.len_after
    );
}

#[test]
fn a_second_compact_finds_nothing_to_gain() {
    let f = quiet();
    wide_squeezed_tree(&f.vol);
    let tree = snapshot(&f.vol);
    let disk = f.disk.clone();
    let first = f.vol.compact().unwrap();
    assert!(first.meta_len_after <= first.meta_len_before, "{first:?}");
    assert_meta_trimmed(&first, disk.image(), "populated");
    let (second, image) = compact_image(disk.image());
    // Margin: the second compact moves the file 24,576 B on this tree (1,372,160 -> 1,347,584,
    // recovery on) against the FIXED_POINT bound of 64 KiB. What is left of it: the closing
    // flush places the blocks it rewrites first-fit while their old copies are still pinned.
    assert_fixed_point(&first, &second, "populated");
    metadata_blocks(image.clone());
    let (_, v) = reopen(image, &f.clock);
    assert_eq!(snapshot(&v), tree);
}

#[test]
fn compact_after_deleting_a_wide_tree_reaches_its_fixed_point_at_once() {
    // What a fresh image comes to.
    let empty = quiet();
    force_commit(&empty.vol);
    let empty_disk = empty.disk.clone();
    let fresh = empty.vol.compact().unwrap().len_after;
    metadata_blocks(empty_disk.image());

    let f = quiet();
    wide_squeezed_tree(&f.vol);
    for name in names(&f.vol, ROOT) {
        remove_tree(&f.vol, ROOT, &name);
    }
    assert_eq!(names(&f.vol, ROOT), Vec::<String>::new());
    let disk = f.disk.clone();
    f.vol.close().unwrap();

    let (first, image) = compact_image(disk.image());
    assert!(
        first.meta_len_after < first.meta_len_before,
        "redb gave its free pages back: {first:?}"
    );
    assert_meta_trimmed(&first, image.clone(), "deleted");
    let blocks = metadata_blocks(image.clone());
    let space = image_space(image.clone());
    assert_eq!(space.data, 0, "{space:?}");
    let bound = fresh + FIXED_POINT + 2 * 16 * 1024 * blocks;
    println!("after rm + compact: fresh {fresh}, {blocks} metadata blocks, {space:?}");
    assert!(
        first.len_after <= bound,
        "deleted tree compacts to {} > fresh {fresh} + {FIXED_POINT} + 2 x 16 KiB x {blocks} blocks",
        first.len_after
    );
    let (second, _) = compact_image(image);
    assert_fixed_point(&first, &second, "deleted");
}

/// `(compressed blocks, raw blocks a compact would still compress)` of a
/// committed image, opened writable as `Meta` alone.
fn metadata_compression(image: Vec<u8>) -> (usize, usize) {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let mut meta = chonkfs_meta::Meta::open(Arc::new(store)).unwrap();
    let coded = meta.verify_with(&[]).unwrap().coded_blocks;
    (coded, meta.recompress().unwrap())
}

/// An image made before `compressed-meta` (raw blocks), upgraded: one
/// compact stores every block that compresses compressed (redb's own
/// compaction rewrites only some of them), and a second compact is still
/// within the fixed point.
#[test]
fn one_compact_converts_an_upgraded_image_and_reaches_its_fixed_point() {
    let f = fixture_featured(
        false,
        FeatureSet {
            incompat: INCOMPAT_PACKED,
            ..FeatureSet::default()
        },
    );
    wide_squeezed_tree(&f.vol);
    let tree = snapshot(&f.vol);
    let disk = f.disk.clone();
    f.vol.close().unwrap();
    // What `chonkfs upgrade` does.
    let disk = SimDisk::from_image(disk.image());
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    store
        .enable_features(CREATE_FEATURES.difference(&store.features().unwrap()))
        .unwrap();
    store.close().unwrap();
    let img = disk.image();
    let (coded, raw) = metadata_compression(img.clone());
    assert_eq!(coded, 0);
    assert!(raw > 50, "{raw} raw blocks that compress");

    let (first, image) = compact_image(img);
    let (coded, raw) = metadata_compression(image.clone());
    println!("upgraded: {coded} blocks compressed, {raw} left");
    assert!(coded > 50 && raw == 0, "{coded} compressed, {raw} left");
    let (second, image) = compact_image(image);
    assert_fixed_point(&first, &second, "upgraded");
    let (_, v) = reopen(image, &f.clock);
    assert_eq!(snapshot(&v), tree);
}
