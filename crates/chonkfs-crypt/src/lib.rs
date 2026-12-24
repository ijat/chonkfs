//! The keys of an encrypted chonkfs volume.
//!
//! A volume has one random [`MasterKey`]. Every other key is derived from it
//! ([`VolumeKeys`]), and each way of opening the volume (a [`KeyFile`], a
//! [`RecoveryCode`] or a [`SavedSecret`]) has its own [`Slot`] that holds the
//! master key sealed under that way's secret. So ways in are added and removed
//! without touching the volume's data.
//!
//! This is the only crate that uses the cryptography library (lunecrypto): the
//! format of every sealed byte and every derivation is decided here.

mod error;
mod key_file;
mod keys;
mod recovery_code;
mod seal;
mod slot;
mod unlock;

pub use error::{CryptError, Result};
pub use key_file::{Flush, KeyFile, MAX_KEY_FILE_LEN};
pub use keys::{CRYPT_ID_LEN, HEADER_TAG_LEN, MASTER_KEY_LEN, MasterKey, NewKeys, VolumeKeys};
pub use recovery_code::RecoveryCode;
pub use seal::{Purpose, sealed_len};
pub use slot::{Label, MAX_LABEL_LEN, SLOT_LEN, Slot, SlotId, SlotKind};
pub use unlock::{SavedSecret, Unlock, Unlocked, unlock};
