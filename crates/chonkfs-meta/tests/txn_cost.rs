//! What a small metadata write transaction costs: one-phase commits (the
//! default) against quick repair on every transaction (the behaviour before).
//!
//! This is a measurement, not a regression test: it is `#[ignore]` and
//! needs `CHONKFS_MEASURE=1`. It fails if one-phase commits don't at least
//! halve the cost, the bar the decision rests on (DECISIONS.md → Follow-ups
//! — metadata transactions). Run it in a release build:
//!
//! ```text
//! CHONKFS_MEASURE=1 cargo test --release -p chonkfs-meta --test txn_cost -- --ignored --nocapture
//! ```
//!
//! Instrument (wall clock, `std::time::Instant`): a 40,000-row table in a
//! [`Meta`] on a [`SimDisk`] (so no device barrier is timed; a store commit
//! costs the same in both modes and is measured by
//! `chonkfs-store/tests/commit_cost.rs`). Each round runs [`TXNS`]
//! transactions that each update one existing row (96-byte value), then one
//! [`Meta::commit`]. Reported per transaction: the mean of the transactions
//! alone, and the mean with the round's [`Meta::commit`] spread over them,
//! which for the default includes the quick-repair boundary commit before
//! the flush. The gate uses the second.
//!
//! Sanity check of the instrument: quick repair on every transaction is the
//! behaviour before, so its mean must land near the planner probe's
//! 66–69 us (release build).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, Store};

const T: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("rows");
const ROWS: u64 = 40_000;
const TXNS: u64 = 4_000;
const ROUNDS: usize = 3;

struct Cost {
    txn: Duration,
    with_commit: Duration,
}

fn measure(quick_repair_each: bool) -> Cost {
    let store = Arc::new(Store::create(SimDisk::new(), CreateOptions::default()).unwrap());
    let mut meta = Meta::create(store).unwrap();
    meta.set_quick_repair_each(quick_repair_each);
    let txn = meta.begin_write().unwrap();
    {
        let mut t = txn.open_table(T).unwrap();
        for k in 0..ROWS {
            t.insert(k, [k as u8; 96].as_slice()).unwrap();
        }
    }
    txn.commit().unwrap();
    meta.commit().unwrap();

    let (mut txns, mut commits) = (Duration::ZERO, Duration::ZERO);
    let mut key = 0u64;
    for round in 0..ROUNDS {
        let t = Instant::now();
        for _ in 0..TXNS {
            // Spread over the table, so the updates touch many leaves.
            key = (key + 7919) % ROWS;
            let txn = meta.begin_write().unwrap();
            txn.open_table(T)
                .unwrap()
                .insert(key, [round as u8; 96].as_slice())
                .unwrap();
            txn.commit().unwrap();
        }
        txns += t.elapsed();
        let t = Instant::now();
        meta.commit().unwrap();
        commits += t.elapsed();
    }
    let n = TXNS as u32 * ROUNDS as u32;
    Cost {
        txn: txns / n,
        with_commit: (txns + commits) / n,
    }
}

#[test]
#[ignore = "measurement; needs CHONKFS_MEASURE=1"]
fn one_phase_commits_halve_the_transaction_cost() {
    if std::env::var_os("CHONKFS_MEASURE").is_none() {
        panic!("set CHONKFS_MEASURE=1 to run this measurement");
    }
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let before = measure(true);
    let one_phase = measure(false);
    for (name, c) in [
        ("quick repair each (before)", &before),
        ("one-phase + boundary (default)", &one_phase),
    ] {
        println!(
            "{name:<32} txn {:>8.1} us   txn + commit share {:>8.1} us",
            us(c.txn),
            us(c.with_commit)
        );
    }
    let ratio = one_phase.with_commit.as_secs_f64() / before.with_commit.as_secs_f64();
    println!("default / quick repair each (with commit): {ratio:.3}");
    assert!(
        ratio <= 0.5,
        "one-phase commits save too little: {ratio:.3} of the cost before"
    );
}
