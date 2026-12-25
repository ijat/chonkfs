//! Power-cut test: run a workload, cut power at every mutating call, and
//! check that every possible on-disk outcome opens at a commit the workload
//! actually made, with every root in the rollback ring intact.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeSet;
use std::sync::Arc;

use chonkfs_crypt::{Label, NewKeys, SlotKind, Unlock};
use chonkfs_format::{
    CREATE_FEATURES, Checksum, DATA_START, ExtentRef, FeatureSet, MirrorRef, ROOT_RING_LEN,
};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, OpenReport, Result, Store, StoreError};

const ROUNDS: u32 = 12;
/// Extent numbers from here on are big ones, to make the file long.
const BIG: u32 = 100;
const BIG_LEN: usize = 60_000;

/// Which kind of image a workload runs on. Both must survive the same cuts.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Plain,
    Encrypted,
}

impl Kind {
    fn key() -> Unlock {
        Unlock::from_secret(SlotKind::KEY_FILE, &[0x5a; 32]).unwrap()
    }

    fn create(self, disk: Arc<SimDisk>) -> Result<Store> {
        match self {
            Self::Plain => Store::create(disk, CreateOptions::default()),
            Self::Encrypted => {
                let opts = CreateOptions {
                    features: CREATE_FEATURES,
                    ..CreateOptions::default()
                };
                let mut keys = NewKeys::seeded([3; 32]).unwrap();
                keys.add(Self::key(), Label::new("key", 0).unwrap());
                Store::create_encrypted(disk, opts, keys)
            }
        }
    }

    fn open(self, disk: Arc<SimDisk>, opts: OpenOptions) -> Result<(Store, OpenReport)> {
        match self {
            Self::Plain => Store::open(disk, opts),
            Self::Encrypted => Store::open_with(disk, opts, &Self::key()),
        }
    }
}

/// Deterministic payload for extent `j` of round `round`, of varied sizes.
fn payload(round: u32, j: u32) -> Vec<u8> {
    let len = if j >= BIG {
        BIG_LEN
    } else {
        100 + (round as usize * 1777 + j as usize * 4099) % 9000
    };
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
    round_with(store, round, live, 0)
}

/// [`round`] with `big` more big extents, which the round after next frees.
fn round_with(
    store: &Store,
    round: u32,
    live: &mut Vec<(u32, u32, ExtentRef)>,
    big: u32,
) -> Result<u64> {
    for j in (0..3).chain(BIG..BIG + big) {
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
fn workload(kind: Kind, disk: &Arc<SimDisk>) -> Option<u32> {
    let store = kind.create(disk.clone()).ok()?;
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

/// Every root retained in the header ring opens and verifies, however the file
/// was shrunk, extended or cut short by a power loss on the way here.
fn check_image(kind: Kind, img: Vec<u8>, committed: Option<u32>) {
    let opened = kind.open(SimDisk::from_image(img.clone()), OpenOptions::default());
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
        let old = kind.open(
            SimDisk::from_image(img.clone()),
            OpenOptions {
                writable: false,
                rollback: k,
            },
        );
        match old {
            Ok((old, _)) => assert_eq!(verify(&old), got - k as u32, "rollback {k}"),
            Err(e) => panic!("rollback {k}: {e}"),
        }
    }

    // The image must also accept new work and survive a clean close.
    let disk = SimDisk::from_image(img);
    let (store, _) = kind
        .open(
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
    let (store, report) = kind
        .open(SimDisk::from_image(disk.image()), OpenOptions::default())
        .unwrap();
    assert!(report.was_clean);
    assert_eq!(verify(&store), got + 1);
}

#[test]
fn survives_power_cut_at_every_write() {
    survives_power_cuts(Kind::Plain);
}

/// Create and every commit, as above, with keyed header checks and sealed
/// allocator states: each root of the ring still opens.
#[test]
fn an_encrypted_image_survives_power_cut_at_every_write() {
    survives_power_cuts(Kind::Encrypted);
}

fn survives_power_cuts(kind: Kind) {
    let clean = SimDisk::new();
    assert_eq!(workload(kind, &clean), Some(ROUNDS));
    let total = clean.ops();
    assert!(
        total > 100,
        "workload too small to be interesting: {total} ops"
    );

    let mut images = 0;
    for n in 0..total {
        let disk = SimDisk::new();
        disk.crash_at(n);
        let committed = workload(kind, &disk);
        assert!(disk.crashed());
        for img in disk.crash_images() {
            check_image(kind, img, committed);
            images += 1;
        }
    }
    eprintln!("checked {images} crash images over {total} crash points");
}

/// The header-only operations the store offers on a finished image.
#[derive(Debug, Clone, Copy)]
enum HeaderOp {
    EnableFeatures,
    DropHistory,
}

/// Opens the image, runs `op`, keeps working (so ranges `drop_history`
/// released get reused), and closes. Stops at the first error, like a crash.
fn header_op_workload(disk: &Arc<SimDisk>, op: HeaderOp) -> Result<()> {
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )?;
    match op {
        HeaderOp::EnableFeatures => store.enable_features(CREATE_FEATURES)?,
        HeaderOp::DropHistory => {
            store.drop_history()?;
        }
    }
    let mut live = match store.meta_root()? {
        Some(m) => decode_meta(&store.read_mirrored(&m)?).1,
        None => Vec::new(),
    };
    round(&store, ROUNDS + 1, &mut live)?;
    store.close()
}

/// Power cut at every mutating call of a header-only operation: every
/// possible image opens (with or without the new bit) with an intact ring,
/// at the round the workload had reached, and keeps accepting work.
#[test]
fn header_only_operations_survive_power_cut_at_every_write() {
    let base = SimDisk::new();
    assert_eq!(workload(Kind::Plain, &base), Some(ROUNDS));
    let base = base.image();
    for op in [HeaderOp::EnableFeatures, HeaderOp::DropHistory] {
        let clean = SimDisk::from_image(base.clone());
        header_op_workload(&clean, op).unwrap();
        let total = clean.ops();
        assert!(total >= 10, "{op:?}: only {total} ops");
        let (end, _) =
            Store::open(SimDisk::from_image(clean.image()), OpenOptions::default()).unwrap();
        let header = end.header().unwrap();
        match op {
            HeaderOp::EnableFeatures => assert_eq!(header.features, CREATE_FEATURES),
            HeaderOp::DropHistory => {
                assert_eq!(header.roots.len(), 2, "one kept root plus the new round");
                assert!(header.features.is_empty());
            }
        }

        let mut images = 0;
        for n in 0..total {
            let disk = SimDisk::from_image(base.clone());
            disk.crash_at(n);
            let _ = header_op_workload(&disk, op);
            assert!(disk.crashed(), "{op:?} at {n}");
            for img in disk.crash_images() {
                let (store, _) =
                    Store::open(SimDisk::from_image(img.clone()), OpenOptions::default())
                        .unwrap_or_else(|e| panic!("{op:?} at {n}: image doesn't open: {e}"));
                let features = store.features().unwrap();
                assert!(
                    features == FeatureSet::default() || features == CREATE_FEATURES,
                    "{op:?} at {n}: {features:?}"
                );
                let ring = store.header().unwrap().roots.len();
                match op {
                    HeaderOp::EnableFeatures => assert!(ring >= ROOT_RING_LEN.min(8) - 1),
                    HeaderOp::DropHistory => {
                        assert!(features.is_empty());
                        assert!(ring == 1 || ring == 2 || ring >= ROOT_RING_LEN - 1);
                    }
                }
                drop(store);
                check_image(Kind::Plain, img, Some(ROUNDS));
                images += 1;
            }
        }
        eprintln!("{op:?}: checked {images} crash images over {total} crash points");
    }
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
    workload(Kind::Plain, &disk);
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
    workload(Kind::Plain, &disk);
    let mut img = disk.image();
    img[..DATA_START as usize].fill(0);
    let (store, report) = Store::open(SimDisk::from_image(img), OpenOptions::default()).unwrap();
    assert_eq!(report.slot, chonkfs_format::HeaderSlot::Tail);
    assert_eq!(verify(&store), ROUNDS);
}

#[test]
fn rotten_mirror_copy_is_survivable() {
    let disk = SimDisk::new();
    workload(Kind::Plain, &disk);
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
    workload(Kind::Plain, &disk);
    let (store, _) = Store::open(disk, OpenOptions::default()).unwrap();
    assert!(matches!(
        store.write_extent(b"x"),
        Err(StoreError::ReadOnly)
    ));
    assert!(matches!(store.commit(None), Err(StoreError::ReadOnly)));
}

/// Round 1 writes ten big extents that round 3 frees; the 16 rounds after
/// that release the space and trim the file's tail while older roots, written
/// when the file was longer, are still in the ring. Returns the last round
/// whose commit returned Ok.
fn shrinking_workload(disk: &Arc<SimDisk>) -> Option<u32> {
    let store = Store::create(disk.clone(), CreateOptions::default()).ok()?;
    let mut committed = 0;
    let mut live = Vec::new();
    for r in 1..=SHRINK_ROUNDS {
        let big = if r == 1 { 10 } else { 0 };
        if round_with(&store, r, &mut live, big).is_err() {
            return Some(committed);
        }
        committed = r;
    }
    let _ = store.close();
    Some(committed)
}

const SHRINK_ROUNDS: u32 = 20;

/// The shrinking workload's file really gets shorter (or the test proves
/// nothing), and every root of the ring opens and verifies after a power cut
/// at every mutating call, including the ones that truncate the file.
#[test]
fn every_retained_root_survives_power_cut_while_the_file_shrinks() {
    let clean = SimDisk::new();
    assert_eq!(shrinking_workload(&clean), Some(SHRINK_ROUNDS));
    let total = clean.ops();
    let longest = (0..total)
        .map(|n| {
            let d = SimDisk::new();
            d.crash_at(n);
            shrinking_workload(&d);
            d.crash_images().iter().map(Vec::len).max().unwrap_or(0)
        })
        .max()
        .unwrap();
    let end = clean.image().len();
    assert!(
        end + 400_000 < longest,
        "the file should shrink by the big extents: {longest} -> {end}"
    );

    let mut images = 0;
    for n in 0..total {
        let disk = SimDisk::new();
        disk.crash_at(n);
        let committed = shrinking_workload(&disk);
        assert!(disk.crashed());
        for img in disk.crash_images() {
            check_image(Kind::Plain, img, committed);
            images += 1;
        }
    }
    eprintln!("checked {images} crash images over {total} crash points");
    // And the finished image, rolled back through the whole ring.
    check_image(Kind::Plain, clean.image(), Some(SHRINK_ROUNDS));
}
