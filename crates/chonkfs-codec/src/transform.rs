//! The block-transform stage between a codec and the store: sealing for
//! encrypted images slots in here without touching any codec.

use std::sync::Arc;

use chonkfs_crypt::{CryptError, Purpose, VolumeKeys, sealed_len};
use chonkfs_format::{BLOCK_SIZE, TransformId};

use crate::error::{CodecError, Result};

/// Maps compressed bytes to stored bytes and back.
///
/// A transform may grow the data: by at most [`Transform::overhead`] bytes for
/// input that is whole 4 KiB blocks, and the format reserves 4 KiB for it.
pub trait Transform: Send + Sync {
    /// The on-disk id; assigned once and never reused.
    fn id(&self) -> TransformId;

    /// Transforms compressed bytes for storing.
    fn apply(&self, data: Vec<u8>) -> Result<Vec<u8>>;

    /// Reverses [`apply`](Self::apply). Refuses to produce more than `max_len`
    /// bytes, so an untrusted extent can't make it allocate without bound.
    fn undo(&self, stored: &[u8], max_len: usize) -> Result<Vec<u8>>;

    /// The most bytes `apply` adds to input that is whole 4 KiB blocks, at
    /// most 4096.
    fn overhead(&self) -> usize;

    /// The number of bytes `apply` turns `len` bytes into.
    fn stored_len(&self, len: usize) -> usize {
        len
    }

    /// Whether `apply` can have produced `len` stored bytes. A reader that
    /// gets another length from a record calls the piece corrupt before it
    /// reads it.
    fn accepts_len(&self, _len: usize) -> bool {
        true
    }
}

/// Transform 0: no transform.
#[derive(Debug, Clone, Copy)]
pub struct Identity;

impl Transform for Identity {
    fn id(&self) -> TransformId {
        TransformId::NONE
    }

    fn apply(&self, data: Vec<u8>) -> Result<Vec<u8>> {
        Ok(data)
    }

    fn undo(&self, stored: &[u8], max_len: usize) -> Result<Vec<u8>> {
        if stored.len() > max_len {
            return Err(CodecError::TooLarge);
        }
        Ok(stored.to_vec())
    }

    fn overhead(&self) -> usize {
        0
    }
}

/// Transform 1: sealing under one of the volume's keys (FORMAT.md → Sealed
/// pieces). Stored bytes are a box padded to whole 4 KiB blocks.
#[derive(Debug, Clone)]
pub struct Sealed {
    keys: VolumeKeys,
    purpose: Purpose,
}

/// Clear bytes in front of a transform's box: none.
const OUTER: usize = 0;

impl Sealed {
    /// Sealing under `purpose`'s key of `keys`.
    pub fn new(keys: VolumeKeys, purpose: Purpose) -> Self {
        Self { keys, purpose }
    }
}

impl Transform for Sealed {
    fn id(&self) -> TransformId {
        TransformId::SEALED
    }

    fn apply(&self, data: Vec<u8>) -> Result<Vec<u8>> {
        self.keys
            .seal(self.purpose, OUTER, &data)
            .map_err(|e| CodecError::Seal(e.to_string()))
    }

    fn undo(&self, stored: &[u8], max_len: usize) -> Result<Vec<u8>> {
        self.keys
            .open(self.purpose, OUTER, stored, max_len)
            .map_err(|e| match e {
                CryptError::TooLarge => CodecError::TooLarge,
                e => CodecError::Corrupt(e.to_string()),
            })
    }

    fn overhead(&self) -> usize {
        BLOCK_SIZE as usize
    }

    fn stored_len(&self, len: usize) -> usize {
        // Longer than any piece the format allows, so a caller's bound
        // refuses it.
        sealed_len(OUTER, len).unwrap_or(usize::MAX)
    }

    fn accepts_len(&self, len: usize) -> bool {
        len != 0 && len.is_multiple_of(BLOCK_SIZE as usize)
    }
}

/// The transforms one kind of piece of one image may use, by id, and the one
/// new pieces are written with.
#[derive(Clone)]
pub struct TransformRegistry {
    transforms: Vec<Arc<dyn Transform>>,
    writer: TransformId,
}

impl TransformRegistry {
    /// An image that isn't encrypted: identity (0) only.
    pub fn builtin() -> Self {
        Self::only(Arc::new(Identity))
    }

    /// Packs and file data of an image whose store holds `keys` (`None`: not
    /// encrypted).
    pub fn for_file_data(keys: Option<&VolumeKeys>) -> Self {
        Self::for_image(keys, Purpose::FileData)
    }

    /// Metadata blocks of an image whose store holds `keys` (`None`: not
    /// encrypted).
    pub fn for_meta_blocks(keys: Option<&VolumeKeys>) -> Self {
        Self::for_image(keys, Purpose::MetaBlocks)
    }

    fn for_image(keys: Option<&VolumeKeys>, purpose: Purpose) -> Self {
        match keys {
            Some(keys) => Self::only(Arc::new(Sealed::new(keys.clone(), purpose))),
            None => Self::builtin(),
        }
    }

    fn only(transform: Arc<dyn Transform>) -> Self {
        Self {
            writer: transform.id(),
            transforms: vec![transform],
        }
    }

    /// The transform new pieces are stored with.
    pub fn writer(&self) -> Result<&dyn Transform> {
        self.get(self.writer)
    }

    /// This registry plus `extra`; a transform with the same id is replaced.
    /// For tests.
    #[must_use]
    pub fn with(mut self, extra: Arc<dyn Transform>) -> Self {
        self.transforms.retain(|t| t.id() != extra.id());
        self.transforms.push(extra);
        self
    }

    /// The transform with this id. An id this build knows but this image
    /// mustn't hold is [`CodecError::WrongTransform`], any other it doesn't
    /// have [`CodecError::UnknownTransform`].
    pub fn get(&self, id: TransformId) -> Result<&dyn Transform> {
        self.transforms
            .iter()
            .find(|t| t.id() == id)
            .map(|t| t.as_ref())
            .ok_or(match id {
                TransformId::NONE | TransformId::SEALED => CodecError::WrongTransform(id.0),
                _ => CodecError::UnknownTransform(id.0),
            })
    }
}

impl std::fmt::Debug for TransformRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.transforms.iter().map(|t| t.id().0))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use chonkfs_crypt::NewKeys;

    use super::*;

    #[test]
    fn a_registry_holds_the_one_transform_its_image_may_use() {
        let new = NewKeys::generate().unwrap();
        let sealed = TransformRegistry::for_file_data(Some(new.keys()));
        let plain = TransformRegistry::for_file_data(None);
        assert_eq!(sealed.writer().unwrap().id(), TransformId::SEALED);
        assert_eq!(plain.writer().unwrap().id(), TransformId::NONE);
        for (registry, wrong) in [(&sealed, TransformId::NONE), (&plain, TransformId::SEALED)] {
            assert_eq!(
                registry.get(wrong).map(|t| t.id()),
                Err(CodecError::WrongTransform(wrong.0))
            );
            assert_eq!(
                registry.get(TransformId(7)).map(|t| t.id()),
                Err(CodecError::UnknownTransform(7))
            );
        }
    }

    #[test]
    fn sealed_pieces_fill_whole_blocks_and_open_only_under_their_key() {
        let new = NewKeys::generate().unwrap();
        let data = Sealed::new(new.keys().clone(), Purpose::FileData);
        for (len, stored) in [(1, 4096), (65536, 69_632), (1 << 20, 1_052_672)] {
            assert_eq!(data.stored_len(len), stored);
        }
        assert_eq!(data.stored_len(16 * 1024), 20_480);
        let piece = data.apply(vec![9; 65536]).unwrap();
        assert_eq!(piece.len(), 69_632);
        assert!(data.accepts_len(piece.len()));
        assert!(!data.accepts_len(piece.len() - 1) && !data.accepts_len(0));
        assert_eq!(data.undo(&piece, 65536).unwrap(), vec![9; 65536]);
        assert_eq!(data.undo(&piece, 65535), Err(CodecError::TooLarge));

        let meta = Sealed::new(new.keys().clone(), Purpose::MetaBlocks);
        assert!(matches!(
            meta.undo(&piece, 65536),
            Err(CodecError::Corrupt(_))
        ));
        let mut flipped = piece.clone();
        flipped[100] ^= 1;
        assert!(matches!(
            data.undo(&flipped, 65536),
            Err(CodecError::Corrupt(_))
        ));
        assert!(data.undo(&piece[..4095], 65536).is_err());
        assert!(data.undo(&[], 65536).is_err());
    }
}
