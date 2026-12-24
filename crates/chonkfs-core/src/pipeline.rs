//! The seam between file bytes and stored extents: where codecs and block
//! transforms (encryption) plug in.
//!
//! [`Pipeline`] owns the codec and transform registries of one image. Kind-1
//! (direct) mappings are raw only: one block per extent, passed through the
//! image's transform. Packs (feature `packed`): extent bytes, checksum
//! verified, then the transform undone, then the codec decoded to exactly
//! `raw_len` bytes. An id this build doesn't know, or a transform the image
//! mustn't use, is refused before any I/O, so an image written by a newer
//! chonkfs is never misread and a clear piece on an encrypted image is never
//! believed.

use std::borrow::Cow;

use chonkfs_codec::{CodecRegistry, Transform, TransformRegistry, recovery};
use chonkfs_format::{
    CodecId, ExtentMapping, ExtentRef, MAX_MAPPED_EXTENT_LEN, MAX_MAPPING_LEN, MAX_PACK_STORED_LEN,
    PackRecord, RecoveryRecord, TransformId,
};
use chonkfs_store::{ExtentRead, Store};

use crate::error::{CoreError, Result};

/// The codecs and transforms an image's pieces are read and written with.
#[derive(Debug, Clone)]
pub(crate) struct Pipeline {
    codecs: CodecRegistry,
    transforms: TransformRegistry,
}

impl Pipeline {
    /// The registries of `store`'s image: raw, zstd and xz, and sealing under
    /// the file-data key if it is encrypted, else no transform.
    pub(crate) fn for_store(store: &Store) -> Self {
        Self::new(
            CodecRegistry::builtin(),
            TransformRegistry::for_file_data(store.keys()),
        )
    }

    /// The registries of an image that isn't encrypted.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn builtin() -> Self {
        Self::new(CodecRegistry::builtin(), TransformRegistry::builtin())
    }

    pub(crate) fn new(codecs: CodecRegistry, transforms: TransformRegistry) -> Self {
        Self { codecs, transforms }
    }

    /// The codecs packs are encoded and decoded with.
    pub(crate) fn codecs(&self) -> &CodecRegistry {
        &self.codecs
    }

    /// The block transforms packs pass through.
    pub(crate) fn transforms(&self) -> &TransformRegistry {
        &self.transforms
    }

    /// Fails with a typed error unless this build knows the pack's codec and
    /// transform, the image may use that transform, and it can have produced
    /// the extent's length. Touches no extent.
    pub(crate) fn check_pack_ids(&self, pack: &PackRecord) -> Result<()> {
        let transform = self.transforms.get(pack.transform)?;
        self.codecs.get(pack.codec)?;
        check_len(transform, &pack.extent)
    }

    /// Fails unless this build can decode `m`, as
    /// [`check_pack_ids`](Self::check_pack_ids) does for a pack.
    pub(crate) fn check_ids(&self, m: &ExtentMapping) -> Result<()> {
        let transform = self.transforms.get(m.transform)?;
        if m.codec != CodecId::RAW {
            return Err(CoreError::UnsupportedCodec(m.codec.0));
        }
        check_len(transform, &m.extent)
    }

    /// Whether `m`'s extent is long enough to hold the bytes it covers. False
    /// too for a mapping [`check_ids`](Self::check_ids) refuses.
    pub(crate) fn holds(&self, m: &ExtentMapping) -> bool {
        self.transforms
            .get(m.transform)
            .is_ok_and(|t| t.stored_len(m.logical_len as usize) <= m.extent.len as usize)
    }

    /// The first `logical_len` file bytes of `m`, given the extent's stored
    /// bytes.
    ///
    /// A mapping can cover less than its extent holds (truncate shortens the
    /// mapping and leaves the data alone); the rest is not file content.
    pub(crate) fn decode(&self, m: &ExtentMapping, stored: Vec<u8>) -> Result<Vec<u8>> {
        self.check_ids(m)?;
        let mut bytes = if m.transform == TransformId::NONE {
            // The identity: the stored bytes are the file's, not copied.
            stored
        } else {
            self.transforms
                .get(m.transform)?
                .undo(&stored, MAX_MAPPING_LEN as usize)
                .map_err(|e| CoreError::Corrupt(format!("block: {e}")))?
        };
        let want = m.logical_len as usize;
        if bytes.len() < want {
            return Err(CoreError::Corrupt(format!(
                "mapping covers {want} bytes but its extent holds {}",
                bytes.len()
            )));
        }
        bytes.truncate(want);
        Ok(bytes)
    }

    /// Reads the file bytes `m` covers.
    pub(crate) fn load(&self, store: &Store, m: &ExtentMapping) -> Result<Vec<u8>> {
        // Refuse before any I/O: an unknown id says nothing about the extent.
        self.check_ids(m)?;
        self.decode(m, store.read_extent(&m.extent)?)
    }

    /// Writes `data` (1 to `MAX_MAPPING_LEN` file bytes) to a new extent and
    /// returns the mapping that covers it. The caller owns the extent until a
    /// transaction records the mapping, and must free it if that never happens.
    pub(crate) fn store_block(&self, store: &Store, data: &[u8]) -> Result<ExtentMapping> {
        // A longer mapping would be unreadable (the decoder refuses it).
        let logical_len = u32::try_from(data.len())
            .ok()
            .filter(|n| *n <= MAX_MAPPING_LEN)
            .ok_or_else(|| CoreError::Corrupt(format!("block of {} bytes", data.len())))?;
        let transform = self.transforms.writer()?;
        let stored = if transform.id() == TransformId::NONE {
            Cow::Borrowed(data)
        } else {
            Cow::Owned(
                transform
                    .apply(data.to_vec())
                    .map_err(|e| CoreError::Corrupt(format!("block: {e}")))?,
            )
        };
        if stored.len() > MAX_MAPPED_EXTENT_LEN as usize {
            return Err(CoreError::Corrupt(format!(
                "block encodes to {} bytes",
                stored.len()
            )));
        }
        let extent: ExtentRef = store.write_extent(&stored)?;
        Ok(ExtentMapping {
            codec: CodecId::RAW,
            transform: transform.id(),
            logical_len,
            extent,
        })
    }

    /// The `raw_len` bytes a pack holds: extent (checksum verified), transform
    /// undone, codec decoded.
    ///
    /// Reads at most `MAX_PACK_STORED_LEN` bytes and decodes at most
    /// `raw_len` ≤ `MAX_PACK_RAW_LEN` (both caps are enforced by the record
    /// decoder and again by the codecs), whatever the image claims.
    pub(crate) fn decode_pack(&self, store: &Store, pack: &PackRecord) -> Result<Vec<u8>> {
        // Before any I/O: an unknown id says nothing about the extent.
        self.check_pack_ids(pack)?;
        let stored = store.read_extent(&pack.extent)?;
        self.decode_stored(pack, &stored)
    }

    /// Like [`decode_pack`](Self::decode_pack), but a pack whose extent
    /// doesn't verify is rebuilt from its recovery row when it can be (the
    /// reader's self-heal); [`Decoded::healed`] says which happened.
    ///
    /// The pack is read once (`read_extent_or_blocks`; after a read error,
    /// block by block once more): a verified extent costs exactly what
    /// `decode_pack` costs, and `row` isn't called. A damaged one costs at most its parity extent on top (`row.parity`, at
    /// most `MAX_PACK_STORED_LEN` by the row decoder's limits and
    /// bounds-checked before it is read), so the stored bytes loaded and
    /// hashed stay at most `2 × MAX_PACK_STORED_LEN`. `row` gives the
    /// snapshot's row for the pack, `None` if there is none or it can't be
    /// read. Any failure to rebuild (no row, a row that doesn't bind to this
    /// extent, parity refused, too much damage) returns the read's own error
    /// unchanged: a pack relocated under a stale snapshot must still fail
    /// with `CorruptExtent`, which the reader retries on a fresh one.
    pub(crate) fn decode_pack_healing(
        &self,
        store: &Store,
        pack: &PackRecord,
        row: impl FnOnce() -> Option<RecoveryRecord>,
    ) -> Result<Decoded> {
        let (stored, healed) = self.read_pack_healing(store, pack, row)?;
        Ok(Decoded {
            raw: self.decode_stored(pack, &stored)?,
            healed,
        })
    }

    /// The read of [`decode_pack_healing`](Self::decode_pack_healing): the
    /// pack's stored bytes, and whether they had to be rebuilt.
    fn read_pack_healing(
        &self,
        store: &Store,
        pack: &PackRecord,
        row: impl FnOnce() -> Option<RecoveryRecord>,
    ) -> Result<(Vec<u8>, bool)> {
        self.check_pack_ids(pack)?;
        match store.read_extent_or_blocks(&pack.extent)? {
            ExtentRead::Verified(stored) => Ok((stored, false)),
            ExtentRead::Damaged { blocks, error } => match rebuild(store, pack, &blocks, row) {
                Some(stored) => Ok((stored, true)),
                None => Err(error.into()),
            },
        }
    }

    /// The codec's output for a pack, for storing it again under another
    /// transform, and whether the pack had to be rebuilt from `row`. Decodes
    /// it too, so a pack no reader could use fails here.
    pub(crate) fn load_codec_bytes(
        &self,
        store: &Store,
        pack: &PackRecord,
        row: Option<&RecoveryRecord>,
    ) -> Result<(Vec<u8>, bool)> {
        let (stored, healed) = self.read_pack_healing(store, pack, || row.cloned())?;
        let transform = self.transforms.get(pack.transform)?;
        let bytes = transform.undo(&stored, MAX_PACK_STORED_LEN as usize)?;
        let codec = self.codecs.get(pack.codec)?;
        codec.decompress(&bytes, pack.raw_len as usize)?;
        Ok((bytes, healed))
    }

    /// The half of [`decode_pack`](Self::decode_pack) after the read: the
    /// transform undone on the extent's `stored` bytes, then the codec
    /// decoded to `raw_len` bytes. Split out so tests can feed it bytes
    /// without an extent.
    pub(crate) fn decode_stored(&self, pack: &PackRecord, stored: &[u8]) -> Result<Vec<u8>> {
        let transform = self.transforms.get(pack.transform)?;
        let codec = self.codecs.get(pack.codec)?;
        let compressed = transform.undo(stored, MAX_PACK_STORED_LEN as usize)?;
        Ok(codec.decompress(&compressed, pack.raw_len as usize)?)
    }
}

/// A decoded pack, and whether its stored bytes had to be rebuilt.
pub(crate) struct Decoded {
    /// The pack's `raw_len` bytes.
    pub raw: Vec<u8>,
    /// The extent didn't verify and was rebuilt from its recovery row.
    pub healed: bool,
}

/// The stored bytes of `pack` rebuilt from its damaged `blocks` and the row
/// `row` gives, or `None` (with the reason at debug level) if they can't be.
fn rebuild(
    store: &Store,
    pack: &PackRecord,
    blocks: &[Option<Vec<u8>>],
    row: impl FnOnce() -> Option<RecoveryRecord>,
) -> Option<Vec<u8>> {
    let Some(row) = row() else {
        tracing::debug!(
            offset = pack.extent.offset,
            "damaged pack has no recovery row"
        );
        return None;
    };
    if !row.binds(&pack.extent) {
        tracing::debug!(
            offset = pack.extent.offset,
            "damaged pack's recovery row is stale"
        );
        return None;
    }
    let parity = store
        .read_extent_blocks(&row.parity)
        .inspect_err(|e| {
            tracing::debug!(offset = pack.extent.offset, error = %e, "parity extent refused");
        })
        .ok()?;
    recovery::reconstruct(blocks, &parity, &row.hashes, &pack.extent)
        .inspect_err(|e| {
            tracing::debug!(offset = pack.extent.offset, error = %e, "pack can't be rebuilt");
        })
        .ok()
}

/// Fails for a stored length `transform` can't have produced.
fn check_len(transform: &dyn Transform, extent: &ExtentRef) -> Result<()> {
    if transform.accepts_len(extent.len as usize) {
        return Ok(());
    }
    Err(CoreError::Corrupt(format!(
        "a stored piece of {} bytes under transform {}, which writes whole 4 KiB blocks",
        extent.len,
        transform.id().0
    )))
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
        assert_eq!(
            Pipeline::builtin().decode(&m, vec![1, 2, 3, 4, 5]).unwrap(),
            [1, 2, 3]
        );
    }

    #[test]
    fn extent_shorter_than_mapping_is_corrupt() {
        let m = mapping(0, 0, 6);
        assert!(matches!(
            Pipeline::builtin().decode(&m, vec![0; 5]),
            Err(CoreError::Corrupt(_))
        ));
    }

    mod packs {
        use std::sync::Arc;

        use chonkfs_codec::{Codec, CodecError, Transform};
        use chonkfs_format::Level;
        use chonkfs_store::testing::SimDisk;
        use chonkfs_store::{CreateOptions, Store};

        use super::*;

        fn store() -> Store {
            Store::create(SimDisk::new(), CreateOptions::default()).unwrap()
        }

        /// A pack record for `raw` stored through `codec` and no transform.
        fn pack(store: &Store, id: CodecId, raw: &[u8]) -> PackRecord {
            let codec = CodecRegistry::builtin();
            let stored = codec
                .get(id)
                .unwrap()
                .compress(raw, Level::Balanced, chonkfs_codec::Class::Binary)
                .unwrap();
            PackRecord {
                extent: store.write_extent(&stored).unwrap(),
                codec: id,
                transform: TransformId::NONE,
                raw_len: raw.len() as u32,
                live_bytes: raw.len() as u32,
            }
        }

        #[test]
        fn a_pack_decodes_through_every_builtin_codec() {
            let store = store();
            let raw: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
            for id in [CodecId::RAW, CodecId::ZSTD, CodecId::XZ] {
                let rec = pack(&store, id, &raw);
                assert_eq!(Pipeline::builtin().decode_pack(&store, &rec).unwrap(), raw);
            }
        }

        #[test]
        fn unknown_ids_are_refused_before_any_io() {
            let (disk, store) = {
                let disk = SimDisk::new();
                (
                    disk.clone(),
                    Store::create(disk, CreateOptions::default()).unwrap(),
                )
            };
            let rec = pack(&store, CodecId::ZSTD, &[7; 5000]);
            let before = disk.read_bytes();
            for (bad, want_codec) in [
                (
                    PackRecord {
                        codec: CodecId(9),
                        ..rec
                    },
                    true,
                ),
                (
                    PackRecord {
                        transform: TransformId(4),
                        ..rec
                    },
                    false,
                ),
            ] {
                let err = Pipeline::builtin().decode_pack(&store, &bad).unwrap_err();
                match (err, want_codec) {
                    (CoreError::UnsupportedCodec(9), true)
                    | (CoreError::UnsupportedTransform(4), false) => {}
                    (other, _) => panic!("{other:?}"),
                }
            }
            assert_eq!(disk.read_bytes(), before, "no extent byte read");
        }

        #[test]
        fn a_wrong_raw_len_and_a_flipped_byte_are_corrupt() {
            let store = store();
            let rec = pack(&store, CodecId::ZSTD, &[7; 5000]);
            let short = PackRecord {
                raw_len: 4999,
                ..rec
            };
            let long = PackRecord {
                raw_len: 5001,
                ..rec
            };
            for bad in [short, long] {
                assert!(matches!(
                    Pipeline::builtin().decode_pack(&store, &bad),
                    Err(CoreError::Corrupt(_))
                ));
            }
            let mut wrong_sum = rec;
            wrong_sum.extent.checksum.0[0] ^= 1;
            assert!(matches!(
                Pipeline::builtin().decode_pack(&store, &wrong_sum),
                Err(CoreError::Store(_))
            ));
        }

        /// A transform that adds one byte, to see the stage run in order.
        struct Plus1;

        impl Transform for Plus1 {
            fn id(&self) -> TransformId {
                TransformId(7)
            }

            fn apply(&self, data: Vec<u8>) -> chonkfs_codec::Result<Vec<u8>> {
                Ok(data.into_iter().map(|b| b.wrapping_add(1)).collect())
            }

            fn undo(&self, stored: &[u8], max_len: usize) -> chonkfs_codec::Result<Vec<u8>> {
                if stored.len() > max_len {
                    return Err(CodecError::TooLarge);
                }
                Ok(stored.iter().map(|b| b.wrapping_sub(1)).collect())
            }

            fn overhead(&self) -> usize {
                0
            }
        }

        #[test]
        fn a_registered_transform_is_undone_before_the_codec_runs() {
            let store = store();
            let raw = vec![42u8; 3000];
            let compressed = Arc::new(chonkfs_codec::Zstd)
                .compress(&raw, Level::Balanced, chonkfs_codec::Class::Binary)
                .unwrap();
            let stored = Plus1.apply(compressed).unwrap();
            let rec = PackRecord {
                extent: store.write_extent(&stored).unwrap(),
                codec: CodecId::ZSTD,
                transform: TransformId(7),
                raw_len: 3000,
                live_bytes: 3000,
            };
            let with = Pipeline::new(
                CodecRegistry::builtin(),
                TransformRegistry::builtin().with(Arc::new(Plus1)),
            );
            assert_eq!(with.decode_pack(&store, &rec).unwrap(), raw);
            assert!(matches!(
                Pipeline::builtin().decode_pack(&store, &rec),
                Err(CoreError::UnsupportedTransform(7))
            ));
        }
    }

    #[test]
    fn unknown_ids_are_typed_errors() {
        let plain = Pipeline::builtin();
        assert!(matches!(
            plain.decode(&mapping(9, 0, 1), vec![0]),
            Err(CoreError::UnsupportedCodec(9))
        ));
        assert!(matches!(
            plain.decode(&mapping(0, 4, 1), vec![0]),
            Err(CoreError::UnsupportedTransform(4))
        ));
        // A sealed piece on an image that isn't encrypted is damage, not a
        // newer format.
        assert!(matches!(
            plain.decode(&mapping(0, 1, 1), vec![0]),
            Err(CoreError::Corrupt(_))
        ));
    }
}
