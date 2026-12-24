//! What a person or a computer offers to open a volume, and the search of the
//! slots with it.

use std::fmt;

use lunecrypto::Secret;

use crate::error::{CryptError, Result};
use crate::key_file::KeyFile;
use crate::keys::{CRYPT_ID_LEN, VolumeKeys, os_random};
use crate::recovery_code::RecoveryCode;
use crate::slot::{Slot, SlotId, SlotKind};

const SAVED_SECRET_LEN: usize = 32;

/// The random secret a computer's own credential store keeps. It opens only
/// its own kind of slot, so it is never the master key or a key file.
pub struct SavedSecret(Secret<SAVED_SECRET_LEN>);

impl SavedSecret {
    /// A new secret from the operating system.
    pub fn generate() -> Result<Self> {
        let mut secret = Secret::from_bytes([0; SAVED_SECRET_LEN]);
        os_random(secret.expose_secret_mut())?;
        Ok(Self(secret))
    }

    /// The secret as loaded from the store: exactly 32 bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        Secret::try_from_slice(bytes)
            .map(Self)
            .map_err(|_| CryptError::BadSecret)
    }

    /// The bytes to hand to the store.
    pub fn expose_secret(&self) -> &[u8; SAVED_SECRET_LEN] {
        self.0.expose_secret()
    }
}

impl fmt::Debug for SavedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SavedSecret([redacted])")
    }
}

/// One way of opening a volume.
#[derive(Debug)]
pub enum Unlock {
    /// A key file.
    KeyFile(KeyFile),
    /// A recovery code.
    RecoveryCode(RecoveryCode),
    /// A secret saved on this computer.
    Saved(SavedSecret),
}

impl Unlock {
    /// The kind of slot this opens.
    pub fn kind(&self) -> SlotKind {
        match self {
            Self::KeyFile(_) => SlotKind::KEY_FILE,
            Self::RecoveryCode(_) => SlotKind::RECOVERY_CODE,
            Self::Saved(_) => SlotKind::SAVED,
        }
    }

    /// The secret bytes, to pass to a child process over a pipe.
    pub fn expose_secret(&self) -> &[u8] {
        match self {
            Self::KeyFile(key) => key.expose_secret(),
            Self::RecoveryCode(code) => code.expose_secret(),
            Self::Saved(secret) => secret.expose_secret(),
        }
    }

    /// The reverse of [`kind`](Self::kind) and
    /// [`expose_secret`](Self::expose_secret).
    pub fn from_secret(kind: SlotKind, secret: &[u8]) -> Result<Self> {
        match kind {
            SlotKind::KEY_FILE => KeyFile::from_secret(secret).map(Self::KeyFile),
            SlotKind::RECOVERY_CODE => RecoveryCode::from_secret(secret).map(Self::RecoveryCode),
            SlotKind::SAVED => SavedSecret::from_bytes(secret).map(Self::Saved),
            _ => Err(CryptError::BadSecret),
        }
    }
}

/// An opened volume's keys.
#[derive(Debug)]
pub struct Unlocked {
    /// Every key of the volume.
    pub keys: VolumeKeys,
    /// The slot that opened.
    pub slot: SlotId,
}

/// Tries `way` on the slots of its kind. When none opens, whatever the reason,
/// the answer is [`CryptError::CannotUnlock`].
pub fn unlock(
    slots: &[Slot],
    volume_id: &[u8; 16],
    crypt_id: &[u8; CRYPT_ID_LEN],
    way: &Unlock,
) -> Result<Unlocked> {
    for slot in slots {
        if let Some(master) = slot.open_master(volume_id, crypt_id, way)? {
            return Ok(Unlocked {
                keys: VolumeKeys::derive(&master, crypt_id)?,
                slot: slot.id(),
            });
        }
    }
    Err(CryptError::CannotUnlock)
}
