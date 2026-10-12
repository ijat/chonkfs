//! Extent addresses and the checksummed pointers to them.
//!
//! Pointers carry the checksum of what they point to (ZFS-style), so a read
//! verifies the bytes it gets, and a misdirected or stale write is caught as a
//! mismatch rather than returned as data.

use crate::error::Result;
use crate::wire::{Reader, Writer};

/// BLAKE3-256 of an extent's stored bytes.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Checksum(pub [u8; 32]);

impl Checksum {
    /// Hashes `data`.
    pub fn of(data: &[u8]) -> Self {
        Self(*blake3::hash(data).as_bytes())
    }
}

impl std::fmt::Debug for Checksum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The first 8 bytes are plenty to tell checksums apart in logs.
        for b in &self.0[..8] {
            write!(f, "{b:02x}")?;
        }
        f.write_str("…")
    }
}

/// A checksummed pointer to `len` bytes at `offset` in slice `slice_id`.
///
/// `slice_id` indexes the image's slice table; single-file images have one
/// slice, id 0, which is the image file itself (DESIGN.md §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ExtentRef {
    /// Index into the slice table; 0 for single-file images.
    pub slice_id: u32,
    /// Exact length of the stored bytes (the allocation is rounded up to blocks).
    pub len: u32,
    /// Byte offset inside the slice; always block-aligned.
    pub offset: u64,
    /// BLAKE3 of the `len` stored bytes.
    pub checksum: Checksum,
}

impl ExtentRef {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = 4 + 4 + 8 + 32;

    pub(crate) fn encode(&self, w: &mut Writer) {
        w.u32(self.slice_id);
        w.u32(self.len);
        w.u64(self.offset);
        w.bytes(&self.checksum.0);
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            slice_id: r.u32()?,
            len: r.u32()?,
            offset: r.u64()?,
            checksum: Checksum(r.array()?),
        })
    }
}

/// Two copies of the same bytes in separate extents.
///
/// Metadata is always stored twice (DESIGN.md §7), so one rotten copy can be
/// served and later repaired from the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MirrorRef {
    /// Both copies; they hold identical bytes and therefore the same checksum.
    pub copies: [ExtentRef; 2],
}

impl MirrorRef {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = 2 * ExtentRef::ENCODED_LEN;

    /// Encoding of "no mirror": all zero. A real mirror is never all zero
    /// because its extents live past the headers, so `offset` is non-zero.
    pub(crate) fn encode_opt(m: Option<&Self>, w: &mut Writer) {
        let m = m.copied().unwrap_or_default();
        for c in &m.copies {
            c.encode(w);
        }
    }

    pub(crate) fn decode_opt(r: &mut Reader<'_>) -> Result<Option<Self>> {
        let m = Self {
            copies: [ExtentRef::decode(r)?, ExtentRef::decode(r)?],
        };
        Ok((m != Self::default()).then_some(m))
    }
}
