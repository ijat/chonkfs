//! Crafted page tables and metadata blocks (I-META-BOUND): every one is
//! refused when the table loads or when the block is read, never decoded
//! past one 16 KiB page, never a panic; and `check`'s view (open, then
//! verify) refuses exactly what loading refuses.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;

use chonkfs_codec::{Class, Codec, Zstd};
use chonkfs_format::{
    CodecId, FeatureSet, INCOMPAT_COMPRESSED_META, Level, MetaBlock, MetaPageTable, MirrorRef,
    TransformId,
};
use chonkfs_meta::{Meta, MetaError};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use redb::{ReadableDatabase, TableDefinition};

const ROWS: TableDefinition<u64, &str> = TableDefinition::new("rows");
const COUNT: u64 = 3000;
const PAGE: u32 = 16384;

fn row(k: u64) -> String {
    format!("row {k}: {}", "chonk".repeat(k as usize % 13))
}

fn coded() -> FeatureSet {
    FeatureSet {
        incompat: INCOMPAT_COMPRESSED_META,
        ..FeatureSet::default()
    }
}

/// A closed image with `COUNT` rows, spread over several blocks.
fn image(features: FeatureSet) -> Vec<u8> {
    let disk = SimDisk::new();
    let opts = CreateOptions {
        features,
        ..CreateOptions::default()
    };
    let meta = Meta::create(Arc::new(Store::create(disk.clone(), opts).unwrap())).unwrap();
    let txn = meta.begin_write().unwrap();
    {
        let mut t = txn.open_table(ROWS).unwrap();
        for k in 0..COUNT {
            t.insert(k, row(k).as_str()).unwrap();
        }
    }
    txn.commit().unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    disk.image()
}

/// Rewrites the image's page table through `edit`, which may also write
/// extents, and commits it. Old copies `edit` replaces are its to free.
fn craft(image: Vec<u8>, edit: impl FnOnce(&Store, &mut MetaPageTable)) -> Vec<u8> {
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let old = store.meta_root().unwrap().unwrap();
    let mut table = MetaPageTable::decode(&store.read_mirrored(&old).unwrap()).unwrap();
    edit(&store, &mut table);
    let root = store.write_mirrored(&table.encode().unwrap()).unwrap();
    store.free_mirrored(&old).unwrap();
    store.commit(Some(root)).unwrap();
    store.close().unwrap();
    disk.image()
}

/// Index of the last block that holds data.
fn last_block(table: &MetaPageTable) -> usize {
    table.blocks.iter().rposition(Option::is_some).unwrap()
}

/// Points block `i` at new copies holding `stored`, named as `codec`;
/// frees the old ones, so only the decode can be wrong.
fn replace(store: &Store, table: &mut MetaPageTable, i: usize, codec: CodecId, stored: &[u8]) {
    let old = table.blocks[i].unwrap();
    store.free_mirrored(&old.mirror).unwrap();
    table.blocks[i] = Some(MetaBlock {
        codec,
        transform: TransformId::NONE,
        mirror: store.write_mirrored(stored).unwrap(),
    });
}

/// Gives block `last_block` this coding and these copy lengths, without
/// touching its bytes (the table must be refused before they're read).
fn relabel(table: &mut MetaPageTable, codec: u16, transform: u16, lens: [u32; 2]) {
    let i = last_block(table);
    let b = table.blocks[i].as_mut().unwrap();
    b.codec = CodecId(codec);
    b.transform = TransformId(transform);
    b.mirror.copies[0].len = lens[0];
    b.mirror.copies[1].len = lens[1];
}

fn open(image: &[u8]) -> Result<Meta, MetaError> {
    let (store, _) = Store::open(SimDisk::from_image(image.to_vec()), OpenOptions::default())?;
    Meta::open(Arc::new(store))
}

/// What `chonkfs check` makes of the metadata: an open error is a problem,
/// then verify's problems.
fn check(image: &[u8]) -> Vec<String> {
    match open(image) {
        Err(e) => vec![format!("metadata: {e}")],
        Ok(mut meta) => meta.verify().unwrap().problems,
    }
}

/// Refused when the page table loads, with `want` in the reason, and
/// `check` refuses it too.
fn refused_at_load(image: &[u8], want: &str) {
    match open(image) {
        Err(e @ (MetaError::PageTable(_) | MetaError::Format(_))) => {
            assert!(e.to_string().contains(want), "{e}")
        }
        Err(e) => panic!("refused, but not by the page table: {e}"),
        Ok(_) => panic!("loaded a table it must refuse ({want})"),
    }
    let problems = check(image);
    assert!(
        problems.len() == 1 && problems[0].contains(want),
        "{problems:?}"
    );
}

/// Loads, but the block is refused when read: by redb while opening, or
/// by `check` decoding it. Either way nothing past a page was decoded.
fn refused_at_read(image: &[u8]) {
    match open(image) {
        Err(MetaError::PageTable(e)) => panic!("the table itself is valid: {e}"),
        Err(_) => {}
        Ok(mut meta) => {
            let report = meta.verify().unwrap();
            assert!(
                report.problems.iter().any(|p| p.contains("doesn't decode")),
                "{:?}",
                report.problems
            );
        }
    }
    assert!(!check(image).is_empty());
}

#[test]
fn an_untouched_coded_image_checks_clean_and_is_compressed() {
    let img = craft(image(coded()), |_, _| {});
    assert!(check(&img).is_empty(), "{:?}", check(&img));
    let mut meta = open(&img).unwrap();
    let report = meta.verify().unwrap();
    assert!(report.coded_blocks > 0);
    let raw_equivalent = report.blocks as u64 * u64::from(PAGE) * 2;
    eprintln!(
        "{} of {} blocks compressed; blocks + table stored {} bytes vs {} raw blocks: {:.2}x",
        report.coded_blocks,
        report.blocks,
        report.stored_len,
        raw_equivalent,
        raw_equivalent as f64 / report.stored_len as f64
    );
    let read = meta.db().unwrap().begin_read().unwrap();
    let t = read.open_table(ROWS).unwrap();
    for k in 0..COUNT {
        assert_eq!(t.get(k).unwrap().unwrap().value(), row(k));
    }
}

#[test]
fn a_raw_copy_longer_than_a_page_is_refused() {
    let img = craft(image(coded()), |_, t| relabel(t, 0, 0, [PAGE + 1; 2]));
    refused_at_load(&img, "page extent of 16385 bytes");
}

#[test]
fn a_compressed_copy_of_a_whole_page_is_refused() {
    let img = craft(image(coded()), |_, t| relabel(t, 1, 0, [PAGE; 2]));
    refused_at_load(&img, "page extent of 16384 bytes");
}

#[test]
fn a_transformed_copy_above_the_limit_is_refused() {
    let img = craft(image(coded()), |_, t| relabel(t, 1, 1, [20_481; 2]));
    refused_at_load(&img, "page extent of 20481 bytes");
    // At the limit, the length passes and sealing, which this image mustn't
    // hold, is refused.
    let img = craft(image(coded()), |_, t| relabel(t, 1, 1, [20_480; 2]));
    refused_at_load(&img, "transform id 1 doesn't belong on this image");
}

#[test]
fn copies_of_different_lengths_are_refused() {
    let img = craft(image(coded()), |_, t| relabel(t, 0, 0, [PAGE, 12_288]));
    refused_at_load(&img, "copies of different lengths");
}

#[test]
fn an_empty_copy_is_refused() {
    let img = craft(image(coded()), |_, t| relabel(t, 1, 0, [0; 2]));
    refused_at_load(&img, "page extent of 0 bytes");
}

#[test]
fn unknown_codecs_and_transforms_are_refused() {
    let img = craft(image(coded()), |_, t| relabel(t, 99, 0, [4096; 2]));
    refused_at_load(&img, "unknown codec id 99; needs a newer chonkfs");
    let img = craft(image(coded()), |_, t| relabel(t, 1, 5, [4096; 2]));
    refused_at_load(&img, "unknown transform id 5; needs a newer chonkfs");
}

#[test]
fn a_hole_with_a_codec_is_refused() {
    let img = craft(image(coded()), |_, t| {
        let hole = t.blocks.iter().position(Option::is_none);
        let i = hole.unwrap_or(t.blocks.len());
        if hole.is_none() {
            // No hole yet: grow the table by one block, which reads as zeros.
            t.blocks.push(None);
            t.logical_len = t.blocks.len() as u64 * u64::from(PAGE);
        }
        t.blocks[i] = Some(MetaBlock {
            codec: CodecId::ZSTD,
            transform: TransformId::NONE,
            mirror: MirrorRef::default(),
        });
    });
    refused_at_load(&img, "is a hole with codec 1");
}

#[test]
fn a_kind_3_table_without_the_feature_is_refused() {
    let img = craft(image(FeatureSet::default()), |_, t| t.coded = true);
    refused_at_load(
        &img,
        "kind-3 page table on an image without the compressed-meta",
    );
}

/// An upgraded image keeps its kind-2 table until the next flush.
#[test]
fn a_kind_2_table_with_the_feature_loads() {
    let disk = SimDisk::from_image(image(FeatureSet::default()));
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    store.enable_features(coded()).unwrap();
    store.close().unwrap();
    let img = disk.image();
    assert!(check(&img).is_empty(), "{:?}", check(&img));
}

/// Stores `stored` as block 0, which redb reads while opening (an error,
/// not a panic), and as the last block, which only `check` reads here.
fn refused_at_read_as(stored: &[u8]) {
    let img = craft(image(coded()), |s, t| {
        replace(s, t, 0, CodecId::ZSTD, stored)
    });
    match open(&img) {
        Err(MetaError::Db(_)) => {}
        Err(e) => panic!("expected redb's read to fail, got {e}"),
        Ok(_) => panic!("redb opened over an undecodable block 0"),
    }
    assert!(!check(&img).is_empty());
    let img = craft(image(coded()), |s, t| {
        let i = last_block(t);
        replace(s, t, i, CodecId::ZSTD, stored);
    });
    refused_at_read(&img);
}

fn page_of(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn a_frame_one_byte_short_of_a_page_is_refused() {
    let frame = Zstd
        .compress(&page_of(PAGE as usize - 1), Level::Balanced, Class::Text)
        .unwrap();
    refused_at_read_as(&frame);
}

#[test]
fn a_frame_one_byte_past_a_page_is_refused() {
    let frame = Zstd
        .compress(&page_of(PAGE as usize + 1), Level::Balanced, Class::Text)
        .unwrap();
    refused_at_read_as(&frame);
}

#[test]
fn a_frame_with_trailing_bytes_is_refused() {
    let mut frame = Zstd.compress_fast(&page_of(PAGE as usize)).unwrap();
    frame.extend_from_slice(b"trailing");
    refused_at_read_as(&frame);
}

/// The control for the three above: an exact page in one frame reads.
#[test]
fn an_exact_frame_reads() {
    let frame = Zstd.compress_fast(&page_of(PAGE as usize)).unwrap();
    let img = craft(image(coded()), |s, t| {
        let i = last_block(t);
        replace(s, t, i, CodecId::ZSTD, &frame);
    });
    let mut meta = open(&img).unwrap();
    let report = meta.verify().unwrap();
    // The page is the wrong page for redb, but it decodes.
    assert!(
        !report.problems.iter().any(|p| p.contains("doesn't decode")),
        "{:?}",
        report.problems
    );
}
