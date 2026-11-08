//! Target `recovery`: Reed-Solomon reconstruction of a pack's stored bytes.
//!
//! `reconstruct` takes blocks, parity and block hashes straight from an
//! untrusted image, so it is fuzzed in two modes picked by the first byte
//! (even: round trip, odd: crafted). Both end the process with a deliberate
//! abort, as `rows` does, when the codec breaks its one promise: bytes it
//! returns hash to the pack's checksum, and a pack with at most m damaged
//! blocks comes back. Any other panic is a finding too.

use std::collections::BTreeSet;

use chonkfs_codec::recovery::{encode, reconstruct};
use chonkfs_format::{
    Checksum, ExtentRef, MAX_PACK_STORED_LEN, RECOVERY_SHARD_LEN, block_hash, data_shards,
};

const SHARD: usize = RECOVERY_SHARD_LEN as usize;

/// Most stored bytes a round trip protects: the longest pack the format
/// allows, so every k a row may name is reached.
const MAX_STORED: usize = MAX_PACK_STORED_LEN as usize;
/// Most damage entries of a round trip (the count byte is taken modulo
/// `MAX_DAMAGE + 1`).
const MAX_DAMAGE: u8 = 31;
/// Most data shards and most parity shards a crafted input makes room for;
/// past a row's own limit (257) everything is a shape error anyway.
const MAX_SHARDS: usize = 300;

/// Crafted-mode flag: the hashes are those of the blocks as given (a damaged
/// block then passes), not read from the input.
pub(crate) const HASHES_OF_BLOCKS: u8 = 1 << 0;
/// Crafted-mode flag: the pack checksum is that of the first `pack_len` bytes
/// of the data blocks as given, not read from the input.
pub(crate) const CHECKSUM_OF_BLOCKS: u8 = 1 << 1;

/// `[mode][...]`. Even mode, a round trip:
/// `[m: u16][damage count: u8][count × (block: u16, kind: u8)][stored bytes]`.
/// The stored bytes are protected with `m` (taken into 1..=k) parity shards,
/// the listed blocks of data and parity are flipped (kind even) or lost
/// (kind odd), and `reconstruct` must return the stored bytes if at most m
/// distinct blocks were hit, and never other bytes.
///
/// Odd mode, crafted: `[flags][pack_len: u32][data blocks: u16]
/// [parity blocks: u16][checksum: 32 bytes]`, then `8 × blocks` hash bytes
/// unless [`HASHES_OF_BLOCKS`], then the blocks in 4096-byte pieces (data
/// first; the pieces that are missing are unreadable blocks, the last piece
/// may be short). Whatever `reconstruct` answers, an `Ok` must be
/// `pack_len` bytes that hash to the checksum.
pub fn recovery(data: &[u8]) {
    recovery_op(data);
}

/// Runs the target; whether `reconstruct` returned a pack (so tests can tell
/// a seed that reaches the rebuild from one that bounces off a shape check).
pub fn recovery_op(data: &[u8]) -> bool {
    match data.split_first() {
        Some((mode, rest)) if mode & 1 == 0 => round_trip(rest),
        Some((_, rest)) => crafted(rest),
        None => false,
    }
}

/// Ends the process on a codec that broke its promise; the message on stderr
/// is all an abort carries.
fn finding(what: &str) -> ! {
    eprintln!("chonkfs-fuzz: recovery: {what}");
    std::process::abort()
}

fn round_trip(input: &[u8]) -> bool {
    let mut at = Reader(input);
    let (Some(m), Some(count)) = (at.u16(), at.u8()) else {
        return false;
    };
    let mut hits = Vec::new();
    for _ in 0..count % (MAX_DAMAGE + 1) {
        let (Some(block), Some(kind)) = (at.u16(), at.u8()) else {
            return false;
        };
        hits.push((block, kind));
    }
    let stored = at.0.get(..MAX_STORED).unwrap_or(at.0);
    if stored.is_empty() {
        return false;
    }
    let k = data_shards(len_u32(stored));
    let m = 1 + m % k;
    let Ok(protection) = encode(stored, m) else {
        finding("a valid pack was refused");
    };

    let mut padded = stored.to_vec();
    padded.resize(usize::from(k) * SHARD, 0);
    let mut blocks: Vec<Option<Vec<u8>>> = padded
        .chunks_exact(SHARD)
        .chain(protection.parity.chunks_exact(SHARD))
        .map(|b| Some(b.to_vec()))
        .collect();
    let mut damaged = BTreeSet::new();
    for (block, kind) in hits {
        let index = usize::from(block) % blocks.len();
        damaged.insert(index);
        if kind & 1 == 0 {
            if let Some(Some(bytes)) = blocks.get_mut(index) {
                let at = usize::from(kind >> 1) * 31 % SHARD;
                bytes[at] ^= 0xff;
            }
        } else {
            blocks[index] = None;
        }
    }
    let parity = blocks.split_off(usize::from(k));
    let pack = ExtentRef {
        len: len_u32(stored),
        checksum: Checksum::of(stored),
        ..ExtentRef::default()
    };
    match reconstruct(&blocks, &parity, &protection.hashes, &pack) {
        Ok(bytes) if bytes == stored => true,
        Ok(_) => finding("a rebuilt pack differs from the one protected"),
        Err(_) if damaged.len() > usize::from(m) => false,
        Err(_) => finding("a pack with at most m damaged blocks was not rebuilt"),
    }
}

fn crafted(input: &[u8]) -> bool {
    let mut at = Reader(input);
    let (Some(flags), Some(pack_len), Some(data), Some(parity), Some(checksum)) =
        (at.u8(), at.u32(), at.u16(), at.u16(), at.array::<32>())
    else {
        return false;
    };
    let data = usize::from(data).min(MAX_SHARDS);
    let parity = usize::from(parity).min(MAX_SHARDS);
    let count = data + parity;
    let mut hashes = Vec::with_capacity(count);
    if flags & HASHES_OF_BLOCKS == 0 {
        for _ in 0..count {
            hashes.push(at.array::<8>().unwrap_or_default());
        }
    }
    let mut pieces = at.0.chunks(SHARD);
    let mut shards: Vec<Option<Vec<u8>>> = (0..count)
        .map(|_| pieces.next().map(<[u8]>::to_vec))
        .collect();
    if flags & HASHES_OF_BLOCKS != 0 {
        hashes = shards
            .iter()
            .map(|s| s.as_deref().map(block_hash).unwrap_or_default())
            .collect();
    }
    let parity_blocks = shards.split_off(data);
    let checksum = if flags & CHECKSUM_OF_BLOCKS != 0 {
        let joined: Vec<u8> = shards.iter().flatten().flatten().copied().collect();
        let wanted = usize::try_from(pack_len).map_or(joined.len(), |n| n.min(joined.len()));
        Checksum::of(&joined[..wanted])
    } else {
        Checksum(checksum)
    };
    let pack = ExtentRef {
        len: pack_len,
        checksum,
        ..ExtentRef::default()
    };
    let Ok(bytes) = reconstruct(&shards, &parity_blocks, &hashes, &pack) else {
        return false;
    };
    if usize::try_from(pack_len) != Ok(bytes.len()) || Checksum::of(&bytes) != checksum {
        finding("a rebuilt pack does not match its checksum");
    }
    true
}

/// A pack's stored length as the record keeps it; callers cap it first.
fn len_u32(stored: &[u8]) -> u32 {
    u32::try_from(stored.len()).unwrap_or(u32::MAX)
}

/// Little-endian fields off the front of the input.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.array::<1>().map(|[b]| b)
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A round-trip input over `stored` with parity `m` and `damage`.
    fn input(stored: &[u8], m: u16, damage: &[(u16, u8)]) -> Vec<u8> {
        let mut out = vec![0];
        out.extend_from_slice(&(m - 1).to_le_bytes());
        out.push(damage.len() as u8);
        for (block, kind) in damage {
            out.extend_from_slice(&block.to_le_bytes());
            out.push(*kind);
        }
        out.extend_from_slice(stored);
        out
    }

    fn stored(blocks: usize) -> Vec<u8> {
        (0..blocks * SHARD - 100)
            .map(|i| (i * 7 + i / 251) as u8)
            .collect()
    }

    #[test]
    fn at_most_m_damaged_blocks_come_back_and_one_more_does_not() {
        let stored = stored(6);
        // m = 2: a flipped data block and a lost parity block (index 6).
        assert!(recovery_op(&input(&stored, 2, &[(1, 0), (6, 1)])));
        // The same block hit twice counts once.
        assert!(recovery_op(&input(&stored, 2, &[(1, 0), (1, 1), (7, 1)])));
        // Three distinct blocks: refused, and that is no finding.
        assert!(!recovery_op(&input(&stored, 2, &[(0, 0), (1, 1), (2, 0)])));
    }

    #[test]
    fn crafted_inputs_reach_the_rebuild_and_its_checks() {
        let stored = stored(3);
        let protection = encode(&stored, 1).unwrap();
        let mut padded = stored.clone();
        padded.resize(3 * SHARD, 0);
        let header = |flags: u8, checksum: Checksum| {
            let mut out = vec![1, flags];
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&3u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&checksum.0);
            out
        };
        let mut explicit = header(0, Checksum::of(&stored));
        explicit.extend(protection.hashes.iter().flatten());
        explicit.extend_from_slice(&padded);
        explicit.extend_from_slice(&protection.parity);
        assert!(recovery_op(&explicit));
        // A damaged block is found by its hash and rebuilt.
        explicit[41 + 8 * 4 + 5] ^= 1;
        assert!(recovery_op(&explicit));
        // Hashes taken from the blocks as given miss the damage, and the
        // checksum of the original then refuses the result.
        let mut blind = header(HASHES_OF_BLOCKS, Checksum::of(&stored));
        blind.extend_from_slice(&padded);
        blind.extend_from_slice(&protection.parity);
        blind[41 + 5] ^= 1;
        assert!(!recovery_op(&blind));
        // A checksum taken from the blocks as given always agrees with them.
        let mut agreeing = header(HASHES_OF_BLOCKS | CHECKSUM_OF_BLOCKS, Checksum([0; 32]));
        agreeing.extend_from_slice(&padded);
        agreeing.extend_from_slice(&protection.parity);
        agreeing[41 + 5] ^= 1;
        assert!(recovery_op(&agreeing));
    }

    #[test]
    fn the_largest_pack_with_the_most_parity_is_quick() {
        let stored = vec![0x5a; MAX_STORED];
        let start = std::time::Instant::now();
        let k = data_shards(len_u32(&stored));
        assert!(recovery_op(&input(&stored, k, &[(0, 1), (3, 0), (300, 1)])));
        // Debug build, no SIMD tuning: still far below libFuzzer's 10 s.
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }
}
