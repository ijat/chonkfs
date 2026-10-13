//! Records of the `packed` feature: chunks, packs and their limits
//! (FORMAT.md → Feature `packed`).
//!
//! A kind-2 extent mapping names a *chunk* by the BLAKE3 of its bytes; the
//! chunk row says where inside which *pack* those bytes sit; the pack row
//! points at one extent holding one compressed frame. Every decoder here
//! refuses out-of-cap values, so a crafted image can't make a reader allocate
//! or decode more than the caps allow.

use crate::error::Result;
use crate::extent::ExtentRef;
use crate::fs::{CodecId, TransformId};
use crate::wire::{Reader, Writer};

/// [`ChunkId`] → [`ChunkRecord`]. Exists only in images with the `packed` feature.
pub const CHUNK_TABLE: &str = "fs.chunk";
/// Pack id key → [`PackRecord`]. Exists only in images with the `packed` feature.
pub const PACK_TABLE: &str = "fs.pack";
/// Row of the `fs.super` table with the next pack id to hand out. Monotonic;
/// ids are never reused, so a stale chunk row can never name a different pack.
pub const NEXT_PACK_KEY: &str = "next_pack";
/// The first pack id (0 is never a pack).
pub const FIRST_PACK_ID: u64 = 1;

/// The most raw (decompressed) bytes one pack may hold.
///
/// Bounds what a reader decodes per chunk, whatever an image claims; a larger
/// pack needs an `incompat` feature bit.
pub const MAX_PACK_RAW_LEN: u32 = 1 << 20;
/// The most stored bytes a pack's extent may hold: [`MAX_PACK_RAW_LEN`] plus
/// 4 KiB of room for a block transform's overhead (as for direct mappings).
pub const MAX_PACK_STORED_LEN: u32 = MAX_PACK_RAW_LEN + 4096;
/// Within one file, consecutive kind-2 mappings start at least this many bytes
/// apart. Together with the pack caps this bounds the packs a read can meet.
pub const MIN_CHUNK_MAPPING_SPACING: u64 = 256 << 10;
/// The most memory an xz decoder may use for one pack. Writers cap the xz
/// dictionary so a valid stream stays far below it.
pub const MAX_XZ_DECODER_MEMORY: u64 = 4 << 20;

/// BLAKE3-256 of a chunk's bytes: the key of its [`ChunkRecord`].
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ChunkId(pub [u8; 32]);

impl ChunkId {
    /// Hashes a chunk's bytes.
    pub fn of(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }
}

impl std::fmt::Debug for ChunkId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The first 8 bytes are plenty to tell ids apart in logs.
        for b in &self.0[..8] {
            write!(f, "{b:02x}")?;
        }
        f.write_str("…")
    }
}

/// Checks `skip + len ≤ MAX_PACK_RAW_LEN` without overflow.
pub(crate) fn within_pack(skip: u32, len: u32) -> bool {
    skip.checked_add(len)
        .is_some_and(|end| end <= MAX_PACK_RAW_LEN)
}

/// The value of an `fs.pack` row: one extent holding `transform(codec(raw))`,
/// where `raw` is `raw_len` bytes (the live chunks back to back, plus the
/// bytes of chunks that died until the pack is repacked).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackRecord {
    /// Where the stored bytes are; `1..=MAX_PACK_STORED_LEN` of them.
    pub extent: ExtentRef,
    /// How `raw` was compressed.
    pub codec: CodecId,
    /// Transform applied to the compressed bytes.
    pub transform: TransformId,
    /// Decompressed length, `1..=MAX_PACK_RAW_LEN`.
    pub raw_len: u32,
    /// Bytes of `raw` that live chunks use, `1..=raw_len`.
    pub live_bytes: u32,
}

impl PackRecord {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = ExtentRef::ENCODED_LEN + 2 + 2 + 4 + 4;

    /// Serialises the record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        self.extent.encode(&mut w);
        w.u16(self.codec.0);
        w.u16(self.transform.0);
        w.u32(self.raw_len);
        w.u32(self.live_bytes);
        w.into_inner()
    }

    /// Parses a record; bytes after it are ignored. Codec and transform ids
    /// decode whatever they are; the reader refuses unknown ones at use.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf, "pack record");
        let extent = ExtentRef::decode(&mut r)?;
        if !(1..=MAX_PACK_STORED_LEN).contains(&extent.len) {
            return Err(r.invalid(format!(
                "extent of {} bytes outside 1..={MAX_PACK_STORED_LEN}",
                extent.len
            )));
        }
        let codec = CodecId(r.u16()?);
        let transform = TransformId(r.u16()?);
        let raw_len = r.u32()?;
        if !(1..=MAX_PACK_RAW_LEN).contains(&raw_len) {
            return Err(r.invalid(format!(
                "raw length {raw_len} outside 1..={MAX_PACK_RAW_LEN}"
            )));
        }
        let live_bytes = r.u32()?;
        if !(1..=raw_len).contains(&live_bytes) {
            return Err(r.invalid(format!("live bytes {live_bytes} outside 1..={raw_len}")));
        }
        Ok(Self {
            extent,
            codec,
            transform,
            raw_len,
            live_bytes,
        })
    }
}

/// The value of an `fs.chunk` row: where a chunk's bytes sit inside a pack's
/// raw bytes, and how many kind-2 mappings name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkRecord {
    /// The pack holding the chunk; at least [`FIRST_PACK_ID`].
    pub pack: u64,
    /// Offset of the chunk inside the pack's raw bytes.
    pub skip: u32,
    /// Length of the chunk, at least 1; `skip + len ≤ MAX_PACK_RAW_LEN`.
    pub len: u32,
    /// Number of kind-2 mappings naming this chunk, at least 1.
    pub refcount: u64,
}

impl ChunkRecord {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = 8 + 4 + 4 + 8;

    /// Serialises the record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.pack);
        w.u32(self.skip);
        w.u32(self.len);
        w.u64(self.refcount);
        w.into_inner()
    }

    /// Parses a record; bytes after it are ignored.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf, "chunk record");
        let pack = r.u64()?;
        if pack < FIRST_PACK_ID {
            return Err(r.invalid(format!("pack id {pack} below {FIRST_PACK_ID}")));
        }
        let skip = r.u32()?;
        let len = r.u32()?;
        if len == 0 {
            return Err(r.invalid("empty chunk"));
        }
        if !within_pack(skip, len) {
            return Err(r.invalid(format!(
                "chunk bytes {skip}+{len} beyond the pack limit {MAX_PACK_RAW_LEN}"
            )));
        }
        let refcount = r.u64()?;
        if refcount == 0 {
            return Err(r.invalid("reference count 0"));
        }
        Ok(Self {
            pack,
            skip,
            len,
            refcount,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::FormatError;
    use crate::extent::Checksum;
    use proptest::prelude::*;

    fn sample_extent(len: u32) -> ExtentRef {
        ExtentRef {
            slice_id: 0,
            len,
            offset: 8192,
            checksum: Checksum::of(b"pack"),
        }
    }

    fn sample_pack() -> PackRecord {
        PackRecord {
            extent: sample_extent(4000),
            codec: CodecId::ZSTD,
            transform: TransformId::NONE,
            raw_len: 300_000,
            live_bytes: 200_000,
        }
    }

    fn sample_chunk() -> ChunkRecord {
        ChunkRecord {
            pack: 7,
            skip: 4096,
            len: 65536,
            refcount: 3,
        }
    }

    fn is_invalid<T: std::fmt::Debug>(r: Result<T>) -> bool {
        matches!(r, Err(FormatError::Invalid { .. }))
    }

    #[test]
    fn ids_and_names_are_pinned_forever() {
        assert_eq!(CHUNK_TABLE, "fs.chunk");
        assert_eq!(PACK_TABLE, "fs.pack");
        assert_eq!(NEXT_PACK_KEY, "next_pack");
        assert_eq!(FIRST_PACK_ID, 1);
        assert_eq!(MAX_PACK_RAW_LEN, 1_048_576);
        assert_eq!(MAX_PACK_STORED_LEN, 1_052_672);
        assert_eq!(MIN_CHUNK_MAPPING_SPACING, 262_144);
        assert_eq!(MAX_XZ_DECODER_MEMORY, 4_194_304);
    }

    #[test]
    fn chunk_id_is_blake3_of_the_bytes() {
        assert_eq!(ChunkId::of(b"abc").0, *blake3::hash(b"abc").as_bytes());
        assert_eq!(format!("{:?}", ChunkId::of(b"abc")).chars().count(), 17);
    }

    #[test]
    fn pack_record_layout() {
        let b = sample_pack().encode();
        assert_eq!(b.len(), PackRecord::ENCODED_LEN);
        assert_eq!(PackRecord::ENCODED_LEN, 60);
        assert_eq!(&b[4..8], &4000u32.to_le_bytes()); // extent.len
        assert_eq!(&b[48..50], &1u16.to_le_bytes()); // codec
        assert_eq!(&b[50..52], &0u16.to_le_bytes()); // transform
        assert_eq!(&b[52..56], &300_000u32.to_le_bytes());
        assert_eq!(&b[56..60], &200_000u32.to_le_bytes());
        assert_eq!(PackRecord::decode(&b).unwrap(), sample_pack());
    }

    #[test]
    fn chunk_record_layout() {
        let b = sample_chunk().encode();
        assert_eq!(b.len(), ChunkRecord::ENCODED_LEN);
        assert_eq!(ChunkRecord::ENCODED_LEN, 24);
        assert_eq!(&b[0..8], &7u64.to_le_bytes());
        assert_eq!(&b[8..12], &4096u32.to_le_bytes());
        assert_eq!(&b[12..16], &65536u32.to_le_bytes());
        assert_eq!(&b[16..24], &3u64.to_le_bytes());
        assert_eq!(ChunkRecord::decode(&b).unwrap(), sample_chunk());
    }

    #[test]
    fn records_ignore_trailing_bytes() {
        let mut b = sample_pack().encode();
        b.extend_from_slice(b"future");
        assert_eq!(PackRecord::decode(&b).unwrap(), sample_pack());
        let mut b = sample_chunk().encode();
        b.extend_from_slice(b"future");
        assert_eq!(ChunkRecord::decode(&b).unwrap(), sample_chunk());
    }

    #[test]
    fn records_reject_truncation_at_every_length() {
        let good = sample_pack().encode();
        for len in 0..good.len() {
            assert!(matches!(
                PackRecord::decode(&good[..len]),
                Err(FormatError::Truncated { .. })
            ));
        }
        let good = sample_chunk().encode();
        for len in 0..good.len() {
            assert!(matches!(
                ChunkRecord::decode(&good[..len]),
                Err(FormatError::Truncated { .. })
            ));
        }
    }

    #[test]
    fn pack_record_limits() {
        let at = |len: u32, raw_len: u32, live_bytes: u32| PackRecord {
            extent: sample_extent(len),
            raw_len,
            live_bytes,
            ..sample_pack()
        };
        for ok in [
            at(1, 1, 1),
            at(MAX_PACK_STORED_LEN, MAX_PACK_RAW_LEN, MAX_PACK_RAW_LEN),
            at(10, 100, 1),
        ] {
            assert_eq!(PackRecord::decode(&ok.encode()).unwrap(), ok);
        }
        for bad in [
            at(0, 100, 50),
            at(MAX_PACK_STORED_LEN + 1, 100, 50),
            at(u32::MAX, 100, 50),
            at(10, 0, 0),
            at(10, MAX_PACK_RAW_LEN + 1, 50),
            at(10, u32::MAX, 50),
            at(10, 100, 0),
            at(10, 100, 101),
            at(10, 100, u32::MAX),
        ] {
            assert!(is_invalid(PackRecord::decode(&bad.encode())), "{bad:?}");
        }
    }

    #[test]
    fn pack_record_decodes_unknown_codec_and_transform_ids() {
        let p = PackRecord {
            codec: CodecId(60000),
            transform: TransformId(9),
            ..sample_pack()
        };
        assert_eq!(PackRecord::decode(&p.encode()).unwrap(), p);
    }

    #[test]
    fn chunk_record_limits() {
        let at = |pack: u64, skip: u32, len: u32, refcount: u64| ChunkRecord {
            pack,
            skip,
            len,
            refcount,
        };
        for ok in [
            at(1, 0, 1, 1),
            at(u64::MAX, 0, MAX_PACK_RAW_LEN, u64::MAX),
            at(2, MAX_PACK_RAW_LEN - 1, 1, 1),
        ] {
            assert_eq!(ChunkRecord::decode(&ok.encode()).unwrap(), ok);
        }
        for bad in [
            at(0, 0, 1, 1),
            at(1, 0, 0, 1),
            at(1, 0, MAX_PACK_RAW_LEN + 1, 1),
            at(1, 1, MAX_PACK_RAW_LEN, 1),
            at(1, MAX_PACK_RAW_LEN, 1, 1),
            at(1, u32::MAX, u32::MAX, 1),
            at(1, u32::MAX, 1, 1),
            at(1, 0, 1, 0),
        ] {
            assert!(is_invalid(ChunkRecord::decode(&bad.encode())), "{bad:?}");
        }
    }

    proptest! {
        #[test]
        fn pack_records_round_trip(
            slice_id in any::<u32>(),
            len in 1..=MAX_PACK_STORED_LEN,
            offset in any::<u64>(),
            sum in any::<[u8; 32]>(),
            codec in any::<u16>(),
            transform in any::<u16>(),
            (raw_len, live_bytes) in (1..=MAX_PACK_RAW_LEN).prop_flat_map(|r| (Just(r), 1..=r)),
        ) {
            let p = PackRecord {
                extent: ExtentRef { slice_id, len, offset, checksum: Checksum(sum) },
                codec: CodecId(codec),
                transform: TransformId(transform),
                raw_len,
                live_bytes,
            };
            prop_assert_eq!(PackRecord::decode(&p.encode()).unwrap(), p);
        }

        #[test]
        fn chunk_records_round_trip(
            pack in FIRST_PACK_ID..=u64::MAX,
            (skip, len) in (0..MAX_PACK_RAW_LEN).prop_flat_map(|s| (Just(s), 1..=MAX_PACK_RAW_LEN - s)),
            refcount in 1..=u64::MAX,
        ) {
            let c = ChunkRecord { pack, skip, len, refcount };
            prop_assert_eq!(ChunkRecord::decode(&c.encode()).unwrap(), c);
        }

        #[test]
        fn decoders_never_panic(buf in proptest::collection::vec(any::<u8>(), 0..120)) {
            let _ = PackRecord::decode(&buf);
            let _ = ChunkRecord::decode(&buf);
        }

        /// Whatever decodes satisfies every cap, so no consumer re-derives them.
        #[test]
        fn decoded_records_always_respect_the_caps(
            buf in proptest::collection::vec(any::<u8>(), 0..100),
        ) {
            if let Ok(p) = PackRecord::decode(&buf) {
                prop_assert!((1..=MAX_PACK_STORED_LEN).contains(&p.extent.len));
                prop_assert!((1..=MAX_PACK_RAW_LEN).contains(&p.raw_len));
                prop_assert!((1..=p.raw_len).contains(&p.live_bytes));
            }
            if let Ok(c) = ChunkRecord::decode(&buf) {
                prop_assert!(c.pack >= FIRST_PACK_ID && c.len >= 1 && c.refcount >= 1);
                prop_assert!(u64::from(c.skip) + u64::from(c.len) <= u64::from(MAX_PACK_RAW_LEN));
            }
        }
    }
}
