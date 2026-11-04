//! Records of the `recovery` feature: parity rows, their limits and the
//! arithmetic every reader and writer shares (FORMAT.md → Feature `recovery`).
//!
//! A pack's stored bytes, zero-padded to whole blocks, are the data shards of
//! a Reed-Solomon code; the parity shards sit in an extent of their own, and
//! one `fs.recovery` row binds the two together. Rows are read from an
//! untrusted image, so the decoder refuses anything outside the limits before
//! it allocates; the erasure code itself lives in `chonkfs-codec`.

use crate::BLOCK_SIZE;
use crate::error::Result;
use crate::extent::{Checksum, ExtentRef};
use crate::packed::MAX_PACK_STORED_LEN;
use crate::wire::{Reader, Writer};

/// Pack id key (`pack_key`) → [`RecoveryRecord`]. Exists only in images with
/// the `recovery` feature.
pub const RECOVERY_TABLE: &str = "fs.recovery";

/// The only scheme: Reed-Solomon over GF(2^16) with 4096-byte shards, as
/// FORMAT.md defines it. Another scheme needs its own feature bit, because a
/// writer must not free or relocate rows it can't read.
pub const RECOVERY_SCHEME: u16 = 1;

/// Bytes per shard: one allocation block.
pub const RECOVERY_SHARD_LEN: u32 = BLOCK_SIZE as u32;

/// The most data shards a row may name: a pack of [`MAX_PACK_STORED_LEN`]
/// bytes (257; the quotient fits `u16` many times over).
pub const MAX_RECOVERY_DATA_SHARDS: u16 = MAX_PACK_STORED_LEN.div_ceil(RECOVERY_SHARD_LEN) as u16;

/// How many data shards a pack of `stored_len` bytes has: ⌈len / 4096⌉.
///
/// Saturates at `u16::MAX` rather than wrapping, so a crafted length can't
/// alias a small `k`: anything above [`MAX_RECOVERY_DATA_SHARDS`] is refused
/// by every user of this number.
pub fn data_shards(stored_len: u32) -> u16 {
    u16::try_from(stored_len.div_ceil(RECOVERY_SHARD_LEN)).unwrap_or(u16::MAX)
}

/// How many parity shards a pack of `k` data shards gets at `percent`:
/// none at 0, else ⌈k · percent / 100⌉, at least 1 and at most `k`.
///
/// `percent` comes from the header, so any `u8` must be safe, including
/// values above the 50 that `chonkfs create` accepts.
pub fn parity_shards(k: u16, percent: u8) -> u16 {
    if percent == 0 {
        return 0;
    }
    let wanted = (u32::from(k) * u32::from(percent)).div_ceil(100).max(1);
    k.min(u16::try_from(wanted).unwrap_or(k))
}

/// The hash a row keeps per block: the first 8 bytes of its BLAKE3.
///
/// It only locates damage. A collision can lose a repair but can't pass wrong
/// bytes, because the rebuilt pack must still match its BLAKE3-256 checksum.
pub fn block_hash(block: &[u8]) -> [u8; 8] {
    let mut out = [0; 8];
    out.copy_from_slice(&blake3::hash(block).as_bytes()[..8]);
    out
}

/// The value of an `fs.recovery` row: the parity of one pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryRecord {
    /// Data shards (k), `1..=MAX_RECOVERY_DATA_SHARDS`.
    pub data: u16,
    /// Parity shards (m), `1..=data`.
    pub parity_shards: u16,
    /// The checksum of the pack extent this parity was computed from.
    pub pack_checksum: Checksum,
    /// The extent holding the parity shards back to back, `m × 4096` bytes.
    pub parity: ExtentRef,
    /// [`block_hash`] of the k data blocks (zero-padded), then the m parity
    /// blocks.
    pub hashes: Vec<[u8; 8]>,
}

impl RecoveryRecord {
    /// Size of everything before the hashes.
    pub const FIXED_LEN: usize = 2 + 2 + 2 + 2 + 32 + ExtentRef::ENCODED_LEN;

    /// Encoded size in bytes.
    pub fn encoded_len(&self) -> usize {
        Self::FIXED_LEN + 8 * self.hashes.len()
    }

    /// Serialises the record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u16(RECOVERY_SCHEME);
        w.u16(self.data);
        w.u16(self.parity_shards);
        w.u16(0); // Reserved.
        w.bytes(&self.pack_checksum.0);
        self.parity.encode(&mut w);
        for hash in &self.hashes {
            w.bytes(hash);
        }
        w.into_inner()
    }

    /// Parses a record; bytes after it and the reserved field are ignored.
    ///
    /// Unlike a pack's codec id, an unknown scheme is refused here: the row's
    /// length depends on the scheme, so nothing past the fixed fields could
    /// be read. `k` and `m` are checked before anything is allocated, so a
    /// row costs at most `2 × MAX_RECOVERY_DATA_SHARDS` hashes.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        let mut r = Reader::new(buf, "recovery record");
        let scheme = r.u16()?;
        if scheme != RECOVERY_SCHEME {
            return Err(r.invalid(format!("unknown scheme {scheme}")));
        }
        let data = r.u16()?;
        if !(1..=MAX_RECOVERY_DATA_SHARDS).contains(&data) {
            return Err(r.invalid(format!(
                "{data} data shards outside 1..={MAX_RECOVERY_DATA_SHARDS}"
            )));
        }
        let parity_shards = r.u16()?;
        if !(1..=data).contains(&parity_shards) {
            return Err(r.invalid(format!("{parity_shards} parity shards outside 1..={data}")));
        }
        r.u16()?; // Reserved.
        let pack_checksum = Checksum(r.array()?);
        let parity = ExtentRef::decode(&mut r)?;
        let parity_len = u32::from(parity_shards) * RECOVERY_SHARD_LEN;
        if parity.len != parity_len {
            return Err(r.invalid(format!(
                "parity extent of {} bytes, {parity_shards} shards need {parity_len}",
                parity.len
            )));
        }
        let count = usize::from(data) + usize::from(parity_shards);
        let stored = r.take(8 * count)?;
        let hashes = stored
            .chunks_exact(8)
            .map(|hash| {
                let mut out = [0; 8];
                out.copy_from_slice(hash);
                out
            })
            .collect();
        Ok(Self {
            data,
            parity_shards,
            pack_checksum,
            parity,
            hashes,
        })
    }

    /// Whether this row belongs to `pack`'s current bytes: the one definition
    /// of "not stale". A pack extent may move (other offset) and keep its row;
    /// a row that doesn't bind is never used for repair and is a `check`
    /// problem.
    pub fn binds(&self, pack: &ExtentRef) -> bool {
        self.data == data_shards(pack.len) && self.pack_checksum == pack.checksum
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::FormatError;
    use proptest::prelude::*;

    fn record(k: u16, m: u16) -> RecoveryRecord {
        RecoveryRecord {
            data: k,
            parity_shards: m,
            pack_checksum: Checksum([0xaa; 32]),
            parity: ExtentRef {
                slice_id: 0,
                len: u32::from(m) * 4096,
                offset: 0x2000,
                checksum: Checksum([0xbb; 32]),
            },
            hashes: (0..usize::from(k) + usize::from(m))
                .map(|i| [i as u8; 8])
                .collect(),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A valid row with a little-endian `u16` put at byte `at`.
    fn with_u16(row: &RecoveryRecord, at: usize, value: u16) -> Vec<u8> {
        let mut bytes = row.encode();
        bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
        bytes
    }

    fn assert_invalid(bytes: &[u8], expect: &str) {
        match RecoveryRecord::decode(bytes) {
            Err(FormatError::Invalid { detail, .. }) => {
                assert!(detail.contains(expect), "{detail}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn limits_are_pinned_forever() {
        assert_eq!(RECOVERY_TABLE, "fs.recovery");
        assert_eq!(RECOVERY_SCHEME, 1);
        assert_eq!(RECOVERY_SHARD_LEN, 4096);
        assert_eq!(MAX_RECOVERY_DATA_SHARDS, 257);
        assert_eq!(RecoveryRecord::FIXED_LEN, 88);
    }

    #[test]
    fn a_row_is_byte_for_byte_what_format_md_says() {
        let golden = concat!(
            "0100",                                                             // scheme 1
            "0200",                                                             // k = 2
            "0100",                                                             // m = 1
            "0000",                                                             // reserved
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", // pack checksum
            "00000000",                                                         // parity: slice 0
            "00100000",                                                         // len 4096
            "0020000000000000",                                                 // offset 0x2000
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", // checksum
            "0000000000000000",                                                 // data block 0
            "0101010101010101",                                                 // data block 1
            "0202020202020202",                                                 // parity block 0
        );
        let row = record(2, 1);
        assert_eq!(hex(&row.encode()), golden);
        assert_eq!(row.encoded_len(), 88 + 3 * 8);
        assert_eq!(row.encoded_len(), golden.len() / 2);
    }

    #[test]
    fn unknown_schemes_are_refused() {
        let row = record(2, 1);
        assert_invalid(&with_u16(&row, 0, 0), "scheme 0");
        assert_invalid(&with_u16(&row, 0, 2), "scheme 2");
    }

    #[test]
    fn shard_counts_are_refused_at_their_boundaries() {
        let row = record(2, 1);
        assert_invalid(&with_u16(&row, 2, 0), "0 data shards");
        assert_invalid(&with_u16(&row, 2, 258), "258 data shards");
        assert_invalid(&with_u16(&row, 4, 0), "0 parity shards");
        assert_invalid(&with_u16(&row, 4, 3), "3 parity shards");
        // The largest m and k pass these checks.
        let row = record(257, 257);
        assert!(RecoveryRecord::decode(&row.encode()).is_ok());
        assert_invalid(&with_u16(&row, 4, 258), "258 parity shards");
    }

    #[test]
    fn huge_counts_are_refused_before_anything_is_allocated() {
        // k = m = 65535 in a 16-byte buffer: the refusal comes from the
        // limits, not from running out of input.
        let mut bytes = vec![0; 16];
        bytes[..2].copy_from_slice(&1u16.to_le_bytes());
        bytes[2..6].fill(0xff);
        assert_invalid(&bytes, "65535 data shards");
    }

    #[test]
    fn the_parity_extent_must_be_exactly_m_blocks() {
        let row = record(4, 2);
        for len in [8191, 8193, 4096, 12288, 0] {
            let mut bad = row.clone();
            bad.parity.len = len;
            assert_invalid(&bad.encode(), "parity extent");
        }
    }

    #[test]
    fn a_row_one_hash_short_is_truncated() {
        let row = record(4, 2);
        let bytes = row.encode();
        assert!(matches!(
            RecoveryRecord::decode(&bytes[..bytes.len() - 8]),
            Err(FormatError::Truncated { .. })
        ));
        assert!(matches!(
            RecoveryRecord::decode(&bytes[..bytes.len() - 1]),
            Err(FormatError::Truncated { .. })
        ));
        for len in 0..RecoveryRecord::FIXED_LEN {
            assert!(RecoveryRecord::decode(&bytes[..len]).is_err(), "{len}");
        }
    }

    #[test]
    fn trailing_bytes_and_the_reserved_field_are_ignored() {
        let row = record(4, 2);
        let mut bytes = with_u16(&row, 6, 0xbeef);
        bytes.extend_from_slice(&[0xee; 13]);
        assert_eq!(RecoveryRecord::decode(&bytes), Ok(row));
    }

    #[test]
    fn the_largest_row_round_trips() {
        let row = record(257, 257);
        assert_eq!(row.encoded_len(), 88 + 514 * 8);
        assert_eq!(RecoveryRecord::decode(&row.encode()), Ok(row));
    }

    #[test]
    fn binds_follows_the_checksum_and_k_not_the_offset() {
        let row = record(2, 1);
        let pack = ExtentRef {
            slice_id: 0,
            len: 5000,
            offset: 0x4000,
            checksum: row.pack_checksum,
        };
        assert!(row.binds(&pack));
        assert!(row.binds(&ExtentRef {
            offset: 0x9000,
            ..pack
        }));
        // Same k, same checksum: the row can't tell, and the final checksum
        // decides at use.
        assert!(row.binds(&ExtentRef { len: 8192, ..pack }));
        assert!(row.binds(&ExtentRef { len: 4097, ..pack }));
        assert!(!row.binds(&ExtentRef { len: 4096, ..pack }));
        assert!(!row.binds(&ExtentRef { len: 8193, ..pack }));
        assert!(!row.binds(&ExtentRef {
            checksum: Checksum([0xcc; 32]),
            ..pack
        }));
    }

    #[test]
    fn data_shards_round_up_and_never_wrap() {
        for (len, k) in [
            (0, 0),
            (1, 1),
            (4096, 1),
            (4097, 2),
            (MAX_PACK_STORED_LEN, 257),
            // 65536 blocks would wrap to 0 in a u16.
            (65536 * 4096, u16::MAX),
            (u32::MAX, u16::MAX),
        ] {
            assert_eq!(data_shards(len), k, "{len}");
        }
    }

    #[test]
    fn parity_shards_cases() {
        for (k, percent, m) in [
            (16, 5, 1),
            (257, 5, 13),
            (1, 5, 1),
            (257, 50, 129),
            (2, 255, 2),
            (20, 5, 1),
            (21, 5, 2),
            (16, 0, 0),
            (u16::MAX, 255, u16::MAX),
        ] {
            assert_eq!(parity_shards(k, percent), m, "({k}, {percent})");
        }
    }

    #[test]
    fn block_hash_is_the_head_of_blake3() {
        // BLAKE3 of the empty input, from the reference test vectors.
        assert_eq!(hex(&block_hash(b"")), "af1349b9f5f9a1a6");
        assert_eq!(
            block_hash(&[7; 4096])[..],
            blake3::hash(&[7; 4096]).as_bytes()[..8]
        );
    }

    proptest! {
        #[test]
        fn every_valid_row_round_trips(
            k in 1..=MAX_RECOVERY_DATA_SHARDS,
            m_seed: u16,
            offset: u64,
            slice_id: u32,
            checksums: ([u8; 32], [u8; 32]),
            seed: u8,
        ) {
            let m = m_seed % k + 1;
            let row = RecoveryRecord {
                data: k,
                parity_shards: m,
                pack_checksum: Checksum(checksums.0),
                parity: ExtentRef {
                    slice_id,
                    len: u32::from(m) * 4096,
                    offset,
                    checksum: Checksum(checksums.1),
                },
                hashes: (0..u32::from(k) + u32::from(m))
                    .map(|i| [seed.wrapping_add(i as u8); 8])
                    .collect(),
            };
            prop_assert_eq!(RecoveryRecord::decode(&row.encode()), Ok(row));
        }

        #[test]
        fn no_input_makes_the_decoder_panic(bytes in proptest::collection::vec(any::<u8>(), 0..512)) {
            let _ = RecoveryRecord::decode(&bytes);
        }

        #[test]
        fn parity_shards_stay_in_range(k in 1u16.., percent in 1u8..) {
            prop_assert!((1..=k).contains(&parity_shards(k, percent)));
        }
    }
}
