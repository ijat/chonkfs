//! Fixed vectors for the on-disk formats, and the refusals around them.
//!
//! The expected bytes come from an independent implementation (Python's
//! HMAC-SHA-256 and a from-scratch XChaCha20-Poly1305 checked against RFC
//! 8439), not from this crate's own output: a change that moves any of them
//! changes the format.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::Path;

use chonkfs_crypt::{
    CryptError, KeyFile, Label, MAX_KEY_FILE_LEN, MAX_LABEL_LEN, MasterKey, NewKeys, Purpose,
    RecoveryCode, SLOT_LEN, SavedSecret, Slot, SlotKind, Unlock, VolumeKeys, sealed_len, unlock,
};

const VOLUME: [u8; 16] = [0x11; 16];
const HEADER_TAG: &str = "f494dc6ec5620a5e1a76c729221486d1729131bc07940b53cdd1c1534c9c1f84";
const RECORDS_BOX: &str = "010001505152535455565758595a5b5c5d5e5f6061626364656667d42827fa7039efaa98fb2006bac136a7da765105676c5086e55726fd";
const FILE_DATA_BOX: &str = "010001505152535455565758595a5b5c5d5e5f606162636465666779fc3436172f2ed60cea9c90534ec6c778ab3a831c639edf93a309f7";
const META_BLOCKS_BOX: &str = "010001505152535455565758595a5b5c5d5e5f60616263646566671b25aa99dd8bd8657ef9eab5701c41ede37c593778f2d0c375f99850";
const KEY_LINE: &str =
    "chonkfs-key-v1:808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f:b2e2c7ec";
const CODE: &str = "000G-40R4-0M30-E209-185G-R38E-1W81-37NR";
const KEY_FILE_SLOT: &str = "a8a9aaabacadaeaf01000000606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f010001010101010101010101010101010101010101010101010101746a89e7879719ac3d4025f699ec6145f046fdfec4bfd36c1404dd62bb967c70c62ae71d9fdc132ce8a14a3210705af20100010909090909090909090909090909090909090909090909099a153dfdf5882bebc52761cef1282f414b9a6af344336d0ea4d8979de0b256cb25fffdbf7252e1baaba88b362e8017fa71e8a5b371ca69dd046d80bd5be99107607f19b3ca48c255a2080295be2f3fc4";
const CODE_SLOT: &str = "b0b1b2b3b4b5b6b702000000606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f01000102020202020202020202020202020202020202020202020249b92db9d2a46ad48f2b5b14e7cbc49fb0dfbe96a647665ce001d6090cfcf93f604afc3db5360171b607b7cfddeffa570100010a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0ab641f3a5829d1ae4e5208cb0d6bd95a0111a27dc550fcc9d186929dbf2af037bb877d604bd7a0cca28e62a223ced4c6aed1b6fe8749eb48364c15268f862317a8e4ed4615aa87c4d2de20f99c0c6290b";
const SAVED_SLOT: &str = "c0c1c2c3c4c5c6c704000000606162636465666768696a6b6c6d6e6f707172737475767778797a7b7c7d7e7f0100010404040404040404040404040404040404040404040404043e185e0235e09640ccb355bcb72ec4e93044ddc721a1ef15e99cf76615045f911a72fa4facac117e285a8ca8f17463460100010c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c7df202ce500f007db3d3e0faa7715fe5148fd11d1a4213974aa9f8f5cd568775891599613588c7df99901c5067e63cdd81f586cd17c16d5ffba3bf8a2c52e25d7eb0cd9f7afecff9fef6fb586116c87b";

fn bytes_from<const N: usize>(first: u8) -> [u8; N] {
    std::array::from_fn(|i| first + i as u8)
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn master() -> MasterKey {
    MasterKey::from_bytes(bytes_from(0))
}

fn crypt_id() -> [u8; 32] {
    bytes_from(32)
}

fn keys() -> VolumeKeys {
    VolumeKeys::derive(&master(), &crypt_id()).unwrap()
}

fn key_file() -> Unlock {
    Unlock::KeyFile(KeyFile::parse(KEY_LINE.as_bytes()).unwrap())
}

fn code() -> Unlock {
    Unlock::RecoveryCode(RecoveryCode::parse(CODE.as_bytes()).unwrap())
}

fn saved() -> Unlock {
    Unlock::Saved(SavedSecret::from_bytes(&bytes_from::<32>(0xc0)).unwrap())
}

fn slot(text: &str) -> Slot {
    Slot::decode(&unhex(text)).unwrap()
}

/// Whether `way` opens `bytes` as a slot of the vector volume.
fn opens(bytes: &[u8], way: &Unlock) -> bool {
    let slot = Slot::decode(bytes).unwrap();
    match unlock(&[slot], &VOLUME, &crypt_id(), way) {
        Ok(_) => true,
        Err(CryptError::CannotUnlock) => false,
        Err(e) => panic!("unexpected: {e}"),
    }
}

#[test]
fn derivation_vector() {
    let keys = keys();
    let tag = keys.header_tag(b"chonkfs header vector").unwrap();
    assert_eq!(hex(&tag), HEADER_TAG);
    keys.verify_header(b"chonkfs header vector", &tag).unwrap();
    assert!(keys.verify_header(b"chonkfs header vectoR", &tag).is_err());
    assert!(
        keys.verify_header(b"chonkfs header vector", &tag[..31])
            .is_err()
    );

    let boxes = [
        (Purpose::Records, RECORDS_BOX),
        (Purpose::FileData, FILE_DATA_BOX),
        (Purpose::MetaBlocks, META_BLOCKS_BOX),
    ];
    for (purpose, text) in boxes {
        for (other, _) in boxes {
            let opened = keys.open(other, 4041, &unhex(text), 8);
            if other == purpose {
                assert_eq!(opened.unwrap(), b"vector!!");
            } else {
                assert!(matches!(opened, Err(CryptError::Damaged)));
            }
        }
    }
}

#[test]
fn slot_vectors_open_with_their_own_way_only() {
    let ways = [key_file(), code(), saved()];
    let slots = [slot(KEY_FILE_SLOT), slot(CODE_SLOT), slot(SAVED_SLOT)];
    let kinds = [SlotKind::KEY_FILE, SlotKind::RECOVERY_CODE, SlotKind::SAVED];
    for ((way, own), kind) in ways.iter().zip(&slots).zip(kinds) {
        assert_eq!(way.kind(), kind);
        assert_eq!(own.kind(), kind);
        assert_eq!(own.as_bytes().len(), SLOT_LEN);
        assert_eq!(own.id().to_string(), hex(&own.as_bytes()[..8]));

        // Among all three, the way finds its own.
        let opened = unlock(&slots, &VOLUME, &crypt_id(), way).unwrap();
        assert_eq!(opened.slot, own.id());
        assert_eq!(
            hex(&opened.keys.header_tag(b"chonkfs header vector").unwrap()),
            HEADER_TAG
        );
        let label = opened.keys.slot_label(&VOLUME, own).unwrap();
        assert_eq!(
            (label.text(), label.created()),
            ("vector key", 1_800_000_000)
        );

        // A secret handed over a pipe opens the same slot.
        let handed = Unlock::from_secret(way.kind(), way.expose_secret()).unwrap();
        assert!(opens(own.as_bytes(), &handed));
    }
}

#[test]
fn a_wrong_kind_volume_or_encryption_does_not_open() {
    let key_slot = slot(KEY_FILE_SLOT);
    assert!(!opens(key_slot.as_bytes(), &code()));
    assert!(!opens(key_slot.as_bytes(), &saved()));

    // The key file's bytes offered as a saved key, even with the slot
    // relabelled to match: the kind is bound into the wrap key and the boxes.
    let as_saved = Unlock::from_secret(SlotKind::SAVED, key_file().expose_secret()).unwrap();
    assert!(!opens(key_slot.as_bytes(), &as_saved));
    let mut relabelled = key_slot.as_bytes().to_vec();
    relabelled[8] = 4;
    assert!(!opens(&relabelled, &as_saved));

    for (volume, id) in [([0x12; 16], crypt_id()), (VOLUME, bytes_from(33))] {
        let slots = [slot(KEY_FILE_SLOT)];
        assert!(matches!(
            unlock(&slots, &volume, &id, &key_file()),
            Err(CryptError::CannotUnlock)
        ));
    }
    assert!(matches!(
        unlock(&[], &VOLUME, &crypt_id(), &key_file()),
        Err(CryptError::CannotUnlock)
    ));
    for kind in [SlotKind::PASSWORD, SlotKind(0), SlotKind(9)] {
        assert!(matches!(
            Unlock::from_secret(kind, &[0; 32]),
            Err(CryptError::BadSecret)
        ));
    }
    assert!(Unlock::from_secret(SlotKind::SAVED, &[0; 31]).is_err());
    assert!(Unlock::from_secret(SlotKind::RECOVERY_CODE, &[0; 20]).is_err());
}

#[test]
fn a_flipped_bit_in_any_slot_field_is_noticed() {
    let good = unhex(KEY_FILE_SLOT);
    let way = key_file();
    let keys = keys();
    for bit in 0..good.len() * 8 {
        let at = bit / 8;
        let mut bad = good.clone();
        bad[at] ^= 1 << (bit % 8);
        match at {
            // id, kind, salt, wrapped key.
            0..10 | 12..119 => assert!(!opens(&bad, &way), "byte {at}"),
            // Reserved: ignored here, covered by the header check.
            10..12 => assert!(opens(&bad, &way), "byte {at}"),
            // The label: the way still opens, the label is refused.
            _ => {
                assert!(opens(&bad, &way), "byte {at}");
                let label = keys.slot_label(&VOLUME, &Slot::decode(&bad).unwrap());
                assert!(matches!(label, Err(CryptError::Damaged)), "byte {at}");
            }
        }
    }
}

#[test]
fn unknown_kinds_of_any_length_are_kept_and_skipped() {
    let keys = keys();
    for (kind, len) in [(3_u16, 12), (3, 226), (3, 400), (900, 12), (0, 400)] {
        let mut record = vec![0xee; len];
        record[8..10].copy_from_slice(&kind.to_le_bytes());
        let unknown = Slot::decode(&record).unwrap();
        assert_eq!(unknown.as_bytes(), record);
        assert_eq!(unknown.kind(), SlotKind(kind));
        assert!(matches!(
            keys.slot_label(&VOLUME, &unknown),
            Err(CryptError::Damaged)
        ));
        let slots = [unknown, slot(KEY_FILE_SLOT)];
        let opened = unlock(&slots, &VOLUME, &crypt_id(), &key_file()).unwrap();
        assert_eq!(opened.slot, slots[1].id());
    }
    assert!(matches!(
        Slot::decode(&[0; 11]),
        Err(CryptError::SlotCorrupt)
    ));
}

#[test]
fn a_known_kind_needs_all_its_bytes_and_ignores_more() {
    for (text, way) in [
        (KEY_FILE_SLOT, key_file()),
        (CODE_SLOT, code()),
        (SAVED_SLOT, saved()),
    ] {
        let mut record = unhex(text);
        assert!(matches!(
            Slot::decode(&record[..SLOT_LEN - 1]),
            Err(CryptError::SlotCorrupt)
        ));
        record.extend_from_slice(&[0x5a; 74]);
        let longer = Slot::decode(&record).unwrap();
        assert_eq!(longer.as_bytes(), record);
        assert!(opens(&record, &way));
        assert_eq!(
            keys().slot_label(&VOLUME, &longer).unwrap().text(),
            "vector key"
        );
    }
}

#[test]
fn key_file_vector() {
    let expected = key_file();
    for ending in ["", "\n", "\r\n", "\r"] {
        let parsed = KeyFile::parse(format!("{KEY_LINE}{ending}").as_bytes()).unwrap();
        assert_eq!(
            Unlock::KeyFile(parsed).expose_secret(),
            expected.expose_secret()
        );
    }
    assert_eq!(expected.expose_secret(), bytes_from::<32>(0x80));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("volume.key");
    KeyFile::parse(KEY_LINE.as_bytes())
        .unwrap()
        .create(&path, new_file)
        .unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{KEY_LINE}\n"));
    assert_eq!(
        KeyFile::read(&path).unwrap(),
        KeyFile::parse(KEY_LINE.as_bytes()).unwrap()
    );
}

/// Makes a file for `KeyFile::create`; its access rules are the caller's
/// business (`crates/chonkfs-cli/tests/convert.rs` tests them).
fn new_file(path: &Path) -> std::io::Result<fs::File> {
    fs::File::create_new(path)
}

#[test]
fn anything_but_the_one_key_line_is_refused() {
    let (body, check) = KEY_LINE.rsplit_once(':').unwrap();
    let mut wrong_check = check.to_string();
    wrong_check.replace_range(7.., if check.ends_with('0') { "1" } else { "0" });
    let mut long = format!("{KEY_LINE}\n");
    long.push_str(&" ".repeat(MAX_KEY_FILE_LEN));
    let refused = [
        String::new(),
        "password".into(),
        KEY_LINE[..KEY_LINE.len() - 1].into(),
        body.into(),
        format!("{KEY_LINE}0"),
        format!("{KEY_LINE} "),
        format!(" {KEY_LINE}"),
        format!("{KEY_LINE}\n\n"),
        format!("{KEY_LINE}\n{KEY_LINE}\n"),
        format!("{body}:{wrong_check}"),
        KEY_LINE.replace("8081", "8082"),
        KEY_LINE.to_uppercase(),
        KEY_LINE.replace("-v1:", "-v2:"),
        KEY_LINE.replacen("80", "8g", 1),
        long,
    ];
    let dir = tempfile::tempdir().unwrap();
    for (n, content) in refused.iter().enumerate() {
        assert!(
            matches!(
                KeyFile::parse(content.as_bytes()),
                Err(CryptError::NotAKeyFile)
            ),
            "case {n}"
        );
        let path = dir.path().join(n.to_string());
        fs::write(&path, content).unwrap();
        assert!(
            matches!(KeyFile::read(&path), Err(CryptError::NotAKeyFile)),
            "case {n}"
        );
    }
    assert!(matches!(
        KeyFile::read(&dir.path().join("absent")),
        Err(CryptError::KeyFileIo { action: "read", source, .. })
            if source.kind() == std::io::ErrorKind::NotFound
    ));
}

#[test]
fn creating_a_key_file_never_touches_an_existing_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("volume.key");
    fs::write(&path, "precious").unwrap();
    let refused = KeyFile::generate().unwrap().create(&path, new_file);
    assert!(matches!(
        refused,
        Err(CryptError::KeyFileIo { action: "create", source, .. })
            if source.kind() == std::io::ErrorKind::AlreadyExists
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "precious");

    let made = KeyFile::generate().unwrap();
    let path = dir.path().join("new.key");
    made.create(&path, new_file).unwrap();
    assert_eq!(KeyFile::read(&path).unwrap(), made);
    assert_ne!(KeyFile::generate().unwrap(), made);
}

#[test]
fn recovery_code_vector() {
    let parsed = RecoveryCode::parse(CODE.as_bytes()).unwrap();
    assert_eq!(parsed.to_text().expose_secret(), CODE.as_bytes());
    assert_eq!(code().expose_secret(), bytes_from::<18>(0));

    let plain = CODE.replace('-', "");
    let typed = [
        plain.clone(),
        CODE.to_lowercase(),
        CODE.replace('-', " "),
        format!("  {CODE} \r\n"),
        CODE.replace('0', "O"),
        CODE.replace('0', "o"),
        CODE.replace('1', "I"),
        CODE.replace('1', "l"),
    ];
    for text in typed {
        assert_eq!(
            RecoveryCode::parse(text.as_bytes()).unwrap(),
            parsed,
            "{text}"
        );
    }

    let refused = [
        String::new(),
        plain[1..].into(),
        format!("{plain}0"),
        format!("{}U", &plain[..31]),
        CODE.replace('-', "_"),
        "é".repeat(16),
    ];
    for text in refused {
        assert!(
            matches!(
                RecoveryCode::parse(text.as_bytes()),
                Err(CryptError::CodeMistyped)
            ),
            "{text}"
        );
    }
}

#[test]
fn every_single_wrong_character_and_swap_is_caught() {
    let mut codes = vec![CODE.to_string()];
    for _ in 0..20 {
        let text = RecoveryCode::generate().unwrap().to_text();
        codes.push(String::from_utf8(text.expose_secret().to_vec()).unwrap());
    }
    for text in codes {
        assert_eq!(text.len(), 39);
        let chars: Vec<u8> = text.bytes().filter(|&c| c != b'-').collect();
        let refused = |typed: &[u8]| {
            assert!(
                matches!(RecoveryCode::parse(typed), Err(CryptError::CodeMistyped)),
                "{text} typed as {}",
                String::from_utf8_lossy(typed)
            );
        };
        for at in 0..chars.len() {
            for &other in b"0123456789ABCDEFGHJKMNPQRSTVWXYZ" {
                if other != chars[at] {
                    let mut typed = chars.clone();
                    typed[at] = other;
                    refused(&typed);
                }
            }
            if at + 1 < chars.len() && chars[at] != chars[at + 1] {
                let mut typed = chars.clone();
                typed.swap(at, at + 1);
                refused(&typed);
            }
        }
    }
}

#[test]
fn padding_fills_whole_blocks_and_no_more() {
    let keys = keys();
    let cases = [
        (0, 0, 4096),
        (0, 1, 4096),
        (0, 4049, 4096),
        (0, 4050, 8192),
        (0, 65_536, 69_632),
        (0, 1_048_576, 1_052_672),
        (8, 4041, 4096),
        (8, 4042, 8192),
    ];
    for (outer, len, total) in cases {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let boxed = keys.seal(Purpose::FileData, outer, &data).unwrap();
        assert_eq!(outer + boxed.len(), total, "outer {outer}, len {len}");
        assert_eq!(sealed_len(outer, len), Some(boxed.len()));
        assert_eq!(
            keys.open(Purpose::FileData, outer, &boxed, len).unwrap(),
            data
        );
        // The other `outer` asks for another length.
        let other = 8 - outer;
        assert!(
            keys.open(Purpose::FileData, other, &boxed, len + 4096)
                .is_err(),
            "outer {outer} opened as {other}, len {len}"
        );
        if len > 0 {
            assert!(matches!(
                keys.open(Purpose::FileData, outer, &boxed, len - 1),
                Err(CryptError::TooLarge)
            ));
        }
    }
    assert_eq!(sealed_len(0, usize::MAX), None);
}

#[test]
fn a_changed_or_truncated_box_is_damaged() {
    let keys = keys();
    let good = keys.seal(Purpose::Records, 0, b"page table").unwrap();
    for at in [0, 1, 2, 3, 26, 27, 2000, good.len() - 1] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        assert!(matches!(
            keys.open(Purpose::Records, 0, &bad, 100),
            Err(CryptError::Damaged)
        ));
    }
    for len in [0, 3, 42, 43, 4095] {
        assert!(matches!(
            keys.open(Purpose::Records, 0, &good[..len], 100),
            Err(CryptError::Damaged)
        ));
    }
    // Two seals of the same bytes take different nonces.
    assert_ne!(keys.seal(Purpose::Records, 0, b"page table").unwrap(), good);
}

#[test]
fn two_volumes_have_different_keys() {
    let (a, b) = (NewKeys::generate().unwrap(), NewKeys::generate().unwrap());
    assert_ne!(a.keys().crypt_id(), b.keys().crypt_id());
    assert_ne!(
        a.keys().header_tag(b"x").unwrap(),
        b.keys().header_tag(b"x").unwrap()
    );
    for purpose in [Purpose::Records, Purpose::FileData, Purpose::MetaBlocks] {
        let boxed = a.keys().seal(purpose, 0, b"x").unwrap();
        assert!(matches!(
            b.keys().open(purpose, 0, &boxed, 1),
            Err(CryptError::Damaged)
        ));
    }
    // One master key under two encryption ids gives two sets of keys.
    let other = VolumeKeys::derive(&master(), &bytes_from(33)).unwrap();
    assert_ne!(
        other.header_tag(b"x").unwrap(),
        keys().header_tag(b"x").unwrap()
    );
}

#[test]
fn new_keys_make_one_slot_per_way() {
    let mut new = NewKeys::generate().unwrap();
    let text = RecoveryCode::generate().unwrap().to_text();
    let code = || Unlock::RecoveryCode(RecoveryCode::parse(text.expose_secret()).unwrap());
    new.add(key_file(), Label::new("first", 1).unwrap());
    new.add(code(), Label::new("", 2).unwrap());
    let slots = new.slots(&VOLUME).unwrap();
    assert_eq!(slots.len(), 2);
    assert_ne!(slots[0].id(), slots[1].id());
    for (way, slot) in [key_file(), code()].iter().zip(&slots) {
        let opened = unlock(&slots, &VOLUME, new.keys().crypt_id(), way).unwrap();
        assert_eq!(opened.slot, slot.id());
        assert_eq!(
            opened.keys.header_tag(b"x").unwrap(),
            new.keys().header_tag(b"x").unwrap()
        );
    }

    // An opened volume can be given another way in.
    let opened = unlock(&slots, &VOLUME, new.keys().crypt_id(), &key_file()).unwrap();
    let label = Label::new("é".repeat(27) + "!", u64::MAX).unwrap();
    let added = opened.keys.new_slot(&VOLUME, &saved(), &label).unwrap();
    assert_eq!(opened.keys.slot_label(&VOLUME, &added).unwrap(), label);
    let all = [added];
    unlock(&all, &VOLUME, new.keys().crypt_id(), &saved()).unwrap();
}

#[test]
fn a_label_is_at_most_55_bytes() {
    assert!(Label::new("a".repeat(MAX_LABEL_LEN), 0).is_ok());
    assert!(matches!(
        Label::new("a".repeat(MAX_LABEL_LEN + 1), 0),
        Err(CryptError::LabelTooLong)
    ));
    assert!(matches!(
        Label::new("é".repeat(28), 0),
        Err(CryptError::LabelTooLong)
    ));
}

/// The seeded constructor gives the same bytes every time, whatever the order
/// in which threads seal.
#[test]
fn seeded_output_does_not_depend_on_threads() {
    let pieces: Vec<Vec<u8>> = (0..64).map(|i| vec![i; 1000 + usize::from(i)]).collect();
    let run = |threads: usize| {
        let mut new = NewKeys::seeded([7; 32]).unwrap();
        new.add(key_file(), Label::new("seeded", 3).unwrap());
        let keys = new.keys();
        let mut sealed = vec![Vec::new(); pieces.len()];
        std::thread::scope(|scope| {
            let per_thread = pieces.len().div_ceil(threads);
            for (input, output) in pieces.chunks(per_thread).zip(sealed.chunks_mut(per_thread)) {
                scope.spawn(move || {
                    for (data, out) in input.iter().zip(output).rev() {
                        *out = keys.seal(Purpose::FileData, 0, data).unwrap();
                    }
                });
            }
        });
        (*keys.crypt_id(), new.slots(&VOLUME).unwrap(), sealed)
    };
    let one = run(1);
    assert!(one == run(8), "1 and 8 threads differ");
    assert!(one == run(1), "two runs differ");

    let other = NewKeys::seeded([8; 32]).unwrap();
    assert_ne!(other.keys().crypt_id(), &one.0);
    // Equal data under different keys' uses takes different nonces.
    let keys = NewKeys::seeded([7; 32]).unwrap();
    let data = keys.keys().seal(Purpose::FileData, 0, b"same").unwrap();
    let meta = keys.keys().seal(Purpose::MetaBlocks, 0, b"same").unwrap();
    assert_ne!(data[3..27], meta[3..27]);
}

#[test]
fn debug_output_shows_no_secret() {
    let mut new = NewKeys::generate().unwrap();
    new.add(key_file(), Label::new("first", 1).unwrap());
    let shown = format!(
        "{:?} {:?} {:?} {:?} {:?} {new:?}",
        master(),
        keys(),
        key_file(),
        code(),
        saved(),
    );
    assert_eq!(shown.matches("[redacted]").count(), 7, "{shown}");
    for secret in [key_file(), code(), saved()] {
        let bytes = secret.expose_secret();
        assert!(!shown.contains(&hex(bytes)));
        assert!(!shown.contains(&format!("{:?}", &bytes[..4]).replace(']', "")));
    }
}

/// A failure leaves no key file; where that can't be had, the error says that
/// one is there.
#[test]
fn a_key_file_that_fails_is_removed_or_named() {
    let dir = tempfile::tempdir().unwrap();
    let key = KeyFile::generate().unwrap();
    // Written to a file that isn't under the name, so it doesn't read back.
    let elsewhere = |path: &Path| fs::File::create_new(path.with_extension("moved"));
    let path = dir.path().join("a.key");
    let failed = key.create(&path, |path| {
        fs::write(path, "")?;
        elsewhere(path)
    });
    assert!(matches!(failed, Err(CryptError::NotAKeyFile)), "{failed:?}");
    assert!(!path.exists());

    // Nothing removes a folder as a file.
    let path = dir.path().join("b.key");
    let failed = key.create(&path, |path| {
        fs::create_dir(path)?;
        elsewhere(path)
    });
    let failed = failed.unwrap_err();
    assert!(
        matches!(failed, CryptError::KeyFileLeft { .. }),
        "{failed:?}"
    );
    let said = failed.to_string();
    assert!(
        said.contains("b.key is unfinished and can't be removed"),
        "{said}"
    );
    assert!(path.exists());
}
