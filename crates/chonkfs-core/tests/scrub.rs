//! `scrub` on damaged copies of the 0.4.0 golden: what it repairs, from
//! where, what it leaves and names, what it refuses, that a dry run or a
//! clean image is never written, and that a power cut at any write leaves an
//! image no worse than before, which a second scrub repairs.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use chonkfs_core::testing::{
    START, force_commit, mappings, pack_rows, put_recovery_row, recovery_rows, reopen,
    verify_image, write_extent,
};
use chonkfs_core::{ManualClock, RepairSource, ScrubItem, ScrubOptions, ScrubReport, scrub};
use chonkfs_format::{
    BLOCK_SIZE, DATA_START, ExtentRef, HEADER_SIZE, HeaderSlot, Mapping, PackRecord, RecoveryRecord,
};
use chonkfs_meta::{Meta, RootMirrors, root_mirrors};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use common::*;

const BLOCK: usize = BLOCK_SIZE as usize;

fn golden(v: &str, n: &str) -> Vec<u8> {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images")
        .join(v)
        .join(n);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn golden_recovery() -> Vec<u8> {
    golden("0.4.0", "fs-recovery.chonk")
}

/// Scrubs a copy of `img`; returns the report and the bytes afterwards.
fn run(img: &[u8], dry_run: bool) -> (ScrubReport, Vec<u8>) {
    let disk = SimDisk::from_image(img.to_vec());
    let r = scrub(Box::new(disk.clone()), ScrubOptions { dry_run }, None).unwrap();
    (r, disk.image())
}

fn open_store(img: &[u8], rollback: usize) -> Store {
    Store::open(
        SimDisk::from_image(img.to_vec()),
        OpenOptions {
            writable: false,
            rollback,
        },
    )
    .unwrap_or_else(|e| panic!("root {rollback}: {e}"))
    .0
}

fn was_clean(img: &[u8]) -> bool {
    Store::open(SimDisk::from_image(img.to_vec()), OpenOptions::default())
        .unwrap()
        .1
        .was_clean
}

fn headers_ok(img: &[u8]) -> bool {
    open_store(img, 0)
        .header_copies()
        .unwrap()
        .iter()
        .all(|(_, c)| c.is_ok())
}

/// What the image's newest root keeps, and its packs and rows.
struct Facts {
    data_end: usize,
    roots: Vec<RootMirrors>,
    packs: BTreeMap<u64, PackRecord>,
    rows: BTreeMap<u64, RecoveryRecord>,
}

fn facts(img: &[u8]) -> Facts {
    let store = Arc::new(open_store(img, 0));
    let header = store.header().unwrap();
    let roots = header
        .roots
        .iter()
        .map(|r| root_mirrors(&store, r).unwrap())
        .collect();
    let v = open_read_only(img.to_vec());
    Facts {
        data_end: header.roots[0].data_end as usize,
        roots,
        packs: pack_rows(&v).into_iter().collect(),
        rows: recovery_rows(&v).into_iter().collect(),
    }
}

impl Facts {
    fn k_m(&self, id: u64) -> (usize, usize) {
        let r = &self.rows[&id];
        (usize::from(r.data), usize::from(r.parity_shards))
    }

    /// Offset of block `i` of pack `id`: its data blocks, then its parity.
    fn block(&self, id: u64, i: usize) -> usize {
        let (k, _) = self.k_m(id);
        if i < k {
            self.packs[&id].extent.offset as usize + i * BLOCK
        } else {
            self.rows[&id].parity.offset as usize + (i - k) * BLOCK
        }
    }
}

fn flip(img: &mut [u8], at: usize) {
    img[at] ^= 0x10;
}

fn flip_extent(img: &mut [u8], e: &ExtentRef) {
    flip(img, e.offset as usize + (e.len as usize / 2));
}

fn items(r: &ScrubReport) -> BTreeSet<String> {
    r.repairs.iter().map(|x| x.item.to_string()).collect()
}

/// Asserts a scrub of `damaged` repairs exactly `expect` (with sources),
/// leaving nothing, after a dry run that writes nothing and says the same;
/// that the repaired image checks clean and keeps the clean marker as found;
/// and that a second scrub finds nothing and writes nothing. Returns the
/// repaired image.
#[track_caller]
fn assert_repairs(damaged: &[u8], expect: &[(ScrubItem, RepairSource)]) -> Vec<u8> {
    let want: BTreeSet<String> = expect.iter().map(|(i, _)| i.to_string()).collect();
    let (dry, after_dry) = run(damaged, true);
    assert!(after_dry == damaged, "a dry run wrote");
    assert!(dry.dry_run);
    assert_eq!(items(&dry), want, "dry run");
    assert!(
        dry.unrepairable.is_empty() && dry.refused.is_empty(),
        "{dry:#?}"
    );
    assert_eq!(dry.exit_code(), 1);

    let (r, after) = run(damaged, false);
    assert!(r.unrepairable.is_empty() && r.refused.is_empty(), "{r:#?}");
    assert_eq!(r.exit_code(), 0, "{r:#?}");
    let got: Vec<_> = r
        .repairs
        .iter()
        .map(|x| (x.item.to_string(), x.source))
        .collect();
    for (item, source) in expect {
        assert!(
            got.contains(&(item.to_string(), *source)),
            "{item} {source:?} not in {got:#?}"
        );
    }
    assert_eq!(got.len(), expect.len(), "{got:#?}");
    assert_eq!(r.was_clean, was_clean(damaged));
    assert_eq!(was_clean(&after), was_clean(damaged), "marker kept");
    let check = verify_image(after.clone());
    assert!(check.is_ok(), "{:#?}", check.problems);
    assert!(headers_ok(&after));

    let (again, after_again) = run(&after, false);
    assert!(again.is_clean(), "{again:#?}");
    assert_eq!(again.exit_code(), 0);
    assert!(after_again == after, "a second scrub wrote");
    after
}

/// The extent area of `a` and `b` is identical: past the start slots, up to
/// and including the tail copy.
#[track_caller]
fn assert_same_past_headers(a: &[u8], b: &[u8]) {
    assert_eq!(a.len(), b.len());
    assert!(a[DATA_START as usize..] == b[DATA_START as usize..]);
}

#[test]
fn clean_goldens_are_left_byte_identical() {
    for (v, n) in [
        ("0.1.0", "fs-basic.chonk"),
        ("0.2.0", "fs-packed.chonk"),
        ("0.3.0", "fs-meta.chonk"),
        ("0.4.0", "fs-recovery.chonk"),
    ] {
        let img = golden(v, n);
        for dry_run in [false, true] {
            let (r, after) = run(&img, dry_run);
            assert!(r.is_clean(), "{v}/{n}: {r:#?}");
            assert!(r.problems.is_empty(), "{v}/{n}: {:#?}", r.problems);
            assert_eq!(r.exit_code(), 0);
            assert!(after == img, "{v}/{n}: written (dry run {dry_run})");
        }
    }
}

#[test]
fn a_problem_no_repair_covers_keeps_the_exit_code_at_1() {
    // An extent nothing references: `check` flags it as a leak, and scrub has
    // nothing to restore for it, so it is not "no damage left" (Q10).
    let clock = Arc::new(ManualClock::new(START));
    let (disk, vol) = reopen(golden_recovery(), &clock);
    write_extent(&vol, &[7u8; 5000]);
    force_commit(&vol);
    let img = disk.image();
    drop(vol);
    for dry_run in [false, true] {
        let (r, after) = run(&img, dry_run);
        assert!(r.repairs.is_empty() && r.unrepairable.is_empty() && r.refused.is_empty());
        assert_eq!(r.other_problems, 1, "{:#?}", r.problems);
        assert_eq!(r.exit_code(), 1, "dry run {dry_run}");
        assert!(after == img, "written (dry run {dry_run})");
    }
}

#[test]
fn a_metadata_block_copy_comes_back_from_its_mirror() {
    let img = golden_recovery();
    let f = facts(&img);
    let block = f.roots[0].blocks[0];
    for (bad, good) in [
        (block.copies[0], block.copies[1]),
        (block.copies[1], block.copies[0]),
    ] {
        let mut damaged = img.clone();
        flip_extent(&mut damaged, &bad);
        let after = assert_repairs(
            &damaged,
            &[(
                ScrubItem::MetaCopy {
                    what: "metadata block",
                    root: 0,
                    extent: bad,
                },
                RepairSource::Mirror { from: good },
            )],
        );
        assert_same_past_headers(&after, &img);
    }
}

#[test]
fn a_page_table_copy_comes_back_from_its_mirror() {
    let img = golden_recovery();
    let f = facts(&img);
    let table = f.roots[0].page_table.unwrap();
    let mut damaged = img.clone();
    flip_extent(&mut damaged, &table.copies[1]);
    let after = assert_repairs(
        &damaged,
        &[(
            ScrubItem::MetaCopy {
                what: "page table",
                root: 0,
                extent: table.copies[1],
            },
            RepairSource::Mirror {
                from: table.copies[0],
            },
        )],
    );
    assert_same_past_headers(&after, &img);
}

#[test]
fn the_newest_allocator_copy_comes_back_from_its_mirror() {
    let img = golden_recovery();
    let f = facts(&img);
    let alloc = f.roots[0].alloc;
    let mut damaged = img.clone();
    flip_extent(&mut damaged, &alloc.copies[0]);
    let after = assert_repairs(
        &damaged,
        &[(
            ScrubItem::MetaCopy {
                what: "allocator state",
                root: 0,
                extent: alloc.copies[0],
            },
            RepairSource::Mirror {
                from: alloc.copies[1],
            },
        )],
    );
    assert_same_past_headers(&after, &img);
}

/// The golden with two more commits, so the ring holds older roots.
fn with_history() -> Vec<u8> {
    let clock = Arc::new(ManualClock::new(START));
    let (disk, vol) = reopen(golden_recovery(), &clock);
    file_with(&vol, ROOT, "h1", &pattern(1, 9000));
    force_commit(&vol);
    file_with(&vol, ROOT, "h2", &pattern(2, 9000));
    force_commit(&vol);
    vol.close().unwrap();
    let img = disk.image();
    assert!(verify_image(img.clone()).is_ok());
    img
}

#[test]
fn an_older_roots_allocator_copy_comes_back_and_check_never_saw_it() {
    let img = with_history();
    let f = facts(&img);
    assert!(f.roots.len() >= 3, "{}", f.roots.len());
    let alloc = f.roots[1].alloc;
    let mut damaged = img.clone();
    flip_extent(&mut damaged, &alloc.copies[0]);
    // `check` reads the newest root only.
    assert!(verify_image(damaged.clone()).is_ok());
    let after = assert_repairs(
        &damaged,
        &[(
            ScrubItem::MetaCopy {
                what: "allocator state",
                root: 1,
                extent: alloc.copies[0],
            },
            RepairSource::Mirror {
                from: alloc.copies[1],
            },
        )],
    );
    assert_same_past_headers(&after, &img);
    open_store(&after, 1).read_extent(&alloc.copies[0]).unwrap();
}

#[test]
fn an_older_roots_page_table_that_cannot_load_is_named() {
    let img = with_history();
    let f = facts(&img);
    let table = f.roots[1].page_table.unwrap();
    assert!(
        !f.roots[0]
            .page_table
            .unwrap()
            .copies
            .iter()
            .any(|c| table.copies.contains(c)),
        "root 1 must have its own table"
    );
    let mut damaged = img.clone();
    for c in &table.copies {
        flip_extent(&mut damaged, c);
    }
    let (r, after) = run(&damaged, false);
    assert!(after == damaged, "nothing to restore, so nothing written");
    assert_eq!(r.exit_code(), 1);
    assert_eq!(r.unrepairable.len(), 1, "{r:#?}");
    assert_eq!(r.unrepairable[0].item, ScrubItem::PageTable { root: 1 });
}

#[test]
fn a_pack_with_m_damaged_blocks_is_rebuilt() {
    let img = golden_recovery();
    let f = facts(&img);
    let id = 6;
    let (k, m) = f.k_m(id);
    assert!(m >= 2 && k > m, "pack 6 is the big one (k {k}, m {m})");
    let mut damaged = img.clone();
    for i in 0..m {
        flip(&mut damaged, f.block(id, i * (k / m)) + 17);
    }
    let after = assert_repairs(
        &damaged,
        &[(
            ScrubItem::Pack {
                id,
                extent: f.packs[&id].extent,
            },
            RepairSource::RecoveryData,
        )],
    );
    assert_same_past_headers(&after, &img);
}

#[test]
fn a_pack_with_m_plus_one_damaged_blocks_is_left_and_its_files_named() {
    let img = golden_recovery();
    let f = facts(&img);
    let id = 6;
    let (k, m) = f.k_m(id);
    let mut damaged = img.clone();
    for i in 0..=m {
        flip(&mut damaged, f.block(id, i * (k / (m + 1))) + 17);
    }
    for dry_run in [false, true] {
        let (r, after) = run(&damaged, dry_run);
        assert!(after == damaged, "nothing restorable, so nothing written");
        assert_eq!(r.exit_code(), 1);
        assert!(r.repairs.is_empty() && r.refused.is_empty(), "{r:#?}");
        assert_eq!(r.unrepairable.len(), 1, "{r:#?}");
        let u = &r.unrepairable[0];
        assert_eq!(
            u.item,
            ScrubItem::Pack {
                id,
                extent: f.packs[&id].extent
            }
        );
        assert!(u.reason.contains("too damaged"), "{}", u.reason);
        let files = u.files.as_ref().unwrap();
        assert!(!files.listed.is_empty());
        for (ino, path) in &files.listed {
            let path = path.as_deref().unwrap();
            let v = open_read_only(img.clone());
            let found = path
                .split('/')
                .filter(|p| !p.is_empty())
                .fold(ROOT, |dir, name| find(&v, dir, name).unwrap().ino);
            assert_eq!(found.0, *ino, "{path}");
        }
    }
}

#[test]
fn a_parity_block_alone_is_recomputed_from_the_pack() {
    let img = golden_recovery();
    let f = facts(&img);
    for id in [2, 6] {
        let (k, _) = f.k_m(id);
        let mut damaged = img.clone();
        flip(&mut damaged, f.block(id, k) + 5);
        let after = assert_repairs(
            &damaged,
            &[(
                ScrubItem::Parity {
                    pack: id,
                    extent: f.rows[&id].parity,
                },
                RepairSource::RecomputedParity,
            )],
        );
        assert_same_past_headers(&after, &img);
    }
}

#[test]
fn pack_and_parity_blocks_within_m_are_both_restored() {
    let img = golden_recovery();
    let f = facts(&img);
    let id = 6;
    let (k, m) = f.k_m(id);
    let mut damaged = img.clone();
    for i in 0..m / 2 {
        flip(&mut damaged, f.block(id, 3 + i * 11) + 1);
    }
    for i in m / 2..m {
        flip(&mut damaged, f.block(id, k + i) + 1);
    }
    let after = assert_repairs(
        &damaged,
        &[
            (
                ScrubItem::Pack {
                    id,
                    extent: f.packs[&id].extent,
                },
                RepairSource::RecoveryData,
            ),
            (
                ScrubItem::Parity {
                    pack: id,
                    extent: f.rows[&id].parity,
                },
                RepairSource::RecomputedParity,
            ),
        ],
    );
    assert_same_past_headers(&after, &img);
}

#[test]
fn a_kind_1_block_is_left_and_its_path_named() {
    let img = golden_recovery();
    let v = open_read_only(img.clone());
    let big = find(&v, ROOT, "big").unwrap().ino;
    let three = find(&v, big, "three-mib").unwrap().ino;
    let (offset, extent) = mappings(&v, three.0)
        .into_iter()
        .find_map(|(o, m)| match m {
            Mapping::Direct(d) => Some((o, d.extent)),
            Mapping::Chunk(_) => None,
        })
        .unwrap();
    drop(v);
    let mut damaged = img.clone();
    flip_extent(&mut damaged, &extent);
    for dry_run in [false, true] {
        let (r, after) = run(&damaged, dry_run);
        assert!(after == damaged);
        assert_eq!(r.exit_code(), 1);
        assert_eq!(r.unrepairable.len(), 1, "{r:#?}");
        let u = &r.unrepairable[0];
        assert_eq!(
            u.item,
            ScrubItem::Kind1 {
                ino: three.0,
                offset,
                extent
            }
        );
        let files = u.files.as_ref().unwrap();
        assert_eq!(files.listed, [(three.0, Some("/big/three-mib".into()))]);
        assert!(!r.problems.is_empty(), "check's lines come with the report");
    }
}

#[test]
fn header_slot_a_is_rewritten_by_the_open_and_close() {
    let img = golden_recovery();
    let mut damaged = img.clone();
    flip(&mut damaged, 100);
    assert!(!headers_ok(&damaged));
    let after = assert_repairs(
        &damaged,
        &[(ScrubItem::Header(HeaderSlot::A), RepairSource::HeaderCommit)],
    );
    assert_same_past_headers(&after, &img);
}

#[test]
fn a_tail_copy_that_does_not_decode_is_rewritten() {
    let img = golden_recovery();
    let f = facts(&img);
    assert_eq!(img.len(), f.data_end + HEADER_SIZE);
    let mut damaged = img.clone();
    flip(&mut damaged, f.data_end + 100);
    assert!(!headers_ok(&damaged));
    let after = assert_repairs(
        &damaged,
        &[(
            ScrubItem::Header(HeaderSlot::Tail),
            RepairSource::TailRewrite,
        )],
    );
    assert_eq!(after.len(), img.len());
    assert!(after[DATA_START as usize..f.data_end] == img[DATA_START as usize..f.data_end]);
}

#[test]
fn an_image_with_overlapping_extents_is_never_written() {
    // Pack 2's row moved onto pack 6: "restoring" that parity would write
    // pack 2's parity over pack 6.
    let clock = Arc::new(ManualClock::new(START));
    let (disk, vol) = reopen(golden_recovery(), &clock);
    let pack6 = pack_rows(&vol)
        .into_iter()
        .find(|(id, _)| *id == 6)
        .unwrap()
        .1
        .extent;
    let mut row = recovery_rows(&vol)
        .into_iter()
        .find(|(id, _)| *id == 2)
        .unwrap()
        .1;
    row.parity.offset = pack6.offset + BLOCK_SIZE;
    put_recovery_row(&vol, 2, &row);
    force_commit(&vol);
    vol.close().unwrap();
    let mut damaged = disk.image();
    // Plus damage that would be repairable on its own, and a bad tail.
    let f = facts(&damaged);
    flip_extent(&mut damaged, &f.roots[0].blocks[0].copies[0]);
    flip(&mut damaged, f.data_end + 100);
    for dry_run in [false, true] {
        let (r, after) = run(&damaged, dry_run);
        assert!(after == damaged, "written (dry run {dry_run})");
        assert_eq!(r.exit_code(), 1);
        assert!(r.repairs.is_empty(), "{r:#?}");
        let refused: BTreeSet<String> = r
            .refused
            .iter()
            .map(|x| x.repair.item.to_string())
            .collect();
        assert!(
            refused.contains(
                &ScrubItem::Parity {
                    pack: 2,
                    extent: row.parity
                }
                .to_string()
            ),
            "{refused:#?}"
        );
        assert!(refused.contains("header copy Tail"), "{refused:#?}");
        assert!(
            r.refused.iter().all(|x| x.reason.contains("overlapping")),
            "{r:#?}"
        );
        assert_eq!(refused.len(), 3, "{refused:#?}");
    }
}

#[test]
fn a_crashed_image_keeps_its_open_marker() {
    let img = golden_recovery();
    // A writable open never closed: what a crash leaves.
    let disk = SimDisk::from_image(img.clone());
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    drop(store);
    let mut crashed = disk.image();
    assert!(!was_clean(&crashed));
    let f = facts(&crashed);
    flip_extent(&mut crashed, &f.roots[0].blocks[1].copies[1]);
    let after = assert_repairs(
        &crashed,
        &[(
            ScrubItem::MetaCopy {
                what: "metadata block",
                root: 0,
                extent: f.roots[0].blocks[1].copies[1],
            },
            RepairSource::Mirror {
                from: f.roots[0].blocks[1].copies[0],
            },
        )],
    );
    assert!(!was_clean(&after));
}

// ---- power cut at every write of a scrub ----

/// Every repair kind at once: a metadata copy, a pack, a parity extent,
/// header slot B and the tail.
struct Sweep {
    damaged: Vec<u8>,
    data_end: usize,
    /// Block spans the scrub restores.
    targets: Vec<(usize, usize)>,
    problems: BTreeSet<String>,
}

fn span(e: &ExtentRef) -> (usize, usize) {
    let start = e.offset as usize;
    (start, start + (e.len as usize).div_ceil(BLOCK) * BLOCK)
}

impl Sweep {
    fn new() -> Self {
        let img = golden_recovery();
        let f = facts(&img);
        let mut damaged = img.clone();
        let block = f.roots[0].blocks[2].copies[0];
        flip_extent(&mut damaged, &block);
        let (k, _) = f.k_m(6);
        for i in [0, k / 2, k - 1] {
            flip(&mut damaged, f.block(6, i) + 9);
        }
        flip(&mut damaged, f.block(2, 1) + 9);
        flip(&mut damaged, HEADER_SIZE + 100);
        flip(&mut damaged, f.data_end + 100);
        let mut targets = vec![
            span(&block),
            span(&f.packs[&6].extent),
            span(&f.rows[&2].parity),
        ];
        targets.sort_unstable();
        let problems = verify_image(damaged.clone()).problems.into_iter().collect();
        Self {
            damaged,
            data_end: f.data_end,
            targets,
            problems,
        }
    }

    /// Checks one crash image; returns how many of `check`'s problems it
    /// still has.
    fn check_crash_image(&self, img: Vec<u8>) -> usize {
        assert_eq!(img.len(), self.damaged.len());
        let mut from = DATA_START as usize;
        for &(start, end) in &self.targets {
            assert!(
                img[from..start] == self.damaged[from..start],
                "{from}..{start}"
            );
            from = end;
        }
        assert!(img[from..self.data_end] == self.damaged[from..self.data_end]);

        let roots = open_store(&img, 0).header().unwrap().roots.len();
        for rollback in 0..roots {
            Meta::open(Arc::new(open_store(&img, rollback)))
                .unwrap_or_else(|e| panic!("root {rollback}: {e}"));
        }
        let now = verify_image(img.clone());
        for p in &now.problems {
            assert!(self.problems.contains(p), "new problem: {p}");
        }

        let (r, after) = run(&img, false);
        assert_eq!(r.exit_code(), 0, "{r:#?}");
        assert!(verify_image(after.clone()).is_ok());
        assert!(headers_ok(&after));
        now.problems.len()
    }
}

#[test]
fn a_scrub_survives_a_power_cut_at_every_write() {
    let sweep = Sweep::new();
    let clean = SimDisk::from_image(sweep.damaged.clone());
    let r = scrub(Box::new(clean.clone()), ScrubOptions::default(), None).unwrap();
    assert_eq!(r.exit_code(), 0, "{r:#?}");
    assert_eq!(r.repairs.len(), 5, "{r:#?}");
    let total = clean.ops();
    // Open (2), one batch of 3 restores and its barrier (4), tail (2),
    // close (2).
    assert_eq!(total, 10);

    let mut images = 0;
    let mut left = BTreeSet::new();
    for n in 0..total {
        let disk = SimDisk::from_image(sweep.damaged.clone());
        disk.crash_at(n);
        scrub(Box::new(disk.clone()), ScrubOptions::default(), None).unwrap_err();
        assert!(disk.crashed());
        for img in disk.crash_images() {
            left.insert(sweep.check_crash_image(img));
            images += 1;
        }
    }
    // The sweep saw images with everything, some and none of it repaired.
    assert!(left.contains(&0), "{left:?}");
    assert!(left.contains(&sweep.problems.len()), "{left:?}");
    assert!(left.len() >= 3, "{left:?}");
    eprintln!("checked {images} crash images over {total} crash points");
}
