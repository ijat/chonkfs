//! Structural records stored inside extents (FORMAT.md → Records).
//!
//! Every structure chonkfs writes into an extent starts with an 8-byte
//! envelope: kind tag, reserved flags and payload length. The extent pointer
//! already carries a checksum, so the envelope only has to say *what* the
//! bytes are; that lets `check` and future tools recognise structures and
//! skip ones they don't know.

use crate::error::{FormatError, Result};
use crate::extent::MirrorRef;
use crate::fs::{CodecId, TransformId};
use crate::wire::{Reader, Writer};

/// Record kinds. Assigned once, never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    /// [`AllocState`].
    AllocState,
    /// [`MetaPageTable`] of raw blocks only (every image).
    MetaPageTable,
    /// [`MetaPageTable`] with a codec and transform per block (feature
    /// `compressed-meta`).
    CodedMetaPageTable,
    /// Another record, encrypted (feature `encrypted`); see
    /// [`encode_sealed_record`].
    Sealed,
}

impl RecordKind {
    fn tag(self) -> u16 {
        match self {
            Self::AllocState => 1,
            Self::MetaPageTable => 2,
            Self::CodedMetaPageTable => 3,
            Self::Sealed => 4,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::AllocState => "allocator state",
            Self::MetaPageTable => "metadata page table",
            Self::CodedMetaPageTable => "coded metadata page table",
            Self::Sealed => "sealed",
        }
    }
}

const ENVELOPE_LEN: usize = 8;

fn open(kind: RecordKind, buf: &[u8]) -> Result<Reader<'_>> {
    open_one_of(&[kind], kind.name(), buf).map(|(_, r)| r)
}

/// Opens a record of any of `kinds` and says which it is; `what` names the
/// structure in errors.
fn open_one_of<'a>(
    kinds: &[RecordKind],
    what: &'static str,
    buf: &'a [u8],
) -> Result<(RecordKind, Reader<'a>)> {
    let mut r = Reader::new(buf, what);
    let tag = r.u16()?;
    let Some(&kind) = kinds.iter().find(|k| k.tag() == tag) else {
        return Err(FormatError::WrongRecordKind {
            expected: what,
            found: tag,
        });
    };
    r.u16()?;
    let len = r.u32()? as usize;
    if r.remaining() < len {
        return Err(FormatError::Truncated {
            what: kind.name(),
            needed: len - r.remaining(),
        });
    }
    Ok((
        kind,
        Reader::new(&buf[ENVELOPE_LEN..ENVELOPE_LEN + len], kind.name()),
    ))
}

fn encode_record(kind: RecordKind, payload: Writer) -> Vec<u8> {
    let payload = payload.into_inner();
    let mut w = Writer::new();
    w.u16(kind.tag());
    w.u16(0);
    // Extents are capped at u32::MAX bytes, so a record that fits one fits here.
    w.u32(u32::try_from(payload.len()).unwrap_or(u32::MAX));
    w.bytes(&payload);
    w.into_inner()
}

/// The clear bytes in front of the box of a sealed record: its envelope.
pub const SEALED_RECORD_OUTER: usize = ENVELOPE_LEN;

/// Wraps `boxed`, an encrypted record (its own envelope included), in a
/// kind-4 envelope. This crate knows no keys, so sealing and opening the box
/// are the caller's.
pub fn encode_sealed_record(boxed: &[u8]) -> Vec<u8> {
    let mut w = Writer::new();
    w.bytes(boxed);
    encode_record(RecordKind::Sealed, w)
}

/// The box inside a sealed record. Unlike other records it may not be
/// followed by anything: the box is padded inside, so trailing bytes are not
/// something a writer left.
pub fn decode_sealed_record(buf: &[u8]) -> Result<&[u8]> {
    let boxed = open(RecordKind::Sealed, buf)?.remaining();
    if ENVELOPE_LEN + boxed != buf.len() {
        return Err(FormatError::Invalid {
            what: RecordKind::Sealed.name(),
            detail: format!("{} bytes after the box", buf.len() - ENVELOPE_LEN - boxed),
        });
    }
    Ok(&buf[ENVELOPE_LEN..])
}

/// A byte range inside one slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Range {
    /// Slice the range is in.
    pub slice_id: u32,
    /// Start, block-aligned.
    pub offset: u64,
    /// Length, a multiple of the block size.
    pub len: u64,
}

impl Range {
    fn encode(&self, w: &mut Writer) {
        w.u32(self.slice_id);
        w.u64(self.offset);
        w.u64(self.len);
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            slice_id: r.u32()?,
            offset: r.u64()?,
            len: r.u64()?,
        })
    }
}

/// A range freed by commit `freed_in`, not reusable until that commit's
/// predecessor has left the rollback ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingFree {
    /// Sequence number of the commit that stopped referencing the range.
    pub freed_in: u64,
    /// The range.
    pub range: Range,
}

/// Allocator state: reusable gaps plus frees still held for rollback.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllocState {
    /// Free and reusable ranges, sorted, non-overlapping, coalesced.
    pub free: Vec<Range>,
    /// Ranges freed recently, oldest first.
    pub pending: Vec<PendingFree>,
}

impl AllocState {
    /// Serialises into an enveloped record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.free.len() as u64);
        for r in &self.free {
            r.encode(&mut w);
        }
        w.u64(self.pending.len() as u64);
        for p in &self.pending {
            w.u64(p.freed_in);
            p.range.encode(&mut w);
        }
        encode_record(RecordKind::AllocState, w)
    }

    /// Parses an enveloped record.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = open(RecordKind::AllocState, buf)?;
        let n = count(&mut r, 20)?;
        let free = (0..n)
            .map(|_| Range::decode(&mut r))
            .collect::<Result<_>>()?;
        let n = count(&mut r, 28)?;
        let pending = (0..n)
            .map(|_| {
                Ok(PendingFree {
                    freed_in: r.u64()?,
                    range: Range::decode(&mut r)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self { free, pending })
    }
}

/// The most bytes one stored copy of a metadata block may hold: a 16 KiB
/// block plus the 4 KiB the format reserves for a block transform. A page
/// table entry claiming more is invalid, so reading one page never loads
/// more than this per copy (FORMAT.md → Feature `compressed-meta`).
pub const MAX_META_STORED_LEN: u32 = 16 * 1024 + 4096;

/// One stored metadata block: where its two copies are, and how their bytes
/// turn back into the block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetaBlock {
    /// How the block was compressed; [`CodecId::RAW`] for stored as is.
    pub codec: CodecId,
    /// Transform applied after the codec; [`TransformId::NONE`] for none.
    pub transform: TransformId,
    /// Both copies of the stored bytes.
    pub mirror: MirrorRef,
}

impl MetaBlock {
    /// Encoded size of a kind-3 entry: codec, transform, mirror.
    pub const ENCODED_LEN: usize = 2 + 2 + MirrorRef::ENCODED_LEN;

    /// A block stored as is, the only kind a kind-2 table can name.
    pub fn raw(mirror: MirrorRef) -> Self {
        Self {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            mirror,
        }
    }

    /// Whether the stored bytes are the block itself (no codec, no transform).
    pub fn is_raw(&self) -> bool {
        self.codec == CodecId::RAW && self.transform == TransformId::NONE
    }
}

/// Maps the metadata store's logical byte space onto mirrored extents.
///
/// The logical space is cut into fixed-size blocks; block `i` covers
/// `[i * block_size, (i + 1) * block_size)`. A missing block reads as zeros.
///
/// Two record kinds: 2 lists raw blocks only, 3 adds a codec and transform
/// per block (feature `compressed-meta`). Limits on the entries (copy
/// lengths, known ids) are the metadata layer's to check before it reads a
/// block; this type only enforces the encoding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaPageTable {
    /// Logical length in bytes.
    pub logical_len: u64,
    /// Block size in bytes.
    pub block_size: u32,
    /// Record kind 3 (`true`) or 2.
    pub coded: bool,
    /// One entry per block; `None` = never written (zeros).
    pub blocks: Vec<Option<MetaBlock>>,
}

impl MetaPageTable {
    /// Serialises into an enveloped record of kind 3 if `coded`, else 2.
    /// Fails if a kind-2 table would have to name a block that isn't raw.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut w = Writer::new();
        w.u64(self.logical_len);
        w.u32(self.block_size);
        w.u64(self.blocks.len() as u64);
        if self.coded {
            for b in &self.blocks {
                // A hole is an all-zero entry.
                let (codec, transform) = b.map_or((0, 0), |b| (b.codec.0, b.transform.0));
                w.u16(codec);
                w.u16(transform);
                MirrorRef::encode_opt(b.as_ref().map(|b| &b.mirror), &mut w);
            }
            return Ok(encode_record(RecordKind::CodedMetaPageTable, w));
        }
        for (i, b) in self.blocks.iter().enumerate() {
            if b.is_some_and(|b| !b.is_raw()) {
                return Err(FormatError::Invalid {
                    what: RecordKind::MetaPageTable.name(),
                    detail: format!("block {i} isn't raw; only kind 3 can name it"),
                });
            }
            MirrorRef::encode_opt(b.as_ref().map(|b| &b.mirror), &mut w);
        }
        Ok(encode_record(RecordKind::MetaPageTable, w))
    }

    /// Parses an enveloped record of kind 2 or 3.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let (kind, mut r) = open_one_of(
            &[RecordKind::MetaPageTable, RecordKind::CodedMetaPageTable],
            RecordKind::MetaPageTable.name(),
            buf,
        )?;
        let logical_len = r.u64()?;
        let block_size = r.u32()?;
        if block_size == 0 {
            return Err(r.invalid("block size 0"));
        }
        let coded = kind == RecordKind::CodedMetaPageTable;
        let entry_len = if coded {
            MetaBlock::ENCODED_LEN
        } else {
            MirrorRef::ENCODED_LEN
        };
        let n = count(&mut r, entry_len)?;
        let blocks = (0..n)
            .map(|i| {
                if !coded {
                    return Ok(MirrorRef::decode_opt(&mut r)?.map(MetaBlock::raw));
                }
                let (codec, transform) = (CodecId(r.u16()?), TransformId(r.u16()?));
                match MirrorRef::decode_opt(&mut r)? {
                    Some(mirror) => Ok(Some(MetaBlock {
                        codec,
                        transform,
                        mirror,
                    })),
                    None if codec == CodecId::RAW && transform == TransformId::NONE => Ok(None),
                    None => Err(r.invalid(format!(
                        "block {i} is a hole with codec {} and transform {}",
                        codec.0, transform.0
                    ))),
                }
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            logical_len,
            block_size,
            coded,
            blocks,
        })
    }
}

/// Reads an element count and checks the elements can actually be present,
/// so a corrupt count can't trigger a huge allocation.
fn count(r: &mut Reader<'_>, elem_len: usize) -> Result<usize> {
    let n = r.u64()?;
    match usize::try_from(n) {
        Ok(n) if n.checked_mul(elem_len).is_some_and(|b| b <= r.remaining()) => Ok(n),
        _ => Err(r.invalid(format!("count {n} exceeds the record"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extent::{Checksum, ExtentRef};
    use proptest::prelude::*;

    #[test]
    fn alloc_state_round_trips() {
        let s = AllocState {
            free: vec![Range {
                slice_id: 0,
                offset: 8192,
                len: 4096,
            }],
            pending: vec![PendingFree {
                freed_in: 4,
                range: Range {
                    slice_id: 0,
                    offset: 65536,
                    len: 8192,
                },
            }],
        };
        assert_eq!(AllocState::decode(&s.encode()).unwrap(), s);
    }

    #[test]
    fn page_table_round_trips() {
        let e = ExtentRef {
            slice_id: 0,
            len: 16384,
            offset: 8192,
            checksum: Checksum::of(b"x"),
        };
        let t = MetaPageTable {
            logical_len: 40000,
            block_size: 16384,
            coded: false,
            blocks: vec![
                Some(MetaBlock::raw(MirrorRef { copies: [e, e] })),
                None,
                None,
            ],
        };
        let bytes = t.encode().unwrap();
        assert_eq!(&bytes[..2], &2u16.to_le_bytes());
        assert_eq!(MetaPageTable::decode(&bytes).unwrap(), t);
    }

    fn coded_table() -> MetaPageTable {
        let e = ExtentRef {
            slice_id: 0,
            len: 5000,
            offset: 8192,
            checksum: Checksum::of(b"x"),
        };
        MetaPageTable {
            logical_len: 40000,
            block_size: 16384,
            coded: true,
            blocks: vec![
                Some(MetaBlock {
                    codec: CodecId::ZSTD,
                    transform: TransformId(7),
                    mirror: MirrorRef { copies: [e, e] },
                }),
                None,
                Some(MetaBlock::raw(MirrorRef { copies: [e, e] })),
            ],
        }
    }

    #[test]
    fn coded_page_table_round_trips() {
        let t = coded_table();
        let bytes = t.encode().unwrap();
        assert_eq!(&bytes[..2], &3u16.to_le_bytes());
        assert_eq!(bytes.len(), 8 + 8 + 4 + 8 + 3 * MetaBlock::ENCODED_LEN);
        assert_eq!(MetaBlock::ENCODED_LEN, 100);
        assert_eq!(MetaPageTable::decode(&bytes).unwrap(), t);
    }

    #[test]
    fn kind_2_refuses_to_encode_a_coded_block() {
        let t = MetaPageTable {
            coded: false,
            ..coded_table()
        };
        assert!(matches!(t.encode(), Err(FormatError::Invalid { .. })));
    }

    #[test]
    fn a_hole_with_a_codec_or_transform_is_invalid() {
        for (codec, transform) in [(1, 0), (0, 1)] {
            let mut t = coded_table();
            t.blocks[1] = Some(MetaBlock {
                codec: CodecId(codec),
                transform: TransformId(transform),
                mirror: MirrorRef::default(),
            });
            let err = MetaPageTable::decode(&t.encode().unwrap()).unwrap_err();
            assert!(
                matches!(&err, FormatError::Invalid { detail, .. } if detail.contains("hole")),
                "{err}"
            );
        }
    }

    #[test]
    fn a_kind_3_count_is_bounded_by_its_entry_size() {
        let mut bytes = coded_table().encode().unwrap();
        // Three entries of 100 bytes; claim a fourth.
        bytes[20..28].copy_from_slice(&4u64.to_le_bytes());
        assert!(MetaPageTable::decode(&bytes).is_err());
    }

    #[test]
    fn a_sealed_record_is_its_envelope_and_box_and_nothing_more() {
        let bytes = encode_sealed_record(b"a box");
        assert_eq!(bytes, *b"\x04\0\0\0\x05\0\0\0a box");
        assert_eq!(decode_sealed_record(&bytes).unwrap(), b"a box");
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(matches!(
            decode_sealed_record(&longer),
            Err(FormatError::Invalid { .. })
        ));
        assert!(decode_sealed_record(&bytes[..bytes.len() - 1]).is_err());
        // Neither kind passes for the other.
        assert!(matches!(
            decode_sealed_record(&AllocState::default().encode()),
            Err(FormatError::WrongRecordKind { found: 1, .. })
        ));
        assert!(matches!(
            AllocState::decode(&bytes),
            Err(FormatError::WrongRecordKind { found: 4, .. })
        ));
        assert!(matches!(
            MetaPageTable::decode(&bytes),
            Err(FormatError::WrongRecordKind { found: 4, .. })
        ));
    }

    #[test]
    fn kinds_are_not_interchangeable() {
        let bytes = AllocState::default().encode();
        assert!(matches!(
            MetaPageTable::decode(&bytes),
            Err(FormatError::WrongRecordKind { .. })
        ));
    }

    proptest! {
        #[test]
        fn decoders_never_panic(buf in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = AllocState::decode(&buf);
            let _ = MetaPageTable::decode(&buf);
            let _ = decode_sealed_record(&buf);
        }

        /// Kind 3 with a valid envelope around arbitrary payload.
        #[test]
        fn coded_table_decoder_never_panics(payload in proptest::collection::vec(any::<u8>(), 0..1024)) {
            let mut buf = vec![3, 0, 0, 0];
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(&payload);
            let _ = MetaPageTable::decode(&buf);
        }

        #[test]
        fn huge_counts_are_rejected(n in 1_000_000u64..u64::MAX) {
            let mut buf = vec![1, 0, 0, 0, 8, 0, 0, 0];
            buf.extend_from_slice(&n.to_le_bytes());
            prop_assert!(AllocState::decode(&buf).is_err());
        }
    }
}
