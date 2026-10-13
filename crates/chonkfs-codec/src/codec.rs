//! The [`Codec`] trait and its registry.

use std::sync::Arc;

use chonkfs_format::{CodecId, Level};

use crate::detect::Class;
use crate::error::{CodecError, Result};
use crate::raw::Raw;
use crate::xz::Xz;
use crate::zstd::Zstd;

/// Turns raw bytes into a compressed stream and back.
///
/// Codecs are pure functions of their input: no I/O, no hidden state. The
/// decoder is the security boundary (it reads bytes from an untrusted image),
/// so `decompress` must return **exactly** `raw_len` bytes or an error, and
/// must never allocate more than `raw_len` plus its own fixed state.
pub trait Codec: Send + Sync {
    /// The on-disk id; assigned once and never reused.
    fn id(&self) -> CodecId;

    /// Short name for diagnostics.
    fn name(&self) -> &'static str;

    /// How much this codec wants to handle data of `class` at `level`: higher
    /// is preferred, `None` means don't use it.
    fn score(&self, class: Class, level: Level) -> Option<u8>;

    /// Compresses `raw`. `class` lets a codec pick a filter (an executable
    /// filter for machine code).
    fn compress(&self, raw: &[u8], level: Level, class: Class) -> Result<Vec<u8>>;

    /// Decompresses `stored` to exactly `raw_len` bytes. Rejects `raw_len`
    /// above the pack limit with [`CodecError::TooLarge`] before allocating.
    fn decompress(&self, stored: &[u8], raw_len: usize) -> Result<Vec<u8>>;
}

/// The codecs a build knows, by id.
#[derive(Clone)]
pub struct CodecRegistry {
    codecs: Vec<Arc<dyn Codec>>,
}

impl CodecRegistry {
    /// raw (0), zstd (1) and xz (2).
    pub fn builtin() -> Self {
        Self {
            codecs: vec![Arc::new(Raw), Arc::new(Zstd), Arc::new(Xz)],
        }
    }

    /// This registry plus `extra`; a codec with the same id is replaced. For
    /// tests (a deliberately broken codec); production code uses [`builtin`](Self::builtin).
    #[must_use]
    pub fn with(mut self, extra: Arc<dyn Codec>) -> Self {
        self.codecs.retain(|c| c.id() != extra.id());
        self.codecs.push(extra);
        self
    }

    /// The codec with this id, or [`CodecError::UnknownCodec`].
    pub fn get(&self, id: CodecId) -> Result<&dyn Codec> {
        self.codecs
            .iter()
            .find(|c| c.id() == id)
            .map(|c| c.as_ref())
            .ok_or(CodecError::UnknownCodec(id.0))
    }

    /// The codecs that accept `class` at `level`, best score first, ties by
    /// ascending id so the order is deterministic.
    pub fn ranked(&self, class: Class, level: Level) -> Vec<&dyn Codec> {
        let mut scored: Vec<(u8, &dyn Codec)> = self
            .codecs
            .iter()
            .filter_map(|c| Some((c.score(class, level)?, c.as_ref())))
            .collect();
        scored.sort_by_key(|(score, c)| (std::cmp::Reverse(*score), c.id().0));
        scored.into_iter().map(|(_, c)| c).collect()
    }
}

impl std::fmt::Debug for CodecRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.codecs.iter().map(|c| c.name()))
            .finish()
    }
}
