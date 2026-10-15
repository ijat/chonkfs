//! Golden images: every released format must stay readable forever
//! (DECISIONS.md → Versioning & upgrades). Each fixture is opened, verified
//! and read back here.
//!
//! Regenerate the current version's fixture (only when FORMAT.md changes in
//! the same commit): `CHONKFS_REGEN_FIXTURES=1 cargo test -p chonkfs-meta --test golden`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;

use chonkfs_format::{FeatureSet, HeaderSlot, Level, Settings};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use redb::{ReadableDatabase, TableDefinition};

const ROWS: TableDefinition<u64, &str> = TableDefinition::new("golden");
const UUID: [u8; 16] = *b"chonkfs-golden-1";

fn fixture(version: &str, name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images")
        .join(version)
        .join(name)
}

fn row(k: u64) -> String {
    format!("row {k}: {}", "chonk".repeat(k as usize % 7))
}

/// Builds the 0.1.0 "basic" image: a few hundred rows over three commits.
fn build_basic() -> Vec<u8> {
    let disk = SimDisk::new();
    let store = Store::create(
        disk.clone(),
        CreateOptions {
            settings: Settings {
                level: Level::Max,
                case_sensitive: true,
                recovery_percent: 7,
                max_size: None,
            },
            // The 0.1.0 image has no feature bits.
            features: FeatureSet::default(),
            image_uuid: Some(UUID),
        },
    )
    .unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    for batch in 0..3u64 {
        let txn = meta.begin_write().unwrap();
        {
            let mut t = txn.open_table(ROWS).unwrap();
            for k in batch * 100..batch * 100 + 100 {
                t.insert(k, row(k).as_str()).unwrap();
            }
        }
        txn.commit().unwrap();
        meta.commit().unwrap();
    }
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    disk.image()
}

#[test]
fn image_creation_is_deterministic() {
    assert!(build_basic() == build_basic());
}

#[test]
fn reads_0_1_0_basic() {
    let path = fixture("0.1.0", "basic.chonk");
    if std::env::var_os("CHONKFS_REGEN_FIXTURES").is_some() && env!("CARGO_PKG_VERSION") == "0.1.0"
    {
        std::fs::write(&path, build_basic()).unwrap();
    }
    let img = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));

    let (store, report) = Store::open(SimDisk::from_image(img), OpenOptions::default()).unwrap();
    assert!(report.was_clean);
    assert!(report.bad_slots.is_empty());
    let h = store.header().unwrap();
    assert_eq!(h.image_uuid, UUID);
    assert_eq!(h.settings.level, Level::Max);
    assert!(h.settings.case_sensitive);
    assert_eq!(h.settings.recovery_percent, 7);
    assert_eq!(h.creator_version, "0.1.0");
    for (slot, res) in store.header_copies().unwrap() {
        assert!(res.is_ok(), "{slot:?}: {res:?}");
        let _: HeaderSlot = slot;
    }

    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open());
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    let read = meta.db().unwrap().begin_read().unwrap();
    let t = read.open_table(ROWS).unwrap();
    for k in 0..300 {
        assert_eq!(t.get(k).unwrap().unwrap().value(), row(k));
    }
    assert!(t.get(300).unwrap().is_none());
}
