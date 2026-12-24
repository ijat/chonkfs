//! Replays every seed and every checked-in regression through every target,
//! and checks that the seeds really reach the code they are meant to (a
//! seed extractor that quietly yields nothing would leave the campaign
//! fuzzing from nothing).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chonkfs_core::testing::START;
use chonkfs_core::{ManualClock, Volume, VolumeOptions, scan_recovery_rows};
use chonkfs_crypt::{KeyFile, RecoveryCode};
use chonkfs_format::{AllocState, HEADER_SIZE, Header, MetaPageTable, PackRecord};
use chonkfs_fuzz::TARGETS;
use chonkfs_fuzz::seeds::{golden_images, plain_images, seeds};
use chonkfs_fuzz::targets::{
    RepairOutcome, recovery_op, repair_op, reseal_image_headers, rows_op, seal_volume_image,
    sealed_op,
};
use chonkfs_meta::{Meta, decode_coded_block};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};

fn crate_dir() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

/// The files of `regressions/<target>/`, in name order; the only
/// directories a test reads (`parked/` holds findings that hang or exhaust
/// memory inside redb, and is never replayed).
fn regressions(target: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let dir = crate_dir().join("regressions").join(target);
    let Ok(read) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = read.map(|e| e.unwrap().path()).collect();
    paths.sort();
    paths
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

fn open_ro(image: Vec<u8>) -> Option<Meta> {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .ok()?;
    Meta::open(Arc::new(store)).ok()
}

#[test]
fn the_golden_images_are_found() {
    let names: Vec<_> = golden_images().iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "0.1.0/basic.chonk",
            "0.1.0/fs-basic.chonk",
            "0.2.0/fs-packed.chonk",
            "0.3.0/fs-meta.chonk",
            "0.4.0/fs-recovery.chonk",
            "0.6.0/fs-encrypted.chonk"
        ]
    );
    let plain: Vec<_> = plain_images().map(|(n, _)| n.as_str()).collect();
    assert_eq!(plain, names[..names.len() - 1]);
}

#[test]
fn every_seed_and_regression_runs_on_every_target() {
    for (name, target) in TARGETS {
        let seeds = seeds(name);
        assert!(!seeds.is_empty(), "no seeds for {name}");
        for (i, seed) in seeds.iter().enumerate() {
            eprintln!("{name}: seed {i} ({} bytes)", seed.len());
            target(seed);
        }
        for (path, bytes) in regressions(name) {
            eprintln!("{name}: {}", path.display());
            target(&bytes);
        }
    }
}

#[test]
fn every_target_has_a_driver_binary() {
    let manifest = crate_dir().join("../../fuzz/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    for (name, _) in TARGETS {
        assert!(
            text.contains(&format!("name = \"{name}\"")),
            "fuzz/Cargo.toml has no [[bin]] named {name}"
        );
    }
}

#[test]
fn resealing_headers_changes_no_golden() {
    for (name, image) in golden_images() {
        let mut copy = image.clone();
        reseal_image_headers(&mut copy);
        assert!(copy == *image, "{name} changed");
    }
}

#[test]
fn header_seeds_decode() {
    let seeds = seeds("header");
    assert!(seeds.len() >= golden_images().len());
    for s in &seeds {
        assert_eq!(s.len(), HEADER_SIZE);
        Header::decode(s).unwrap();
    }
    let encrypted = |s: &&Vec<u8>| Header::decode(s).unwrap().features.is_encrypted();
    assert!(seeds.iter().filter(encrypted).count() >= 2);
}

#[test]
fn key_file_seeds_are_a_key_and_a_code() {
    let seeds = seeds("key_file");
    assert_eq!(
        seeds.iter().filter(|s| KeyFile::parse(s).is_ok()).count(),
        1
    );
    assert_eq!(
        seeds
            .iter()
            .filter(|s| RecoveryCode::parse(s).is_ok())
            .count(),
        1
    );
}

/// The seeds come from the encrypted golden; they open only while the target's
/// fixed keys are that image's.
#[test]
fn sealed_seeds_open_with_the_fixed_keys() {
    let mut opened = [0; 4];
    let mut kept = 0;
    for s in &seeds("sealed") {
        if sealed_op(s[0], &s[1..]) {
            opened[usize::from(s[0])] += 1;
        } else {
            kept += 1;
        }
    }
    // Two slots open; the one of an unknown kind is the only seed that doesn't.
    assert_eq!((opened[0], kept), (2, 1), "{opened:?}");
    assert!(opened[1..].iter().all(|&n| n >= 2), "{opened:?}");
}

#[test]
fn record_seeds_decode() {
    let seeds = seeds("records");
    let (mut allocs, mut tables) = (0, 0);
    for s in &seeds {
        match s[0] {
            0 => {
                AllocState::decode(&s[1..]).unwrap();
                allocs += 1;
            }
            _ => {
                MetaPageTable::decode(&s[1..]).unwrap();
                tables += 1;
            }
        }
    }
    assert!(allocs > 0 && tables > 0);
}

#[test]
fn every_row_decoder_is_reached_by_a_seed() {
    let seeds = seeds("rows");
    // One selector per operation, 0..=15 (see `targets::rows`).
    for sel in 0..=15u8 {
        assert!(
            seeds.iter().any(|s| s[0] == sel && rows_op(s[0], &s[1..])),
            "no seed decodes under selector {sel}"
        );
    }
}

#[test]
fn pack_seeds_decode_to_their_raw_bytes() {
    let seeds = seeds("pack");
    assert!(!seeds.is_empty());
    for s in &seeds {
        let (head, stored) = s.split_at(PackRecord::ENCODED_LEN);
        let rec = PackRecord::decode(head).unwrap();
        let raw = chonkfs_core::testing::decode_pack_stored(&rec, stored).unwrap();
        assert_eq!(raw.len(), rec.raw_len as usize);
    }
}

#[test]
fn meta_block_seeds_decode_to_pages() {
    let seeds = seeds("meta_block");
    assert!(!seeds.is_empty());
    let mut compressed = 0;
    for s in &seeds {
        let codec = u16::from_le_bytes([s[0], s[1]]);
        let transform = u16::from_le_bytes([s[2], s[3]]);
        decode_coded_block(codec, transform, &s[4..]).unwrap();
        compressed += usize::from(codec != 0);
    }
    assert!(compressed > 0, "no compressed block among the seeds");
}

#[test]
fn each_golden_sealed_into_a_fresh_image_opens_read_only() {
    let seeds = seeds("volume");
    assert_eq!(seeds.len(), 2 * plain_images().count());
    let mut opened = 0;
    for s in &seeds {
        let image = seal_volume_image(s[0], s[1], &s[2..]).unwrap();
        let meta = open_ro(image).unwrap();
        let opts = VolumeOptions {
            clock: Arc::new(ManualClock::new(START)),
            ..VolumeOptions::default()
        };
        // The 0.1.0 `basic` image has a metadata store but no file system.
        opened += usize::from(Volume::open(meta, opts).is_ok());
    }
    assert_eq!(
        opened,
        seeds.len() - 2,
        "every golden but `basic` holds a file system"
    );
}

#[test]
fn every_recovery_seed_gets_a_pack_back() {
    let seeds = seeds("recovery");
    // Five per pack of the 0.4.0 golden that has a row: three round trips
    // (even first byte) and two crafted inputs, each damaged by at most one
    // block, so each one must reconstruct.
    assert!(seeds.len() >= 5 * 11, "{} recovery seeds", seeds.len());
    assert_eq!(
        seeds.iter().filter(|s| s[0] & 1 == 0).count() * 5,
        seeds.len() * 3
    );
    for (i, s) in seeds.iter().enumerate() {
        assert!(
            recovery_op(s),
            "seed {i} ({} bytes) rebuilds nothing",
            s.len()
        );
    }
}

#[test]
fn a_volume_seed_with_the_recovery_bit_opens_a_volume_with_it() {
    let with_bit: Vec<_> = seeds("volume")
        .into_iter()
        .filter(|s| s[1] & 0b100 != 0)
        .collect();
    assert!(!with_bit.is_empty(), "no volume seed carries bit 2");
    for s in &with_bit {
        let image = seal_volume_image(s[0], s[1], &s[2..]).unwrap();
        let meta = open_ro(image).unwrap();
        assert!(meta.store().features().unwrap().has_recovery());
        let opts = VolumeOptions {
            clock: Arc::new(ManualClock::new(START)),
            ..VolumeOptions::default()
        };
        let vol = Volume::open(meta, opts).unwrap();
        let scan = scan_recovery_rows(&vol);
        assert!(scan.rows > 0, "the sealed seed has recovery rows: {scan:?}");
        assert_eq!(scan.errors, 0);
    }
}

#[test]
fn image_seeds_open_after_the_reseal() {
    for s in &seeds("image") {
        assert_eq!(s[0], 0);
        let mut image = s[1..].to_vec();
        reseal_image_headers(&mut image);
        assert!(open_ro(image).is_some());
    }
}

#[test]
fn repair_seeds_reach_every_kind_of_repair_and_every_heal() {
    let seeds = seeds("repair");
    assert!(seeds.len() >= 2 * plain_images().count(), "{}", seeds.len());
    let mut total = RepairOutcome::default();
    for (i, s) in seeds.iter().enumerate() {
        eprintln!("repair: seed {i} ({} bytes)", s.len());
        let r = repair_op(s);
        total.compared += r.compared;
        total.healed += r.healed;
        total.copies += r.copies;
        total.packs += r.packs;
        total.parity += r.parity;
        total.headers += r.headers;
        total.left += r.left;
    }
    eprintln!("repair: {} seeds, {total:?}", seeds.len());
    // A seed that quietly reaches nothing would leave the campaign fuzzing
    // from nothing.
    assert!(total.compared > 0, "no read was compared: {total:?}");
    assert!(total.healed > 0, "no pack read was healed: {total:?}");
    assert!(total.copies > 0, "no metadata copy was restored: {total:?}");
    assert!(total.packs > 0, "no pack was restored: {total:?}");
    assert!(total.parity > 0, "no parity extent was restored: {total:?}");
    assert!(total.headers > 0, "no header copy was rewritten: {total:?}");
    assert!(total.left > 0, "no seed leaves damage behind: {total:?}");
}

#[test]
fn empty_and_tiny_inputs_are_harmless() {
    for (_, target) in TARGETS {
        target(&[]);
        for len in 1..=70 {
            target(&vec![0; len]);
            target(&vec![0xff; len]);
        }
    }
}
