//! The `testing` hooks that let a fuzzer build and decode metadata from raw
//! bytes (`seal_logical`, `logical_bytes`, `decode_coded_block`,
//! `coded_blocks`) behave as the load path does.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;

use chonkfs_format::{CodecId, MAX_META_STORED_LEN, TransformId};
use chonkfs_meta::{
    BLOCK_SIZE, Meta, MetaError, coded_blocks, decode_coded_block, logical_bytes, seal_logical,
};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};

/// The 0.3.0 golden: a `compressed-meta` image, so it has coded blocks.
fn golden_meta() -> (Meta, CreateOptions) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images/0.3.0/fs-meta.chonk");
    let img = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let (store, _) = Store::open(
        SimDisk::from_image(img),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let h = store.header().unwrap();
    let opts = CreateOptions {
        features: h.features,
        settings: h.settings,
        image_uuid: Some(h.image_uuid),
    };
    (Meta::open(Arc::new(store)).unwrap(), opts)
}

#[test]
fn a_golden_survives_logical_bytes_then_seal_logical() {
    let (meta, opts) = golden_meta();
    let bytes = logical_bytes(&meta).unwrap();
    assert!(!bytes.is_empty());

    let store = Arc::new(Store::create(SimDisk::new(), opts).unwrap());
    seal_logical(store.clone(), &bytes).unwrap();
    let reopened = Meta::open(store).unwrap();
    assert!(logical_bytes(&reopened).unwrap() == bytes);
}

#[test]
fn seal_logical_takes_an_empty_file() {
    let store = Arc::new(Store::create(SimDisk::new(), CreateOptions::default()).unwrap());
    seal_logical(store.clone(), &[]).unwrap();
    // No redb file in it: refused with an error, not a panic.
    assert!(Meta::open(store).is_err());
}

#[test]
fn a_stored_length_past_the_limit_is_refused() {
    let stored = vec![0u8; MAX_META_STORED_LEN as usize + 1];
    assert!(matches!(
        decode_coded_block(CodecId::RAW.0, TransformId::NONE.0, &stored),
        Err(MetaError::PageTable(msg)) if msg.contains("page extent")
    ));
    assert!(decode_coded_block(CodecId::RAW.0, TransformId::NONE.0, &[]).is_err());
    // A codec this build doesn't have.
    assert!(decode_coded_block(0xfff0, TransformId::NONE.0, &[1]).is_err());
}

#[test]
fn every_golden_block_decodes_to_a_page() {
    let (meta, _) = golden_meta();
    let blocks = coded_blocks(&meta).unwrap();
    assert!(!blocks.is_empty());
    assert!(
        blocks.iter().any(|(codec, _, _)| *codec != CodecId::RAW.0),
        "the 0.3.0 golden holds a compressed block"
    );
    for (codec, transform, stored) in blocks {
        let page = decode_coded_block(codec, transform, &stored).unwrap();
        assert_eq!(page.len(), BLOCK_SIZE as usize);
    }
}
