//! Conversion between plain and encrypted: the volume is the same row by row
//! and file by file, nothing is lost quietly, an unfinished target is no
//! volume, and the estimate covers what a conversion takes.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chonkfs_core::testing::{
    START, fixture_configured, force_commit, free_unchecked, mappings, orphans, pack_rows,
    recovery_rows, ref_problems, remove_recovery_row,
};
use chonkfs_core::{
    ConvertReport, CoreError, ManualClock, Progress, ScrubItem, ScrubOptions, SqueezeOptions,
    Volume, VolumeOptions, convert, create_target, estimate, fsck, scrub, scrub_with,
};
use chonkfs_crypt::{Label, NewKeys};
use chonkfs_format::{
    CREATE_FEATURES, FeatureSet, HEADER_SIZE, Header, INCOMPAT_ENCRYPTED, Level, Mapping,
    PackRecord, RO_COMPAT_RECOVERY, RecoveryRecord, Settings, TransformId, UnknownRecord,
    data_shards,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{Backing, CreateOptions, OpenOptions, Store, StoreError};
use chonkfs_vfs::{Filesystem, Ino, SetAttr};
use common::*;
use redb::{ReadableDatabase, ReadableTable, TableDefinition, TableHandle};

const MIB: usize = 1 << 20;

fn settings(level: Level, recovery_percent: u8) -> Settings {
    Settings {
        level,
        recovery_percent,
        case_sensitive: true,
        max_size: Some(1 << 40),
    }
}

fn never() -> bool {
    false
}

// ---- opening, with a key or without ----

fn open_store(image: &[u8], keyed: bool) -> Result<Store, StoreError> {
    let disk = SimDisk::from_image(image.to_vec());
    if keyed {
        open_encrypted_store(&disk, false, 0)
    } else {
        Store::open(disk, OpenOptions::default()).map(|(s, _)| s)
    }
}

fn open_meta(image: &[u8], keyed: bool) -> Meta {
    Meta::open(Arc::new(open_store(image, keyed).unwrap())).unwrap()
}

fn volume(image: &[u8], keyed: bool) -> Volume {
    Volume::open(open_meta(image, keyed), VolumeOptions::default()).unwrap()
}

#[track_caller]
fn assert_clean(image: &[u8], keyed: bool) {
    let report = fsck(&mut open_meta(image, keyed)).unwrap();
    assert!(report.is_ok(), "{:#?}", report.problems);
    if report.stats.packs > 0 {
        assert!(ref_problems(&volume(image, keyed)).is_empty());
    }
}

fn new_keys() -> NewKeys {
    let mut keys = NewKeys::generate().unwrap();
    keys.add(way(), Label::new("new key", 0).unwrap());
    keys
}

/// A disk that remembers how long it ever was.
#[derive(Debug, Clone)]
struct Peak(Arc<SimDisk>, Arc<AtomicU64>);

impl Peak {
    fn new(disk: Arc<SimDisk>) -> Self {
        Self(disk, Arc::default())
    }

    fn note(&self) {
        self.1.fetch_max(self.0.len().unwrap(), Ordering::Relaxed);
    }
}

impl Backing for Peak {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let r = self.0.write_at(offset, data);
        self.note();
        r
    }
    fn len(&self) -> io::Result<u64> {
        self.0.len()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn sync(&self) -> io::Result<()> {
        self.0.sync()
    }
}

/// Converts and closes; also checks the estimate, the progress, that one root
/// is left and that a source open for writing isn't written.
#[track_caller]
fn converted(image: &[u8], from: bool, to: bool) -> (Vec<u8>, ConvertReport) {
    let original = SimDisk::from_image(image.to_vec());
    let options = OpenOptions {
        writable: true,
        rollback: 0,
    };
    let store = if from {
        open_encrypted_store(&original, true, 0).unwrap()
    } else {
        Store::open(original.clone(), options).unwrap().0
    };
    let source = Meta::open(Arc::new(store)).unwrap();
    let writes = original.ops();
    let disk = Peak::new(SimDisk::new());
    let target = Arc::new(create_target(&source, disk.clone(), to.then(new_keys)).unwrap());
    let needed = estimate(&source).unwrap();
    let progress = Progress::new();
    let report = convert(&source, target.clone(), Some(&progress), &never).unwrap();
    let state = progress.snapshot();
    assert_eq!(state.phase, "converting");
    assert_eq!(Some(state.done), state.total);
    assert_eq!(target.header().unwrap().roots.len(), 1);
    Arc::into_inner(target).unwrap().close().unwrap();
    assert_eq!(original.ops(), writes);
    let peak = disk.1.load(Ordering::Relaxed);
    assert!(peak <= needed, "took {peak}, estimated {needed}");
    (disk.0.image(), report)
}

fn failed(image: &[u8], from: bool, to: bool) -> CoreError {
    let source = open_meta(image, from);
    let target = create_target(&source, SimDisk::new(), to.then(new_keys)).unwrap();
    convert(&source, Arc::new(target), None, &never).unwrap_err()
}

// ---- rows ----

type Rows = BTreeMap<Vec<u8>, Vec<u8>>;

/// Every byte-keyed table of the file system, and `fs.super`.
fn tables(meta: &Meta) -> (BTreeMap<String, Rows>, Vec<(String, u64)>) {
    let txn = meta.db().unwrap().begin_read().unwrap();
    let mut out = BTreeMap::new();
    let names: Vec<String> = txn
        .list_tables()
        .unwrap()
        .map(|t| t.name().to_owned())
        .collect();
    for name in names.iter().filter(|n| *n != "fs.super") {
        if name == "chonkfs.schema" {
            continue;
        }
        let def: TableDefinition<&[u8], &[u8]> = TableDefinition::new(name);
        let rows = txn
            .open_table(def)
            .unwrap()
            .iter()
            .unwrap()
            .map(|r| r.map(|(k, v)| (k.value().to_vec(), v.value().to_vec())))
            .collect::<Result<_, _>>()
            .unwrap();
        out.insert(name.clone(), rows);
    }
    let def: TableDefinition<&str, u64> = TableDefinition::new("fs.super");
    let sup = txn
        .open_table(def)
        .unwrap()
        .iter()
        .unwrap()
        .map(|r| r.map(|(k, v)| (k.value().to_owned(), v.value())).unwrap())
        .collect();
    (out, sup)
}

/// `rows` of `table` with what a conversion may change blanked. A recovery row
/// keeps its number of parity blocks only.
fn comparable(table: &str, rows: &Rows) -> Rows {
    let blank = |v: &Vec<u8>| match table {
        "fs.extmap" => match Mapping::decode(v).unwrap() {
            Mapping::Direct(mut m) => {
                m.extent = Default::default();
                m.transform = TransformId::NONE;
                Mapping::Direct(m).encode()
            }
            Mapping::Chunk(_) => v.clone(),
        },
        "fs.pack" => {
            let mut p = PackRecord::decode(v).unwrap();
            p.extent = Default::default();
            p.transform = TransformId::NONE;
            p.encode()
        }
        "fs.recovery" => RecoveryRecord::decode(v)
            .unwrap()
            .parity_shards
            .to_le_bytes()
            .to_vec(),
        _ => v.clone(),
    };
    rows.iter().map(|(k, v)| (k.clone(), blank(v))).collect()
}

#[track_caller]
fn assert_same_rows(a: &Meta, b: &Meta) {
    let ((a, a_super), (b, b_super)) = (tables(a), tables(b));
    assert_eq!(a_super, b_super);
    assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
    for (name, rows) in &a {
        assert!(
            comparable(name, rows) == comparable(name, &b[name]),
            "{name} differs"
        );
    }
}

/// What a volume keeps in its header.
fn identity(meta: &Meta) -> ([u8; 16], Settings, String, FeatureSet) {
    let h = meta.store().header().unwrap();
    let mut features = h.features;
    features.incompat &= !INCOMPAT_ENCRYPTED;
    (h.image_uuid, h.settings, h.creator_version, features)
}

// ---- the volume ----

/// Each marker is planted in one kind of place and nowhere else.
const MARKERS: [&[u8]; 8] = [
    b"MARK-dirname-q81",
    b"MARK-filename-q82",
    b"MARK-smalldata-q83",
    b"MARK-bigdata-q84",
    b"MARK-xattrname-q85",
    b"MARK-xattrvalue-q86",
    b"MARK-symlink-q87",
    b"MARK-orphan-q88",
];

fn squeeze(v: &Volume) {
    let r = v
        .squeeze(&SqueezeOptions {
            threads: 2,
            ..SqueezeOptions::default()
        })
        .unwrap();
    assert!(r.packs > 0, "{r:?}");
}

fn truncate(v: &Volume, ino: Ino, size: u64) {
    let attr = SetAttr {
        size: Some(size),
        ..SetAttr::default()
    };
    v.setattr(&CTX, ino, None, &attr).unwrap();
}

/// Leaves an unlinked file with `data` behind, as a crash does.
fn orphan(v: &Volume, name: &str, data: &[u8]) {
    let (ino, _) = create_file(v, ROOT, name);
    put(v, ino, 0, data);
    v.unlink(&CTX, ROOT, name.as_bytes()).unwrap();
}

/// Everything a volume can hold: the golden tree, packs with shared chunks
/// (one without recovery data), blocks not squeezed yet, some truncated, two
/// orphans (one packed), and the markers.
fn fill(v: &Volume) {
    golden_tree(v);
    for i in 0..12 {
        file_with(
            v,
            ROOT,
            &format!("t{i}"),
            &text(i % 5, 3000 + 700 * i as usize),
        );
    }
    let big = file_with(v, ROOT, "big", &noise(1, MIB));
    put(v, big, MIB as u64, &noise(2, MIB / 2));
    file_with(v, ROOT, "twice-a", &text(9, MIB));
    file_with(v, ROOT, "twice-b", &text(9, MIB));
    orphan(v, "gone-packed", &noise(5, 300_000));
    v.commit_now().unwrap();
    squeeze(v);
    let (id, row) = recovery_rows(v).pop().unwrap();
    remove_recovery_row(v, id);
    free_unchecked(v, &row.parity);

    let dir = mkdir(v, ROOT, "MARK-dirname-q81");
    let small = file_with(v, dir, "MARK-filename-q82", b"MARK-smalldata-q83 and more");
    let mut data = noise(3, 200_000);
    data[70_000..70_016].copy_from_slice(b"MARK-bigdata-q84");
    let fresh = file_with(v, dir, "fresh", &data);
    truncate(v, fresh, 100_001);
    truncate(v, fresh, 150_000);
    set_xattr(v, small, "user.MARK-xattrname-q85", b"MARK-xattrvalue-q86");
    let e = v.symlink(&CTX, ROOT, b"link", b"MARK-symlink-q87").unwrap();
    v.forget(e.attr.ino, 1);
    orphan(v, "gone", b"MARK-orphan-q88");
}

/// The committed image of a filled volume, as a crash leaves it, and its tree.
fn filled(keyed: bool) -> (Vec<u8>, Tree) {
    let settings = settings(Level::Balanced, 30);
    let f = if keyed {
        encrypted_fixture(settings, CREATE_FEATURES)
    } else {
        fixture_configured(settings, CREATE_FEATURES)
    };
    fill(&f.vol);
    force_commit(&f.vol);
    (f.disk.image(), snapshot(&f.vol))
}

fn found(image: &[u8]) -> Vec<bool> {
    MARKERS
        .iter()
        .map(|m| image.windows(m.len()).any(|w| w == *m))
        .collect()
}

#[track_caller]
fn assert_same_volume(a: (&[u8], bool), b: (&[u8], bool), tree: &Tree) {
    assert_same_rows(&open_meta(a.0, a.1), &open_meta(b.0, b.1));
    assert_eq!(
        identity(&open_meta(a.0, a.1)),
        identity(&open_meta(b.0, b.1))
    );
    assert_clean(b.0, b.1);
    assert!(snapshot(&volume(b.0, b.1)) == *tree, "the trees differ");
}

#[test]
fn a_volume_is_the_same_encrypted_and_back() {
    let (plain, tree) = filled(false);
    assert_clean(&plain, false);
    let v = volume(&plain, false);
    assert_eq!(orphans(&v).len(), 2);
    let (packs, protected) = (pack_rows(&v).len() as u64, recovery_rows(&v).len() as u64);
    assert_eq!(protected, packs - 1);
    drop(v);

    let (sealed, report) = converted(&plain, false, true);
    assert_eq!((report.packs, report.protected), (packs, protected));
    assert!(report.blocks > 0 && report.healed == 0, "{report:?}");
    assert_same_volume((&plain, false), (&sealed, true), &tree);
    assert_eq!(found(&sealed), [false; 8]);
    assert!(matches!(
        open_store(&sealed, false),
        Err(StoreError::KeyNeeded)
    ));

    // Decrypting leaves no slot and no need for a key.
    let (back, again) = converted(&sealed, true, false);
    assert_eq!(again, report);
    assert_same_volume((&plain, false), (&back, false), &tree);
    let store = open_store(&back, false).unwrap();
    assert!(store.keys().is_none() && store.slots().unwrap().is_empty());
    assert!(matches!(
        open_store(&back, true),
        Err(StoreError::NotEncrypted)
    ));

    // It goes on as any volume: the orphans are purged, writes land.
    let (disk, v) = chonkfs_core::testing::reopen(back, &Arc::new(ManualClock::new(START)));
    assert!(orphans(&v).is_empty());
    file_with(&v, ROOT, "later", &noise(20, 100_000));
    force_commit(&v);
    assert_clean(&disk.image(), false);
}

#[test]
fn a_volume_made_encrypted_decrypts_and_can_get_other_keys() {
    let (sealed, tree) = filled(true);
    let (plain, _) = converted(&sealed, true, false);
    assert_same_volume((&sealed, true), (&plain, false), &tree);

    let (rekeyed, _) = converted(&sealed, true, true);
    assert_same_volume((&sealed, true), (&rekeyed, true), &tree);
    let id = |image| *open_store(image, true).unwrap().keys().unwrap().crypt_id();
    assert_ne!(id(&sealed), id(&rekeyed));
}

/// The control of the marker search: it does find each of them in the clear.
#[test]
fn the_markers_are_found_in_a_plain_volume_and_not_in_the_encrypted_copy() {
    let f = fixture_configured(settings(Level::None, 30), CREATE_FEATURES);
    fill(&f.vol);
    force_commit(&f.vol);
    let image = f.disk.image();
    assert_eq!(found(&image), [true; 8]);
    let (sealed, _) = converted(&image, false, true);
    assert_eq!(found(&sealed), [false; 8]);
    let (back, _) = converted(&sealed, true, false);
    assert_eq!(found(&back), [true; 8]);
}

#[test]
fn an_image_without_features_gains_what_encryption_needs_and_no_more() {
    let old = fixture_configured(settings(Level::Balanced, 30), FeatureSet::default());
    golden_tree(&old.vol);
    force_commit(&old.vol);
    let image = old.disk.image();
    let (sealed, _) = converted(&image, false, true);
    assert_clean(&sealed, true);
    let features = open_store(&sealed, true).unwrap().features().unwrap();
    assert_eq!(
        features,
        FeatureSet {
            incompat: CREATE_FEATURES.incompat | INCOMPAT_ENCRYPTED,
            ..FeatureSet::default()
        }
    );
    assert_same_rows(&open_meta(&image, false), &open_meta(&sealed, true));
    assert!(snapshot(&volume(&sealed, true)) == snapshot(&old.vol));
}

#[test]
fn an_empty_volume_converts() {
    let f = fixture_configured(settings(Level::Balanced, 0), CREATE_FEATURES);
    let image = f.disk.image();
    let (sealed, report) = converted(&image, false, true);
    assert_eq!(report, ConvertReport::default());
    assert_same_volume((&image, false), (&sealed, true), &snapshot(&f.vol));
}

// ---- recovery data ----

fn shards(image: &[u8], keyed: bool) -> Vec<(u16, u16)> {
    recovery_rows(&volume(image, keyed))
        .iter()
        .map(|(_, r)| (r.data, r.parity_shards))
        .collect()
}

fn scrubbed(image: &[u8], keyed: bool) -> (chonkfs_core::ScrubReport, Vec<u8>) {
    let disk = SimDisk::from_image(image.to_vec());
    let opts = ScrubOptions { dry_run: false };
    let backing = Box::new(disk.clone());
    let report = if keyed {
        scrub_with(backing, opts, &way(), None)
    } else {
        scrub(backing, opts, None)
    };
    (report.unwrap(), disk.image())
}

/// Every block of every pack, damaged alone, is rebuilt.
#[track_caller]
fn assert_blocks_heal(image: &[u8], keyed: bool, tree: &Tree) {
    let (report, _) = scrubbed(image, keyed);
    assert!(
        report.repairs.is_empty() && report.unrepairable.is_empty(),
        "{report:?}"
    );
    for (_, pack) in pack_rows(&volume(image, keyed)) {
        for block in 0..u64::from(data_shards(pack.extent.len)) {
            let mut bad = image.to_vec();
            bad[(pack.extent.offset + block * 4096) as usize + 9] ^= 1;
            let v = volume(&bad, keyed);
            assert!(snapshot(&v) == *tree);
            assert_eq!(v.healed_reads(), 1);
            let (report, repaired) = scrubbed(&bad, keyed);
            assert_eq!(
                (report.repairs.len(), report.unrepairable.len()),
                (1, 0),
                "{report:?}"
            );
            assert_clean(&repaired, keyed);
        }
    }
}

/// A sealed pack with as many parity blocks as data blocks can lose a data
/// block when it is decrypted; it keeps full protection.
#[test]
fn a_pack_that_shrinks_below_its_parity_keeps_full_protection() {
    // 100 %: `chonkfs create` stops at 50, the format doesn't. A sealed pack
    // of 4060 raw bytes takes two blocks, a clear one takes one.
    let f = encrypted_fixture(settings(Level::None, 100), CREATE_FEATURES);
    file_with(&f.vol, ROOT, "f", &noise(1, 4060));
    f.vol.commit_now().unwrap();
    squeeze(&f.vol);
    force_commit(&f.vol);
    let sealed = f.disk.image();
    let tree = snapshot(&f.vol);
    assert_eq!(shards(&sealed, true), [(2, 2)]);

    let (plain, report) = converted(&sealed, true, false);
    assert_eq!(report.protected, 1);
    assert_eq!(shards(&plain, false), [(1, 1)]);
    assert_clean(&plain, false);
    assert_blocks_heal(&plain, false, &tree);

    // From here on nothing changes any more.
    let mut image = plain;
    for _ in 0..2 {
        let (sealed, _) = converted(&image, false, true);
        assert_eq!(shards(&sealed, true), [(2, 1)]);
        assert_blocks_heal(&sealed, true, &tree);
        let (back, _) = converted(&sealed, true, false);
        assert_same_volume((&image, false), (&back, false), &tree);
        assert_eq!(shards(&back, false), [(1, 1)]);
        image = back;
    }
}

/// The same from a plain pack of two blocks, which sealing makes three.
#[test]
fn a_full_two_block_pack_keeps_its_parity_through_two_round_trips() {
    let f = fixture_configured(settings(Level::None, 100), CREATE_FEATURES);
    file_with(&f.vol, ROOT, "f", &noise(1, 8192));
    f.vol.commit_now().unwrap();
    squeeze(&f.vol);
    force_commit(&f.vol);
    let tree = snapshot(&f.vol);
    let mut image = f.disk.image();
    assert_eq!(shards(&image, false), [(2, 2)]);
    for _ in 0..2 {
        let (sealed, _) = converted(&image, false, true);
        assert_eq!(shards(&sealed, true), [(3, 2)]);
        assert_blocks_heal(&sealed, true, &tree);
        let (back, _) = converted(&sealed, true, false);
        assert_eq!(shards(&back, false), [(2, 2)]);
        assert_same_volume((&image, false), (&back, false), &tree);
        assert_blocks_heal(&back, false, &tree);
        image = back;
    }
}

// ---- damage ----

#[test]
fn a_damaged_pack_is_healed_and_one_that_cannot_be_is_refused_by_name() {
    for keyed in [false, true] {
        let (image, tree) = filled(keyed);
        let v = volume(&image, keyed);
        let rows = recovery_rows(&v);
        let packs = pack_rows(&v);
        drop(v);
        let (protected, bare): (Vec<&(u64, PackRecord)>, Vec<_>) = packs
            .iter()
            .partition(|(id, _)| rows.iter().any(|(r, _)| r == id));

        let mut bad = image.clone();
        bad[protected[0].1.extent.offset as usize + 5] ^= 1;
        // Damaged parity costs nothing: it is computed anew.
        bad[rows[1].1.parity.offset as usize + 5] ^= 1;
        let (out, report) = converted(&bad, keyed, !keyed);
        assert_eq!(report.healed, 1);
        assert_same_volume((&image, keyed), (&out, !keyed), &tree);

        let (id, pack) = bare[0];
        let mut bad = image.clone();
        bad[pack.extent.offset as usize + 5] ^= 1;
        match failed(&bad, keyed, !keyed) {
            CoreError::DamagedData { item, files, .. } => {
                let extent = pack.extent;
                assert_eq!(item, ScrubItem::Pack { id: *id, extent });
                assert!(!files.listed.is_empty(), "{files:?}");
            }
            e => panic!("{e}"),
        }
    }
}

#[test]
fn a_damaged_block_is_refused_with_its_files_name() {
    for keyed in [false, true] {
        let (image, tree) = filled(keyed);
        let ino = tree["/MARK-dirname-q81/fresh"].ino;
        let Mapping::Direct(m) = mappings(&volume(&image, keyed), ino)[1].1 else {
            panic!("the file isn't squeezed");
        };
        let mut bad = image;
        bad[m.extent.offset as usize + 5] ^= 1;
        let e = failed(&bad, keyed, !keyed);
        assert!(e.to_string().contains("/MARK-dirname-q81/fresh"), "{e}");
        let CoreError::DamagedData { files, .. } = e else {
            panic!("{e}");
        };
        assert_eq!(files.listed.len(), 1);
    }
}

// ---- what this build doesn't know ----

/// `image` with every header copy rewritten by `edit`.
fn with_headers(mut image: Vec<u8>, edit: impl Fn(&mut Header)) -> Vec<u8> {
    let tail = image.len() - HEADER_SIZE;
    for at in [0, HEADER_SIZE, tail] {
        let copy = &mut image[at..at + HEADER_SIZE];
        if let Ok(mut header) = Header::decode(copy) {
            edit(&mut header);
            copy.copy_from_slice(&header.encode().unwrap());
        }
    }
    image
}

#[test]
fn a_volume_from_a_newer_chonkfs_is_refused() {
    let (image, _) = filled(false);
    let odd = with_headers(image.clone(), |h| {
        h.features.ro_compat |= 1 << 40;
    });
    let source = open_meta(&odd, false);
    assert!(matches!(
        create_target(&source, SimDisk::new(), Some(new_keys())),
        Err(CoreError::Store(StoreError::UnknownFeatureBits { .. }))
    ));
    // Nor into a target made some other way.
    let good = open_meta(&image, false);
    let target = Arc::new(create_target(&good, SimDisk::new(), None).unwrap());
    assert!(matches!(
        convert(&source, target, None, &never),
        Err(CoreError::Store(StoreError::UnknownFeatureBits { .. }))
    ));

    // A table, a longer row, another schema row.
    type Edit = fn(&redb::WriteTransaction);
    let edits: [(&str, Edit); 3] = [
        ("fs.future", |txn| {
            let def: TableDefinition<&[u8], u64> = TableDefinition::new("fs.future");
            txn.open_table(def).unwrap();
        }),
        ("fs.pack", |txn| {
            let def: TableDefinition<&[u8], &[u8]> = TableDefinition::new("fs.pack");
            let mut t = txn.open_table(def).unwrap();
            let (k, mut v) = {
                let (k, v) = t.first().unwrap().unwrap();
                (k.value().to_vec(), v.value().to_vec())
            };
            v.push(7);
            t.insert(k.as_slice(), v.as_slice()).unwrap();
        }),
        ("schema", |txn| {
            let def: TableDefinition<&str, u64> = TableDefinition::new("chonkfs.schema");
            txn.open_table(def).unwrap().insert("later", 1).unwrap();
        }),
    ];
    for (what, edit) in edits {
        let disk = SimDisk::from_image(image.clone());
        let options = OpenOptions {
            writable: true,
            rollback: 0,
        };
        let meta = Meta::open(Arc::new(Store::open(disk.clone(), options).unwrap().0)).unwrap();
        let txn = meta.begin_write().unwrap();
        edit(&txn);
        txn.commit().unwrap();
        meta.commit().unwrap();
        match failed(&disk.image(), false, true) {
            CoreError::NewerFormat(m) => assert!(m.contains(what), "{m}"),
            e => panic!("{what}: {e}"),
        }
    }
}

#[test]
fn unknown_header_records_are_refused() {
    let (image, _) = filled(false);
    // As a newer chonkfs would write it: a record with a tag no build has yet.
    let odd = with_headers(image, |h| {
        h.unknown_records.push(UnknownRecord {
            tag: 900,
            payload: vec![1; 8],
        });
    });
    assert!(matches!(
        create_target(&open_meta(&odd, false), SimDisk::new(), None),
        Err(CoreError::Store(StoreError::UnknownHeaderRecords))
    ));
}

#[test]
fn a_recovery_row_without_a_pack_is_refused() {
    let f = fixture_configured(settings(Level::Balanced, 30), CREATE_FEATURES);
    fill(&f.vol);
    let row = recovery_rows(&f.vol)[0].1.clone();
    chonkfs_core::testing::put_recovery_row(&f.vol, 9999, &row);
    force_commit(&f.vol);
    assert!(matches!(
        failed(&f.disk.image(), false, true),
        CoreError::Corrupt(_)
    ));
}

#[test]
fn a_target_not_made_for_the_source_is_refused() {
    let (image, _) = filled(false);
    let source = open_meta(&image, false);
    let refused = |target: Store, what: &str| match convert(&source, Arc::new(target), None, &never)
    {
        Err(CoreError::WrongTarget(m)) => assert!(m.contains(what), "{m}"),
        r => panic!("{what}: {r:?}"),
    };
    let header = source.store().header().unwrap();
    let make = |settings, features, uuid| {
        let options = CreateOptions {
            settings,
            features,
            image_uuid: Some(uuid),
        };
        Store::create(SimDisk::new(), options).unwrap()
    };
    let id = header.image_uuid;
    refused(make(header.settings, header.features, [1; 16]), "volume id");
    refused(
        make(settings(Level::Max, 30), header.features, id),
        "settings",
    );
    let fewer = FeatureSet {
        ro_compat: header.features.ro_compat & !RO_COMPAT_RECOVERY,
        ..header.features
    };
    refused(make(header.settings, fewer, id), "feature bits");

    let used = Arc::new(create_target(&source, SimDisk::new(), None).unwrap());
    convert(&source, used.clone(), None, &never).unwrap();
    refused(Arc::into_inner(used).unwrap(), "already holds");
}

// ---- stopping, batches, power cuts ----

/// What opening an unfinished target gives.
#[track_caller]
fn assert_no_volume(image: &[u8], keyed: bool) {
    let store = Arc::new(open_store(image, keyed).unwrap());
    if store.meta_root().unwrap().is_some() {
        let meta = Meta::open(store).unwrap();
        assert!(matches!(
            Volume::open(meta, VolumeOptions::default()),
            Err(CoreError::NoFileSystem)
        ));
    }
}

#[test]
fn a_stop_ends_it_at_any_point_and_leaves_no_volume() {
    let (image, _) = filled(false);
    let source = open_meta(&image, false);
    let run = |after: u64| {
        let disk = SimDisk::new();
        let target = Arc::new(create_target(&source, disk.clone(), Some(new_keys())).unwrap());
        let asked = AtomicU64::new(0);
        let stop = || asked.fetch_add(1, Ordering::Relaxed) >= after;
        let progress = Progress::new();
        let result = convert(&source, target, Some(&progress), &stop);
        (
            result,
            asked.into_inner(),
            disk.image(),
            progress.snapshot(),
        )
    };
    let (result, total, _, end) = run(u64::MAX);
    result.unwrap();
    let mut partway = 0;
    for after in (0..total)
        .step_by((total as usize / 20).max(1))
        .chain([total - 1])
    {
        let (result, _, target, state) = run(after);
        partway += u32::from((1..end.done).contains(&state.done));
        assert!(matches!(result, Err(CoreError::Interrupted)), "{after}");
        assert_no_volume(&target, true);
    }
    assert!(partway > 5, "stopped {partway} times while copying");
}

/// More rows than one batch holds: committed in between, nothing kept for it,
/// and still no volume before the end.
#[test]
fn many_rows_are_committed_in_batches() {
    let f = fixture_configured(settings(Level::Balanced, 30), CREATE_FEATURES);
    for i in 0..400 {
        let ino = file_with(&f.vol, ROOT, &format!("f{i}"), b"x");
        set_xattr(&f.vol, ino, "user.big", &noise(i, 60_000));
    }
    force_commit(&f.vol);
    let image = f.disk.image();
    let tree = snapshot(&f.vol);
    let (sealed, _) = converted(&image, false, true);
    assert_same_volume((&image, false), (&sealed, true), &tree);
    // A plain conversion, commits counted by sequence.
    let source = open_meta(&image, false);
    let disk = SimDisk::new();
    let target = Arc::new(create_target(&source, disk.clone(), None).unwrap());
    let rows = AtomicU64::new(0);
    let watch = target.clone();
    let most_roots = AtomicU64::new(0);
    let stop = || {
        rows.fetch_add(1, Ordering::Relaxed);
        let header = watch.header().unwrap();
        most_roots.fetch_max(header.roots.len() as u64, Ordering::Relaxed);
        header.sequence > 4
    };
    assert!(matches!(
        convert(&source, target, None, &stop),
        Err(CoreError::Interrupted)
    ));
    // `create` and `Meta::create` leave two; every batch ends with one.
    assert!(most_roots.into_inner() <= 2);
    drop(watch);
    assert_no_volume(&disk.image(), false);
}

/// A power cut at any write leaves a target that doesn't open as a volume, or
/// the whole one.
#[test]
fn a_power_cut_leaves_no_volume_or_the_whole_one() {
    let f = fixture_configured(settings(Level::Balanced, 30), CREATE_FEATURES);
    golden_tree(&f.vol);
    f.vol.commit_now().unwrap();
    squeeze(&f.vol);
    file_with(&f.vol, ROOT, "fresh", &noise(2, 100_000));
    force_commit(&f.vol);
    let source = open_meta(&f.disk.image(), false);
    let tree = snapshot(&f.vol);
    let run = |disk: &Arc<SimDisk>| -> chonkfs_core::Result<()> {
        let target = Arc::new(create_target(&source, disk.clone(), Some(new_keys()))?);
        convert(&source, target, None, &never).map(|_| ())
    };
    let clean = SimDisk::new();
    run(&clean).unwrap();
    let (mut whole, mut none) = (0, 0);
    for n in 0..clean.ops() {
        let disk = SimDisk::new();
        disk.crash_at(n);
        assert!(run(&disk).is_err());
        for image in disk.crash_images() {
            let store = match open_store(&image, true) {
                Ok(store) => Arc::new(store),
                Err(StoreError::NoValidHeader) => {
                    none += 1;
                    continue;
                }
                Err(e) => panic!("write {n}: {e}"),
            };
            if store.meta_root().unwrap().is_none() {
                none += 1;
                continue;
            }
            match Volume::open(Meta::open(store).unwrap(), VolumeOptions::default()) {
                Ok(v) => {
                    assert!(snapshot(&v) == tree, "write {n}: part of a volume");
                    drop(v);
                    assert_clean(&image, true);
                    whole += 1;
                }
                Err(CoreError::NoFileSystem) => none += 1,
                Err(e) => panic!("write {n}: {e}"),
            }
        }
    }
    assert!(whole > 0 && none > 0, "{whole} whole, {none} not");
}

/// Mappings keep covering what they did when only part of a block is a file's.
#[test]
fn what_a_truncation_left_behind_is_not_copied() {
    let f = fixture_configured(settings(Level::None, 0), CREATE_FEATURES);
    let ino = file_with(
        &f.vol,
        ROOT,
        "f",
        &[b"keep-this".as_slice(), &[0; 991], b"CUT-OFF-q90"].concat(),
    );
    truncate(&f.vol, ino, 1000);
    force_commit(&f.vol);
    let image = f.disk.image();
    let has = |image: &[u8]| image.windows(11).any(|w| w == b"CUT-OFF-q90");
    assert!(has(&image));
    let (sealed, _) = converted(&image, false, true);
    let (back, _) = converted(&sealed, true, false);
    assert!(!has(&back));
    assert_same_volume((&image, false), (&back, false), &snapshot(&f.vol));
}
