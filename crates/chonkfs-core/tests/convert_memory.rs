//! Converting a volume and checking the copy take the same memory whatever the
//! volume's size (DECISIONS.md D8). Alone in its binary: it counts every
//! allocation of the process.
//!
//! It does not see the check hold every pack's recovery row again: the two
//! volumes have 40 and 160 packs, whose rows stay far under [`SLACK`], and
//! thousands of real packs would make the test slow. `fsck.rs` says what the
//! check may keep.

#![allow(clippy::unwrap_used)]

mod common;

use std::alloc::System;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cap::Cap;
use chonkfs_core::testing::{OWNER, START, force_commit};
use chonkfs_core::{
    ManualClock, SqueezeOptions, Volume, VolumeOptions, convert, create_target, estimate, fsck,
};
use chonkfs_format::CREATE_FEATURES;
use chonkfs_meta::{Meta, WALK_CACHE_BYTES};
use chonkfs_store::{Backing, CreateOptions, FileBacking, OpenOptions, Store};
use chonkfs_vfs::Filesystem;
use common::*;

/// Only counts; the limit is never reached.
#[global_allocator]
static HEAP: Cap<System> = Cap::new(System, usize::MAX);

/// How much more the larger volume may take. A little is expected: the page
/// tables, and what the check keeps of each pack. The larger one has 30,720
/// more blocks and 12 MiB more attributes; holding on to the pages read, or to
/// every block's extent once, takes 4 MiB and more.
const SLACK: usize = 3 << 20;

/// An image file that notes the most heap in use at any read or write of it.
/// What a phase holds for the whole volume is held while it does those.
#[derive(Debug, Clone)]
struct Watched(Arc<FileBacking>, Arc<AtomicUsize>);

impl Watched {
    fn note(&self) {
        self.1.fetch_max(HEAP.allocated(), Ordering::Relaxed);
    }
}

impl Backing for Watched {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.note();
        self.0.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.note();
        self.0.write_at(offset, data)
    }
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    /// No power cut here, and a full flush is slow.
    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

/// A volume of `scale` times 1024 single blocks of file data and 4 packs, and
/// `attributes` MiB of big attributes: 12 are enough to fill the caches and a
/// batch of rows.
fn make(path: &Path, scale: u64, attributes: u64) {
    let store = Store::create(
        FileBacking::create(path).unwrap(),
        CreateOptions {
            features: CREATE_FEATURES,
            ..CreateOptions::default()
        },
    )
    .unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    let clock = Arc::new(ManualClock::new(START));
    Volume::format(&meta, OWNER, clock.as_ref()).unwrap();
    let options = VolumeOptions {
        clock,
        ..VolumeOptions::default()
    };
    let vol = Volume::open(meta, options).unwrap();
    let blocks = |name: &str, seeds: std::ops::Range<u64>, len: usize| {
        let (ino, fh) = create_file(&vol, ROOT, name);
        for (at, seed) in (0u64..).zip(seeds) {
            vol.write(ino, Some(fh), at << 16, &noise(seed, len))
                .unwrap();
        }
        vol.release(ino, fh);
        ino
    };
    // Whole 1 MiB packs, each with recovery data.
    blocks("packed", 0..scale * 4 * 16, 1 << 16);
    vol.squeeze(&SqueezeOptions::default()).unwrap();
    for part in 0..scale {
        let first = (part + 1) << 32;
        blocks(&format!("blocks {part}"), first..first + 1024, 100);
    }
    for i in 0..attributes {
        let ino = touch(&vol, ROOT, &format!("attributes {i}"));
        for j in 0..18 {
            set_xattr(&vol, ino, &format!("user.{j}"), &noise(i << 8 | j, 60_000));
        }
    }
    force_commit(&vol);
}

fn open(image: &Watched) -> Meta {
    let options = OpenOptions::default();
    let (store, _) = Store::open(image.clone(), options).unwrap();
    Meta::open_with_cache(Arc::new(store), WALK_CACHE_BYTES).unwrap()
}

/// The most heap the copy of the volume at `path` takes, and the check after
/// it, as `chonkfs encrypt` does them (the source stays open for the check).
fn peaks(path: &Path) -> (usize, usize) {
    let peak = Arc::new(AtomicUsize::new(0));
    let watched = |backing| Watched(Arc::new(backing), peak.clone());
    let source = watched(FileBacking::open(path, false).unwrap());
    let new = watched(FileBacking::create(&path.with_extension("new")).unwrap());

    let before = HEAP.allocated();
    let source = open(&source);
    estimate(&source).unwrap();
    let target = Arc::new(create_target(&source, new.clone(), None).unwrap());
    convert(&source, target.clone(), None, &|| false).unwrap();
    Arc::into_inner(target).unwrap().close().unwrap();
    let copy = peak.swap(0, Ordering::Relaxed) - before;

    let mut copied = open(&new);
    let report = fsck(&mut copied).unwrap();
    assert!(report.is_ok(), "{:#?}", report.problems);
    assert!(report.stats.extents > 0 && report.stats.recovery_rows > 0);
    (copy, peak.load(Ordering::Relaxed) - before)
}

#[test]
fn a_volume_of_four_times_the_size_takes_no_more_memory() {
    let dir = tempfile::tempdir().unwrap();
    let measure = |scale: u64, attributes: u64| {
        let path = dir.path().join(format!("{scale}.chonk"));
        make(&path, scale, attributes);
        peaks(&path)
    };
    let (small, large) = (measure(10, 12), measure(40, 24));
    eprintln!("copy and check: {small:?}, then {large:?} bytes");
    assert!(large.0 < small.0 + SLACK, "copy: {small:?}, {large:?}");
    assert!(large.1 < small.1 + SLACK, "check: {small:?}, {large:?}");
}
