//! Whole-volume totals (`Volume::totals`): exact counts on a small tree, the
//! stop flag, and the timing of a scan over many inodes (`measure_totals_scan`,
//! `#[ignore]`: run it by hand in release, see DECISIONS.md → app-split).

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use chonkfs_core::testing::{OWNER, START};
use chonkfs_core::{ManualClock, Volume, VolumeOptions, VolumeTotals};
use chonkfs_format::{CREATE_FEATURES, Settings};
use chonkfs_meta::Meta;
use chonkfs_store::{CreateOptions, FileBacking, OpenOptions, Store};
use chonkfs_vfs::{Filesystem, Ino, SetAttr};
use common::*;

fn write_file(f: &Fixture, name: &str, len: usize) -> Ino {
    let (ino, fh) = create_file(&f.vol, ROOT, name);
    if len > 0 {
        f.vol.write(ino, Some(fh), 0, &vec![7; len]).unwrap();
    }
    f.vol.release(ino, fh);
    f.vol.forget(ino, 1);
    ino
}

fn totals(v: &Volume) -> VolumeTotals {
    v.totals(&AtomicBool::new(false)).unwrap().unwrap()
}

#[test]
fn counts_regular_files_once_and_sums_their_sizes() {
    let f = fixture(true);
    let v = &f.vol;
    let before = totals(v);
    assert_eq!((before.logical_bytes, before.logical_files), (0, 0));

    write_file(&f, "empty", 0);
    write_file(&f, "one", 1);
    let four_k = write_file(&f, "four-k", 4096);
    let sparse = write_file(&f, "sparse", 0);
    v.setattr(
        &CTX,
        sparse,
        None,
        &SetAttr {
            size: Some(10 << 20),
            ..SetAttr::default()
        },
    )
    .unwrap();
    let dir = mkdir(v, ROOT, "dir");
    touch(v, dir, "inner");
    let link = v.symlink(&CTX, ROOT, b"sym", b"four-k").unwrap();
    v.forget(link.attr.ino, 1);
    // A second name for an existing file must not count it twice.
    let hard = v.link(&CTX, four_k, dir, b"again").unwrap();
    v.forget(hard.attr.ino, 1);

    let t = totals(v);
    assert_eq!(t.logical_files, 5, "empty, one, four-k, sparse, inner");
    assert_eq!(t.logical_bytes, 1 + 4096 + (10 << 20));
    assert_eq!(
        t.image_bytes,
        f.disk.image().len() as u64,
        "the image size is the backing's length"
    );
}

#[test]
fn a_stop_requested_first_gives_none() {
    let f = fixture(true);
    touch(&f.vol, ROOT, "a");
    let stop = AtomicBool::new(true);
    assert_eq!(f.vol.totals(&stop).unwrap(), None);
}

/// A file-backed volume in `dir`, opened for writing.
fn make_volume(dir: &Path) -> Volume {
    let store = Store::create(
        FileBacking::create(&dir.join("t.chonk")).unwrap(),
        CreateOptions {
            settings: Settings::default(),
            features: CREATE_FEATURES,
            image_uuid: Some([7; 16]),
        },
    )
    .unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    let clock = ManualClock::new(START);
    Volume::format(&meta, OWNER, &clock).unwrap();
    Volume::open(
        meta,
        VolumeOptions {
            clock: Arc::new(clock),
            ..VolumeOptions::default()
        },
    )
    .unwrap()
}

/// The image in `dir` opened read-only, as a fresh daemon or `chonkfs info`
/// sees it: nothing cached by this process.
fn reopen_read_only(dir: &Path) -> Volume {
    let (store, _) = Store::open(
        FileBacking::open(&dir.join("t.chonk"), false).unwrap(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    Volume::open(meta, VolumeOptions::default()).unwrap()
}

/// P-STATS: how long one scan takes over a large inode table. Files are
/// empty (the scan reads inode rows only), spread over directories of
/// 1000 so no directory is huge.
#[test]
#[ignore = "timing measurement; run by hand in release with --nocapture"]
fn measure_totals_scan() {
    for files in [36_067u64, 1_000_000] {
        let dir = tempfile::tempdir().unwrap();
        let vol = make_volume(dir.path());
        let build = Instant::now();
        let mut made = 0u64;
        while made < files {
            let parent = mkdir(&vol, ROOT, &format!("d{made}"));
            for i in 0..1000.min(files - made) {
                touch(&vol, parent, &format!("f{i}"));
            }
            made += 1000.min(files - made);
        }
        vol.commit_now().unwrap();
        let built = build.elapsed();
        let mut times = Vec::new();
        let mut last = None;
        for _ in 0..3 {
            let t0 = Instant::now();
            last = vol.totals(&AtomicBool::new(false)).unwrap();
            times.push(t0.elapsed());
        }
        let t = last.unwrap();
        assert_eq!(t.logical_files, files, "known answer: files created");
        assert_eq!(t.logical_bytes, 0);
        println!(
            "P-STATS: {files} files, built in {built:?}, totals() runs {times:?}, image {} bytes",
            t.image_bytes
        );
        vol.close().unwrap();
        let fresh = reopen_read_only(dir.path());
        let t0 = Instant::now();
        let cold = fresh.totals(&AtomicBool::new(false)).unwrap().unwrap();
        println!(
            "P-STATS: {files} files, first totals() after a fresh read-only open: {:?}",
            t0.elapsed()
        );
        assert_eq!(cold.logical_files, files);
        fresh.close().unwrap();
    }
}
