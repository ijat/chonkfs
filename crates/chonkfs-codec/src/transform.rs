//! The block-transform stage between a codec and the store (encryption slots
//! in here later without touching any codec).

use std::sync::Arc;

use chonkfs_format::TransformId;

use crate::error::{CodecError, Result};

/// Maps compressed bytes to stored bytes and back.
///
/// A transform may grow the data by at most [`Transform::overhead`] bytes (a
/// nonce and tag, later); the format reserves 4 KiB for it.
pub trait Transform: Send + Sync {
    /// The on-disk id; assigned once and never reused.
    fn id(&self) -> TransformId;

    /// Transforms compressed bytes for storing.
    fn apply(&self, data: Vec<u8>) -> Result<Vec<u8>>;

    /// Reverses [`apply`](Self::apply). Refuses to produce more than `max_len`
    /// bytes, so an untrusted extent can't make it allocate without bound.
    fn undo(&self, stored: &[u8], max_len: usize) -> Result<Vec<u8>>;

    /// The most bytes `apply` adds, at most 4096.
    fn overhead(&self) -> usize;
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

/// The transforms a build knows, by id.
#[derive(Clone)]
pub struct TransformRegistry {
    transforms: Vec<Arc<dyn Transform>>,
}

impl TransformRegistry {
    /// Identity (0) only.
    pub fn builtin() -> Self {
        Self {
            transforms: vec![Arc::new(Identity)],
        }
    }

    /// This registry plus `extra`; a transform with the same id is replaced.
    /// For tests; encryption registers itself here later.
    #[must_use]
    pub fn with(mut self, extra: Arc<dyn Transform>) -> Self {
        self.transforms.retain(|t| t.id() != extra.id());
        self.transforms.push(extra);
        self
    }

    /// The transform with this id, or [`CodecError::UnknownTransform`].
    pub fn get(&self, id: TransformId) -> Result<&dyn Transform> {
        self.transforms
            .iter()
            .find(|t| t.id() == id)
            .map(|t| t.as_ref())
            .ok_or(CodecError::UnknownTransform(id.0))
    }
}

impl std::fmt::Debug for TransformRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.transforms.iter().map(|t| t.id().0))
            .finish()
    }
}
