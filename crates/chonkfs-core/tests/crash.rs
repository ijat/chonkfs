//! Power loss at every write of a file-system workload: each crash image must
//! open, pass fsck, and show exactly the tree of one commit boundary (the last
//! completed commit or the one in flight), never a mixture.
//!
//! Power loss is simulated by `SimDisk` (D21: crash tests never crash a mounted
//! daemon). Default runs sample the crash points to stay under a minute;
//! `CHONKFS_FULL_CRASH=1` runs every one.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chonkfs_core::testing::{fixture_with, orphans, reopen};
use chonkfs_core::{ManualClock, Volume, VolumeOptions, fsck};
use chonkfs_format::{CREATE_FEATURES, Settings};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store, StoreError};
use chonkfs_vfs::{Fh, Filesystem, Ino, SetAttr, XattrMode};
use common::*;

const ROUNDS: usize = 5;

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(chonkfs_core::testing::START))
}

fn truncate(v: &Volume, ino: Ino, size: u64) -> Result<(), chonkfs_vfs::VfsError> {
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

/// Names of the objects the rounds act on.
struct Names {
    d1: Ino,
    f1: Ino,
    f2: Ino,
    f3: Ino,
    open_f1: Option<Fh>,
}

/// One round of the workload. Errors (the disk lost power) propagate as `Err`.
fn round(v: &Volume, r: usize, n: &mut Option<Names>) -> Result<(), chonkfs_vfs::VfsError> {
    match r {
        1 => {
            let d1 = v.mkdir(&CTX, ROOT, b"d1", 0o755)?.attr.ino;
            v.mkdir(&CTX, d1, b"sub", 0o755)?;
            let (e, fh) = v.create(&CTX, d1, b"f1", 0o644, rw(), true)?;
            let f1 = e.attr.ino;
            v.write(f1, Some(fh), 0, &pattern(1, 70_000))?;
            v.release(f1, fh);
            let f2 = v.create(&CTX, ROOT, b"f2", 0o644, rw(), true)?.0.attr.ino;
            v.write(f2, None, 0, b"second file")?;
            v.setxattr(&CTX, f2, b"user.tag", b"one", XattrMode::Upsert)?;
            *n = Some(Names {
                d1,
                f1,
                f2,
                f3: Ino(0),
                open_f1: None,
            });
        }
        2 => {
            let n = n.as_mut().unwrap();
            // Overwrite across the block boundary at 65536.
            v.write(n.f1, None, 60_000, &pattern(2, 10_000))?;
            truncate(v, n.f2, 0)?;
            v.write(n.f2, None, 0, b"rewritten")?;
            let f3 = v.create(&CTX, ROOT, b"f3", 0o644, rw(), true)?.0.attr.ino;
            v.write(f3, None, 0, &pattern(3, 5_000))?;
            v.link(&CTX, f3, n.d1, b"f3-link")?;
            n.f3 = f3;
        }
        3 => {
            let n = n.as_mut().unwrap();
            // Rename over an existing file, and move a directory.
            v.rename(&CTX, ROOT, b"f2", ROOT, b"f3", Default::default())?;
            v.rename(&CTX, n.d1, b"sub", ROOT, b"sub2", Default::default())?;
            v.setxattr(&CTX, n.f1, b"user.a", b"alpha", XattrMode::Upsert)?;
        }
        4 => {
            let n = n.as_mut().unwrap();
            // Unlink with an open handle: the inode stays, as an orphan, across this commit.
            let fh = v.open(&CTX, n.f1, rw())?;
            n.open_f1 = Some(fh);
            v.unlink(&CTX, n.d1, b"f1")?;
            truncate(v, n.f3, 100)?;
            v.mkdir(&CTX, ROOT, b"tmp", 0o700)?;
            v.rmdir(&CTX, ROOT, b"tmp")?;
            v.removexattr(&CTX, n.f2, b"user.tag")?;
        }
        5 => {
            let n = n.as_mut().unwrap();
            let big = v.create(&CTX, ROOT, b"big", 0o644, rw(), true)?.0.attr.ino;
            v.write(big, None, 0, &pattern(5, 130_000))?;
            truncate(v, big, 200_000)?;
            if let Some(fh) = n.open_f1.take() {
                v.release(n.f1, fh);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

/// Formats an image on `disk` and runs the rounds, each ending in a commit.
/// Returns how many rounds committed, counting the format as round 0, or
/// `None` if even the format didn't complete. If `states` is given, records
/// the tree after every commit.
fn workload(disk: &Arc<SimDisk>, mut states: Option<&mut Vec<Tree>>) -> Option<usize> {
    let clock = clock();
    let store = Store::create(
        disk.clone(),
        CreateOptions {
            settings: Settings {
                case_sensitive: false,
                ..Settings::default()
            },
            features: CREATE_FEATURES,
            image_uuid: Some([7; 16]),
        },
    )
    .ok()?;
    let meta = Meta::create(Arc::new(store)).ok()?;
    Volume::format(&meta, chonkfs_core::testing::OWNER, clock.as_ref()).ok()?;
    let vol = Volume::open(
        meta,
        VolumeOptions {
            clock: clock.clone(),
            ..VolumeOptions::default()
        },
    )
    .ok()?;
    if let Some(s) = states.as_deref_mut() {
        s.push(snapshot(&vol));
    }
    let mut committed = 0;
    let mut names = None;
    for r in 1..=ROUNDS {
        if round(&vol, r, &mut names).is_err() || vol.commit_now().is_err() {
            return Some(committed);
        }
        committed = r;
        if let Some(s) = states.as_deref_mut() {
            s.push(snapshot(&vol));
        }
    }
    // Dropped without close: the last commit is all that exists, like a crash.
    Some(committed)
}

/// `None`: the image isn't a volume yet (power cut inside the format).
fn open_for_check(img: &[u8]) -> Option<Meta> {
    let (store, _) = match Store::open(
        SimDisk::from_image(img.to_vec()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    ) {
        Ok(s) => s,
        Err(StoreError::NoValidHeader) => return None,
        Err(e) => panic!("image doesn't open: {e}"),
    };
    store.meta_root().unwrap()?;
    Some(Meta::open(Arc::new(store)).unwrap())
}

fn check_image(img: &[u8], committed: Option<usize>, states: &[Tree]) {
    let Some(mut meta) = open_for_check(img) else {
        assert_eq!(
            committed, None,
            "image after commit {committed:?} isn't a volume"
        );
        return;
    };
    assert!(!meta.repaired_on_open(), "redb needed repair");
    let report = fsck(&mut meta).unwrap();
    if !report.stats.has_file_system {
        // Metadata committed, format not yet.
        assert_eq!(committed, None);
        return;
    }
    assert!(
        report.is_ok(),
        "fsck after commit {committed:?}: {:#?}",
        report.problems
    );
    let tree = snapshot(&Volume::open(meta, VolumeOptions::default()).unwrap());
    let last = committed.unwrap_or(0);
    let allowed = if committed.is_some() {
        vec![last, (last + 1).min(ROUNDS)]
    } else {
        vec![0]
    };
    let which = allowed
        .iter()
        .find(|&&j| tree == states[j])
        .unwrap_or_else(|| {
            panic!("tree matches none of the states {allowed:?} (last commit {committed:?})")
        });
    assert!(*which >= last);

    // Recovery: a writable open purges orphans; fsck stays clean; a further
    // round of work commits.
    let (disk, vol) = reopen(img.to_vec(), &clock());
    assert!(orphans(&vol).is_empty(), "orphans survive a writable open");
    assert!(tree == snapshot(&vol), "recovery changed the visible tree");
    vol.commit_now().unwrap();
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "fsck after recovery: {:#?}", r.problems);
    let dir = mkdir(&vol, ROOT, "after-recovery");
    file_with(&vol, dir, "new", &pattern(9, 70_000));
    vol.commit_now().unwrap();
    let r = chonkfs_core::testing::verify_image(disk.image());
    assert!(r.is_ok(), "fsck after one more round: {:#?}", r.problems);
    vol.close().unwrap();
}

#[test]
fn the_file_system_survives_power_loss_at_every_write() {
    let clean = SimDisk::new();
    let mut states = Vec::new();
    assert_eq!(workload(&clean, Some(&mut states)), Some(ROUNDS));
    assert_eq!(states.len(), ROUNDS + 1);
    assert!(
        states.windows(2).all(|w| w[0] != w[1]),
        "every round must change the tree"
    );
    // The rounds exercise what the plan lists.
    let last = &states[ROUNDS];
    assert!(last.contains_key("/f3") && last.contains_key("/sub2") && last.contains_key("/big"));
    assert_eq!(states[2]["/d1/f3-link"].nlink, 2);
    assert_eq!(last["/d1/f3-link"].nlink, 1, "its twin was renamed over");
    assert!(!last.contains_key("/d1/f1"));
    assert!(!last.contains_key("/tmp"));

    let total = clean.ops();
    let full = std::env::var_os("CHONKFS_FULL_CRASH").is_some();
    let stride = if full { 1 } else { (total / 150).max(1) };
    let points: Vec<u64> = (0..total).filter(|n| n % stride == 0).collect();
    let images = AtomicUsize::new(0);
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&n) = points.get(i) else { break };
                    let disk = SimDisk::new();
                    disk.crash_at(n);
                    let committed = workload(&disk, None);
                    for img in disk.crash_images() {
                        check_image(&img, committed, &states);
                        images.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    eprintln!(
        "checked {} crash images over {} of {total} crash points (stride {stride}, {workers} workers)",
        images.load(Ordering::Relaxed),
        points.len()
    );
}

/// Sanity check of the instrument: a tree compare that can't tell states apart
/// would make the test above vacuous.
#[test]
fn snapshots_tell_states_apart() {
    let f = fixture_with(false, |_| {});
    let before = snapshot(&f.vol);
    file_with(&f.vol, ROOT, "x", b"1");
    let after = snapshot(&f.vol);
    assert!(before != after);
    let ino = after["/x"].ino;
    f.vol.write(Ino(ino), None, 0, b"2").unwrap();
    assert!(after != snapshot(&f.vol));
}
