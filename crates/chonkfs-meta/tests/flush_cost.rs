//! What compressing metadata adds to a commit, per block it writes.
//!
//! This is a measurement, not a regression test: it is `#[ignore]` and
//! needs `CHONKFS_MEASURE=1`. It fails above 60 us of extra commit time per
//! written block, the bound the decision rests on (DECISIONS.md → D7: the
//! planner probe measured 36 us per block for zstd level 3). Run it in a
//! release build:
//!
//! ```text
//! CHONKFS_MEASURE=1 cargo test --release -p chonkfs-meta --test flush_cost -- --ignored --nocapture
//! ```
//!
//! Instrument (wall clock, `std::time::Instant`): two images on a
//! [`SimDisk`] (no device barrier is timed), the same except for the
//! `compressed-meta` bit, each with one table of [`ROWS`] directory-entry
//! like rows (a path, then numbers). Each round rewrites every row in one
//! transaction, which dirties every block, then times [`Meta::commit`]
//! alone: the boundary commit, encoding (compress, then the round-trip
//! decode `Coding::encode` does), writing and the store commit. The extra
//! cost per block is the difference of the two images' commit times over
//! the blocks the coded image's commit wrote (blocks whose location
//! changed).
//!
//! That difference is net: the coded commit also hashes and writes less
//! (a compressed copy instead of 16 KiB), and on a `SimDisk` writing is
//! dearer than on a host file, so it understates what encoding costs. The
//! test therefore also times the encoder's work on a page alone (compress,
//! round-trip decode) and holds both numbers to the bound.
//!
//! Sanity check of the instrument: the raw image's commit writes every
//! block too, so the two block counts must agree within a few blocks, and
//! the coded image must store its blocks smaller.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use chonkfs_codec::Codec;
use chonkfs_format::{FeatureSet, INCOMPAT_COMPRESSED_META};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, Store};

const T: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("dirents");
const ROWS: u64 = 40_000;
const ROUNDS: u64 = 5;
/// Extra commit time per written block the decision allows.
const BOUND_US: f64 = 60.0;

/// A row like a directory entry and its inode: a pnpm path with a hash in
/// it, then a size, a time with nanoseconds, mode and owner. About as
/// compressible as the planner probe's real metadata (2.18x at level 3).
fn row(k: u64, round: u64) -> Vec<u8> {
    let hash = chonkfs_format::Checksum::of(&(k % 997).to_le_bytes()).0;
    let noise = chonkfs_format::Checksum::of(&(k * 1000 + round).to_le_bytes()).0;
    let hex: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
    let mut v = format!(
        "node_modules/.pnpm/pkg-{}@{}.{}.0_{hex}/node_modules/pkg-{}/lib/file-{k}.js",
        k % 997,
        k % 13,
        k % 7,
        k % 997
    )
    .into_bytes();
    v.extend_from_slice(&noise[..12]);
    for n in [k * 131 % 70_000, 0o100644, 501, 20] {
        v.extend_from_slice(&n.to_le_bytes());
    }
    v
}

/// The encoder's work for one page on its own, as a cross-check: zstd at
/// the fast level, then the round-trip decode `Coding::encode` does.
fn encode_cost() -> (Duration, f64) {
    let rows: Vec<u8> = (0..400).flat_map(|k| row(k, 0)).collect();
    let pages: Vec<&[u8]> = rows
        .as_chunks::<{ 16 * 1024 }>()
        .0
        .iter()
        .map(|p| p.as_slice())
        .collect();
    let (mut stored, mut took) = (0, Duration::ZERO);
    for _ in 0..50 {
        for page in &pages {
            let t = Instant::now();
            let z = chonkfs_codec::Zstd.compress_fast(page).unwrap();
            let back = chonkfs_codec::Zstd.decompress(&z, page.len()).unwrap();
            took += t.elapsed();
            assert!(back == *page);
            stored += z.len();
        }
    }
    let n = 50 * pages.len();
    (took / n as u32, (n * 16 * 1024) as f64 / stored as f64)
}

struct Cost {
    commit: Duration,
    blocks_written: u64,
    blocks: u64,
    stored: u64,
}

fn measure(coded: bool) -> Cost {
    let opts = CreateOptions {
        features: FeatureSet {
            incompat: if coded { INCOMPAT_COMPRESSED_META } else { 0 },
            ..FeatureSet::default()
        },
        ..CreateOptions::default()
    };
    let store = Arc::new(Store::create(SimDisk::new(), opts).unwrap());
    let mut meta = Meta::create(store).unwrap();
    let mut cost = Cost {
        commit: Duration::ZERO,
        blocks_written: 0,
        blocks: 0,
        stored: 0,
    };
    for round in 0..=ROUNDS {
        let txn = meta.begin_write().unwrap();
        {
            let mut t = txn.open_table(T).unwrap();
            for k in 0..ROWS {
                t.insert(k, row(k, round).as_slice()).unwrap();
            }
        }
        txn.commit().unwrap();
        let before = meta.block_mirrors().unwrap();
        let t = Instant::now();
        meta.commit().unwrap();
        let took = t.elapsed();
        // Round 0 fills the table; the rounds after it rewrite it.
        if round > 0 {
            let after = meta.block_mirrors().unwrap();
            cost.commit += took;
            cost.blocks_written += after
                .iter()
                .enumerate()
                .filter(|(i, b)| b.is_some() && before.get(*i) != Some(b))
                .count() as u64;
        }
    }
    let report = meta.verify().unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
    cost.blocks = report.blocks as u64;
    cost.stored = report.blocks_stored_len;
    cost
}

#[test]
#[ignore = "measurement; needs CHONKFS_MEASURE=1"]
fn compressing_metadata_costs_at_most_60_us_per_written_block() {
    if std::env::var_os("CHONKFS_MEASURE").is_none() {
        panic!("set CHONKFS_MEASURE=1 to run this measurement");
    }
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let raw = measure(false);
    let coded = measure(true);
    for (name, c) in [("raw (kind 2)", &raw), ("compressed-meta", &coded)] {
        println!(
            "{name:<16} {ROUNDS} commits {:>9.0} us, {} blocks written ({:.1} us/block); {} blocks, {} bytes stored",
            us(c.commit),
            c.blocks_written,
            us(c.commit) / c.blocks_written as f64,
            c.blocks,
            c.stored
        );
    }
    assert!(
        raw.blocks_written.abs_diff(coded.blocks_written) <= ROUNDS * 4,
        "the two images should write the same blocks"
    );
    assert!(coded.stored < raw.stored, "nothing was compressed");
    println!(
        "metadata compression {:.2}x",
        raw.stored as f64 / coded.stored as f64
    );
    let (encode, ratio) = encode_cost();
    println!(
        "cross-check: compress + verify-decode of one page alone {:.1} us ({ratio:.2}x)",
        us(encode)
    );
    let extra = (us(coded.commit) - us(raw.commit)) / coded.blocks_written as f64;
    println!("extra commit time per written block: {extra:.1} us (bound {BOUND_US} us)");
    assert!(extra <= BOUND_US, "{extra:.1} us per block");
    assert!(us(encode) <= BOUND_US, "{:.1} us per page", us(encode));
}
