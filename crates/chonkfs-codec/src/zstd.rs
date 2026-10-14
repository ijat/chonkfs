//! Codec 1: zstd frames, no dictionary.

use chonkfs_format::{CodecId, Level, MAX_PACK_RAW_LEN};

use crate::codec::Codec;
use crate::detect::Class;
use crate::error::{CodecError, Result};

/// Compression level for packs: they are written once in the background and
/// read many times, so the slowest practical level pays off.
const COMPRESSION_LEVEL: i32 = 19;

/// Level for [`Zstd::compress_fast`]: metadata blocks are compressed inside
/// a commit's exclusive section, where level 19 measured about 2 ms per
/// 16 KiB block and level 3 about 36 µs for nearly the same ratio
/// (DECISIONS.md → Follow-ups, D7).
pub const FAST_LEVEL: i32 = 3;

/// zstd (libzstd, statically bundled).
#[derive(Debug, Clone, Copy)]
pub struct Zstd;

impl Zstd {
    /// Compresses `raw` into one frame at [`FAST_LEVEL`], for data written
    /// on the commit path. Decodes with [`Codec::decompress`] like any other
    /// zstd stream. Deterministic for a given libzstd.
    pub fn compress_fast(&self, raw: &[u8]) -> Result<Vec<u8>> {
        if raw.len() > MAX_PACK_RAW_LEN as usize {
            return Err(CodecError::TooLarge);
        }
        zstd::bulk::compress(raw, FAST_LEVEL).map_err(|e| CodecError::Compress(e.to_string()))
    }
}

impl Codec for Zstd {
    fn id(&self) -> CodecId {
        CodecId::ZSTD
    }

    fn name(&self) -> &'static str {
        "zstd"
    }

    /// Everything but already-compressed data, and never at level `none`.
    fn score(&self, class: Class, level: Level) -> Option<u8> {
        match (class, level) {
            (_, Level::None) | (Class::Compressed, _) => None,
            _ => Some(50),
        }
    }

    fn compress(&self, raw: &[u8], _level: Level, _class: Class) -> Result<Vec<u8>> {
        if raw.len() > MAX_PACK_RAW_LEN as usize {
            return Err(CodecError::TooLarge);
        }
        // One-shot compression records the content size in the frame header.
        zstd::bulk::compress(raw, COMPRESSION_LEVEL)
            .map_err(|e| CodecError::Compress(e.to_string()))
    }

    /// Decodes into a buffer of at most `raw_len` bytes, so a frame that
    /// expands further (a decompression bomb) fails instead of allocating.
    fn decompress(&self, stored: &[u8], raw_len: usize) -> Result<Vec<u8>> {
        if raw_len > MAX_PACK_RAW_LEN as usize {
            return Err(CodecError::TooLarge);
        }
        let mut decoder =
            zstd::bulk::Decompressor::new().map_err(|e| CodecError::Corrupt(e.to_string()))?;
        let out = decoder
            .decompress(stored, raw_len)
            .map_err(|e| CodecError::Corrupt(e.to_string()))?;
        if out.len() != raw_len {
            return Err(CodecError::Corrupt(format!(
                "zstd frame decodes to {} bytes, expected {raw_len}",
                out.len()
            )));
        }
        Ok(out)
    }
}
