//! Codec 0: bytes stored as they are.

use chonkfs_format::{CodecId, Level, MAX_PACK_RAW_LEN};

use crate::codec::Codec;
use crate::detect::Class;
use crate::error::{CodecError, Result};

/// The identity codec: the fallback when nothing compresses.
#[derive(Debug, Clone, Copy)]
pub struct Raw;

impl Codec for Raw {
    fn id(&self) -> CodecId {
        CodecId::RAW
    }

    fn name(&self) -> &'static str {
        "raw"
    }

    /// Always accepted, always last: every other codec outscores it.
    fn score(&self, _class: Class, _level: Level) -> Option<u8> {
        Some(0)
    }

    fn compress(&self, raw: &[u8], _level: Level, _class: Class) -> Result<Vec<u8>> {
        if raw.len() > MAX_PACK_RAW_LEN as usize {
            return Err(CodecError::TooLarge);
        }
        Ok(raw.to_vec())
    }

    fn decompress(&self, stored: &[u8], raw_len: usize) -> Result<Vec<u8>> {
        if raw_len > MAX_PACK_RAW_LEN as usize {
            return Err(CodecError::TooLarge);
        }
        if stored.len() != raw_len {
            return Err(CodecError::Corrupt(format!(
                "raw pack holds {} bytes, expected {raw_len}",
                stored.len()
            )));
        }
        Ok(stored.to_vec())
    }
}
