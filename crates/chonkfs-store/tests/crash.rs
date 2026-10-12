//! Power-cut test: run a workload, cut power at every mutating call, and
//! check that every possible on-disk outcome opens at a commit the workload
//! actually made, with every root in the rollback ring intact.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeSet;
use std::sync::Arc;

use chonkfs_format::{Checksum, DATA_START, ExtentRef, MirrorRef, ROOT_RING_LEN};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Result, Store, StoreError};

const ROUNDS: u32 = 12;

/// Deterministic payload for extent `j` of round `round`, of varied sizes.
fn payload(round: u32, j: u32) -> Vec<u8> {
    let len = 100 + (round as usize * 1777 + j as usize * 4099) % 9000;
    (0..len)
        .map(|k| (k as u32 ^ round ^ (j << 4)) as u8)
        .collect()
}

/// The test's stand-in for metadata: which round it is and its live extents.
fn encode_meta(round: u32, live: &[(u32, u32, ExtentRef)]) -> Vec<u8> {
    let mut out = round.to_le_bytes().to_vec();
    for (r, j, e) in live {
        out.extend_from_slice(&r.to_le_bytes());
        out.extend_from_slice(&j.to_le_bytes());
        out.extend_from_slice(&e.offset.to_le_bytes());
        out.extend_from_slice(&e.len.to_le_bytes());
        out.extend_from_slice(&e.checksum.0);
    }
    out
}

fn decode_meta(buf: &[u8]) -> (u32, Vec<(u32, u32, ExtentRef)>) {
    let round = u32::from_le_bytes(buf[..4].try_into().unwrap());
    let live = buf[4..]
        .chunks(52)
        .map(|c| {
            let e = ExtentRef {
                slice_id: 0,
                offset: u64::from_le_bytes(c[8..16].try_into().unwrap()),
                len: u32::from_le_bytes(c[16..20].try_into().unwrap()),
                checksum: Checksum(c[20..52].try_into().unwrap()),
            };
            (
                u32::from_le_bytes(c[..4].try_into().unwrap()),
                u32::from_le_bytes(c[4..8].try_into().unwrap()),
                e,
            )
        })
        .collect();
    (round, live)
}

/// One round: three new extents, frees from two rounds back, new metadata.
fn round(store: &Store, round: u32, live: &mut Vec<(u32, u32, ExtentRef)>) -> Result<u64> {
    for j in 0..3 {
        let e = store.write_extent(&payload(round, j))?;
        live.push((round, j, e));
    }
    let (old, keep): (Vec<_>, Vec<_>) = live.drain(..).partition(|(r, _, _)| r + 2 <= round);
    *live = keep;
    for (_, _, e) in &old {
        store.free(e)?;
    }
    if let Some(prev) = store.meta_root()? {
        store.free_mirrored(&prev)?;
    }
    let meta = store.write_mirrored(&encode_meta(round, live))?;
    store.commit(Some(meta))
}

/// Runs the workload until it finishes or the disk loses power. Returns the
/// last round whose commit returned Ok (0 = only create), if any.
fn workload(disk: &Arc<SimDisk>) -> Option<u32> {
    let store = Store::create(disk.clone(), CreateOptions::default()).ok()?;
    let mut committed = 0;
    let mut live = Vec::new();
    for r in 1..=ROUNDS {
        if round(&store, r, &mut live).is_err() {
            return Some(committed);
        }
        committed = r;
    }
    let _ = store.close();
    Some(committed)
}

/// Checks one root's contents; returns its round.
fn verify(store: &Store) -> u32 {
    let Some(meta) = store.meta_root().unwrap() else {
        return 0;
    };
    let (round, live) = decode_meta(&store.read_mirrored(&meta).unwrap());
    let mut used = BTreeSet::new();
    for (r, j, e) in &live {
        assert_eq!(store.read_extent(e).unwrap(), payload(*r, *j));
        used.insert(e.offset);
    }
    for c in meta.copies {
        used.insert(c.offset);
    }
    // Nothing the root references may be up for reuse.
    for f in store.alloc_state().unwrap().free {
        assert!(
            used.range(f.offset..f.offset + f.len).next().is_none(),
            "free range {f:?} holds live data"
        );
    }
    round
}

fn check_image(img: Vec<u8>, committed: Option<u32>) {
    let opened = Store::open(SimDisk::from_image(img.clone()), OpenOptions::default());
    let (store, _) = match (opened, committed) {
        (Ok(s), _) => s,
        // Power cut during create, before its first commit was durable.
        (Err(StoreError::NoValidHeader), None) => return,
        (Err(e), c) => panic!("image after commit {c:?} doesn't open: {e}"),
    };
    let got = verify(&store);
    let last = committed.unwrap_or(0);
    assert!(
        got == last || got == last + 1,
        "opened round {got}, but the last commit was {last}"
    );

    let ring = store.header().unwrap().roots.len();
    assert!(ring <= ROOT_RING_LEN);
    for k in 1..ring {
        let (old, _) = Store::open(
            SimDisk::from_image(img.clone()),
            OpenOptions {
                writable: false,
                rollback: k,
            },
        )
        .unwrap();
        assert_eq!(verify(&old), got - k as u32, "rollback {k}");
    }

    // The image must also accept new work and survive a clean close.
    let disk = SimDisk::from_image(img);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let mut live = store
        .meta_root()
        .unwrap()
        .map(|m| decode_meta(&store.read_mirrored(&m).unwrap()).1)
        .unwrap_or_default();
    round(&store, got + 1, &mut live).unwrap();
    store.close().unwrap();
    let (store, report) =
        Store::open(SimDisk::from_image(disk.image()), OpenOptions::default()).unwrap();
    assert!(report.was_clean);
    assert_eq!(verify(&store), got + 1);
}

#[test]
fn survives_power_cut_at_every_write() {
    let clean = SimDisk::new();
    assert_eq!(workload(&clean), Some(ROUNDS));
    let total = clean.ops();
    assert!(
        total > 100,
        "workload too small to be interesting: {total} ops"
    );

    let mut images = 0;
    for n in 0..total {
        let disk = SimDisk::new();
        disk.crash_at(n);
        let committed = workload(&disk);
        assert!(disk.crashed());
        for img in disk.crash_images() {
            check_image(img, committed);
            images += 1;
        }
    }
    eprintln!("checked {images} crash images over {total} crash points");
}

#[test]
fn steady_workload_stops_growing() {
    // Frees wait for the rollback ring, so growth only levels off once the
    // ring has turned over a few times.
    let store = Store::create(SimDisk::new(), CreateOptions::default()).unwrap();
    let mut live = Vec::new();
    let mut end_at = Vec::new();
    for r in 1..=80 {
        round(&store, r, &mut live).unwrap();
        if r % 40 == 0 {
            end_at.push(store.data_end().unwrap());
        }
    }
    assert!(
        end_at[1] <= end_at[0] + end_at[0] / 4,
        "image kept growing: {end_at:?}"
    );
    assert_eq!(verify(&store), 80);
}

#[test]
fn torn_header_falls_back_to_other_slot() {
    let disk = SimDisk::new();
    workload(&disk);
    let mut img = disk.image();
    let (store, _) = Store::open(SimDisk::from_image(img.clone()), OpenOptions::default()).unwrap();
    let seq = store.header().unwrap().sequence;
    // Destroy the newest slot.
    let at = if seq % 2 == 0 { 0 } else { 4096 };
    img[at + 100] ^= 0xff;
    let (store, report) = Store::open(SimDisk::from_image(img), OpenOptions::default()).unwrap();
    assert_eq!(store.header().unwrap().sequence, seq - 1);
    assert_eq!(report.bad_slots.len(), 1);
}

#[test]
fn tail_copy_rescues_overwritten_start() {
    let disk = SimDisk::new();
    workload(&disk);
    let mut img = disk.image();
    img[..DATA_START as usize].fill(0);
    let (store, report) = Store::open(SimDisk::from_image(img), OpenOptions::default()).unwrap();
    assert_eq!(report.slot, chonkfs_format::HeaderSlot::Tail);
    assert_eq!(verify(&store), ROUNDS);
}

#[test]
fn rotten_mirror_copy_is_survivable() {
    let disk = SimDisk::new();
    workload(&disk);
    let mut img = disk.image();
    let (store, _) = Store::open(SimDisk::from_image(img.clone()), OpenOptions::default()).unwrap();
    let meta: MirrorRef = store.meta_root().unwrap().unwrap();
    img[meta.copies[0].offset as usize] ^= 1;
    let (store, _) = Store::open(SimDisk::from_image(img), OpenOptions::default()).unwrap();
    assert_eq!(verify(&store), ROUNDS);
    assert_eq!(store.degraded_reads().unwrap(), 1);
}

#[test]
fn read_only_store_refuses_writes() {
    let disk = SimDisk::new();
    workload(&disk);
    let (store, _) = Store::open(disk, OpenOptions::default()).unwrap();
    assert!(matches!(
        store.write_extent(b"x"),
        Err(StoreError::ReadOnly)
    ));
    assert!(matches!(store.commit(None), Err(StoreError::ReadOnly)));
}
