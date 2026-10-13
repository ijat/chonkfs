//! The seam between file bytes and stored extents: where a codec and a block
//! transform (encryption) will plug in.
//!
//! Only "raw" (codec 0) and "no transform" (transform 0) exist in M3. Every
//! mapping still records both ids, so images written now stay readable once
//! codecs arrive, and an image written by a newer chonkfs is refused with a
//! typed error instead of being misread.

use std::borrow::Cow;

use chonkfs_format::{
    CodecId, ExtentMapping, ExtentRef, MAX_MAPPED_EXTENT_LEN, MAX_MAPPING_LEN, TransformId,
};
use chonkfs_store::Store;

use crate::error::{CoreError, Result};

/// File bytes ready to be stored, and the ids that say how to undo it.
pub(crate) struct Encoded<'a> {
    pub codec: CodecId,
    pub transform: TransformId,
    pub bytes: Cow<'a, [u8]>,
}

/// Prepares `data` (a file's bytes) for storage.
pub(crate) fn encode(data: &[u8]) -> Encoded<'_> {
    Encoded {
        codec: CodecId::RAW,
        transform: TransformId::NONE,
        bytes: Cow::Borrowed(data),
    }
}

/// Fails unless this build can decode `m`.
pub(crate) fn check_ids(m: &ExtentMapping) -> Result<()> {
    if m.transform != TransformId::NONE {
        return Err(CoreError::UnsupportedTransform(m.transform.0));
    }
    if m.codec != CodecId::RAW {
        return Err(CoreError::UnsupportedCodec(m.codec.0));
    }
    Ok(())
}

/// The first `logical_len` file bytes of `m`, given the extent's stored bytes.
///
/// A mapping can cover less than its extent holds (truncate shortens the
/// mapping and leaves the data alone); the rest is not file content.
pub(crate) fn decode(m: &ExtentMapping, mut stored: Vec<u8>) -> Result<Vec<u8>> {
    check_ids(m)?;
    let want = m.logical_len as usize;
    if stored.len() < want {
        return Err(CoreError::Corrupt(format!(
            "mapping covers {want} bytes but its extent holds {}",
            stored.len()
        )));
    }
    stored.truncate(want);
    Ok(stored)
}

/// Reads the file bytes `m` covers.
pub(crate) fn load(store: &Store, m: &ExtentMapping) -> Result<Vec<u8>> {
    // Refuse before any I/O: an unknown id says nothing about the extent.
    check_ids(m)?;
    decode(m, store.read_extent(&m.extent)?)
}

/// Writes `data` (1 to `MAX_MAPPING_LEN` file bytes) to a new extent and
/// returns the mapping that covers it. The caller owns the extent until a
/// transaction records the mapping, and must free it if that never happens.
pub(crate) fn store_block(store: &Store, data: &[u8]) -> Result<ExtentMapping> {
    // A longer mapping would be unreadable (the decoder refuses it).
    let logical_len = u32::try_from(data.len())
        .ok()
        .filter(|n| *n <= MAX_MAPPING_LEN)
        .ok_or_else(|| CoreError::Corrupt(format!("block of {} bytes", data.len())))?;
    let encoded = encode(data);
    if encoded.bytes.len() > MAX_MAPPED_EXTENT_LEN as usize {
        return Err(CoreError::Corrupt(format!(
            "block encodes to {} bytes",
            encoded.bytes.len()
        )));
    }
    let extent: ExtentRef = store.write_extent(&encoded.bytes)?;
    Ok(ExtentMapping {
        codec: encoded.codec,
        transform: encoded.transform,
        logical_len,
        extent,
    })
}

#[cfg(test)]
mod tests {
    use chonkfs_format::{Checksum, ExtentRef};

    use super::*;

    fn mapping(codec: u16, transform: u16, logical_len: u32) -> ExtentMapping {
        ExtentMapping {
            codec: CodecId(codec),
            transform: TransformId(transform),
            logical_len,
            extent: ExtentRef {
                slice_id: 0,
                len: 8,
                offset: 0,
                checksum: Checksum([0; 32]),
            },
        }
    }

    #[test]
    fn raw_decode_keeps_only_the_logical_prefix() {
        let m = mapping(0, 0, 3);
        assert_eq!(decode(&m, vec![1, 2, 3, 4, 5]).unwrap(), [1, 2, 3]);
    }

    #[test]
    fn extent_shorter_than_mapping_is_corrupt() {
        let m = mapping(0, 0, 6);
        assert!(matches!(decode(&m, vec![0; 5]), Err(CoreError::Corrupt(_))));
    }

    #[test]
    fn unknown_ids_are_typed_errors() {
        assert!(matches!(
            decode(&mapping(9, 0, 1), vec![0]),
            Err(CoreError::UnsupportedCodec(9))
        ));
        assert!(matches!(
            decode(&mapping(0, 4, 1), vec![0]),
            Err(CoreError::UnsupportedTransform(4))
        ));
    }
}
