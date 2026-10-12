//! Structural records stored inside extents (FORMAT.md → Records).
//!
//! Every structure chonkfs writes into an extent starts with an 8-byte
//! envelope: kind tag, reserved flags and payload length. The extent pointer
//! already carries a checksum, so the envelope only has to say *what* the
//! bytes are; that lets `check` and future tools recognise structures and
//! skip ones they don't know.

use crate::error::{FormatError, Result};
use crate::extent::MirrorRef;
use crate::wire::{Reader, Writer};

/// Record kinds. Assigned once, never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    /// [`AllocState`].
    AllocState,
    /// [`MetaPageTable`].
    MetaPageTable,
}

impl RecordKind {
    fn tag(self) -> u16 {
        match self {
            Self::AllocState => 1,
            Self::MetaPageTable => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::AllocState => "allocator state",
            Self::MetaPageTable => "metadata page table",
        }
    }
}

const ENVELOPE_LEN: usize = 8;

fn open(kind: RecordKind, buf: &[u8]) -> Result<Reader<'_>> {
    let mut r = Reader::new(buf, kind.name());
    let tag = r.u16()?;
    if tag != kind.tag() {
        return Err(FormatError::WrongRecordKind {
            expected: kind.name(),
            found: tag,
        });
    }
    r.u16()?;
    let len = r.u32()? as usize;
    if r.remaining() < len {
        return Err(FormatError::Truncated {
            what: kind.name(),
            needed: len - r.remaining(),
        });
    }
    Ok(Reader::new(
        &buf[ENVELOPE_LEN..ENVELOPE_LEN + len],
        kind.name(),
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

/// Maps the metadata store's logical byte space onto mirrored extents.
///
/// The logical space is cut into fixed-size blocks; block `i` covers
/// `[i * block_size, (i + 1) * block_size)`. A missing block reads as zeros.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetaPageTable {
    /// Logical length in bytes.
    pub logical_len: u64,
    /// Block size in bytes.
    pub block_size: u32,
    /// One entry per block; `None` = never written (zeros).
    pub blocks: Vec<Option<MirrorRef>>,
}

impl MetaPageTable {
    /// Serialises into an enveloped record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.logical_len);
        w.u32(self.block_size);
        w.u64(self.blocks.len() as u64);
        for b in &self.blocks {
            MirrorRef::encode_opt(b.as_ref(), &mut w);
        }
        encode_record(RecordKind::MetaPageTable, w)
    }

    /// Parses an enveloped record.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = open(RecordKind::MetaPageTable, buf)?;
        let logical_len = r.u64()?;
        let block_size = r.u32()?;
        if block_size == 0 {
            return Err(r.invalid("block size 0"));
        }
        let n = count(&mut r, MirrorRef::ENCODED_LEN)?;
        let blocks = (0..n)
            .map(|_| MirrorRef::decode_opt(&mut r))
            .collect::<Result<_>>()?;
        Ok(Self {
            logical_len,
            block_size,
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
            blocks: vec![Some(MirrorRef { copies: [e, e] }), None, None],
        };
        assert_eq!(MetaPageTable::decode(&t.encode()).unwrap(), t);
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
        }

        #[test]
        fn huge_counts_are_rejected(n in 1_000_000u64..u64::MAX) {
            let mut buf = vec![1, 0, 0, 0, 8, 0, 0, 0];
            buf.extend_from_slice(&n.to_le_bytes());
            prop_assert!(AllocState::decode(&buf).is_err());
        }
    }
}
