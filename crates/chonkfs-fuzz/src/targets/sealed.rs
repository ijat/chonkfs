//! Target `sealed`: what only an encrypted image holds, under a fixed key: a
//! key slot record, a sealed structural record and a sealed piece of data.
//!
//! A box opens only if its tag is right, which mutation does not reach, so the
//! seeds are real boxes of the encrypted golden image: this key is that
//! image's.

use std::hint::black_box;
use std::sync::OnceLock;

use chonkfs_crypt::{NewKeys, Purpose, Slot, SlotKind, Unlock, VolumeKeys, unlock};
use chonkfs_format::{
    AllocState, MAX_META_STORED_LEN, MAX_PACK_STORED_LEN, MetaPageTable, SEALED_RECORD_OUTER,
    decode_sealed_record,
};

/// The seed, secrets and volume id of the encrypted golden image, as
/// `chonkfs-core/tests/golden.rs` makes it; a replay test fails if they part.
const SEED: [u8; 32] = *b"chonkfs 0.6.0 test seed, public.";
const KEY_SECRET: [u8; 32] = *b"chonkfs TEST ONLY key - public!!";
const CODE_SECRET: [u8; 18] = *b"TEST-ONLY: public!";
const VOLUME_ID: [u8; 16] = [7; 16];

/// The keys of the golden image.
#[allow(clippy::expect_used)]
fn keys() -> &'static VolumeKeys {
    static KEYS: OnceLock<VolumeKeys> = OnceLock::new();
    KEYS.get_or_init(|| {
        let new = NewKeys::seeded(SEED).expect("seeded keys are derived");
        new.keys().clone()
    })
}

/// The golden image's key file, which also opens its sealed structures when a
/// seed is cut out of it.
#[allow(clippy::expect_used)]
pub(crate) fn key_way() -> Unlock {
    Unlock::from_secret(SlotKind::KEY_FILE, &KEY_SECRET).expect("32 bytes")
}

#[allow(clippy::expect_used)]
fn code_way() -> Unlock {
    Unlock::from_secret(SlotKind::RECOVERY_CODE, &CODE_SECRET).expect("18 bytes")
}

/// `[selector][bytes]`, the selector modulo 4: a key slot record, a sealed
/// structural record, a sealed piece of file data, or a sealed metadata block.
pub fn sealed(data: &[u8]) {
    if let Some((&sel, bytes)) = data.split_first() {
        sealed_op(sel, bytes);
    }
}

/// [`sealed`], saying whether the fixed keys opened `bytes`.
pub fn sealed_op(sel: u8, bytes: &[u8]) -> bool {
    match sel % 4 {
        0 => slot(bytes),
        1 => record(bytes),
        2 => piece(Purpose::FileData, MAX_PACK_STORED_LEN, bytes),
        _ => piece(Purpose::MetaBlocks, MAX_META_STORED_LEN, bytes),
    }
}

/// A slot is kept byte for byte, and tried with each way in.
fn slot(bytes: &[u8]) -> bool {
    let Ok(slot) = Slot::decode(bytes) else {
        return false;
    };
    if slot.as_bytes() != bytes {
        std::process::abort();
    }
    black_box((slot.id(), slot.kind()));
    let keys = keys();
    let _ = black_box(keys.slot_label(&VOLUME_ID, &slot));
    let slots = std::slice::from_ref(&slot);
    let mut opened = false;
    for way in [key_way(), code_way()] {
        opened |= unlock(slots, &VOLUME_ID, keys.crypt_id(), &way).is_ok();
    }
    opened
}

/// The envelope, the box and the record inside, as the store reads them.
fn record(bytes: &[u8]) -> bool {
    let Ok(boxed) = decode_sealed_record(bytes) else {
        return false;
    };
    let opened = keys().open(Purpose::Records, SEALED_RECORD_OUTER, boxed, boxed.len());
    let Ok(inner) = opened else {
        return false;
    };
    let alloc = AllocState::decode(&inner).is_ok();
    let table = MetaPageTable::decode(&inner).is_ok();
    alloc || table
}

/// Opens `bytes` as a stored piece, and seals them as data that must open to
/// itself. `max_len` bounds what either may give out.
fn piece(purpose: Purpose, max_len: u32, bytes: &[u8]) -> bool {
    let keys = keys();
    let max_len = max_len as usize;
    let opened = keys.open(purpose, 0, bytes, max_len).is_ok();
    if bytes.len() <= max_len {
        let again = keys
            .seal(purpose, 0, bytes)
            .and_then(|boxed| keys.open(purpose, 0, &boxed, max_len));
        if again.ok().as_deref() != Some(bytes) {
            std::process::abort();
        }
    }
    opened
}
