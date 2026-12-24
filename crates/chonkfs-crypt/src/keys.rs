//! The master key, the keys derived from it, and where random bytes come from.

use std::fmt;
use std::sync::Arc;

use lunecrypto::rng::{OsRng, Rng};
use lunecrypto::{Secret, aead, kdf, mac};

use crate::error::{CryptError, Result};
use crate::seal::Purpose;
use crate::slot::{Label, Slot};
use crate::unlock::Unlock;

/// Bytes of a master key.
pub const MASTER_KEY_LEN: usize = 32;
/// Bytes of the random id an encryption gets; it salts every derived key.
pub const CRYPT_ID_LEN: usize = 32;
/// Bytes of the keyed check over a header copy.
pub const HEADER_TAG_LEN: usize = 32;

/// HKDF `info` of each derived key: one versioned string per use, so no two
/// uses share a key.
const HEADER_INFO: &[u8] = b"chonkfs v1 header check";
const RECORDS_INFO: &[u8] = b"chonkfs v1 structural records";
const FILE_DATA_INFO: &[u8] = b"chonkfs v1 file data";
const META_BLOCKS_INFO: &[u8] = b"chonkfs v1 metadata blocks";
const LABELS_INFO: &[u8] = b"chonkfs v1 slot labels";

/// The one random key of an encrypted volume.
pub struct MasterKey(Secret<MASTER_KEY_LEN>);

impl MasterKey {
    /// A new key from the operating system's random source.
    pub fn generate() -> Result<Self> {
        Self::draw(&Randomness::Os)
    }

    /// The key with these bytes.
    pub fn from_bytes(bytes: [u8; MASTER_KEY_LEN]) -> Self {
        Self(Secret::from_bytes(bytes))
    }

    pub(crate) fn from_slice(bytes: &[u8]) -> Result<Self> {
        Ok(Self(Secret::try_from_slice(bytes)?))
    }

    pub(crate) fn expose_secret(&self) -> &[u8; MASTER_KEY_LEN] {
        self.0.expose_secret()
    }

    fn draw(random: &Randomness) -> Result<Self> {
        let mut secret = Secret::from_bytes([0; MASTER_KEY_LEN]);
        random.fill(secret.expose_secret_mut())?;
        Ok(Self(secret))
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey([redacted])")
    }
}

/// Every key of one encrypted volume, and the source of the random bytes used
/// with them. Cloning shares the same keys; nothing is copied.
#[derive(Clone)]
pub struct VolumeKeys(Arc<Derived>);

struct Derived {
    master: MasterKey,
    crypt_id: [u8; CRYPT_ID_LEN],
    header: mac::Key,
    records: aead::Key,
    file_data: aead::Key,
    meta_blocks: aead::Key,
    labels: aead::Key,
    random: Randomness,
}

impl VolumeKeys {
    /// The keys of the volume whose encryption has this `crypt_id`. Nonces
    /// come from the operating system.
    pub fn derive(master: &MasterKey, crypt_id: &[u8; CRYPT_ID_LEN]) -> Result<Self> {
        Self::derive_with(master, crypt_id, Randomness::Os)
    }

    fn derive_with(
        master: &MasterKey,
        crypt_id: &[u8; CRYPT_ID_LEN],
        random: Randomness,
    ) -> Result<Self> {
        let ikm = master.expose_secret();
        let header = derive_bytes(ikm, crypt_id, HEADER_INFO)?;
        Ok(Self(Arc::new(Derived {
            master: MasterKey::from_slice(ikm)?,
            crypt_id: *crypt_id,
            header: mac::Key::try_from_slice(header.expose_secret())?,
            records: derive_aead_key(ikm, crypt_id, RECORDS_INFO)?,
            file_data: derive_aead_key(ikm, crypt_id, FILE_DATA_INFO)?,
            meta_blocks: derive_aead_key(ikm, crypt_id, META_BLOCKS_INFO)?,
            labels: derive_aead_key(ikm, crypt_id, LABELS_INFO)?,
            random,
        })))
    }

    /// The id these keys were derived under.
    pub fn crypt_id(&self) -> &[u8; CRYPT_ID_LEN] {
        &self.0.crypt_id
    }

    /// The keyed check (HMAC-SHA-256) of a header copy's bytes.
    pub fn header_tag(&self, bytes: &[u8]) -> Result<[u8; HEADER_TAG_LEN]> {
        Ok(*mac::compute(&self.0.header, bytes)?.as_bytes())
    }

    /// Checks `tag` against `bytes` in constant time;
    /// [`CryptError::Damaged`] when it doesn't match.
    pub fn verify_header(&self, bytes: &[u8], tag: &[u8]) -> Result<()> {
        mac::verify(&self.0.header, bytes, tag).map_err(|_| CryptError::Damaged)
    }

    /// A new slot that opens this volume with `way`.
    pub fn new_slot(&self, volume_id: &[u8; 16], way: &Unlock, label: &Label) -> Result<Slot> {
        Slot::seal(self, volume_id, way, label)
    }

    /// The label of one of this volume's slots. A slot of a kind this build
    /// doesn't know has none it can read ([`CryptError::Damaged`]).
    pub fn slot_label(&self, volume_id: &[u8; 16], slot: &Slot) -> Result<Label> {
        slot.open_label(self, volume_id)
    }

    pub(crate) fn master(&self) -> &MasterKey {
        &self.0.master
    }

    pub(crate) fn labels_key(&self) -> &aead::Key {
        &self.0.labels
    }

    pub(crate) fn key_for(&self, purpose: Purpose) -> &aead::Key {
        match purpose {
            Purpose::Records => &self.0.records,
            Purpose::FileData => &self.0.file_data,
            Purpose::MetaBlocks => &self.0.meta_blocks,
        }
    }

    pub(crate) fn random(&self) -> &Randomness {
        &self.0.random
    }
}

impl fmt::Debug for VolumeKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VolumeKeys([redacted])")
    }
}

/// The keys and ways in of a volume that is being encrypted. The slots are
/// sealed only once the volume id is known.
#[derive(Debug)]
pub struct NewKeys {
    keys: VolumeKeys,
    ways: Vec<(Unlock, Label)>,
}

impl NewKeys {
    /// A new master key and `crypt_id` from the operating system.
    pub fn generate() -> Result<Self> {
        Self::draw(Randomness::Os)
    }

    /// Like [`generate`](Self::generate), but the master key, `crypt_id`, slot
    /// ids, salts and nonces follow from `seed`, so a test or fixture gets the
    /// same bytes every time.
    #[cfg(feature = "testing")]
    pub fn seeded(seed: [u8; 32]) -> Result<Self> {
        Self::draw(Randomness::Seeded {
            seed: Secret::from_bytes(seed),
            drawn: std::sync::atomic::AtomicU64::new(0),
        })
    }

    fn draw(random: Randomness) -> Result<Self> {
        let master = MasterKey::draw(&random)?;
        let mut crypt_id = [0; CRYPT_ID_LEN];
        random.fill(&mut crypt_id)?;
        Ok(Self {
            keys: VolumeKeys::derive_with(&master, &crypt_id, random)?,
            ways: Vec::new(),
        })
    }

    /// Adds a way of opening the volume.
    pub fn add(&mut self, way: Unlock, label: Label) {
        self.ways.push((way, label));
    }

    /// The keys the volume will be encrypted with.
    pub fn keys(&self) -> &VolumeKeys {
        &self.keys
    }

    /// One slot for each way added, in that order, bound to `volume_id`.
    pub fn slots(&self, volume_id: &[u8; 16]) -> Result<Vec<Slot>> {
        self.ways
            .iter()
            .map(|(way, label)| self.keys.new_slot(volume_id, way, label))
            .collect()
    }
}

/// HKDF-SHA-256, 32 bytes.
pub(crate) fn derive_bytes(ikm: &[u8], salt: &[u8], info: &[u8]) -> Result<lunecrypto::SecretVec> {
    Ok(kdf::derive(ikm, salt, info, 32)?)
}

/// An AEAD key derived with [`derive_bytes`].
pub(crate) fn derive_aead_key(ikm: &[u8], salt: &[u8], info: &[u8]) -> Result<aead::Key> {
    let bytes = derive_bytes(ikm, salt, info)?;
    Ok(aead::Key::try_from_slice(bytes.expose_secret())?)
}

/// Fills `out` from the operating system, for secrets made outside a volume.
pub(crate) fn os_random(out: &mut [u8]) -> Result<()> {
    Ok(OsRng.try_fill_bytes(out)?)
}

/// Where ids, salts and nonces come from.
pub(crate) enum Randomness {
    /// The operating system: the only source outside tests.
    Os,
    /// Everything follows from `seed`. Ids and salts are numbered in the order
    /// drawn; a nonce follows from what it seals, so threads can't reorder it.
    #[cfg(feature = "testing")]
    Seeded {
        seed: Secret<32>,
        drawn: std::sync::atomic::AtomicU64,
    },
}

impl Randomness {
    pub(crate) fn fill(&self, out: &mut [u8]) -> Result<()> {
        match self {
            Self::Os => os_random(out),
            #[cfg(feature = "testing")]
            Self::Seeded { seed, drawn } => {
                let number = drawn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let bytes = kdf::derive(
                    seed.expose_secret(),
                    &number.to_le_bytes(),
                    b"chonkfs test random v1",
                    out.len(),
                )?;
                out.copy_from_slice(bytes.expose_secret());
                Ok(())
            }
        }
    }

    /// Seals `plaintext` in a lunecrypto AEAD box. `purpose` names the key's
    /// use; only the seeded source reads it.
    #[cfg_attr(not(feature = "testing"), allow(unused_variables))]
    pub(crate) fn seal(
        &self,
        key: &aead::Key,
        purpose: &str,
        plaintext: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>> {
        match self {
            Self::Os => Ok(aead::seal(key, plaintext, aad)?),
            #[cfg(feature = "testing")]
            Self::Seeded { seed, .. } => {
                let mut content = (aad.len() as u64).to_le_bytes().to_vec();
                content.extend_from_slice(aad);
                content.extend_from_slice(plaintext);
                let mut nonces = SeededNonce {
                    seed,
                    content: lunecrypto::hash::digest(&content),
                    info: format!("chonkfs test nonce v1: {purpose}"),
                };
                Ok(aead::seal_with_rng(&mut nonces, key, plaintext, aad)?)
            }
        }
    }
}

#[cfg(feature = "testing")]
struct SeededNonce<'a> {
    seed: &'a Secret<32>,
    content: [u8; 32],
    info: String,
}

#[cfg(feature = "testing")]
impl Rng for SeededNonce<'_> {
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> std::result::Result<(), lunecrypto::Error> {
        let bytes = kdf::derive(
            self.seed.expose_secret(),
            &self.content,
            self.info.as_bytes(),
            dest.len(),
        )?;
        dest.copy_from_slice(bytes.expose_secret());
        Ok(())
    }
}
