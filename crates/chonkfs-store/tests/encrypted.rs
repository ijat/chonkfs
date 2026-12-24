//! Encrypted images: what opens them, what is refused, and that changing the
//! key slots survives a power cut at every write.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use chonkfs_crypt::{CryptError, Label, NewKeys, Slot, SlotKind, Unlock};
use chonkfs_format::{
    CREATE_FEATURES, Checksum, Encryption, FeatureSet, FormatError, HEADER_SIZE, Header,
    HeaderSlot, INCOMPAT_COMPRESSED_META, INCOMPAT_ENCRYPTED, INCOMPAT_PACKED, MirrorRef, Settings,
    UnknownRecord,
};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{
    CreateOptions, MAX_KEY_SLOTS, OpenOptions, PublicHeader, Result, Store, StoreError,
    read_header_copies,
};

const UUID: [u8; 16] = [0x42; 16];
const BLOCK: usize = 4096;
/// Bytes of a header copy its checksum and its keyed check cover.
const COVERED: usize = HEADER_SIZE - 32;
const WRITABLE: OpenOptions = OpenOptions {
    writable: true,
    rollback: 0,
};

fn key(n: u8) -> Unlock {
    Unlock::from_secret(SlotKind::KEY_FILE, &[n; 32]).unwrap()
}

fn code(n: u8) -> Unlock {
    Unlock::from_secret(SlotKind::RECOVERY_CODE, &[n; 18]).unwrap()
}

fn saved(n: u8) -> Unlock {
    Unlock::from_secret(SlotKind::SAVED, &[n; 32]).unwrap()
}

fn label(text: &str) -> Label {
    Label::new(text, 1_700_000_000).unwrap()
}

fn new_keys(ways: Vec<Unlock>) -> NewKeys {
    let mut keys = NewKeys::seeded([9; 32]).unwrap();
    for way in ways {
        keys.add(way, label("way"));
    }
    keys
}

fn options() -> CreateOptions {
    CreateOptions {
        features: CREATE_FEATURES,
        image_uuid: Some(UUID),
        ..CreateOptions::default()
    }
}

fn create(ways: Vec<Unlock>) -> (Arc<SimDisk>, Store) {
    let disk = SimDisk::new();
    let store = Store::create_encrypted(disk.clone(), options(), new_keys(ways)).unwrap();
    (disk, store)
}

/// A closed image with a few commits, a metadata root and one key file.
fn image() -> Vec<u8> {
    let (disk, store) = create(vec![key(1)]);
    commit_some(&store, 3);
    store.close().unwrap();
    disk.image()
}

/// `n` commits, each with a new record in the place of the metadata root.
fn commit_some(store: &Store, n: u8) {
    for i in 0..n {
        let old = store.meta_root().unwrap();
        let root = store.write_record(&[i; 5000]).unwrap();
        if let Some(old) = old {
            store.free_mirrored(&old).unwrap();
        }
        store.commit(Some(root)).unwrap();
    }
}

fn open(image: &[u8], way: &Unlock) -> Result<Store> {
    Store::open_with(
        SimDisk::from_image(image.to_vec()),
        OpenOptions::default(),
        way,
    )
    .map(|(store, _)| store)
}

fn opens(image: &[u8], way: &Unlock) -> bool {
    match open(image, way) {
        Ok(_) => true,
        Err(StoreError::Crypt(CryptError::CannotUnlock)) => false,
        Err(e) => panic!("unexpected: {e:?}"),
    }
}

fn copy_at(image: &[u8], at: usize) -> Header {
    Header::decode(&image[at..at + HEADER_SIZE]).unwrap()
}

/// Offset of the newest start slot.
fn newest(image: &[u8]) -> usize {
    if copy_at(image, 0).sequence > copy_at(image, HEADER_SIZE).sequence {
        0
    } else {
        HEADER_SIZE
    }
}

/// What someone without the key can do after changing a copy.
fn reseal(image: &mut [u8], at: usize) {
    let sum = Checksum::of(&image[at..at + COVERED]);
    image[at + COVERED..at + HEADER_SIZE].copy_from_slice(&sum.0);
}

fn contains(image: &[u8], needle: &[u8]) -> bool {
    image.windows(needle.len()).any(|w| w == needle)
}

/// The wrapped master key of a slot: what must be gone after a removal.
fn wrapped(slot: &Slot) -> Vec<u8> {
    slot.as_bytes()[44..119].to_vec()
}

/// Offsets of the payloads of records with `tag` in the copy at `at`.
fn records(image: &[u8], at: usize, tag: u16) -> Vec<usize> {
    let u16_at = |p: usize| u16::from_le_bytes([image[p], image[p + 1]]);
    let mut p = at + 1728;
    let mut found = Vec::new();
    while u16_at(p) != 0 {
        if u16_at(p) == tag {
            found.push(p + 4);
        }
        p += 4 + usize::from(u16_at(p + 2));
    }
    found
}

/// `image` with a slot of unknown kind and length `len` in every copy, signed
/// with the volume's keys, as a newer chonkfs would leave it.
fn with_foreign_slot(image: &[u8], len: usize) -> (Vec<u8>, Slot) {
    let keys = open(image, &key(1)).unwrap().keys().unwrap().clone();
    let mut bytes = vec![0xee; len];
    bytes[8..10].copy_from_slice(&77u16.to_le_bytes());
    let foreign = Slot::decode(&bytes).unwrap();
    let mut image = image.to_vec();
    for at in [0, HEADER_SIZE, image.len() - HEADER_SIZE] {
        let mut h = copy_at(&image, at);
        let Encryption::On(info) = &mut h.encryption else {
            panic!("not encrypted");
        };
        info.slots.push(bytes.clone());
        let copy = h
            .encode_checked(|b| Ok::<_, StoreError>(keys.header_tag(b)?))
            .unwrap();
        image[at..at + HEADER_SIZE].copy_from_slice(&copy);
    }
    (image, foreign)
}

#[test]
fn only_a_way_of_the_volume_opens_it() {
    let (disk, store) = create(vec![key(1), code(2), saved(3)]);
    commit_some(&store, 2);
    store.close().unwrap();
    let image = disk.image();
    for way in [key(1), code(2), saved(3)] {
        let store = open(&image, &way).unwrap();
        let root = store.meta_root().unwrap().unwrap();
        assert_eq!(store.read_record(&root).unwrap(), [1; 5000]);
        assert!(store.keys().is_some());
        assert_eq!(store.slots().unwrap().len(), 3);
    }
    // The wrong secret, and the right one offered as another kind.
    for way in [key(2), code(1), saved(1), key(3)] {
        assert!(!opens(&image, &way));
    }
    let no_key = Store::open(SimDisk::from_image(image), OpenOptions::default());
    assert!(matches!(no_key, Err(StoreError::KeyNeeded)));
}

#[test]
fn a_key_is_refused_on_an_image_that_is_not_encrypted() {
    let disk = SimDisk::new();
    let store = Store::create(disk.clone(), options()).unwrap();
    assert!(store.keys().is_none() && store.slots().unwrap().is_empty());
    assert!(matches!(
        store.edit_slots(|_| {}),
        Err(StoreError::NotEncrypted)
    ));
    store.close().unwrap();
    assert!(matches!(
        open(&disk.image(), &key(1)),
        Err(StoreError::NotEncrypted)
    ));
}

#[test]
fn only_creation_with_keys_sets_the_encrypted_bit() {
    let bit = FeatureSet {
        incompat: INCOMPAT_ENCRYPTED,
        ..FeatureSet::default()
    };
    let opts = CreateOptions {
        features: CREATE_FEATURES.union(&bit),
        ..CreateOptions::default()
    };
    assert!(matches!(
        Store::create(SimDisk::new(), opts),
        Err(StoreError::EncryptionNeedsKeys)
    ));
    let store = Store::create(SimDisk::new(), options()).unwrap();
    assert!(matches!(
        store.enable_features(bit),
        Err(StoreError::EncryptionNeedsKeys)
    ));
    assert!(!store.features().unwrap().is_encrypted());

    // And the bit needs the two features sealing builds on.
    for missing in [INCOMPAT_PACKED, INCOMPAT_COMPRESSED_META] {
        let disk = SimDisk::new();
        let opts = CreateOptions {
            features: FeatureSet {
                incompat: CREATE_FEATURES.incompat & !missing,
                ..CREATE_FEATURES
            },
            ..CreateOptions::default()
        };
        assert!(matches!(
            Store::create_encrypted(disk.clone(), opts, new_keys(vec![key(1)])),
            Err(StoreError::Format(FormatError::Invalid { .. }))
        ));
        assert_eq!(disk.ops(), 0);
    }
}

#[test]
fn an_image_needs_a_way_in_that_a_person_holds() {
    for ways in [vec![], vec![saved(1)]] {
        let disk = SimDisk::new();
        assert!(matches!(
            Store::create_encrypted(disk.clone(), options(), new_keys(ways)),
            Err(StoreError::SlotsRefused(_))
        ));
        assert_eq!(disk.ops(), 0);
    }
}

/// Every bit of what the newest copy says is covered: flip one in any byte,
/// repair the public checksum, and the image is refused. The other copies are
/// gone, so no other copy could have been opened instead.
#[test]
fn a_header_changed_without_the_key_is_refused_at_every_byte() {
    let mut image = image();
    let at = newest(&image);
    let tail = image.len() - HEADER_SIZE;
    image[HEADER_SIZE - at..][..HEADER_SIZE].fill(0);
    image[tail..].fill(0);
    assert!(opens(&image, &key(1)), "control");
    for i in 0..COVERED {
        let mut bad = image.clone();
        bad[at + i] ^= 1;
        reseal(&mut bad, at);
        assert!(open(&bad, &key(1)).is_err(), "byte {i} changed unnoticed");
    }
}

/// The newest copy decides. One that fails its keyed check, or contradicts
/// itself, isn't passed over for the good older copy.
#[test]
fn an_altered_newest_copy_is_not_replaced_by_an_older_one() {
    let image = image();
    let at = newest(&image);

    // The count of roots kept, a setting, the state, a slot's label.
    let setting = records(&image, at, 1)[0];
    let label_box = records(&image, at, 5)[0] + 150;
    for i in [at + 9, setting + 2, label_box] {
        let mut bad = image.clone();
        bad[i] ^= 1;
        reseal(&mut bad, at);
        assert!(
            matches!(open(&bad, &key(1)), Err(StoreError::HeaderTampered)),
            "byte {i}"
        );
    }

    // The bit cleared: neither a keyed nor a keyless open goes on.
    let mut bad = image.clone();
    bad[at + 32] &= !(INCOMPAT_ENCRYPTED as u8);
    reseal(&mut bad, at);
    assert!(matches!(open(&bad, &key(1)), Err(StoreError::Format(_))));
    assert!(matches!(
        Store::open(SimDisk::from_image(bad), OpenOptions::default()),
        Err(StoreError::Format(_))
    ));
}

/// A whole header of an unencrypted image over the newest copy: the caller
/// with a key learns that the volume isn't the one it knows.
#[test]
fn a_plain_header_over_an_encrypted_one_is_refused_with_a_key() {
    let mut image = image();
    let at = newest(&image);
    let mut h = copy_at(&image, at);
    h.features = CREATE_FEATURES;
    h.encryption = Encryption::Off;
    image[at..at + HEADER_SIZE].copy_from_slice(&h.encode().unwrap());
    assert!(matches!(
        open(&image, &key(1)),
        Err(StoreError::NotEncrypted)
    ));
    // Without one, its allocator state isn't a record a plain image has.
    assert!(matches!(
        Store::open(SimDisk::from_image(image), OpenOptions::default()),
        Err(StoreError::Format(FormatError::WrongRecordKind {
            found: 4,
            ..
        }))
    ));
}

/// Both sealed the same way under the same key, so only the checksums in what
/// points at them can tell them apart.
#[test]
fn swapped_sealed_records_are_refused() {
    let (disk, store) = create(vec![key(1)]);
    let first = store.write_record(&[1; 5000]).unwrap();
    let second = store.write_record(&[2; 5000]).unwrap();
    store.commit(Some(second)).unwrap();
    let mut image = disk.image();
    let range = |m: &MirrorRef, i: usize| {
        let at = m.copies[i].offset as usize;
        at..at + m.copies[i].len as usize
    };
    for i in 0..2 {
        let (a, b) = (
            image[range(&first, i)].to_vec(),
            image[range(&second, i)].to_vec(),
        );
        assert_ne!(a, b);
        image[range(&first, i)].copy_from_slice(&b);
        image[range(&second, i)].copy_from_slice(&a);
    }
    let store = open(&image, &key(1)).unwrap();
    let root = store.meta_root().unwrap().unwrap();
    assert!(matches!(
        store.read_record(&root),
        Err(StoreError::MirrorLost { .. })
    ));

    // Pointing the header at the other record needs the key.
    let at = newest_of_one_commit(&image);
    let mut bad = copy_at(&image, at);
    bad.roots[0].meta = Some(first);
    let forged = bad
        .encode_checked(|_| Ok::<_, StoreError>([0; 32]))
        .unwrap();
    image[at..at + HEADER_SIZE].copy_from_slice(&forged);
    assert!(matches!(
        open(&image, &key(1)),
        Err(StoreError::HeaderTampered)
    ));
}

/// After two commits (create and one more), the newest copy is slot A.
fn newest_of_one_commit(image: &[u8]) -> usize {
    assert_eq!(copy_at(image, 0).sequence, 2);
    0
}

#[test]
fn a_record_that_is_not_sealed_is_refused_on_an_encrypted_image() {
    let (_, store) = create(vec![key(1)]);
    let clear = store
        .write_mirrored(&chonkfs_format::AllocState::default().encode())
        .unwrap();
    assert!(matches!(
        store.read_record(&clear),
        Err(StoreError::Format(FormatError::WrongRecordKind {
            found: 1,
            ..
        }))
    ));
}

#[test]
fn sealed_records_fill_whole_blocks_and_hide_what_they_hold() {
    let (disk, store) = create(vec![key(1)]);
    for len in [0, 1, 4041, 4042, 10_000] {
        let record = vec![0xab; len];
        let m = store.write_record(&record).unwrap();
        assert_eq!(m.copies[0].len as usize % BLOCK, 0, "{len}");
        assert_eq!(m.copies[0].checksum, m.copies[1].checksum);
        assert_eq!(store.read_record(&m).unwrap(), record);
    }
    assert!(!contains(&disk.image(), &[0xab; 64]));
}

#[test]
fn header_copies_reports_an_altered_copy_and_a_commit_and_tail_rewrite_repair_it() {
    let good = image();
    let older = HEADER_SIZE - newest(&good);
    let tail = good.len() - HEADER_SIZE;
    for (at, slot) in [
        (
            older,
            if older == 0 {
                HeaderSlot::A
            } else {
                HeaderSlot::B
            },
        ),
        (tail, HeaderSlot::Tail),
    ] {
        let mut bad = good.clone();
        bad[at + 9] ^= 1;
        reseal(&mut bad, at);
        // It still opens: only the newest copy decides.
        let disk = SimDisk::from_image(bad);
        let (store, report) = Store::open_with(disk.clone(), WRITABLE, &key(1)).unwrap();
        assert!(report.bad_slots.is_empty());
        drop(store);

        let mut bad = good.clone();
        bad[at + 9] ^= 1;
        reseal(&mut bad, at);
        let disk = SimDisk::from_image(bad);
        let store = open(&disk.image(), &key(1)).unwrap();
        let copies = store.header_copies().unwrap();
        for (s, res) in &copies {
            assert_eq!(res.is_err(), *s == slot, "{copies:?}");
        }
        // What scrub does.
        let (store, _) = Store::open_with(disk.clone(), WRITABLE, &key(1)).unwrap();
        store.rewrite_tail().unwrap();
        store.close_keeping_state().unwrap();
        let store = open(&disk.image(), &key(1)).unwrap();
        let copies = store.header_copies().unwrap();
        assert!(copies.iter().all(|(_, r)| r.is_ok()), "{copies:?}");
    }
}

#[test]
fn a_removed_slot_is_nowhere_in_the_file() {
    let (disk, store) = create(vec![key(1), key(2)]);
    commit_some(&store, 4);
    let slots = store.slots().unwrap();
    let gone = wrapped(&slots[1]);
    assert!(contains(&disk.image(), &gone), "control");
    store
        .edit_slots(|s| s.retain(|s| s.id() != slots[1].id()))
        .unwrap();
    // At once and durably: no later commit or close is needed for it.
    for image in disk.crash_images().into_iter().chain([disk.image()]) {
        assert!(!contains(&image, &gone));
        assert!(opens(&image, &key(1)) && !opens(&image, &key(2)));
    }
    assert!(
        store
            .header_copies()
            .unwrap()
            .iter()
            .all(|(_, r)| r.is_ok())
    );
    // The store goes on working.
    commit_some(&store, 2);
    store.close().unwrap();
    assert!(opens(&disk.image(), &key(1)));
}

#[test]
fn slot_edits_that_would_lock_the_owner_out_or_overflow_are_refused() {
    let (disk, store) = create(vec![key(1), saved(2)]);
    let ops = disk.ops();
    let refused = |edit: &dyn Fn(&mut Vec<Slot>)| {
        assert!(matches!(
            store.edit_slots(edit),
            Err(StoreError::SlotsRefused(_))
        ));
    };
    refused(&|s| s.clear());
    refused(&|s| s.retain(|s| s.kind() != SlotKind::KEY_FILE));
    let keys = store.keys().unwrap();
    let more: Vec<Slot> = (10..17)
        .map(|n| keys.new_slot(&UUID, &key(n), &label("more")).unwrap())
        .collect();
    refused(&|s| s.extend(more.iter().cloned()));
    // Two slots with one id.
    assert!(matches!(
        store.edit_slots(|s| s.push(s[0].clone())),
        Err(StoreError::Format(_))
    ));
    assert_eq!(disk.ops(), ops, "a refused edit wrote");
    // One fewer fits: that is the eighth.
    store
        .edit_slots(|s| s.extend(more[1..].iter().cloned()))
        .unwrap();
    assert_eq!(store.slots().unwrap().len(), MAX_KEY_SLOTS);

    // Not while extents wait for a commit: the tail copy would overwrite them.
    store.write_extent(&[1; 10]).unwrap();
    let ops = disk.ops();
    assert!(matches!(
        store.edit_slots(|_| {}),
        Err(StoreError::RestoreRefused { .. })
    ));
    assert_eq!(disk.ops(), ops);

    let (ro, _) = Store::open_with(
        SimDisk::from_image(disk.image()),
        OpenOptions::default(),
        &key(1),
    )
    .unwrap();
    assert!(matches!(ro.edit_slots(|_| {}), Err(StoreError::ReadOnly)));
}

/// A plain image's header with the creator version `len` characters long.
fn source(len: usize) -> Header {
    let store = Store::create(SimDisk::new(), options()).unwrap();
    Header {
        creator_version: "v".repeat(len),
        settings: Settings {
            case_sensitive: true,
            recovery_percent: 20,
            ..Settings::default()
        },
        ..store.header().unwrap()
    }
}

#[test]
fn eight_slots_and_long_version_texts_fit() {
    let ways = || (1..=8).map(key).collect::<Vec<_>>();
    let make = |len| {
        let disk = SimDisk::new();
        Store::create_from(
            disk.clone(),
            &source(len),
            CREATE_FEATURES,
            Some(new_keys(ways())),
        )
        .map(|store| (disk, store))
    };
    let (disk, store) = make(200).unwrap();
    assert!(store.header().unwrap().free_record_bytes().unwrap() >= 64);
    commit_some(&store, 2);
    store.close().unwrap();
    assert!((1..=8).all(|n| opens(&disk.image(), &key(n))));

    // The 64 bytes stay free: one text longer than that is refused, though
    // the header would still hold it.
    let free = store_free(200);
    make(200 + free - 64).unwrap();
    assert!(matches!(
        make(200 + free - 63),
        Err(StoreError::SlotsRefused(_))
    ));
}

/// Free record bytes with eight slots and a creator version of `len`.
fn store_free(len: usize) -> usize {
    let store = Store::create_from(
        SimDisk::new(),
        &source(len),
        CREATE_FEATURES,
        Some(new_keys((1..=8).map(key).collect())),
    )
    .unwrap();
    store.header().unwrap().free_record_bytes().unwrap()
}

#[test]
fn create_from_keeps_identity_and_settings_in_both_directions() {
    let plain = source(9);
    let disk = SimDisk::new();
    let store = Store::create_from(
        disk.clone(),
        &plain,
        CREATE_FEATURES,
        Some(new_keys(vec![key(1)])),
    )
    .unwrap();
    let sealed = store.header().unwrap();
    assert!(sealed.features.is_encrypted());
    let back = Store::create_from(SimDisk::new(), &sealed, CREATE_FEATURES, None).unwrap();
    let back = back.header().unwrap();
    assert_eq!(back.features, CREATE_FEATURES);
    assert_eq!(back.encryption, Encryption::Off);
    for h in [&sealed, &back] {
        assert_eq!(h.image_uuid, plain.image_uuid);
        assert_eq!(h.settings, plain.settings);
        assert_eq!(h.creator_version, plain.creator_version);
        assert_eq!((h.sequence, h.roots.len()), (1, 1));
    }
    // The features of an encrypted source don't slip through without keys.
    assert!(matches!(
        Store::create_from(SimDisk::new(), &sealed, sealed.features, None),
        Err(StoreError::EncryptionNeedsKeys)
    ));
}

#[test]
fn create_from_refuses_a_source_it_would_lose_something_of() {
    let make = |source: &Header| {
        let disk = SimDisk::new();
        let made = Store::create_from(disk.clone(), source, CREATE_FEATURES, None).map(|_| ());
        assert!(made.is_ok() || disk.ops() == 0);
        made
    };
    let mut record = source(5);
    record.unknown_records.push(UnknownRecord {
        tag: 900,
        payload: vec![1],
    });
    assert!(matches!(
        make(&record),
        Err(StoreError::UnknownHeaderRecords)
    ));
    let mut bits = source(5);
    bits.features.compat = 1 << 40;
    assert!(matches!(
        make(&bits),
        Err(StoreError::UnknownFeatureBits { .. })
    ));
    // A slot of an unknown kind is neither.
    let (image, _) = with_foreign_slot(&image(), 400);
    make(&open(&image, &key(1)).unwrap().header().unwrap()).unwrap();
}

#[test]
fn what_this_build_does_not_know_survives_commits_and_slot_edits() {
    let (image, foreign) = with_foreign_slot(&image(), 400);
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open_with(disk.clone(), WRITABLE, &key(1)).unwrap();
    commit_some(&store, 2);
    let more = store
        .keys()
        .unwrap()
        .new_slot(&UUID, &code(5), &label("code"))
        .unwrap();
    store.edit_slots(|s| s.push(more)).unwrap();
    store
        .edit_slots(|s| s.retain(|s| s.kind() != SlotKind::KEY_FILE))
        .unwrap();
    commit_some(&store, 1);
    store.close().unwrap();
    let image = disk.image();
    for at in [0, HEADER_SIZE, image.len() - HEADER_SIZE] {
        let h = copy_at(&image, at);
        let info = h.encryption_info().unwrap().unwrap();
        assert!(info.slots.iter().any(|s| s == foreign.as_bytes()), "{at}");
    }
    assert!(opens(&image, &code(5)) && !opens(&image, &key(1)));
}

/// More slots than this build writes are no reason to refuse, and an edit
/// that doesn't add to them goes through.
#[test]
fn a_volume_with_more_slots_than_this_build_writes_opens_and_can_lose_some() {
    let image = image();
    let keys = open(&image, &key(1)).unwrap().keys().unwrap().clone();
    let mut image = image;
    for at in [0, HEADER_SIZE, image.len() - HEADER_SIZE] {
        let mut h = copy_at(&image, at);
        let Encryption::On(info) = &mut h.encryption else {
            panic!("not encrypted");
        };
        info.slots.extend((0..30u8).map(|n| vec![n + 100; 12]));
        let copy = h
            .encode_checked(|b| Ok::<_, StoreError>(keys.header_tag(b)?))
            .unwrap();
        image[at..at + HEADER_SIZE].copy_from_slice(&copy);
    }
    let (store, _) = Store::open_with(SimDisk::from_image(image), WRITABLE, &key(1)).unwrap();
    assert_eq!(store.slots().unwrap().len(), 31);
    store
        .edit_slots(|s| {
            s.pop();
        })
        .unwrap();
    assert_eq!(store.slots().unwrap().len(), 30);
    let extra = keys.new_slot(&UUID, &key(2), &label("no")).unwrap();
    assert!(matches!(
        store.edit_slots(|s| s.push(extra)),
        Err(StoreError::SlotsRefused(_))
    ));
}

#[test]
fn a_known_slot_that_is_too_short_is_corrupt() {
    let image = image();
    let at = newest(&image);
    let mut h = copy_at(&image, at);
    let Encryption::On(info) = &mut h.encryption else {
        panic!("not encrypted");
    };
    info.slots[0].truncate(225);
    let mut bad = image.clone();
    let copy = h.encode_checked(|_| Ok::<_, StoreError>([0; 32])).unwrap();
    bad[at..at + HEADER_SIZE].copy_from_slice(&copy);
    assert!(matches!(
        open(&bad, &key(1)),
        Err(StoreError::Crypt(CryptError::SlotCorrupt))
    ));
}

#[test]
fn the_public_header_agrees_with_open_on_bytes_alone() {
    let good = image();
    let public = |image: &[u8]| {
        let copies = read_header_copies(&SimDisk::from_image(image.to_vec())).unwrap();
        PublicHeader::from_copies(&copies)
    };
    let p = public(&good).unwrap();
    let store = open(&good, &key(1)).unwrap();
    assert_eq!(*p.header(), store.header().unwrap());
    assert_eq!(p.slots(), store.slots().unwrap());
    assert!(p.is_encrypted() && p.bad_slots().is_empty());
    let unlocked = p.try_unlock(&key(1)).unwrap();
    assert_eq!(unlocked.slot, p.slots()[0].id());
    assert_eq!(unlocked.keys.crypt_id(), store.keys().unwrap().crypt_id());
    assert!(matches!(
        p.try_unlock(&key(2)),
        Err(StoreError::Crypt(CryptError::CannotUnlock))
    ));

    // The right key on an altered header, seen without following a root.
    let at = newest(&good);
    let mut bad = good.clone();
    bad[at + 9] ^= 1;
    reseal(&mut bad, at);
    assert!(matches!(
        public(&bad).unwrap().try_unlock(&key(1)),
        Err(StoreError::HeaderTampered)
    ));

    // A damaged newest copy: the other one, as open does. Both: the tail.
    let mut torn = good.clone();
    torn[at + 100] ^= 1;
    let p = public(&torn).unwrap();
    assert_eq!(p.bad_slots().len(), 1);
    assert_eq!(p.header().sequence, copy_at(&good, at).sequence - 1);
    p.try_unlock(&key(1)).unwrap();
    torn[..2 * HEADER_SIZE].fill(0);
    let p = public(&torn).unwrap();
    assert_eq!(p.header().slot, HeaderSlot::Tail);
    p.try_unlock(&key(1)).unwrap();
    assert!(matches!(
        PublicHeader::from_copies(&[]),
        Err(StoreError::NoValidHeader)
    ));

    // An image without encryption.
    let disk = SimDisk::new();
    Store::create(disk.clone(), options()).unwrap();
    let p = public(&disk.image()).unwrap();
    assert!(!p.is_encrypted() && p.slots().is_empty());
    assert!(matches!(
        p.try_unlock(&key(1)),
        Err(StoreError::NotEncrypted)
    ));
}

/// The slot change a cut interrupts: the key file is replaced by another.
fn replace_key(store: &Store) -> Result<()> {
    let new = store
        .keys()
        .unwrap()
        .new_slot(&UUID, &key(2), &label("new"))?;
    store.edit_slots(|slots| {
        let old = slots
            .iter()
            .position(|s| s.kind() == SlotKind::KEY_FILE && !is_new(store, s));
        if let Some(old) = old {
            slots[old] = new;
        }
    })
}

fn is_new(store: &Store, slot: &Slot) -> bool {
    store
        .keys()
        .unwrap()
        .slot_label(&UUID, slot)
        .unwrap()
        .text()
        == "new"
}

/// Power cut at every write of open, a slot change and close. The recovery
/// code is in both sets, so it opens every outcome; the change happened or it
/// didn't; and running it again finishes it, with the removed key gone from
/// the whole file.
#[test]
fn a_slot_change_survives_power_cut_at_every_write() {
    let (disk, store) = create(vec![key(1), code(7)]);
    commit_some(&store, 3);
    let old = wrapped(&store.slots().unwrap()[0]);
    store.close().unwrap();
    let base = disk.image();

    let run = |disk: &Arc<SimDisk>| -> Result<()> {
        let (store, _) = Store::open_with(disk.clone(), WRITABLE, &code(7))?;
        replace_key(&store)?;
        store.close()
    };
    let clean = SimDisk::from_image(base.clone());
    run(&clean).unwrap();
    let total = clean.ops();
    assert!(total >= 10, "only {total} ops");

    let mut images = 0;
    for n in 0..total {
        let disk = SimDisk::from_image(base.clone());
        disk.crash_at(n);
        assert!(run(&disk).is_err(), "cut at {n} went unnoticed");
        for image in disk.crash_images() {
            images += 1;
            let store = open(&image, &code(7)).unwrap_or_else(|e| panic!("cut at {n}: {e}"));
            assert_eq!(store.slots().unwrap().len(), 2);
            let root = store.meta_root().unwrap().unwrap();
            assert_eq!(store.read_record(&root).unwrap(), [2; 5000]);
            assert_ne!(
                opens(&image, &key(1)),
                opens(&image, &key(2)),
                "cut at {n}: exactly one of the two keys opens"
            );

            let again = SimDisk::from_image(image);
            run(&again).unwrap_or_else(|e| panic!("cut at {n}, again: {e}"));
            let done = again.image();
            assert!(!contains(&done, &old), "cut at {n}: the old key is left");
            assert!(opens(&done, &key(2)) && !opens(&done, &key(1)));
            let store = open(&done, &code(7)).unwrap();
            let copies = store.header_copies().unwrap();
            assert!(copies.iter().all(|(_, r)| r.is_ok()), "{copies:?}");
        }
    }
    eprintln!("checked {images} crash images over {total} crash points");
}

/// Between the two header commits and the tail, copies hold different sets:
/// `check` must see that the change isn't finished.
#[test]
fn an_unfinished_slot_change_is_reported() {
    let (disk, store) = create(vec![key(1), code(7)]);
    commit_some(&store, 2);
    // Slot X write and sync, then the cut at the other slot's write.
    disk.crash_at(disk.ops() + 2);
    assert!(replace_key(&store).is_err());
    let store = open(&disk.image(), &code(7)).unwrap();
    let copies = store.header_copies().unwrap();
    let outdated = StoreError::OutdatedSlots.to_string();
    let reported: Vec<_> = copies
        .iter()
        .filter(|(_, r)| r.as_ref() == Err(&outdated))
        .collect();
    assert_eq!(reported.len(), 2, "{copies:?}");
}
