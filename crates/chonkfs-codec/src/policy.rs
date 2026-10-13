//! Which codec wins for a piece of data, and the check that it round-trips.

use chonkfs_format::{CodecId, Level};

use crate::codec::{Codec, CodecRegistry};
use crate::detect::Class;
use crate::error::{CodecError, Result};

/// The outcome of [`encode`]: the codec used and its output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Encoded {
    /// The codec that produced `bytes` (raw when nothing was smaller).
    pub codec: CodecId,
    /// The compressed bytes.
    pub bytes: Vec<u8>,
}

/// Compresses `raw` as `level` asks and proves the result decodes back.
///
/// `none` stores raw. `balanced` uses the best-scored codec for `class`. `max`
/// tries every candidate and keeps the smallest. A result that isn't smaller
/// than the input is stored raw. The chosen bytes are always decoded and
/// compared with `raw` ([`CodecError::VerifyFailed`] on any difference), so a
/// codec bug can't reach the disk as data loss.
pub fn encode(registry: &CodecRegistry, raw: &[u8], class: Class, level: Level) -> Result<Encoded> {
    let raw_codec = registry.get(CodecId::RAW)?;
    let ranked: Vec<&dyn Codec> = registry
        .ranked(class, level)
        .into_iter()
        .filter(|c| c.id() != CodecId::RAW)
        .collect();
    let candidates = match level {
        Level::Max => &ranked[..],
        Level::None | Level::Balanced => ranked.get(..1).unwrap_or(&[]),
    };

    let mut best: Option<(&dyn Codec, Vec<u8>)> = None;
    for codec in candidates {
        let bytes = codec.compress(raw, level, class)?;
        // Earlier candidates have higher scores, so a tie keeps the first.
        if bytes.len() < raw.len() && best.as_ref().is_none_or(|(_, b)| bytes.len() < b.len()) {
            best = Some((*codec, bytes));
        }
    }
    let (codec, bytes) = match best {
        Some(found) => found,
        None => (raw_codec, raw_codec.compress(raw, level, class)?),
    };

    if codec.decompress(&bytes, raw.len())? != raw {
        return Err(CodecError::VerifyFailed);
    }
    Ok(Encoded {
        codec: codec.id(),
        bytes,
    })
}
