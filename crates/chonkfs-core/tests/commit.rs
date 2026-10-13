//! Commit machinery: the committer's deadlines (I-WINDOW, I-IDLE), group
//! commits for `fsync` and `sync` (I-DURABLE), whole-operation commits
//! (I-EPOCH), purge safety (H1), failure handling and the session lifecycle.
//!
//! Timing tests use short periods and poll with generous upper bounds; they
//! never assert on a fixed sleep. "The committer looked n times" is observed
//! through its wake-up counter.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_core::testing::{
    committed_sequence, committer_wakeups, fixture_with, has_failed, is_dirty, orphans, reopen,
    set_race_hook, tickets_taken, verify_image,
};
use chonkfs_core::{FILE_BLOCK, Volume};
use chonkfs_vfs::{Filesystem, Ino, OpenFlags, SetAttr, VfsError, XattrMode};
use common::*;

const MS: Duration = Duration::from_millis(1);
/// Upper bound for anything that should happen "soon"; generous on purpose.
const PATIENCE: Duration = Duration::from_secs(10);

fn timed(settle: Duration, interval: Duration) -> Fixture {
    fixture_with(false, |o| {
        o.settle = settle;
        o.commit_interval = interval;
    })
}

/// Polls `cond` until it holds; panics after `limit`.
fn wait_for(what: &str, limit: Duration, mut cond: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        thread::sleep(MS);
    }
    start.elapsed()
}

/// Waits until the committer has finished `n` more waits.
fn let_committer_look(v: &Volume, n: u64) {
    let base = committer_wakeups(v);
    wait_for("the committer to wake", PATIENCE, || {
        committer_wakeups(v) >= base + n
    });
}

fn read_all(v: &Volume, ino: Ino) -> Vec<u8> {
    let size = attr(v, ino).size;
    let mut out = Vec::new();
    while (out.len() as u64) < size {
        let chunk = v.read(ino, None, out.len() as u64, 1 << 20).unwrap();
        assert!(!chunk.is_empty());
        out.extend(chunk);
    }
    out
}

/// Every image a power cut right now could leave behind.
fn crash_images(f: &Fixture) -> Vec<Vec<u8>> {
    f.disk.crash_images()
}

/// Opens every possible post-crash image and runs `check` on it.
fn on_every_crash_image(f: &Fixture, check: impl Fn(&Volume)) {
    for image in crash_images(f) {
        let (_, vol) = reopen(image, &f.clock);
        check(&vol);
    }
}

#[test]
fn an_idle_volume_never_commits() {
    let f = timed(5 * MS, 20 * MS);
    let v = &f.vol;
    let dir = mkdir(v, ROOT, "d");
    let file = touch(v, dir, "f");
    v.commit_now().unwrap();
    v.init().unwrap();
    let before = committed_sequence(v);
    // Reads, lookups, forgets and handles change nothing on disk.
    for _ in 0..20 {
        find(v, dir, "f").unwrap();
        attr(v, file);
        names(v, dir);
        let fh = v.open(&CTX, file, rw()).unwrap();
        v.release(file, fh);
    }
    let_committer_look(v, 5);
    assert_eq!(committed_sequence(v), before);
    v.destroy();
}

#[test]
fn one_change_is_committed_once_the_volume_settles() {
    let settle = 50 * MS;
    let f = timed(settle, Duration::from_secs(60));
    let v = &f.vol;
    v.init().unwrap();
    let before = committed_sequence(v);
    let start = Instant::now();
    mkdir(v, ROOT, "d");
    // tick = settle / 2; the bound adds 2 s of slack for a loaded machine.
    let limit = settle + settle / 2 + Duration::from_secs(2);
    wait_for("the settle commit", limit, || {
        committed_sequence(v) > before
    });
    assert!(
        start.elapsed() >= settle,
        "committed before the volume was quiet for `settle`"
    );
    // Exactly one commit, then idle again.
    let_committer_look(v, 3);
    assert_eq!(committed_sequence(v), before + 1);
    v.destroy();
}

#[test]
fn a_busy_volume_commits_at_least_every_interval() {
    let (settle, interval) = (40 * MS, 200 * MS);
    let f = timed(settle, interval);
    let v = &f.vol;
    v.init().unwrap();
    let before = committed_sequence(v);
    let ino = touch(v, ROOT, "f");
    let start = Instant::now();
    let mut n = 0u64;
    // A change every settle / 4 never lets the volume settle.
    while start.elapsed() < 3 * interval {
        v.write(ino, None, n * 8, &n.to_le_bytes()).unwrap();
        n += 1;
        thread::sleep(settle / 4);
    }
    let commits = committed_sequence(v) - before;
    assert!(commits >= 2, "{commits} commits in 3 intervals of writes");
    v.destroy();
}

#[test]
fn concurrent_fsyncs_share_commits_and_are_durable() {
    const THREADS: usize = 16;
    let f = fixture(false);
    let v = &f.vol;
    let files: Vec<Ino> = (0..THREADS)
        .map(|i| touch(v, ROOT, &format!("f{i}")))
        .collect();
    v.commit_now().unwrap();
    let before = committed_sequence(v);
    let barrier = Barrier::new(THREADS);
    thread::scope(|s| {
        for (i, ino) in files.iter().enumerate() {
            let barrier = &barrier;
            s.spawn(move || {
                v.write(*ino, None, 0, &pattern(i as u8, 3000)).unwrap();
                barrier.wait();
                v.fsync(*ino, None, false).unwrap();
            });
        }
    });
    let commits = committed_sequence(v) - before;
    assert!(
        (1..THREADS as u64).contains(&commits),
        "{commits} commits for {THREADS} fsyncs"
    );
    on_every_crash_image(&f, |vol| {
        for (i, ino) in files.iter().enumerate() {
            assert_eq!(read_all(vol, *ino), pattern(i as u8, 3000), "file {i}");
        }
    });
}

/// I-DURABLE under contention: with one thread changing the volume and
/// another committing in a loop, `fsync` must not return on the strength of a
/// commit that began before the change (the group-commit off-by-one). Right
/// after it returns, nothing uncommitted may be left: no other thread changes
/// anything.
#[test]
fn fsync_never_returns_on_a_commit_that_began_before_the_change() {
    const ROUNDS: usize = 2000;
    let f = fixture(false);
    let v = &f.vol;
    let done = AtomicBool::new(false);
    let mut missed = 0;
    thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                v.commit_now().unwrap();
            }
        });
        for i in 0..ROUNDS {
            let e = v
                .mkdir(&CTX, ROOT, format!("d{i}").as_bytes(), 0o755)
                .unwrap();
            v.forget(e.attr.ino, 1);
            v.fsync(ROOT, None, false).unwrap();
            if is_dirty(v) {
                missed += 1;
            }
        }
        done.store(true, Ordering::Relaxed);
    });
    assert_eq!(missed, 0, "fsync returned with its change uncommitted");
}

#[test]
fn write_then_fsync_then_drop_without_close_keeps_the_data() {
    let f = fixture(false);
    let ino = touch(&f.vol, ROOT, "f");
    f.vol.write(ino, None, 0, &pattern(9, 70_000)).unwrap();
    f.vol.fsync(ino, None, true).unwrap();
    let Fixture { disk, clock, vol } = f;
    drop(vol);
    for image in disk.crash_images() {
        let (_, reopened) = reopen(image, &clock);
        assert_eq!(read_all(&reopened, ino), pattern(9, 70_000));
    }
}

#[test]
fn with_sync_every_mutation_is_durable_when_it_returns() {
    let f = fixture_with(false, |o| o.sync = true);
    let v = &f.vol;
    let dir = v.mkdir(&CTX, ROOT, b"d", 0o755).unwrap().attr.ino;
    on_every_crash_image(&f, |vol| assert_eq!(find(vol, ROOT, "d").unwrap().ino, dir));

    let (e, fh) = v.create(&CTX, dir, b"f", 0o644, rw(), true).unwrap();
    let ino = e.attr.ino;
    on_every_crash_image(&f, |vol| assert_eq!(names(vol, dir), ["f"]));

    v.write(ino, Some(fh), 0, &pattern(3, 5000)).unwrap();
    on_every_crash_image(&f, |vol| assert_eq!(read_all(vol, ino), pattern(3, 5000)));

    let shrink = SetAttr {
        size: Some(100),
        ..SetAttr::default()
    };
    v.setattr(&CTX, ino, Some(fh), &shrink).unwrap();
    on_every_crash_image(&f, |vol| assert_eq!(attr(vol, ino).size, 100));

    v.setxattr(&CTX, ino, b"user.k", b"v", XattrMode::Upsert)
        .unwrap();
    on_every_crash_image(&f, |vol| {
        assert_eq!(vol.getxattr(ino, b"user.k").unwrap(), b"v")
    });

    rename(v, dir, "f", ROOT, "g").unwrap();
    on_every_crash_image(&f, |vol| assert_eq!(find(vol, ROOT, "g").unwrap().ino, ino));

    v.link(&CTX, ino, dir, b"h").unwrap();
    on_every_crash_image(&f, |vol| assert_eq!(attr(vol, ino).nlink, 2));

    v.unlink(&CTX, ROOT, b"g").unwrap();
    on_every_crash_image(&f, |vol| assert!(find(vol, ROOT, "g").is_err()));

    let truncating = OpenFlags {
        truncate: true,
        ..rw()
    };
    let fh2 = v.open(&CTX, ino, truncating).unwrap();
    on_every_crash_image(&f, |vol| assert_eq!(attr(vol, ino).size, 0));

    // Reads and handle bookkeeping commit nothing.
    let before = committed_sequence(v);
    find(v, dir, "h").unwrap();
    names(v, dir);
    v.read(ino, Some(fh), 0, 10).unwrap();
    let fh3 = v.open(&CTX, ino, rw()).unwrap();
    for h in [fh, fh2, fh3] {
        v.release(ino, h);
    }
    assert_eq!(committed_sequence(v), before);
}

#[test]
fn destroy_with_an_open_unlinked_file_lets_close_purge_it() {
    let f = timed(5 * MS, 20 * MS);
    let (ino, _fh) = create_file(&f.vol, ROOT, "f");
    f.vol.write(ino, None, 0, &pattern(1, 200_000)).unwrap();
    f.vol.init().unwrap();
    f.vol.unlink(&CTX, ROOT, b"f").unwrap();
    // A forced unmount: no release, no forget.
    f.vol.destroy();
    // destroy itself let go of the kernel's references: a commit purges.
    f.vol.commit_now().unwrap();
    assert!(orphans(&f.vol).is_empty());
    let Fixture { disk, clock, vol } = f;
    vol.close().unwrap();
    let report = verify_image(disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
    let (_, reopened) = reopen(disk.image(), &clock);
    assert!(orphans(&reopened).is_empty());
}

#[test]
fn the_committer_purges_an_orphan_once_its_last_handle_goes() {
    let f = timed(5 * MS, 20 * MS);
    let v = &f.vol;
    let (ino, fh) = create_file(v, ROOT, "f");
    v.write(ino, None, 0, &pattern(2, 100_000)).unwrap();
    v.forget(ino, 1);
    v.init().unwrap();
    let before = committed_sequence(v);
    v.unlink(&CTX, ROOT, b"f").unwrap();
    wait_for("the unlink to be committed", PATIENCE, || {
        committed_sequence(v) > before
    });
    let_committer_look(v, 3);
    assert_eq!(orphans(v), [ino.0], "still open: must stay");
    let unlinked = committed_sequence(v);
    v.release(ino, fh);
    wait_for("the purge to be committed", PATIENCE, || {
        committed_sequence(v) > unlinked
    });
    assert!(orphans(v).is_empty());
    let_committer_look(v, 3);
    assert_eq!(
        committed_sequence(v),
        unlinked + 1,
        "one purge commit, then idle"
    );
    v.destroy();
    let report = verify_image(f.disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
}

#[test]
fn init_starts_one_committer_per_volume() {
    let f = timed(5 * MS, 20 * MS);
    f.vol.init().unwrap();
    assert_eq!(f.vol.init(), Err(VfsError::Busy));
    f.vol.destroy();
    assert_eq!(
        f.vol.init(),
        Err(VfsError::Busy),
        "a volume serves one session"
    );
}

#[test]
fn a_read_only_volume_starts_no_committer_and_never_commits() {
    let f = fixture(false);
    touch(&f.vol, ROOT, "f");
    f.vol.commit_now().unwrap();
    let (store, _) = chonkfs_store::Store::open(
        chonkfs_store::testing::SimDisk::from_image(f.disk.image()),
        chonkfs_store::OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = chonkfs_meta::Meta::open(Arc::new(store)).unwrap();
    let ro = Volume::open(
        meta,
        chonkfs_core::VolumeOptions {
            settle: MS,
            commit_interval: MS,
            ..chonkfs_core::VolumeOptions::default()
        },
    )
    .unwrap();
    ro.init().unwrap();
    find(&ro, ROOT, "f").unwrap();
    assert_eq!(committer_wakeups(&ro), 0);
    ro.commit_now().unwrap();
    ro.destroy();
    ro.close().unwrap();
}

/// Runs `call` on another thread and fails the test if it takes longer than
/// `limit`: a failed volume must answer, not block.
fn promptly<T: Send + 'static>(limit: Duration, call: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(call());
    });
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("call didn't return within {limit:?}"))
}

#[test]
fn a_power_cut_during_a_periodic_commit_fails_the_volume_promptly() {
    let f = timed(5 * MS, 20 * MS);
    let ino = touch(&f.vol, ROOT, "f");
    f.vol.write(ino, None, 0, &pattern(4, 10_000)).unwrap();
    f.vol.commit_now().unwrap();
    let Fixture { disk, vol, .. } = f;
    let vol = Arc::new(vol);
    vol.init().unwrap();
    // The next disk write fails. A mkdir only touches RAM, so the first
    // write to the disk is the committer's.
    disk.crash_at(disk.ops());
    vol.mkdir(&CTX, ROOT, b"d", 0o755).unwrap();
    wait_for("the commit to fail", PATIENCE, || has_failed(&vol));

    let v = vol.clone();
    let write = promptly(Duration::from_secs(2), move || v.write(ino, None, 0, b"x"));
    assert!(matches!(write, Err(VfsError::Io(_))), "{write:?}");
    let v = vol.clone();
    let mk = promptly(Duration::from_secs(2), move || {
        v.mkdir(&CTX, ROOT, b"e", 0o755).map(|_| ())
    });
    assert!(matches!(mk, Err(VfsError::Io(_))), "{mk:?}");
    let v = vol.clone();
    let sync = promptly(Duration::from_secs(2), move || v.fsync(ino, None, false));
    assert!(matches!(sync, Err(VfsError::Io(_))), "{sync:?}");
    // Reads still work, and the committed state is what they see.
    assert_eq!(read_all(&vol, ino), pattern(4, 10_000));
    assert_eq!(find(&vol, ROOT, "f").unwrap().ino, ino);
    assert!(names(&vol, ROOT).contains(&"f".to_string()));

    vol.destroy();
    let vol = Arc::into_inner(vol).unwrap();
    assert!(vol.close().is_err(), "close must report the failure");
}

/// Per-thread model for the mixed workload: file name -> contents.
type Model = BTreeMap<String, Vec<u8>>;

/// A small deterministic generator (xorshift), so failures replay.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn workload(v: &Volume, dir: Ino, seed: u64, ops: usize) -> Model {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut model = Model::new();
    for _ in 0..ops {
        let name = format!("f{}", rng.below(6));
        match rng.below(10) {
            0..=1 => {
                if let std::collections::btree_map::Entry::Vacant(slot) = model.entry(name) {
                    touch(v, dir, slot.key());
                    slot.insert(Vec::new());
                }
            }
            2..=6 => {
                if let Some(data) = model.get_mut(&name) {
                    let ino = find(v, dir, &name).unwrap().ino;
                    let at = rng.below(3 * u64::from(FILE_BLOCK)) as usize;
                    let len = 1 + rng.below(2 * u64::from(FILE_BLOCK)) as usize;
                    let bytes = pattern(rng.below(256) as u8, len);
                    v.write(ino, None, at as u64, &bytes).unwrap();
                    if data.len() < at + len {
                        data.resize(at + len, 0);
                    }
                    data[at..at + len].copy_from_slice(&bytes);
                }
            }
            7..=8 => {
                let to = format!("f{}", rng.below(6));
                if model.contains_key(&name) && name != to {
                    rename(v, dir, &name, dir, &to).unwrap();
                    let data = model.remove(&name).unwrap();
                    model.insert(to, data);
                }
            }
            _ => {
                if model.remove(&name).is_some() {
                    v.unlink(&CTX, dir, name.as_bytes()).unwrap();
                }
            }
        }
    }
    model
}

#[test]
fn eight_threads_with_a_running_committer_match_the_model_after_reopen() {
    const THREADS: u64 = 8;
    let f = timed(10 * MS, 30 * MS);
    let v = &f.vol;
    let dirs: Vec<Ino> = (0..THREADS)
        .map(|i| mkdir(v, ROOT, &format!("t{i}")))
        .collect();
    v.init().unwrap();
    let before = committed_sequence(v);
    let models: Vec<Model> = thread::scope(|s| {
        let handles: Vec<_> = dirs
            .iter()
            .enumerate()
            .map(|(i, dir)| s.spawn(move || workload(v, *dir, i as u64 + 1, 150)))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert!(
        committed_sequence(v) > before,
        "the committer never committed during the workload"
    );
    v.destroy();
    let Fixture { disk, clock, vol } = f;
    vol.close().unwrap();
    let report = verify_image(disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);

    let (_, reopened) = reopen(disk.image(), &clock);
    for (dir, model) in dirs.iter().zip(&models) {
        let listed = names(&reopened, *dir);
        assert_eq!(listed, model.keys().cloned().collect::<Vec<_>>());
        for (name, data) in model {
            let ino = find(&reopened, *dir, name).unwrap().ino;
            assert_eq!(&read_all(&reopened, ino), data, "{name}");
        }
    }
}

/// I-EPOCH: a commit that ran in the middle of an operation would capture
/// extents it allocated but no committed mapping references yet (a leak in
/// the committed image), or mappings to extents not yet written.
#[test]
fn commits_racing_writers_capture_only_whole_operations() {
    const ROUNDS: usize = 150;
    let f = fixture(false);
    let v = &f.vol;
    let files: Vec<Ino> = (0..4).map(|i| touch(v, ROOT, &format!("f{i}"))).collect();
    let stop = AtomicBool::new(false);
    thread::scope(|s| {
        for (i, ino) in files.iter().enumerate() {
            let stop = &stop;
            s.spawn(move || {
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let at = (n % 5) * u64::from(FILE_BLOCK) / 2;
                    v.write(
                        *ino,
                        None,
                        at,
                        &pattern((i as u8).wrapping_add(n as u8), 100_000),
                    )
                    .unwrap();
                    n += 1;
                }
            });
        }
        let checker = s.spawn(|| {
            for round in 0..ROUNDS {
                v.commit_now().unwrap();
                let report = verify_image(f.disk.image());
                if !report.is_ok() {
                    stop.store(true, Ordering::Relaxed);
                    panic!("round {round}: {:?}", report.problems);
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
        checker.join().unwrap();
    });
}

/// H1: an entry or handle handed out while an unlink and a purge race it
/// must stay usable until it is forgotten or released.
#[test]
fn lookups_and_opens_racing_unlink_and_purge_never_see_a_purged_inode() {
    const ROUNDS: u64 = 3000;
    let f = fixture(false);
    let v = &f.vol;
    let latest = AtomicU64::new(0);
    let done = AtomicBool::new(false);
    let stale = AtomicU64::new(0);
    let handed_out = AtomicU64::new(0);
    thread::scope(|s| {
        // Creates and unlinks "f" over and over.
        s.spawn(|| {
            for _ in 0..ROUNDS {
                if let Ok((e, fh)) = v.create(&CTX, ROOT, b"f", 0o644, rw(), true) {
                    latest.store(e.attr.ino.0, Ordering::Relaxed);
                    v.release(e.attr.ino, fh);
                    v.forget(e.attr.ino, 1);
                }
                let _ = v.unlink(&CTX, ROOT, b"f");
            }
            done.store(true, Ordering::Relaxed);
        });
        // Commits (and so purges) as fast as it can.
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                v.commit_now().unwrap();
            }
        });
        for _ in 0..2 {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    if let Ok(e) = v.lookup(ROOT, b"f") {
                        handed_out.fetch_add(1, Ordering::Relaxed);
                        if v.getattr(e.attr.ino, None) == Err(VfsError::NotFound) {
                            stale.fetch_add(1, Ordering::Relaxed);
                        }
                        v.forget(e.attr.ino, 1);
                    }
                }
            });
        }
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let ino = Ino(latest.load(Ordering::Relaxed));
                if ino.0 == 0 {
                    continue;
                }
                if let Ok(fh) = v.open(&CTX, ino, rw()) {
                    handed_out.fetch_add(1, Ordering::Relaxed);
                    if v.getattr(ino, Some(fh)) == Err(VfsError::NotFound) {
                        stale.fetch_add(1, Ordering::Relaxed);
                    }
                    v.release(ino, fh);
                }
            }
        });
    });
    assert!(handed_out.load(Ordering::Relaxed) > 0, "the race never ran");
    assert_eq!(stale.load(Ordering::Relaxed), 0, "entries of purged inodes");
    let _ = v.commit_now();
    assert!(orphans(v).is_empty(), "nothing refers to them any more");
}

#[test]
fn fsync_of_a_clean_volume_commits_nothing() {
    let f = fixture(false);
    touch(&f.vol, ROOT, "f");
    f.vol.fsync(ROOT, None, false).unwrap();
    let before = committed_sequence(&f.vol);
    for _ in 0..3 {
        f.vol.fsync(ROOT, None, false).unwrap();
        f.vol.fsyncdir(ROOT, None, true).unwrap();
        f.vol.commit_now().unwrap();
    }
    assert_eq!(committed_sequence(&f.vol), before, "I-IDLE");
}

/// Runs `race` on another thread from inside the race window named `at`
/// (the first time the volume reaches it), and gives it `patience` to
/// finish before the window closes. A correct volume blocks the racing
/// commit until the window closes, so the wait runs out; a broken one lets
/// it finish inside the window.
fn race_once(
    vol: &Arc<Volume>,
    at: &'static str,
    patience: Duration,
    race: impl Fn(&Volume) + Send + Sync + 'static,
) -> Arc<Mutex<Option<thread::JoinHandle<()>>>> {
    let weak: Weak<Volume> = Arc::downgrade(vol);
    let fired = AtomicBool::new(false);
    let racer: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::default();
    let slot = racer.clone();
    let race = Arc::new(race);
    set_race_hook(vol, move |point| {
        if point != at || fired.swap(true, Ordering::SeqCst) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (weak, race) = (weak.clone(), race.clone());
        let handle = thread::spawn(move || {
            if let Some(vol) = weak.upgrade() {
                race(&vol);
            }
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(patience);
        *slot.lock().unwrap() = Some(handle);
    });
    racer
}

fn join_racer(racer: &Arc<Mutex<Option<thread::JoinHandle<()>>>>) {
    let handle = racer.lock().unwrap().take();
    handle
        .expect("the race window was never reached")
        .join()
        .unwrap();
}

/// H1, deterministically: an unlink and a purging commit run between
/// lookup's read and the reference it counts.
#[test]
fn a_lookup_keeps_its_inode_when_an_unlink_and_purge_race_it() {
    let vol = Arc::new(fixture(false).vol);
    let ino = touch(&vol, ROOT, "f");
    let racer = race_once(&vol, "lookup", Duration::from_millis(500), |v| {
        v.unlink(&CTX, ROOT, b"f").unwrap();
        v.commit_now().unwrap();
    });
    let e = vol.lookup(ROOT, b"f").unwrap();
    join_racer(&racer);
    assert_eq!(e.attr.ino, ino);
    assert_eq!(
        vol.getattr(ino, None).map(|a| a.nlink),
        Ok(0),
        "the entry handed out must stay valid until forgotten"
    );
    vol.forget(ino, 1);
    vol.commit_now().unwrap();
    assert!(orphans(&vol).is_empty());
}

/// H1 for handles: an unlink and a purging commit run between open's read
/// and the handle it registers.
#[test]
fn an_open_keeps_its_inode_when_an_unlink_and_purge_race_it() {
    let vol = Arc::new(fixture(false).vol);
    let ino = touch(&vol, ROOT, "f");
    let racer = race_once(&vol, "open", Duration::from_millis(500), |v| {
        v.unlink(&CTX, ROOT, b"f").unwrap();
        v.commit_now().unwrap();
    });
    let fh = vol.open(&CTX, ino, rw()).unwrap();
    join_racer(&racer);
    assert_eq!(vol.getattr(ino, Some(fh)).map(|a| a.nlink), Ok(0));
    vol.write(ino, Some(fh), 0, b"still usable").unwrap();
    vol.release(ino, fh);
    vol.commit_now().unwrap();
    assert!(orphans(&vol).is_empty());
}

/// The group-commit off-by-one, deterministically: a change and its fsync
/// arrive after a commit captured its state but before that commit marked
/// its tickets done. The fsync must run a commit of its own.
#[test]
fn an_fsync_arriving_as_a_commit_finishes_waits_for_the_next_one() {
    let vol = Arc::new(fixture(false).vol);
    let weak = Arc::downgrade(&vol);
    let fired = AtomicBool::new(false);
    let verdict: Arc<Mutex<Option<bool>>> = Arc::default();
    let racer: Arc<Mutex<Option<thread::JoinHandle<()>>>> = Arc::default();
    let (verdict2, slot) = (verdict.clone(), racer.clone());
    set_race_hook(&vol, move |point| {
        if point != "commit:finish" || fired.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(v) = weak.upgrade() else { return };
        let taken = tickets_taken(&v);
        let (w, verdict) = (weak.clone(), verdict2.clone());
        let handle = thread::spawn(move || {
            let Some(v) = w.upgrade() else { return };
            let e = v.mkdir(&CTX, ROOT, b"late", 0o755).unwrap();
            v.forget(e.attr.ino, 1);
            v.fsync(ROOT, None, false).unwrap();
            *verdict.lock().unwrap() = Some(is_dirty(&v));
        });
        // Hold the commit here until the late fsync has its ticket.
        let start = Instant::now();
        while tickets_taken(&v) == taken && start.elapsed() < PATIENCE {
            thread::sleep(MS);
        }
        *slot.lock().unwrap() = Some(handle);
    });
    let e = vol.mkdir(&CTX, ROOT, b"early", 0o755).unwrap();
    vol.forget(e.attr.ino, 1);
    vol.commit_now().unwrap();
    join_racer(&racer);
    assert_eq!(
        *verdict.lock().unwrap(),
        Some(false),
        "the late fsync returned with its change uncommitted"
    );
}
