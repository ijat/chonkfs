//! Sealing a piece of the volume, with the one padding rule that hides its
//! size.
//!
//! A sealed piece is a lunecrypto AEAD box (version 1, XChaCha20-Poly1305,
//! empty associated data; the key already names the volume and the use). Its
//! plaintext is `len u32` little-endian, the `len` bytes, then as many zeros as
//! make `outer + box length` the smallest multiple of 4096 that fits. `outer`
//! is the number of clear bytes the caller stores in front of the box.
//! [`VolumeKeys::open`] accepts that form and no other.

use chonkfs_format::BLOCK_SIZE;

use crate::error::{CryptError, Result};
use crate::keys::VolumeKeys;

/// Bytes a box adds to its plaintext: header 3, nonce 24, tag 16.
pub(crate) const BOX_OVERHEAD: usize = 43;

/// Bytes of the length in front of the data.
const LEN_LEN: usize = 4;

/// What a piece is, which picks its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Structural records: the metadata page table and the allocator state.
    Records,
    /// Packs and file data.
    FileData,
    /// Metadata blocks.
    MetaBlocks,
}

impl Purpose {
    fn name(self) -> &'static str {
        match self {
            Self::Records => "structural records",
            Self::FileData => "file data",
            Self::MetaBlocks => "metadata blocks",
        }
    }
}

/// The length of the box that holds `len` bytes behind `outer` clear bytes, or
/// `None` if it doesn't fit a `usize`.
pub fn sealed_len(outer: usize, len: usize) -> Option<usize> {
    let used = outer
        .checked_add(BOX_OVERHEAD + LEN_LEN)?
        .checked_add(len)?;
    let total = used.checked_next_multiple_of(BLOCK_SIZE as usize)?;
    Some(total - outer)
}

impl VolumeKeys {
    /// Seals `data` as a box to be stored behind `outer` clear bytes.
    pub fn seal(&self, purpose: Purpose, outer: usize, data: &[u8]) -> Result<Vec<u8>> {
        let len = u32::try_from(data.len()).map_err(|_| CryptError::TooLarge)?;
        let box_len = sealed_len(outer, data.len()).ok_or(CryptError::TooLarge)?;
        let mut plaintext = Vec::with_capacity(box_len - BOX_OVERHEAD);
        plaintext.extend_from_slice(&len.to_le_bytes());
        plaintext.extend_from_slice(data);
        plaintext.resize(box_len - BOX_OVERHEAD, 0);
        self.random()
            .seal(self.key_for(purpose), purpose.name(), &plaintext, &[])
    }

    /// Opens a box stored behind `outer` clear bytes and returns the data, at
    /// most `max_len` bytes. A box that doesn't authenticate or isn't padded
    /// exactly as [`seal`](Self::seal) pads is [`CryptError::Damaged`].
    pub fn open(
        &self,
        purpose: Purpose,
        outer: usize,
        boxed: &[u8],
        max_len: usize,
    ) -> Result<Vec<u8>> {
        // Refused before anything is allocated: no box of `max_len` bytes or
        // fewer is this long.
        if sealed_len(outer, max_len).is_some_and(|longest| boxed.len() > longest) {
            return Err(CryptError::TooLarge);
        }
        let plaintext = lunecrypto::aead::open(self.key_for(purpose), boxed, &[])
            .map_err(|_| CryptError::Damaged)?;
        let (len, rest) = plaintext
            .expose_secret()
            .split_first_chunk::<LEN_LEN>()
            .ok_or(CryptError::Damaged)?;
        let len = usize::try_from(u32::from_le_bytes(*len)).map_err(|_| CryptError::Damaged)?;
        let (data, padding) = rest.split_at_checked(len).ok_or(CryptError::Damaged)?;
        if sealed_len(outer, len) != Some(boxed.len()) || padding.iter().any(|&b| b != 0) {
            return Err(CryptError::Damaged);
        }
        if len > max_len {
            return Err(CryptError::TooLarge);
        }
        Ok(data.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::MasterKey;

    fn keys() -> VolumeKeys {
        VolumeKeys::derive(&MasterKey::from_bytes([1; 32]), &[2; 32]).unwrap()
    }

    /// A box with a chosen plaintext, as a writer that broke the rule would
    /// make it.
    fn boxed(keys: &VolumeKeys, plaintext: &[u8]) -> Vec<u8> {
        keys.random()
            .seal(keys.key_for(Purpose::FileData), "test", plaintext, &[])
            .unwrap()
    }

    fn plaintext(len: u32, box_len: usize) -> Vec<u8> {
        let mut p = len.to_le_bytes().to_vec();
        p.resize(box_len - BOX_OVERHEAD, 0);
        p
    }

    #[test]
    fn only_the_one_padded_form_opens() {
        let keys = keys();
        let open = |p: &[u8]| keys.open(Purpose::FileData, 0, &boxed(&keys, p), 1 << 20);
        assert_eq!(open(&plaintext(10, 4096)).unwrap(), [0; 10]);

        // Not a multiple of 4096.
        assert!(matches!(
            open(&plaintext(10, 4095)),
            Err(CryptError::Damaged)
        ));
        assert!(matches!(
            open(&plaintext(10, 100)),
            Err(CryptError::Damaged)
        ));
        // One block more than needed.
        assert!(matches!(
            open(&plaintext(10, 8192)),
            Err(CryptError::Damaged)
        ));
        // The length runs past the box.
        assert!(matches!(
            open(&plaintext(4050, 4096)),
            Err(CryptError::Damaged)
        ));
        assert!(matches!(
            open(&plaintext(u32::MAX, 4096)),
            Err(CryptError::Damaged)
        ));
        // A padding byte that isn't zero.
        let mut dirty = plaintext(10, 4096);
        *dirty.last_mut().unwrap() = 1;
        assert!(matches!(open(&dirty), Err(CryptError::Damaged)));
    }

    #[test]
    fn a_length_over_the_bound_is_refused_even_in_a_box_of_the_right_size() {
        let keys = keys();
        let sealed = keys.seal(Purpose::FileData, 0, &[7; 100]).unwrap();
        assert!(matches!(
            keys.open(Purpose::FileData, 0, &sealed, 99),
            Err(CryptError::TooLarge)
        ));
        let sealed = keys.seal(Purpose::FileData, 0, &[7; 10_000]).unwrap();
        assert!(matches!(
            keys.open(Purpose::FileData, 0, &sealed, 100),
            Err(CryptError::TooLarge)
        ));
    }
}
