//! Encrypted volumes: every operation of a plain one works, every stored piece
//! is sealed, nothing written is readable in the file, and damage and power
//! cuts are handled as they are without a key.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use chonkfs_core::testing::{
    START, fixture_configured, force_commit, mappings, pack_rows, put_mapping_row, put_pack_row,
    recovery_rows, ref_problems, write_extent,
};
use chonkfs_core::{
    CoreError, ManualClock, RepairSource, ScrubItem, ScrubOptions, ScrubReport, SqueezeOptions,
    Volume, fsck, scrub, scrub_with,
};
use chonkfs_crypt::{CryptError, SlotKind, Unlock};
use chonkfs_format::{
    CREATE_FEATURES, Checksum, FeatureSet, HEADER_SIZE, Header, HeaderSlot, Level,
    MAX_MAPPED_EXTENT_LEN, MAX_PACK_STORED_LEN, Mapping, RO_COMPAT_RECOVERY, Settings, TransformId,
};
use chonkfs_meta::{Meta, coded_blocks, root_mirrors};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{Store, StoreError};
use chonkfs_vfs::{Filesystem, Ino, SetAttr, VfsError};
use common::*;

const MIB: usize = 1 << 20;
const BLOCK: usize = 4096;

fn features() -> FeatureSet {
    FeatureSet {
        ro_compat: RO_COMPAT_RECOVERY,
        ..CREATE_FEATURES
    }
}

fn settings(level: Level, recovery_percent: u8) -> Settings {
    Settings {
        level,
        recovery_percent,
        ..Settings::default()
    }
}

fn fixture() -> Fixture {
    encrypted_fixture(settings(Level::Balanced, 30), features())
}

fn truncate(v: &Volume, ino: Ino, size: u64) -> Result<(), VfsError> {
    let attr = SetAttr {
        size: Some(size),
        ..SetAttr::default()
    };
    v.setattr(&CTX, ino, None, &attr).map(|_| ())
}

fn squeeze(v: &Volume) -> chonkfs_core::Result<chonkfs_core::SqueezeReport> {
    v.squeeze(&SqueezeOptions {
        threads: 2,
        ..SqueezeOptions::default()
    })
}

/// Commits, then checks the committed image and returns it.
#[track_caller]
fn clean_image(f: &Fixture) -> Vec<u8> {
    force_commit(&f.vol);
    let image = f.disk.image();
    let report = verify_encrypted(image.clone());
    assert!(report.is_ok(), "{:?}", report.problems);
    image
}

/// Every direct mapping, pack and metadata block of the volume is sealed and
/// whole blocks long.
#[track_caller]
fn assert_all_sealed(image: &[u8]) {
    let v = read_encrypted(image.to_vec(), 0);
    let tree = snapshot(&v);
    let mut direct = 0;
    for node in tree.values() {
        for (_, m) in mappings(&v, node.ino) {
            if let Mapping::Direct(d) = m {
                assert_eq!(d.transform, TransformId::SEALED);
                assert!((d.extent.len as usize).is_multiple_of(BLOCK), "{d:?}");
                direct += 1;
            }
        }
    }
    let packs = pack_rows(&v);
    for (id, rec) in &packs {
        assert_eq!(rec.transform, TransformId::SEALED, "pack {id}");
        assert!((rec.extent.len as usize).is_multiple_of(BLOCK), "pack {id}");
    }
    assert!(direct + packs.len() > 0);
    let store = open_encrypted_store(&SimDisk::from_image(image.to_vec()), false, 0).unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let blocks = coded_blocks(&meta).unwrap();
    assert!(!blocks.is_empty());
    for (_, transform, stored) in blocks {
        assert_eq!(transform, TransformId::SEALED.0);
        assert!(stored.len().is_multiple_of(BLOCK));
    }
}

#[test]
fn files_write_read_truncate_and_overwrite_as_in_a_plain_volume() {
    let f = fixture();
    let v = &f.vol;
    let g = golden_tree(v);
    let big = file_with(v, ROOT, "big", &noise(1, 300_000));
    put(v, big, 60_000, &text(2, 10_000));
    truncate(v, big, 130_001).unwrap();
    truncate(v, big, 200_000).unwrap();
    put(v, big, 199_999, b"z");
    truncate(v, g.sparse, 50).unwrap();
    put(v, g.one_byte, 0, b"y");
    let expected = snapshot(v);
    let image = clean_image(&f);
    assert_eq!(snapshot(&read_encrypted(image.clone(), 0)), expected);
    assert_all_sealed(&image);
    // A full 64 KiB block seals to the longest extent a mapping may name.
    let read = read_encrypted(image.clone(), 0);
    assert!(
        mappings(&read, big.0)
            .iter()
            .any(|(_, m)| matches!(m, Mapping::Direct(d) if d.extent.len == MAX_MAPPED_EXTENT_LEN))
    );
    let (disk, again) = reopen_encrypted(image);
    assert_eq!(snapshot(&again), expected);
    put(&again, big, 100, b"after reopening");
    force_commit(&again);
    assert!(verify_encrypted(disk.image()).is_ok());
}

/// Text, noise and duplicates, squeezed.
fn populate(v: &Volume) -> Ino {
    let dir = mkdir(v, ROOT, "more");
    for i in 0..40 {
        file_with(
            v,
            dir,
            &format!("t{i}"),
            &text(i % 7, 3000 + 500 * i as usize),
        );
    }
    for i in 0..4 {
        file_with(v, dir, &format!("n{i}"), &noise(i, 200_000));
    }
    let full = touch(v, dir, "full");
    for part in 0..2 {
        put(v, full, part * MIB as u64, &noise(8 + part, MIB));
    }
    file_with(v, dir, "twice-a", &text(9, MIB));
    file_with(v, dir, "twice-b", &text(9, MIB));
    dir
}

#[test]
fn squeeze_dedup_repack_and_compact_work_and_stay_sealed() {
    let f = fixture();
    let v = &f.vol;
    let dir = populate(v);
    v.commit_now().unwrap();
    let before = snapshot(v);
    let r = squeeze(v).unwrap();
    assert!(r.packs > 0 && r.dedup_hits > 0, "{r:?}");
    assert_eq!(r.failed_packs + r.skipped_damaged + r.poisoned_chunks, 0);
    assert_eq!(snapshot(v), before);
    assert_all_sealed(&clean_image(&f));
    assert!(!recovery_rows(v).is_empty(), "the packs have parity");
    assert!(
        pack_rows(v)
            .iter()
            .any(|(_, p)| p.extent.len == MAX_PACK_STORED_LEN),
        "a full pack fills the format's limit"
    );

    // Delete most of what shares packs, so repack moves the rest.
    for i in (0..40).filter(|i| i % 5 != 0) {
        v.unlink(&CTX, dir, format!("t{i}").as_bytes()).unwrap();
    }
    for i in 0..3 {
        v.unlink(&CTX, dir, format!("n{i}").as_bytes()).unwrap();
    }
    v.commit_now().unwrap();
    let r = squeeze(v).unwrap();
    assert!(r.repacked_chunks > 0, "{r:?}");
    let after = snapshot(v);
    assert_all_sealed(&clean_image(&f));
    assert!(ref_problems(v).is_empty());

    let disk = f.disk.clone();
    let report = f.vol.compact().unwrap();
    assert!(report.extents_moved > 0, "{report:?}");
    let image = disk.image();
    let checked = verify_encrypted(image.clone());
    assert!(checked.is_ok(), "{:?}", checked.problems);
    assert_eq!(snapshot(&read_encrypted(image.clone(), 0)), after);
    assert_all_sealed(&image);
}

#[test]
fn an_older_root_opens_with_the_key() {
    let f = fixture();
    file_with(&f.vol, ROOT, "first", &pattern(1, 100_000));
    f.vol.commit_now().unwrap();
    let first = snapshot(&f.vol);
    file_with(&f.vol, ROOT, "second", &pattern(2, 100_000));
    f.vol.commit_now().unwrap();
    let image = f.disk.image();
    assert_eq!(snapshot(&read_encrypted(image.clone(), 1)), first);
    assert_eq!(snapshot(&read_encrypted(image, 0)), snapshot(&f.vol));
}

/// Each marker is planted in one kind of place and nowhere else.
const MARKERS: [&[u8]; 7] = [
    b"MARK-dirname-q81",
    b"MARK-filename-q82",
    b"MARK-smalldata-q83",
    b"MARK-bigdata-q84",
    b"MARK-xattrname-q85",
    b"MARK-xattrvalue-q86",
    b"MARK-symlink-q87",
];

fn plant_markers(v: &Volume) {
    let dir = mkdir(v, ROOT, "MARK-dirname-q81");
    let small = file_with(v, dir, "MARK-filename-q82", b"MARK-smalldata-q83 and more");
    let mut big = noise(3, 90_000);
    big[70_000..70_000 + 16].copy_from_slice(b"MARK-bigdata-q84");
    file_with(v, dir, "big", &big);
    set_xattr(v, small, "user.MARK-xattrname-q85", b"MARK-xattrvalue-q86");
    let e = v.symlink(&CTX, ROOT, b"link", b"MARK-symlink-q87").unwrap();
    v.forget(e.attr.ino, 1);
}

fn found(image: &[u8]) -> Vec<bool> {
    MARKERS
        .iter()
        .map(|m| image.windows(m.len()).any(|w| w == *m))
        .collect()
}

#[test]
fn nothing_written_is_readable_in_an_encrypted_file() {
    for level in [Level::None, Level::Balanced] {
        let encrypted = encrypted_fixture(settings(level, 30), features());
        plant_markers(&encrypted.vol);
        encrypted.vol.commit_now().unwrap();
        squeeze(&encrypted.vol).unwrap();
        let image = clean_image(&encrypted);
        assert_eq!(found(&image), [false; 7], "{level:?}");
    }
    // The control: the same search does find each of them in the clear.
    let plain = fixture_configured(settings(Level::None, 0), features());
    plant_markers(&plain.vol);
    force_commit(&plain.vol);
    assert_eq!(found(&plain.disk.image()), [true; 7]);
}

fn read_all_of(v: &Volume, ino: Ino) -> Result<Vec<u8>, VfsError> {
    v.read(ino, None, 0, MIB as u32)
}

/// A volume with `f` (one direct mapping) and the mapping.
fn one_file(f: &Fixture) -> (Ino, chonkfs_format::ExtentMapping) {
    let ino = file_with(&f.vol, ROOT, "f", &pattern(1, 8192));
    let [(0, Mapping::Direct(m))] = mappings(&f.vol, ino.0)[..] else {
        panic!("one direct mapping");
    };
    (ino, m)
}

#[track_caller]
fn assert_problem(f: &Fixture, needle: &str) {
    force_commit(&f.vol);
    let store = open_encrypted_store(&SimDisk::from_image(f.disk.image()), false, 0);
    let mut meta = Meta::open(Arc::new(store.unwrap())).unwrap();
    let report = fsck(&mut meta).unwrap();
    assert!(
        report.problems.iter().any(|p| p.contains(needle)),
        "{needle}: {:?}",
        report.problems
    );
}

#[test]
fn a_clear_wrong_length_or_damaged_piece_is_damage_not_data() {
    let f = fixture();
    let (ino, m) = one_file(&f);
    let plain = chonkfs_format::ExtentMapping {
        transform: TransformId::NONE,
        ..m
    };
    put_mapping_row(&f.vol, ino.0, 0, &Mapping::Direct(plain));
    assert!(matches!(read_all_of(&f.vol, ino), Err(VfsError::Io(_))));
    assert_problem(&f, "doesn't belong on this image");

    let mut short = m;
    short.extent.len -= 1;
    put_mapping_row(&f.vol, ino.0, 0, &Mapping::Direct(short));
    assert!(matches!(read_all_of(&f.vol, ino), Err(VfsError::Io(_))));
    assert_problem(&f, "whole 4 KiB blocks");

    // A box nobody sealed, with a right checksum.
    let forged = chonkfs_format::ExtentMapping {
        extent: write_extent(&f.vol, &[7; BLOCK]),
        logical_len: 100,
        ..m
    };
    put_mapping_row(&f.vol, ino.0, 0, &Mapping::Direct(forged));
    truncate(&f.vol, ino, 100).unwrap();
    assert!(matches!(read_all_of(&f.vol, ino), Err(VfsError::Io(_))));
}

#[test]
fn a_clear_pack_on_an_encrypted_volume_and_a_sealed_one_on_a_plain_one_are_damage() {
    let f = fixture();
    let ino = file_with(&f.vol, ROOT, "t", &text(1, 200_000));
    f.vol.commit_now().unwrap();
    squeeze(&f.vol).unwrap();
    let (id, rec) = pack_rows(&f.vol)[0];
    put_pack_row(
        &f.vol,
        id,
        &chonkfs_format::PackRecord {
            transform: TransformId::NONE,
            ..rec
        },
    );
    assert!(matches!(read_all_of(&f.vol, ino), Err(VfsError::Io(_))));
    assert_problem(&f, "doesn't belong on this image");

    let p = fixture_configured(settings(Level::Balanced, 0), CREATE_FEATURES);
    let (ino, m) = one_file(&p);
    let sealed = chonkfs_format::ExtentMapping {
        transform: TransformId::SEALED,
        ..m
    };
    put_mapping_row(&p.vol, ino.0, 0, &Mapping::Direct(sealed));
    assert!(matches!(read_all_of(&p.vol, ino), Err(VfsError::Io(_))));
    force_commit(&p.vol);
    let report = chonkfs_core::testing::verify_image(p.disk.image());
    assert!(
        report
            .problems
            .iter()
            .any(|x| x.contains("doesn't belong on this image")),
        "{:?}",
        report.problems
    );
}

fn run_scrub(image: &[u8]) -> (ScrubReport, Vec<u8>) {
    let disk = SimDisk::from_image(image.to_vec());
    let opts = ScrubOptions { dry_run: false };
    let r = scrub_with(Box::new(disk.clone()), opts, &way(), None).unwrap();
    (r, disk.image())
}

fn copy_at(image: &[u8], at: usize) -> Header {
    Header::decode(&image[at..at + HEADER_SIZE]).unwrap()
}

/// Changes a byte of the key slot in the header copy at `at`, as someone
/// without the key can: with its BLAKE3 recomputed.
fn tamper_slot(image: &mut [u8], at: usize) {
    let store = open_encrypted_store(&SimDisk::from_image(image.to_vec()), false, 0).unwrap();
    let id = store.slots().unwrap()[0].id().0;
    let covered = HEADER_SIZE - 32;
    let found = image[at..at + covered]
        .windows(id.len())
        .position(|w| w == id)
        .unwrap();
    image[at + found + 20] ^= 1;
    let sum = Checksum::of(&image[at..at + covered]);
    image[at + covered..at + HEADER_SIZE].copy_from_slice(&sum.0);
}

fn header_problems(image: &[u8]) -> usize {
    let store = open_encrypted_store(&SimDisk::from_image(image.to_vec()), false, 0).unwrap();
    store
        .header_copies()
        .unwrap()
        .iter()
        .filter(|(_, c)| c.is_err())
        .count()
}

/// A protected, squeezed, closed image and its tree.
fn squeezed_image() -> (Vec<u8>, BTreeMap<String, Node>) {
    let f = fixture();
    for i in 0..3 {
        file_with(&f.vol, ROOT, &format!("n{i}"), &noise(i, 600_000));
    }
    f.vol.commit_now().unwrap();
    squeeze(&f.vol).unwrap();
    let tree = snapshot(&f.vol);
    f.vol.commit_now().unwrap();
    let disk = f.disk.clone();
    f.vol.close().unwrap();
    (disk.image(), tree)
}

#[test]
fn damaged_packs_heal_on_read_and_scrub_repairs_them_and_metadata() {
    let (mut image, tree) = squeezed_image();
    let (rec, meta_copy) = {
        let v = read_encrypted(image.clone(), 0);
        let (_, rec) = pack_rows(&v)[0];
        let store =
            Arc::new(open_encrypted_store(&SimDisk::from_image(image.clone()), false, 0).unwrap());
        let root = store.header().unwrap().roots[0];
        let block = root_mirrors(&store, &root).unwrap().blocks[0];
        (rec, block.copies[0])
    };
    image[rec.extent.offset as usize + 100] ^= 1;
    image[meta_copy.offset as usize + 100] ^= 1;

    let v = read_encrypted(image.clone(), 0);
    assert_eq!(snapshot(&v), tree, "served from parity and the mirror");
    assert_eq!(v.healed_reads(), 1);

    let (report, repaired) = run_scrub(&image);
    assert!(report.unrepairable.is_empty(), "{report:?}");
    assert!(
        report
            .repairs
            .iter()
            .any(|r| matches!(r.item, ScrubItem::Pack { .. })
                && r.source == RepairSource::RecoveryData),
        "{report:?}"
    );
    assert!(
        report
            .repairs
            .iter()
            .any(|r| matches!(r.item, ScrubItem::MetaCopy { .. })),
        "{report:?}"
    );
    let check = verify_encrypted(repaired.clone());
    assert!(check.is_ok(), "{:?}", check.problems);
    assert_eq!(snapshot(&read_encrypted(repaired, 0)), tree);
}

#[test]
fn scrub_rewrites_altered_header_copies_and_needs_the_key() {
    let (image, tree) = squeezed_image();
    let older = if copy_at(&image, 0).sequence > copy_at(&image, HEADER_SIZE).sequence {
        HEADER_SIZE
    } else {
        0
    };
    for (at, slot) in [
        (older, None),
        (image.len() - HEADER_SIZE, Some(HeaderSlot::Tail)),
    ] {
        let mut altered = image.clone();
        tamper_slot(&mut altered, at);
        assert_eq!(header_problems(&altered), 1);

        let (report, repaired) = run_scrub(&altered);
        let rewritten = report.repairs.iter().any(|r| match slot {
            Some(tail) => r.item == ScrubItem::Header(tail),
            None => matches!(r.item, ScrubItem::Header(s) if s != HeaderSlot::Tail),
        });
        assert!(rewritten, "{report:?}");
        assert_eq!(header_problems(&repaired), 0);
        assert_eq!(snapshot(&read_encrypted(repaired, 0)), tree);
    }

    let opts = ScrubOptions { dry_run: true };
    let without = scrub(Box::new(SimDisk::from_image(image.clone())), opts, None);
    assert!(matches!(
        without,
        Err(CoreError::Store(StoreError::KeyNeeded))
    ));
    let wrong = Unlock::from_secret(SlotKind::KEY_FILE, &[2; 32]).unwrap();
    let opts = ScrubOptions { dry_run: true };
    let with_wrong = scrub_with(Box::new(SimDisk::from_image(image)), opts, &wrong, None);
    assert!(matches!(
        with_wrong,
        Err(CoreError::Store(StoreError::Crypt(
            CryptError::CannotUnlock
        )))
    ));
}

const ROUNDS: usize = 5;

/// One round of the power-cut workload; rounds 2 and 4 only squeeze.
fn round(v: &Volume, r: usize) -> chonkfs_core::Result<()> {
    match r {
        1 => {
            let dir = v.mkdir(&CTX, ROOT, b"d", 0o755)?.attr.ino;
            for i in 0..6 {
                let (e, fh) = v.create(&CTX, dir, format!("t{i}").as_bytes(), 0o644, rw(), true)?;
                v.write(e.attr.ino, Some(fh), 0, &text(i, 20_000))?;
                v.release(e.attr.ino, fh);
            }
            let big = v.create(&CTX, ROOT, b"big", 0o644, rw(), true)?.0.attr.ino;
            v.write(big, None, 0, &noise(1, 150_000))?;
        }
        2 | 4 => {
            squeeze(v)?;
        }
        3 => {
            let dir = v.lookup(ROOT, b"d")?.attr.ino;
            for i in 0..5 {
                v.unlink(&CTX, dir, format!("t{i}").as_bytes())?;
            }
            let big = v.lookup(ROOT, b"big")?.attr.ino;
            v.write(big, None, 60_000, &pattern(2, 10_000))?;
            truncate(v, big, 100_000)?;
        }
        5 => {
            let f = v.create(&CTX, ROOT, b"last", 0o644, rw(), true)?.0.attr.ino;
            v.write(f, None, 0, &pattern(3, 70_000))?;
        }
        _ => unreachable!(),
    }
    Ok(())
}

/// Returns how many rounds committed (0: the format), or `None` if even the
/// format didn't complete, recording the tree after each commit in `states`.
fn workload(disk: &Arc<SimDisk>, mut states: Option<&mut Vec<Tree>>) -> Option<usize> {
    let clock = Arc::new(ManualClock::new(START));
    let vol = format_encrypted(disk, settings(Level::Balanced, 30), features(), &clock).ok()?;
    if let Some(s) = states.as_deref_mut() {
        s.push(snapshot(&vol));
    }
    let mut committed = 0;
    for r in 1..=ROUNDS {
        if round(&vol, r).is_err() || vol.commit_now().is_err() {
            break;
        }
        committed = r;
        if let Some(s) = states.as_deref_mut() {
            s.push(snapshot(&vol));
        }
    }
    // Dropped without close, like a crash.
    Some(committed)
}

fn check_crash_image(image: Vec<u8>, committed: Option<usize>, states: &[Tree]) {
    let store: Result<Store, _> =
        open_encrypted_store(&SimDisk::from_image(image.clone()), false, 0);
    let store = match store {
        Ok(store) => store,
        Err(StoreError::NoValidHeader) => {
            assert_eq!(committed, None);
            return;
        }
        Err(e) => panic!("image after commit {committed:?} doesn't open: {e}"),
    };
    if store.meta_root().unwrap().is_none() {
        assert_eq!(committed, None);
        return;
    }
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    assert!(!meta.repaired_on_open(), "redb needed repair");
    let report = fsck(&mut meta).unwrap();
    if !report.stats.has_file_system {
        assert_eq!(committed, None);
        return;
    }
    assert!(report.is_ok(), "{committed:?}: {:#?}", report.problems);
    let tree = snapshot(&Volume::open(meta, Default::default()).unwrap());
    let last = committed.unwrap_or(0);
    let next = (last + usize::from(committed.is_some())).min(ROUNDS);
    assert!(
        tree == states[last] || tree == states[next],
        "the tree matches neither state {last} nor {next}"
    );
    // A writable open and one more commit.
    let (disk, vol) = reopen_encrypted(image);
    file_with(&vol, ROOT, "after-recovery", &pattern(9, 70_000));
    force_commit(&vol);
    let report = verify_encrypted(disk.image());
    assert!(report.is_ok(), "after recovery: {:#?}", report.problems);
}

#[test]
fn an_encrypted_volume_survives_power_loss_at_every_write() {
    let clean = SimDisk::new();
    let mut states = Vec::new();
    assert_eq!(workload(&clean, Some(&mut states)), Some(ROUNDS));
    let total = clean.ops();
    let full = std::env::var_os("CHONKFS_FULL_CRASH").is_some();
    let stride = if full { 1 } else { (total / 60).max(1) };
    let points: Vec<u64> = (0..total).filter(|n| n % stride == 0).collect();
    let next = AtomicUsize::new(0);
    let images = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(8));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&n) = points.get(i) else { break };
                    let disk = SimDisk::new();
                    disk.crash_at(n);
                    let committed = workload(&disk, None);
                    for image in disk.crash_images() {
                        check_crash_image(image, committed, &states);
                        images.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    eprintln!(
        "checked {} crash images over {} of {total} crash points (stride {stride})",
        images.load(Ordering::Relaxed),
        points.len()
    );
}
