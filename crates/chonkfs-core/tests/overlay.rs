//! `OverlayBacking` under a real volume: a writable open, a write and a
//! commit on the 0.3.0 golden image succeed in memory and leave the image's
//! bytes alone, which is what the preflight rehearsal relies on.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::PathBuf;
use std::sync::Arc;

use chonkfs_core::{Volume, VolumeOptions, bounded_walk};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{Backing, OpenOptions, OverlayBacking, Store};
use chonkfs_vfs::{Filesystem, Ino};
use common::*;

fn golden() -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.3.0")
        .join("fs-meta.chonk");
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn a_writable_rehearsal_over_the_golden_leaves_its_bytes_unchanged() {
    let image = golden();
    let disk = SimDisk::from_image(image.clone());
    let overlay = OverlayBacking::new(Box::new(disk.clone())).unwrap();

    let (store, _) = Store::open(
        overlay,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let vol = Volume::open(meta, VolumeOptions::default()).unwrap();

    let walked = bounded_walk(&vol);
    assert!(walked.files > 0 && walked.errors == 0, "{walked:?}");

    let (e, fh) = vol
        .create(&CTX, Ino::ROOT, b"preflight-probe", 0o644, rw(), true)
        .unwrap();
    let ino = e.attr.ino;
    assert_eq!(vol.write(ino, Some(fh), 0, b"x").unwrap(), 1);
    vol.release(ino, fh);
    vol.commit_now().unwrap();
    assert_eq!(vol.read(ino, None, 0, 1).unwrap(), b"x");
    vol.close().unwrap();

    assert!(disk.image() == image, "the golden image changed");
    assert_eq!(disk.ops(), 0);
}

#[test]
fn the_overlay_is_a_working_backing_for_a_read_only_open() {
    let disk = SimDisk::from_image(golden());
    let overlay = OverlayBacking::new(Box::new(disk)).unwrap();
    assert!(overlay.len().unwrap() > 0);
    let (store, _) = Store::open(overlay, OpenOptions::default()).unwrap();
    let vol = Volume::open(
        Meta::open(Arc::new(store)).unwrap(),
        VolumeOptions::default(),
    )
    .unwrap();
    assert!(bounded_walk(&vol).entries > 0);
}
