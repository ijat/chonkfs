//! How a metadata block's stored bytes turn into its page and back
//! (FORMAT.md → Feature `compressed-meta`).
//!
//! Every path that reads stored metadata goes through [`Coding::decode`] or
//! [`Coding::read`], which enforce the bound on untrusted page tables
//! (I-META-BOUND): an entry's limits are checked before any of its bytes are
//! read, a copy is at most [`MAX_META_STORED_LEN`] bytes, and decoding
//! produces exactly one page or an error, never more.

use chonkfs_codec::{Codec, CodecError, CodecRegistry, TransformRegistry, Zstd};
use chonkfs_format::{
    BLOCK_SIZE as EXTENT_BLOCK, CodecId, MAX_META_STORED_LEN, MetaBlock, TransformId,
};
use chonkfs_store::Store;

use crate::backend::BLOCK_SIZE;
use crate::error::{MetaError, Result};

const PAGE: usize = BLOCK_SIZE as usize;

/// The codecs and transforms metadata blocks may name, and the encoder that
/// writes them.
#[derive(Debug)]
pub(crate) struct Coding {
    codecs: CodecRegistry,
    transforms: TransformRegistry,
}

impl Coding {
    /// The codings of `store`'s image: codecs raw, zstd and xz, and the one
    /// transform it may use (sealing if it is encrypted, else none).
    pub(crate) fn for_store(store: &Store) -> Self {
        Self::new(TransformRegistry::for_meta_blocks(store.keys()))
    }

    /// The codings of an image that isn't encrypted.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn builtin() -> Self {
        Self::new(TransformRegistry::builtin())
    }

    fn new(transforms: TransformRegistry) -> Self {
        Self {
            codecs: CodecRegistry::builtin(),
            transforms,
        }
    }

    /// Checks a page table entry's limits, before any of its bytes are
    /// read. `Pages::load` refuses a table with an entry that fails, and
    /// `check` runs the same function, so both accept the same tables.
    ///
    /// - every copy is at least one byte, at most a page if raw, less than
    ///   a page if compressed (a compressed copy is kept only if smaller),
    ///   at most [`MAX_META_STORED_LEN`] if transformed;
    /// - both copies have the same length;
    /// - the codec and transform are ones this build has ("needs a newer
    ///   chonkfs" otherwise), the transform is the one this image may use and
    ///   the length is one it can produce (whole 4 KiB blocks when sealed).
    pub(crate) fn check(&self, b: &MetaBlock) -> std::result::Result<(), String> {
        let max = if b.transform != TransformId::NONE {
            MAX_META_STORED_LEN
        } else if b.codec != CodecId::RAW {
            BLOCK_SIZE - 1
        } else {
            BLOCK_SIZE
        };
        if let Some(c) = b.mirror.copies.iter().find(|c| c.len == 0 || c.len > max) {
            return Err(format!(
                "a page extent of {} bytes (codec {}, transform {}: 1..={max})",
                c.len, b.codec.0, b.transform.0
            ));
        }
        let [a, z] = &b.mirror.copies;
        if a.len != z.len {
            return Err(format!(
                "copies of different lengths ({} and {})",
                a.len, z.len
            ));
        }
        self.codecs
            .get(b.codec)
            .map_err(|e| format!("{e}; needs a newer chonkfs"))?;
        let transform = self.transforms.get(b.transform).map_err(|e| match e {
            CodecError::UnknownTransform(_) => format!("{e}; needs a newer chonkfs"),
            e => e.to_string(),
        })?;
        if !transform.accepts_len(a.len as usize) {
            return Err(format!(
                "a page extent of {} bytes (transform {} stores whole 4 KiB blocks)",
                a.len, b.transform.0
            ));
        }
        Ok(())
    }

    /// Reads block `index` (either copy, checksum-verified) and decodes it.
    pub(crate) fn read(&self, store: &Store, index: u64, b: &MetaBlock) -> Result<Vec<u8>> {
        // Before reading: the limits bound what the read loads.
        let stored = self.read_stored(store, index, b)?;
        self.decode(index, b, &stored)
    }

    /// Reads block `index`'s stored bytes (either copy, checksum-verified)
    /// without decoding them, for relocation, which copies them as they
    /// are. The limits are checked first, as for [`read`](Self::read).
    pub(crate) fn read_stored(&self, store: &Store, index: u64, b: &MetaBlock) -> Result<Vec<u8>> {
        self.check(b).map_err(|detail| bad(index, detail))?;
        Ok(store.read_mirrored(&b.mirror)?)
    }

    /// Turns one copy's verified stored bytes into block `index`'s page:
    /// undo the transform, then decode with the codec to exactly one page.
    /// A raw block shorter than a page is padded with zeros.
    pub(crate) fn decode(&self, index: u64, b: &MetaBlock, stored: &[u8]) -> Result<Vec<u8>> {
        self.check(b).map_err(|detail| bad(index, detail))?;
        if stored.len() > MAX_META_STORED_LEN as usize {
            return Err(bad(index, format!("{} stored bytes", stored.len())));
        }
        let codec_err = |e: chonkfs_codec::CodecError| bad(index, e.to_string());
        let transform = self.transforms.get(b.transform).map_err(codec_err)?;
        let bytes = transform
            .undo(stored, MAX_META_STORED_LEN as usize)
            .map_err(codec_err)?;
        if b.codec == CodecId::RAW {
            if bytes.is_empty() || bytes.len() > PAGE {
                return Err(bad(index, format!("{} raw bytes", bytes.len())));
            }
            let mut page = bytes;
            page.resize(PAGE, 0);
            return Ok(page);
        }
        let page = self
            .codecs
            .get(b.codec)
            .map_err(codec_err)?
            .decompress(&bytes, PAGE)
            .map_err(codec_err)?;
        // The codec contract says exact; a page of any other size must never
        // reach redb, so hold it to that here too.
        if page.len() != PAGE {
            return Err(bad(index, format!("decoded to {} bytes", page.len())));
        }
        Ok(page)
    }

    /// Encodes a page for storing: zstd at the fast level if `compress` and
    /// that saves at least one extent block (4 KiB) after the transform, else
    /// raw; then the image's transform. The codec choice is deterministic.
    /// The bytes are too, so an image's depend only on the operations (I-DET),
    /// unless it is encrypted: sealing draws a random nonce (tests seed it).
    ///
    /// The compressed bytes are decoded and compared before use; if they
    /// don't round-trip (a codec bug) the page is stored raw, so it can only
    /// cost space, never metadata.
    pub(crate) fn encode(
        &self,
        page: &[u8],
        compress: bool,
    ) -> Result<(CodecId, TransformId, Vec<u8>)> {
        let transform = self
            .transforms
            .writer()
            .map_err(|e| MetaError::PageTable(e.to_string()))?;
        let mut out = (CodecId::RAW, page.to_vec());
        if compress {
            let raw_blocks = round_up(transform.stored_len(PAGE));
            match Zstd.compress_fast(page) {
                Ok(z) if round_up(transform.stored_len(z.len())) < raw_blocks => {
                    if Zstd
                        .decompress(&z, page.len())
                        .is_ok_and(|back| back == page)
                    {
                        out = (CodecId::ZSTD, z);
                    } else {
                        tracing::warn!("compressed metadata block didn't round-trip; stored raw");
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "metadata block compression failed; stored raw")
                }
            }
        }
        let (codec, bytes) = out;
        let stored = transform
            .apply(bytes)
            .map_err(|e| MetaError::PageTable(e.to_string()))?;
        Ok((codec, transform.id(), stored))
    }
}

/// Decodes one block as a loader would: the page-table limits check
/// (`Pages::load`'s), then the read-time decode, for a block whose two copies
/// are `stored.len()` bytes of `stored` (feature `testing`, for fuzzing).
#[cfg(feature = "testing")]
pub(crate) fn decode_block(codec: u16, transform: u16, stored: &[u8]) -> Result<Vec<u8>> {
    use chonkfs_format::{Checksum, ExtentRef, MirrorRef};

    let len = u32::try_from(stored.len())
        .map_err(|_| MetaError::PageTable(format!("{} stored bytes", stored.len())))?;
    let copy = ExtentRef {
        slice_id: 0,
        len,
        offset: 0,
        checksum: Checksum([0; 32]),
    };
    let block = MetaBlock {
        codec: CodecId(codec),
        transform: TransformId(transform),
        mirror: MirrorRef {
            copies: [copy, copy],
        },
    };
    let coding = Coding::builtin();
    coding
        .check(&block)
        .map_err(|e| MetaError::PageTable(format!("block 0: {e}")))?;
    coding.decode(0, &block, stored)
}

fn bad(index: u64, detail: String) -> MetaError {
    MetaError::BadBlock { index, detail }
}

/// `len` rounded up to whole extent blocks, which is what it occupies.
fn round_up(len: usize) -> u64 {
    (len as u64).div_ceil(EXTENT_BLOCK) * EXTENT_BLOCK
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_format::{Checksum, ExtentRef, MirrorRef};

    fn block(codec: u16, transform: u16, len: u32) -> MetaBlock {
        let e = ExtentRef {
            slice_id: 0,
            len,
            offset: 8192,
            checksum: Checksum::default(),
        };
        MetaBlock {
            codec: CodecId(codec),
            transform: TransformId(transform),
            mirror: MirrorRef { copies: [e, e] },
        }
    }

    #[test]
    fn limits_are_inclusive_where_the_format_says() {
        let c = Coding::builtin();
        for ok in [
            block(0, 0, 1),
            block(0, 0, BLOCK_SIZE),
            block(1, 0, 1),
            block(1, 0, BLOCK_SIZE - 1),
            block(2, 0, 100),
        ] {
            assert_eq!(c.check(&ok), Ok(()), "{ok:?}");
        }
        for bad in [
            block(0, 0, 0),
            block(0, 0, BLOCK_SIZE + 1),
            block(1, 0, BLOCK_SIZE),
            block(1, 1, MAX_META_STORED_LEN + 1),
        ] {
            assert!(
                c.check(&bad).unwrap_err().contains("page extent"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn encode_keeps_compression_only_when_it_saves_a_block() {
        let c = Coding::builtin();
        let text: Vec<u8> = (0..PAGE).map(|i| (i % 7) as u8).collect();
        let (codec, transform, stored) = c.encode(&text, true).unwrap();
        assert_eq!((codec, transform), (CodecId::ZSTD, TransformId::NONE));
        assert!(round_up(stored.len()) < PAGE as u64);
        assert_eq!(
            c.decode(0, &block(1, 0, stored.len() as u32), &stored)
                .unwrap(),
            text
        );
        // Deterministic.
        assert_eq!(c.encode(&text, true).unwrap().2, stored);
        // Off: raw, the page itself.
        assert_eq!(
            c.encode(&text, false).unwrap(),
            (CodecId::RAW, TransformId::NONE, text)
        );
        let noise: Vec<u8> = (0..PAGE as u64 / 32)
            .flat_map(|i| Checksum::of(&i.to_le_bytes()).0)
            .collect();
        assert_eq!(c.encode(&noise, true).unwrap().0, CodecId::RAW);
    }

    #[test]
    fn short_raw_blocks_are_padded_and_nothing_decodes_past_a_page() {
        let c = Coding::builtin();
        let page = c.decode(3, &block(0, 0, 10), &[1; 10]).unwrap();
        assert_eq!(page.len(), PAGE);
        assert!(page[..10].iter().all(|&b| b == 1) && page[10..].iter().all(|&b| b == 0));
        // Bytes longer than the entry's limit are refused, whatever the entry says.
        assert!(matches!(
            c.decode(
                3,
                &block(1, 0, 100),
                &vec![0; MAX_META_STORED_LEN as usize + 1]
            ),
            Err(MetaError::BadBlock { index: 3, .. })
        ));
    }

    #[test]
    fn a_sealed_image_seals_every_block_and_keeps_compression_only_if_it_saves_one() {
        let new = chonkfs_crypt::NewKeys::generate().unwrap();
        let c = Coding::new(TransformRegistry::for_meta_blocks(Some(new.keys())));
        let noise: Vec<u8> = (0..PAGE as u64 / 32)
            .flat_map(|i| Checksum::of(&i.to_le_bytes()).0)
            .collect();
        // Compresses to about 14,000 bytes: no block saved in the clear (raw
        // is 4 blocks), one saved once sealed (raw is 5).
        let mut tight = noise[..14_000].to_vec();
        tight.resize(PAGE, 0);
        let text: Vec<u8> = (0..PAGE).map(|i| (i % 7) as u8).collect();
        for (page, codec, len) in [
            (&noise, CodecId::RAW, 20_480),
            (&text, CodecId::ZSTD, 4096),
            (&tight, CodecId::ZSTD, 16_384),
        ] {
            let (got, transform, stored) = c.encode(page, true).unwrap();
            assert_eq!((got, transform), (codec, TransformId::SEALED));
            assert_eq!(stored.len(), len);
            let entry = block(codec.0, 1, len as u32);
            assert_eq!(c.check(&entry), Ok(()));
            assert_eq!(&c.decode(0, &entry, &stored).unwrap(), page);
        }
        assert_eq!(
            Coding::builtin().encode(&tight, true).unwrap().0,
            CodecId::RAW
        );
        assert_eq!(
            c.encode(&noise, false).unwrap().2.len(),
            MAX_META_STORED_LEN as usize
        );
        // Not whole blocks, over the limit, or in the clear.
        for bad in [
            block(0, 1, 4095),
            block(0, 1, MAX_META_STORED_LEN + 4096),
            block(0, 0, BLOCK_SIZE),
        ] {
            assert!(c.check(&bad).is_err(), "{bad:?}");
        }
        let plain = Coding::builtin();
        assert!(plain.check(&block(0, 1, 4096)).is_err());
    }
}
