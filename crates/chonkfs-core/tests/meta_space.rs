//! Metadata space under one-phase redb commits (I-RECLAIM).
//!
//! Anything that defers redb's page reuse across write transactions grows
//! the stored metadata for good (non-durable commits did: +40 %). One-phase
//! durable commits must reclaim like quick repair on every transaction, the
//! behaviour before: within 2 %, measured on a volume of a few thousand
//! files after filling it, and again after squeezing and compacting it like
//! `chonkfs squeeze --compact` does.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::Arc;

use chonkfs_core::testing::{OWNER, START, image_space};
use chonkfs_core::{ManualClock, SqueezeOptions, Volume, VolumeOptions};
use chonkfs_format::{CREATE_FEATURES, Settings};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use common::*;

const DIRS: u64 = 30;
const FILES_PER_DIR: u64 = 110;
/// Store commits while filling, as a mount's committer would make them.
const COMMIT_EVERY_FILES: u64 = 250;

/// Non-hole metadata blocks of a committed image, and its stored metadata
/// bytes (both copies of everything).
#[derive(Debug, Clone, Copy)]
struct Space {
    blocks: usize,
    stored: u64,
}

fn space(image: Vec<u8>) -> Space {
    let stored = image_space(image.clone()).metadata;
    let (store, _) = Store::open(SimDisk::from_image(image), OpenOptions::default()).unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    Space {
        blocks: meta.verify().unwrap().blocks,
        stored,
    }
}

/// Metadata space after the fill, and after squeeze + compact.
fn metadata_space(quick_repair_each: bool) -> (Space, Space) {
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
    meta.set_quick_repair_each(quick_repair_each);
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
    let filled = space(disk.image());
    let report = vol
        .squeeze(&SqueezeOptions {
            threads: 2,
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert!(report.packs > 0, "{report:?}");
    vol.compact().unwrap();
    (filled, space(disk.image()))
}

#[test]
fn one_phase_commits_keep_metadata_size() {
    let before = metadata_space(true);
    let one_phase = metadata_space(false);
    for (phase, b, o) in [
        ("fill", before.0, one_phase.0),
        ("squeeze + compact", before.1, one_phase.1),
    ] {
        eprintln!(
            "metadata after {phase}, {} files: quick repair each {} blocks ({} bytes stored), \
             one-phase {} blocks ({} bytes stored)",
            DIRS * FILES_PER_DIR,
            b.blocks,
            b.stored,
            o.blocks,
            o.stored
        );
        assert!(
            o.blocks * 100 <= b.blocks * 102,
            "after {phase}: one-phase needs {} metadata blocks, quick repair each {}: \
             more than 2 % over",
            o.blocks,
            b.blocks
        );
    }
}
