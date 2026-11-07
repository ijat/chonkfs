//! Power-cut test of an in-place repair: a damaged block of a large extent
//! and a damaged copy of a mirrored structure are restored, with power cut at
//! every mutating call of the whole sequence (writable open, restore, tail
//! rewrite, close). Every outcome must open at every ring root, change
//! nothing but the restored blocks, the header slots and the tail copy, and
//! repair fully when the sequence runs again.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;

use chonkfs_format::{BLOCK_SIZE, DATA_START, ExtentRef, HEADER_SIZE, MirrorRef};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Result, Store, StoreError};

/// SimDisk tears a write after its first sector.
const SECTOR: usize = 512;
const BIG_LEN: usize = 70_000;
const META_LEN: usize = 3_000;

fn payload(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8 ^ seed).collect()
}

fn span(r: &ExtentRef) -> (usize, usize) {
    let start = r.offset as usize;
    (
        start,
        start + (r.len as usize).div_ceil(BLOCK_SIZE as usize) * BLOCK_SIZE as usize,
    )
}

struct Case {
    good: Vec<u8>,
    damaged: Vec<u8>,
    big: ExtentRef,
    meta: MirrorRef,
    data_end: usize,
}

impl Case {
    fn new() -> Self {
        let disk = SimDisk::new();
        let store = Store::create(disk.clone(), CreateOptions::default()).unwrap();
        let big = store.write_extent(&payload(BIG_LEN, 1)).unwrap();
        let meta = store.write_mirrored(&payload(META_LEN, 2)).unwrap();
        store.commit(Some(meta)).unwrap();
        // A second commit, so the ring holds an older root too.
        store.commit(Some(meta)).unwrap();
        let data_end = store.data_end().unwrap() as usize;
        store.close().unwrap();
        let good = disk.image();
        let mut damaged = good.clone();
        damaged[big.offset as usize + 5 * BLOCK_SIZE as usize + 7] ^= 0xff;
        damaged[meta.copies[0].offset as usize + 100] ^= 0xff;
        Self {
            good,
            damaged,
            big,
            meta,
            data_end,
        }
    }

    fn items(&self) -> Vec<(ExtentRef, Vec<u8>)> {
        vec![
            (self.big, payload(BIG_LEN, 1)),
            (self.meta.copies[0], payload(META_LEN, 2)),
        ]
    }

    /// The repair a scrub runs.
    fn repair(&self, disk: &Arc<SimDisk>) -> Result<()> {
        let (store, _) = Store::open(
            disk.clone(),
            OpenOptions {
                writable: true,
                rollback: 0,
            },
        )?;
        store.restore_extents(&self.items())?;
        store.rewrite_tail()?;
        store.close_keeping_state()
    }

    /// Byte ranges the repair may change, besides the header slots.
    fn changeable(&self) -> Vec<(usize, usize)> {
        let mut out = vec![
            span(&self.big),
            span(&self.meta.copies[0]),
            (self.data_end, self.data_end + HEADER_SIZE),
        ];
        out.sort_unstable();
        out
    }

    /// `was_clean`: what the image said before this repair, which it keeps
    /// (a cut after the repair's own open leaves it marked open).
    fn assert_repaired(&self, img: &[u8], was_clean: bool) {
        let at = DATA_START as usize;
        assert_eq!(img[at..self.data_end], self.good[at..self.data_end]);
        let (store, report) =
            Store::open(SimDisk::from_image(img.to_vec()), OpenOptions::default()).unwrap();
        assert_eq!(report.was_clean, was_clean);
        assert!(
            store
                .header_copies()
                .unwrap()
                .iter()
                .all(|(_, c)| c.is_ok())
        );
        assert_eq!(store.read_extent(&self.big).unwrap(), payload(BIG_LEN, 1));
        for c in &self.meta.copies {
            assert_eq!(store.read_extent(c).unwrap(), payload(META_LEN, 2));
        }
    }

    /// Checks one crash image; returns which of the two items it holds repaired.
    fn check_crash_image(&self, img: Vec<u8>) -> [bool; 2] {
        assert_eq!(img.len(), self.damaged.len());
        // Outside the header slots and the changeable ranges: untouched.
        let mut from = DATA_START as usize;
        for (start, end) in self.changeable() {
            assert_eq!(
                img[from..start],
                self.damaged[from..start],
                "{from}..{start}"
            );
            from = end;
        }
        assert_eq!(img[from..], self.damaged[from..]);
        // Inside a restored span: every sector old or new.
        for (start, end) in [span(&self.big), span(&self.meta.copies[0])] {
            for s in (start..end).step_by(SECTOR) {
                let got = &img[s..s + SECTOR];
                assert!(
                    got == &self.damaged[s..s + SECTOR] || got == &self.good[s..s + SECTOR],
                    "sector at {s} is neither the damaged nor the repaired bytes"
                );
            }
        }

        let (newest, _) =
            Store::open(SimDisk::from_image(img.clone()), OpenOptions::default()).unwrap();
        let roots = newest.header().unwrap().roots.len();
        assert!(roots >= 2, "{roots}");
        for rollback in 0..roots {
            for writable in [false, true] {
                let (store, _) = Store::open(
                    SimDisk::from_image(img.clone()),
                    OpenOptions { writable, rollback },
                )
                .unwrap_or_else(|e| panic!("root {rollback}, writable {writable}: {e}"));
                assert_eq!(
                    store.read_mirrored(&self.meta).unwrap(),
                    payload(META_LEN, 2)
                );
            }
        }
        let mut repaired = [false; 2];
        for (i, (r, data)) in self.items().into_iter().enumerate() {
            match newest.read_extent(&r) {
                Ok(got) => {
                    assert_eq!(got, data);
                    repaired[i] = true;
                }
                Err(StoreError::CorruptExtent { .. }) => {}
                Err(e) => panic!("extent at {}: {e}", r.offset),
            }
        }

        let (_, report) =
            Store::open(SimDisk::from_image(img.clone()), OpenOptions::default()).unwrap();
        let disk = SimDisk::from_image(img);
        self.repair(&disk).unwrap();
        self.assert_repaired(&disk.image(), report.was_clean);
        repaired
    }
}

#[test]
fn a_repair_survives_power_cut_at_every_write() {
    let case = Case::new();
    let (store, _) = Store::open(
        SimDisk::from_image(case.damaged.clone()),
        OpenOptions::default(),
    )
    .unwrap();
    assert!(store.read_extent(&case.big).is_err());
    assert!(store.read_extent(&case.meta.copies[0]).is_err());
    assert_eq!(case.damaged.len(), case.data_end + HEADER_SIZE);

    let clean = SimDisk::from_image(case.damaged.clone());
    case.repair(&clean).unwrap();
    case.assert_repaired(&clean.image(), true);
    let total = clean.ops();
    // Open (2), restore (2 writes + barrier), tail (2), close (2).
    assert_eq!(total, 9);

    let mut images = 0;
    let mut outcomes = std::collections::BTreeSet::new();
    for n in 0..total {
        let disk = SimDisk::from_image(case.damaged.clone());
        disk.crash_at(n);
        case.repair(&disk).unwrap_err();
        assert!(disk.crashed());
        for img in disk.crash_images() {
            outcomes.insert(case.check_crash_image(img));
            images += 1;
        }
    }
    // The sweep saw neither, each one alone, and both repaired.
    assert_eq!(outcomes.len(), 4, "{outcomes:?}");
    eprintln!("checked {images} crash images over {total} crash points");
}
