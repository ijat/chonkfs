//! Key slot records: one per way of opening a volume.
//!
//! Every slot, of every kind, starts with `id` (8 bytes), `kind` (u16) and
//! `reserved` (u16, written 0, ignored on read). The key file, recovery code
//! and saved key kinds continue with `salt` (32), the wrapped master key (a
//! 75-byte box) and the label (a 107-byte box), 226 bytes in all; bytes after
//! that are ignored. Any other kind is opaque. A slot is kept as the bytes it
//! was read as, so rewriting a header never drops what this build can't read.
//!
//! - wrap key: HKDF-SHA-256 of the way's secret, salted with `salt`, `info`
//!   naming the kind;
//! - both boxes' associated data: the ASCII text `chonkfs v1 slot`, volume id (16), `crypt_id`
//!   (32), slot id (8), kind (u16 little-endian);
//! - label plaintext: unix seconds (u64 little-endian), length (u8), the UTF-8
//!   text, zeros up to 64 bytes. Its box is sealed with the volume's label key.

use std::fmt;

use crate::error::{CryptError, Result};
use crate::keys::{CRYPT_ID_LEN, MASTER_KEY_LEN, MasterKey, VolumeKeys, derive_aead_key};
use crate::seal::BOX_OVERHEAD;
use crate::unlock::Unlock;

/// Most bytes of UTF-8 in a label.
pub const MAX_LABEL_LEN: usize = 55;
/// Bytes of a slot of a kind this build writes.
pub const SLOT_LEN: usize = LABEL_AT + LABEL_BOX_LEN;

const ID_LEN: usize = 8;
const KIND_AT: usize = ID_LEN;
/// Bytes every slot has: id, kind, reserved.
const COMMON_LEN: usize = KIND_AT + 2 + 2;
const SALT_LEN: usize = 32;
const SALT_AT: usize = COMMON_LEN;
const WRAPPED_AT: usize = SALT_AT + SALT_LEN;
const WRAPPED_LEN: usize = BOX_OVERHEAD + MASTER_KEY_LEN;
const LABEL_AT: usize = WRAPPED_AT + WRAPPED_LEN;
/// Date, length byte and text.
const LABEL_PLAIN_LEN: usize = 8 + 1 + MAX_LABEL_LEN;
const LABEL_BOX_LEN: usize = BOX_OVERHEAD + LABEL_PLAIN_LEN;

/// Start of the associated data of both boxes of a slot.
const SLOT_AAD: &[u8] = b"chonkfs v1 slot";

/// What opens a slot. Numbers are assigned once and never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotKind(pub u16);

impl SlotKind {
    /// A key file.
    pub const KEY_FILE: Self = Self(1);
    /// A recovery code.
    pub const RECOVERY_CODE: Self = Self(2);
    /// Reserved for a password; this build keeps such a slot and can't open it.
    pub const PASSWORD: Self = Self(3);
    /// A secret saved on a computer.
    pub const SAVED: Self = Self(4);

    /// The `info` of this kind's wrap key, or `None` for a kind this build
    /// can't open.
    pub(crate) fn wrap_info(self) -> Option<&'static [u8]> {
        match self {
            Self::KEY_FILE => Some(b"chonkfs v1 slot wrap: key file"),
            Self::RECOVERY_CODE => Some(b"chonkfs v1 slot wrap: recovery code"),
            Self::SAVED => Some(b"chonkfs v1 slot wrap: saved key"),
            _ => None,
        }
    }
}

/// The random name of a slot, shown in hexadecimal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotId(pub [u8; ID_LEN]);

impl fmt::Display for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// What the owner of a volume reads in the list of its ways in. It is stored
/// encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    text: String,
    created: u64,
}

impl Label {
    /// A label of at most [`MAX_LABEL_LEN`] bytes, with the unix time in
    /// seconds at which its slot was made.
    pub fn new(text: impl Into<String>, created: u64) -> Result<Self> {
        let text = text.into();
        if text.len() > MAX_LABEL_LEN {
            return Err(CryptError::LabelTooLong);
        }
        Ok(Self { text, created })
    }

    /// The text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Unix seconds at which the slot was made.
    pub fn created(&self) -> u64 {
        self.created
    }

    fn encode(&self) -> [u8; LABEL_PLAIN_LEN] {
        let mut out = [0; LABEL_PLAIN_LEN];
        out[..8].copy_from_slice(&self.created.to_le_bytes());
        // `new` bounds the length to MAX_LABEL_LEN, which fits a byte.
        out[8] = self.text.len() as u8;
        out[9..9 + self.text.len()].copy_from_slice(self.text.as_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let (created, rest) = bytes.split_first_chunk::<8>().ok_or(CryptError::Damaged)?;
        let (&len, text) = rest.split_first().ok_or(CryptError::Damaged)?;
        let text = text.get(..usize::from(len)).ok_or(CryptError::Damaged)?;
        let text = std::str::from_utf8(text).map_err(|_| CryptError::Damaged)?;
        Self::new(text, u64::from_le_bytes(*created)).map_err(|_| CryptError::Damaged)
    }
}

/// One slot record, byte for byte as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    bytes: Vec<u8>,
}

impl Slot {
    /// Takes a slot record. It must hold the common fields, and all of its
    /// kind's fields when this build knows the kind.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < COMMON_LEN {
            return Err(CryptError::SlotCorrupt);
        }
        let slot = Self {
            bytes: bytes.to_vec(),
        };
        if slot.kind().wrap_info().is_some() && bytes.len() < SLOT_LEN {
            return Err(CryptError::SlotCorrupt);
        }
        Ok(slot)
    }

    /// The record to store.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The slot's id.
    pub fn id(&self) -> SlotId {
        let mut id = [0; ID_LEN];
        id.copy_from_slice(&self.bytes[..ID_LEN]);
        SlotId(id)
    }

    /// What opens it.
    pub fn kind(&self) -> SlotKind {
        SlotKind(u16::from_le_bytes([
            self.bytes[KIND_AT],
            self.bytes[KIND_AT + 1],
        ]))
    }

    /// Builds the slot that opens `keys` with `way`.
    pub(crate) fn seal(
        keys: &VolumeKeys,
        volume_id: &[u8; 16],
        way: &Unlock,
        label: &Label,
    ) -> Result<Self> {
        let kind = way.kind();
        let info = kind.wrap_info().ok_or(CryptError::BadSecret)?;
        let mut id = [0; ID_LEN];
        keys.random().fill(&mut id)?;
        let mut salt = [0; SALT_LEN];
        keys.random().fill(&mut salt)?;

        let wrap = derive_aead_key(way.expose_secret(), &salt, info)?;
        let aad = aad(volume_id, keys.crypt_id(), SlotId(id), kind);
        let wrapped =
            keys.random()
                .seal(&wrap, "slot wrap", keys.master().expose_secret(), &aad)?;
        let label = keys
            .random()
            .seal(keys.labels_key(), "slot label", &label.encode(), &aad)?;

        let mut bytes = Vec::with_capacity(SLOT_LEN);
        bytes.extend_from_slice(&id);
        bytes.extend_from_slice(&kind.0.to_le_bytes());
        bytes.extend_from_slice(&[0; 2]);
        bytes.extend_from_slice(&salt);
        bytes.extend_from_slice(&wrapped);
        bytes.extend_from_slice(&label);
        Self::decode(&bytes)
    }

    /// The master key, if `way` is this slot's secret; `None` for any other
    /// secret, kind or volume, or a changed slot.
    pub(crate) fn open_master(
        &self,
        volume_id: &[u8; 16],
        crypt_id: &[u8; CRYPT_ID_LEN],
        way: &Unlock,
    ) -> Result<Option<MasterKey>> {
        let kind = self.kind();
        let (true, Some(info)) = (kind == way.kind(), kind.wrap_info()) else {
            return Ok(None);
        };
        // `decode` checked the length of a slot whose kind has a wrap key.
        let salt = &self.bytes[SALT_AT..WRAPPED_AT];
        let wrap = derive_aead_key(way.expose_secret(), salt, info)?;
        let aad = aad(volume_id, crypt_id, self.id(), kind);
        match lunecrypto::aead::open(&wrap, &self.bytes[WRAPPED_AT..LABEL_AT], &aad) {
            Ok(master) => Ok(Some(MasterKey::from_slice(master.expose_secret())?)),
            Err(_) => Ok(None),
        }
    }

    pub(crate) fn open_label(&self, keys: &VolumeKeys, volume_id: &[u8; 16]) -> Result<Label> {
        if self.kind().wrap_info().is_none() {
            return Err(CryptError::Damaged);
        }
        let aad = aad(volume_id, keys.crypt_id(), self.id(), self.kind());
        let plaintext =
            lunecrypto::aead::open(keys.labels_key(), &self.bytes[LABEL_AT..SLOT_LEN], &aad)
                .map_err(|_| CryptError::Damaged)?;
        Label::decode(plaintext.expose_secret())
    }
}

/// What ties both boxes of a slot to its volume, encryption, id and kind.
fn aad(volume_id: &[u8; 16], crypt_id: &[u8; CRYPT_ID_LEN], id: SlotId, kind: SlotKind) -> Vec<u8> {
    let mut aad = SLOT_AAD.to_vec();
    aad.extend_from_slice(volume_id);
    aad.extend_from_slice(crypt_id);
    aad.extend_from_slice(&id.0);
    aad.extend_from_slice(&kind.0.to_le_bytes());
    aad
}
