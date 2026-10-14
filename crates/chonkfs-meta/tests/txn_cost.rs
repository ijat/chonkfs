//! What a small metadata write transaction costs, durable every time
//! against durable every [`DURABLE_EVERY`]-th.
//!
//! This is a measurement, not a regression test: it is `#[ignore]` and
//! needs `CHONKFS_MEASURE=1`. It fails if batching doesn't at least halve the
//! cost, the bar the batching decision rests on (DECISIONS.md → Follow-ups,
//! D5).
//!
//! ```text
//! CHONKFS_MEASURE=1 cargo test -p chonkfs-meta --test txn_cost -- --ignored --nocapture
//! ```
//!
//! Instrument (wall clock, `std::time::Instant`): a 40,000-row table in a
//! [`Meta`] on a [`SimDisk`] (so no device barrier is timed; a store commit
//! costs the same in both modes and is measured by
//! `chonkfs-store/tests/commit_cost.rs`). Each round runs [`TXNS`]
//! transactions that each update one existing row (96-byte value), then one
//! [`Meta::commit`]. Reported per transaction: the mean of the transactions
//! alone, and the mean with the round's [`Meta::commit`] spread over them,
//! which for `DURABLE_EVERY` includes the boundary commit that makes the
//! non-durable ones durable. The gate uses the second.
//!
//! Sanity check of the instrument: with `every = 1` the transactions are
//! the pre-batching behaviour (all durable with quick repair), so their
//! mean must land near the planner probe's 68.7 us (release build).

#![allow(clippy::unwrap_used, clippy::panic)]

use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chonkfs_meta::{DURABLE_EVERY, Meta};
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

fn measure(every: u64) -> Cost {
    let store = Arc::new(Store::create(SimDisk::new(), CreateOptions::default()).unwrap());
    let mut meta = Meta::create(store).unwrap();
    meta.set_durable_every(NonZeroU64::new(every).unwrap());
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
fn batching_halves_the_transaction_cost() {
    if std::env::var_os("CHONKFS_MEASURE").is_none() {
        panic!("set CHONKFS_MEASURE=1 to run this measurement");
    }
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let one = measure(1);
    let batched = measure(DURABLE_EVERY);
    for (name, c) in [
        ("K = 1 (every transaction durable)".to_string(), &one),
        (format!("K = {DURABLE_EVERY}"), &batched),
    ] {
        println!(
            "{name:<36} txn {:>8.1} us   txn + commit share {:>8.1} us",
            us(c.txn),
            us(c.with_commit)
        );
    }
    let ratio = batched.with_commit.as_secs_f64() / one.with_commit.as_secs_f64();
    println!("K = {DURABLE_EVERY} / K = 1 (with commit): {ratio:.3}");
    assert!(
        ratio <= 0.5,
        "batching saves too little: {ratio:.3} of the K = 1 cost"
    );
}
