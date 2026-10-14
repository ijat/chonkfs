//! Metadata space under redb transaction batching (A8).
//!
//! Non-durable redb commits can't reuse pages freed from redb's last durable
//! root, so batching could grow the metadata. A durable commit every
//! [`DURABLE_EVERY`]-th transaction is meant to keep that within 5 % of
//! committing every transaction durably. Measured here on a volume of a few
//! thousand files, filled, squeezed and compacted like `chonkfs squeeze
//! --compact` does it.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::num::NonZeroU64;
use std::sync::Arc;

use chonkfs_core::testing::{OWNER, START, image_space};
use chonkfs_core::{ManualClock, SqueezeOptions, Volume, VolumeOptions};
use chonkfs_format::{CREATE_FEATURES, Settings};
use chonkfs_meta::{DURABLE_EVERY, Meta};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use common::*;

const DIRS: u64 = 30;
const FILES_PER_DIR: u64 = 110;
/// Store commits while filling, as a mount's committer would make them.
const COMMIT_EVERY_FILES: u64 = 250;

/// Non-hole metadata blocks of the compacted image, and its stored
/// metadata bytes (both copies of everything).
fn squeezed_metadata(every: u64) -> (usize, u64) {
    let disk = SimDisk::new();
    let clock = Arc::new(ManualClock::new(START));
    let store = Store::create(
        disk.clone(),
        CreateOptions {
            settings: Settings::default(),
            features: CREATE_FEATURES,
            image_uuid: Some([7; 16]),
        },
    )
    .unwrap();
    let mut meta = Meta::create(Arc::new(store)).unwrap();
    meta.set_durable_every(NonZeroU64::new(every).unwrap());
    Volume::format(&meta, OWNER, clock.as_ref()).unwrap();
    let vol = Volume::open(
        meta,
        VolumeOptions {
            clock,
            ..VolumeOptions::default()
        },
    )
    .unwrap();
    let mut n = 0;
    for d in 0..DIRS {
        let dir = mkdir(&vol, ROOT, &format!("d{d}"));
        for f in 0..FILES_PER_DIR {
            let seed = d * FILES_PER_DIR + f;
            file_with(
                &vol,
                dir,
                &format!("f{f}.txt"),
                &text(seed % 50, 200 + (seed as usize * 131) % 6000),
            );
            n += 1;
            if n % COMMIT_EVERY_FILES == 0 {
                vol.commit_now().unwrap();
            }
        }
    }
    vol.commit_now().unwrap();
    let report = vol
        .squeeze(&SqueezeOptions {
            threads: 2,
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert!(report.packs > 0, "{report:?}");
    vol.compact().unwrap();

    let image = disk.image();
    let stored = image_space(image.clone()).metadata;
    let (store, _) = Store::open(SimDisk::from_image(image), OpenOptions::default()).unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    (meta.verify().unwrap().blocks, stored)
}

#[test]
fn batched_transactions_keep_metadata_size() {
    let (one, one_bytes) = squeezed_metadata(1);
    let (batched, batched_bytes) = squeezed_metadata(DURABLE_EVERY);
    eprintln!(
        "metadata after squeeze + compact, {} files: K = 1 {one} blocks ({one_bytes} bytes \
         stored), K = {DURABLE_EVERY} {batched} blocks ({batched_bytes} bytes stored)",
        DIRS * FILES_PER_DIR
    );
    assert!(
        batched * 100 <= one * 105,
        "K = {DURABLE_EVERY} needs {batched} metadata blocks, K = 1 {one}: more than 5 % over"
    );
}
