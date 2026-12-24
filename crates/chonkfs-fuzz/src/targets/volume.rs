//! Target `volume`: redb bytes inside a valid image.

use std::sync::Arc;

use chonkfs_core::testing::START;
use chonkfs_core::{
    ManualClock, SqueezeOptions, Volume, VolumeOptions, bounded_walk, fsck, scan_recovery_rows,
};
use chonkfs_format::{CREATE_FEATURES, FeatureSet, RO_COMPAT_RECOVERY, Settings};
use chonkfs_meta::seal_logical;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, Store};
use chonkfs_vfs::{Ctx, Filesystem, SetAttr};

use super::sim::open_meta;

/// Flag bit: names are case-sensitive (the header setting).
pub(crate) const CASE_SENSITIVE: u8 = 1 << 0;
/// Flag bit: run one foreground squeeze pass on the writable volume.
pub(crate) const SQUEEZE: u8 = 1 << 1;
/// Flag bit: compact the writable volume instead of just closing it.
pub(crate) const COMPACT: u8 = 1 << 2;

/// Feature bit: the `recovery` feature (read-only compatible, not one of the
/// incompatible bits the other two are).
pub(crate) const RECOVERY: u8 = 1 << 2;

/// Bytes of decoded packs a volume under test may cache.
const PACK_CACHE_BYTES: u64 = 4 << 20;

/// `[flags][features][redb file bytes]`: the bytes become redb's whole logical
/// file in a fresh, valid image (so header, allocator and page table are
/// good and the bytes alone are under test), created with `features` (bit 0
/// `packed`, bit 1 `compressed-meta`, bit 2 `recovery`, others dropped) and the case
/// sensitivity of `flags`. Then, each stage only if the image opens:
///
/// 1. read-only: `fsck`, then open the volume, walk it and scan its
///    `fs.recovery` rows (the preflight's stage 2);
/// 2. writable (the orphan purge runs): walk, truncate the first regular file
///    to half its size, walk again, then a squeeze pass and compaction as
///    `flags` ask, and close;
/// 3. read-only on what stage 2 left (the image itself if stage 2 didn't
///    run): `fsck`.
pub fn volume(data: &[u8]) {
    let Some((&flags, rest)) = data.split_first() else {
        return;
    };
    let Some((&features, logical)) = rest.split_first() else {
        return;
    };
    let Some(image) = seal(flags, features, logical) else {
        return;
    };
    let mut last = image.clone();
    if let Some((_, mut meta)) = open_meta(image.clone(), false) {
        let _ = fsck(&mut meta);
        if let Ok(vol) = Volume::open(meta, options()) {
            bounded_walk(&vol);
            scan_recovery_rows(&vol);
            let _ = vol.close();
        }
    }
    if let Some((disk, meta)) = open_meta(image, true)
        && let Ok(vol) = Volume::open(meta, options())
    {
        write_stage(vol, flags);
        last = disk.image();
    }
    if let Some((_, mut meta)) = open_meta(last, false) {
        let _ = fsck(&mut meta);
    }
}

pub(crate) fn options() -> VolumeOptions {
    VolumeOptions {
        clock: Arc::new(ManualClock::new(START)),
        pack_cache_bytes: PACK_CACHE_BYTES,
        ..VolumeOptions::default()
    }
}

/// The image bytes of a fresh store holding `logical` as its metadata, made
/// with the `features` and `flags` of [`volume`]; `None` if sealing fails.
pub fn seal(flags: u8, features: u8, logical: &[u8]) -> Option<Vec<u8>> {
    let disk = SimDisk::new();
    let store = Store::create(
        disk.clone(),
        CreateOptions {
            settings: Settings {
                case_sensitive: flags & CASE_SENSITIVE != 0,
                ..Settings::default()
            },
            features: FeatureSet {
                incompat: u64::from(features) & CREATE_FEATURES.incompat,
                ro_compat: if features & RECOVERY != 0 {
                    RO_COMPAT_RECOVERY
                } else {
                    0
                },
                ..FeatureSet::default()
            },
            image_uuid: Some([7; 16]),
        },
    )
    .ok()?;
    seal_logical(Arc::new(store), logical).ok()?;
    Some(disk.image())
}

fn write_stage(vol: Volume, flags: u8) {
    if let Some((ino, size)) = bounded_walk(&vol).first_file {
        let shrink = SetAttr {
            size: Some(size / 2),
            ..SetAttr::default()
        };
        let _ = vol.setattr(&Ctx::default(), ino, None, &shrink);
        bounded_walk(&vol);
    }
    if flags & SQUEEZE != 0 {
        let opts = SqueezeOptions {
            threads: 1,
            ..SqueezeOptions::default()
        };
        let _ = vol.squeeze(&opts);
    }
    if flags & COMPACT != 0 {
        let _ = vol.compact();
    } else {
        let _ = vol.close();
    }
}
