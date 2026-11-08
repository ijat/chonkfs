//! Recovery scheme 1: Reed-Solomon parity over a pack's stored bytes
//! (FORMAT.md → Feature `recovery`).
//!
//! One scheme, one id, so no trait or registry. [`reconstruct`] takes blocks
//! and hashes straight from an untrusted image. Parity alone proves nothing
//! (a corrupted shard decodes without error into wrong bytes), so a block
//! counts only if its hash matches, and the result is returned only if it
//! matches the pack's BLAKE3-256 checksum. Work is bounded by k, m ≤ 257
//! shards of 4096 bytes.

use std::collections::BTreeMap;

use chonkfs_format::{
    Checksum, ExtentRef, MAX_PACK_STORED_LEN, MAX_RECOVERY_DATA_SHARDS, RECOVERY_SHARD_LEN,
    block_hash, data_shards,
};

use crate::error::{CodecError, Result};

const SHARD_LEN: usize = RECOVERY_SHARD_LEN as usize;

/// What a pack needs stored to survive damage: the body of a recovery row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Protection {
    /// The parity shards back to back, `m × 4096` bytes.
    pub parity: Vec<u8>,
    /// `block_hash` of the k data blocks (zero-padded), then the m parity
    /// blocks.
    pub hashes: Vec<[u8; 8]>,
}

fn shape(detail: impl Into<String>) -> CodecError {
    CodecError::RecoveryShape(detail.into())
}

/// Computes `m` parity shards over a pack's `stored` bytes.
///
/// Refuses empty input, more than `MAX_PACK_STORED_LEN` bytes, and `m`
/// outside `1..=k`, where k is `data_shards(stored.len())`.
pub fn encode(stored: &[u8], m: u16) -> Result<Protection> {
    if stored.is_empty() {
        return Err(shape("no bytes to protect"));
    }
    let len = u32::try_from(stored.len())
        .ok()
        .filter(|&len| len <= MAX_PACK_STORED_LEN)
        .ok_or(CodecError::TooLarge)?;
    let k = data_shards(len);
    if !(1..=k).contains(&m) {
        return Err(shape(format!("{m} parity shards outside 1..={k}")));
    }
    let mut padded = stored.to_vec();
    padded.resize(usize::from(k) * SHARD_LEN, 0);
    let shards = reed_solomon_simd::encode(
        usize::from(k),
        usize::from(m),
        padded.chunks_exact(SHARD_LEN),
    )
    .map_err(|e| shape(e.to_string()))?;
    let hashes = padded
        .chunks_exact(SHARD_LEN)
        .chain(shards.iter().map(Vec::as_slice))
        .map(block_hash)
        .collect();
    Ok(Protection {
        parity: shards.concat(),
        hashes,
    })
}

/// Rebuilds a pack's stored bytes from what is left of them.
///
/// `blocks` and `parity` hold one entry per 4096-byte block of the pack
/// (zero-padded) and of its parity extent, `None` where a block couldn't be
/// read; `hashes` is the row's list. `pack` is the pack's own extent, which
/// says how long the result is and what it must hash to.
///
/// Returned bytes always match `pack.checksum`. A bad shape, fewer than k
/// blocks whose hash matches, or a result that fails the checksum are errors.
pub fn reconstruct(
    blocks: &[Option<Vec<u8>>],
    parity: &[Option<Vec<u8>>],
    hashes: &[[u8; 8]],
    pack: &ExtentRef,
) -> Result<Vec<u8>> {
    check_shape(blocks, parity, hashes, pack)?;
    let k = blocks.len();
    let data_present = present(blocks, hashes);
    let parity_present = present(parity, hashes.get(k..).unwrap_or_default());
    let found = data_present.len() + parity_present.len();
    if found < k {
        return Err(CodecError::RecoveryTooDamaged { found, needed: k });
    }
    let restored = if data_present.len() == k {
        BTreeMap::new()
    } else {
        reed_solomon_simd::decode(
            k,
            parity.len(),
            data_present.iter().copied(),
            parity_present,
        )
        .map_err(|e| shape(e.to_string()))?
    };
    let mut out = Vec::with_capacity(k * SHARD_LEN);
    let mut kept = data_present.into_iter().peekable();
    for index in 0..k {
        let block = match kept.next_if(|&(at, _)| at == index) {
            Some((_, block)) => block,
            None => restored
                .get(&index)
                .ok_or_else(|| shape(format!("block {index} was not restored")))?,
        };
        out.extend_from_slice(block);
    }
    out.truncate(pack.len as usize);
    if Checksum::of(&out) != pack.checksum {
        return Err(CodecError::RecoveryChecksum);
    }
    Ok(out)
}

/// Checks everything that bounds [`reconstruct`]'s work before any of it.
fn check_shape(
    blocks: &[Option<Vec<u8>>],
    parity: &[Option<Vec<u8>>],
    hashes: &[[u8; 8]],
    pack: &ExtentRef,
) -> Result<()> {
    let k = data_shards(pack.len);
    if !(1..=MAX_RECOVERY_DATA_SHARDS).contains(&k) {
        return Err(shape(format!(
            "pack of {} bytes has {k} blocks, outside 1..={MAX_RECOVERY_DATA_SHARDS}",
            pack.len
        )));
    }
    if blocks.len() != usize::from(k) {
        return Err(shape(format!(
            "{} data blocks for a pack of {k}",
            blocks.len()
        )));
    }
    if !(1..=blocks.len()).contains(&parity.len()) {
        return Err(shape(format!(
            "{} parity blocks outside 1..={k}",
            parity.len()
        )));
    }
    if hashes.len() != blocks.len() + parity.len() {
        return Err(shape(format!(
            "{} hashes for {} blocks",
            hashes.len(),
            blocks.len() + parity.len()
        )));
    }
    let odd = blocks
        .iter()
        .chain(parity)
        .flatten()
        .find(|block| block.len() != SHARD_LEN);
    match odd {
        Some(block) => Err(shape(format!("a block of {} bytes", block.len()))),
        None => Ok(()),
    }
}

/// The blocks whose hash matches, with their indexes, in order.
fn present<'a>(shards: &'a [Option<Vec<u8>>], hashes: &[[u8; 8]]) -> Vec<(usize, &'a [u8])> {
    shards
        .iter()
        .zip(hashes)
        .enumerate()
        .filter_map(|(index, (shard, hash))| {
            let block = shard.as_deref()?;
            (block_hash(block) == *hash).then_some((index, block))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use reed_solomon_simd::engine::NoSimd;
    use reed_solomon_simd::rate::{DefaultRateEncoder, RateEncoder};

    type Shards = Vec<Option<Vec<u8>>>;

    /// A simple generator, also the input of FORMAT.md's golden vectors.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 32
        }

        fn byte(&mut self) -> u8 {
            (self.next() >> 24) as u8
        }

        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.byte()).collect()
        }

        /// `count` distinct numbers below `below`.
        fn distinct(&mut self, count: usize, below: usize) -> Vec<usize> {
            let mut all: Vec<usize> = (0..below).collect();
            for i in 0..count {
                let j = i + self.next() as usize % (below - i);
                all.swap(i, j);
            }
            all.truncate(count);
            all
        }
    }

    fn pack_of(stored: &[u8]) -> ExtentRef {
        ExtentRef {
            slice_id: 0,
            len: stored.len() as u32,
            offset: 8192,
            checksum: Checksum::of(stored),
        }
    }

    /// What a reader holds for an undamaged pack: its blocks, zero-padded.
    fn split(stored: &[u8], protection: &Protection) -> (Shards, Shards) {
        let mut padded = stored.to_vec();
        padded.resize(stored.len().next_multiple_of(SHARD_LEN), 0);
        let shards = |bytes: &[u8]| -> Shards {
            bytes
                .chunks_exact(SHARD_LEN)
                .map(|block| Some(block.to_vec()))
                .collect()
        };
        (shards(&padded), shards(&protection.parity))
    }

    fn fixture(len: usize, m: u16) -> (Vec<u8>, Protection, Shards, Shards) {
        let stored = Lcg(len as u64).bytes(len);
        let protection = encode(&stored, m).unwrap();
        let (blocks, parity) = split(&stored, &protection);
        (stored, protection, blocks, parity)
    }

    /// Takes the shard at `index`, counting data blocks first, then parity.
    fn shard_at<'a>(
        blocks: &'a mut Shards,
        parity: &'a mut Shards,
        at: usize,
    ) -> &'a mut Option<Vec<u8>> {
        let k = blocks.len();
        if at < k {
            &mut blocks[at]
        } else {
            &mut parity[at - k]
        }
    }

    /// FORMAT.md's input: `(k - 1) × 4096 + 1000` bytes of `Lcg(1)`.
    fn golden_input(k: usize) -> Vec<u8> {
        Lcg(1).bytes((k - 1) * SHARD_LEN + 1000)
    }

    fn no_simd_parity(stored: &[u8], k: usize, m: usize) -> Vec<u8> {
        let mut padded = stored.to_vec();
        padded.resize(k * SHARD_LEN, 0);
        let mut encoder = DefaultRateEncoder::new(k, m, SHARD_LEN, NoSimd::new(), None).unwrap();
        for shard in padded.chunks_exact(SHARD_LEN) {
            encoder.add_original_shard(shard).unwrap();
        }
        let result = encoder.encode().unwrap();
        result.recovery_iter().flatten().copied().collect()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn golden_vectors_hold_on_the_default_engine_and_without_simd() {
        // The input as FORMAT.md defines it, worked out by hand.
        assert_eq!(golden_input(1)[..4], [108, 130, 165, 98]);
        // (k, m, BLAKE3-256 of the parity bytes), as in FORMAT.md. (4, 3)
        // takes the crate's low-rate path, the others its high-rate one.
        for (k, m, want) in [
            (
                4,
                3,
                "98ce94293fb916c8e49fa4223e3005741d6522c486aab099ea7971144545c75a",
            ),
            (
                20,
                2,
                "5282b93fc7266f8b0344ce48368a4c15837be8226c770e6f9c7ae7dd089220bb",
            ),
            (
                257,
                13,
                "d3e0e81b1a9abdca0dc79db636e2c0e4f4dc859c805804c5d25ec0d50535147a",
            ),
            (
                257,
                129,
                "b12e0375c6e79ee3a0cb51e7870e190c05a99a1f4012006d4bcf9deffbc81cf8",
            ),
        ] {
            let stored = golden_input(k);
            let portable = no_simd_parity(&stored, k, m);
            assert_eq!(hex(&Checksum::of(&portable).0), want, "({k}, {m})");
            let protection = encode(&stored, m as u16).unwrap();
            assert_eq!(protection.parity, portable, "({k}, {m})");
        }
    }

    #[test]
    fn with_one_block_and_one_parity_the_parity_is_the_padded_block() {
        let stored = [7u8; 100];
        let protection = encode(&stored, 1).unwrap();
        let mut padded = stored.to_vec();
        padded.resize(SHARD_LEN, 0);
        assert_eq!(protection.parity, padded);
        assert_eq!(protection.hashes, [block_hash(&padded); 2]);
    }

    #[test]
    fn a_last_block_of_one_byte_is_padded() {
        let (stored, protection, mut blocks, parity) = fixture(4097, 1);
        assert_eq!(protection.parity.len(), SHARD_LEN);
        assert_eq!(protection.hashes.len(), 3);
        let mut last = vec![0; SHARD_LEN];
        last[0] = stored[4096];
        assert_eq!(protection.hashes[1], block_hash(&last));
        assert_eq!(protection.hashes[2], block_hash(&protection.parity));
        blocks[1] = None;
        let back = reconstruct(&blocks, &parity, &protection.hashes, &pack_of(&stored));
        assert_eq!(back.unwrap(), stored);
    }

    #[test]
    fn undamaged_blocks_assemble_without_any_parity() {
        let (stored, protection, blocks, _) = fixture(10_000, 2);
        let back = reconstruct(
            &blocks,
            &[None, None],
            &protection.hashes,
            &pack_of(&stored),
        );
        assert_eq!(back.unwrap(), stored);
    }

    #[test]
    fn m_erasures_anywhere_reconstruct_and_m_plus_one_do_not() {
        for (k, m) in [(1u16, 1u16), (16, 1), (20, 2), (257, 13), (257, 129)] {
            let k_len = usize::from(k);
            let len = (k_len - 1) * SHARD_LEN + 777;
            let (stored, protection, blocks, parity) = fixture(len, m);
            let pack = pack_of(&stored);
            let total = k_len + usize::from(m);
            let mut rng = Lcg(u64::from(k) << 16 | u64::from(m));
            for _ in 0..8 {
                let (mut b, mut p) = (blocks.clone(), parity.clone());
                let holes = rng.distinct(usize::from(m) + 1, total);
                for &at in &holes[1..] {
                    *shard_at(&mut b, &mut p, at) = None;
                }
                let back = reconstruct(&b, &p, &protection.hashes, &pack);
                assert_eq!(back.as_ref(), Ok(&stored), "({k}, {m}) {holes:?}");
                *shard_at(&mut b, &mut p, holes[0]) = None;
                assert_eq!(
                    reconstruct(&b, &p, &protection.hashes, &pack),
                    Err(CodecError::RecoveryTooDamaged {
                        found: k_len - 1,
                        needed: k_len
                    }),
                    "({k}, {m}) {holes:?}"
                );
            }
        }
    }

    #[test]
    fn a_flipped_bit_in_parity_excludes_that_block() {
        // Without the hash this decodes "successfully" into wrong bytes.
        let (stored, protection, mut blocks, mut parity) = fixture(16 * SHARD_LEN, 2);
        let pack = pack_of(&stored);
        blocks[3] = None;
        parity[0].as_mut().unwrap()[100] ^= 1;
        let back = reconstruct(&blocks, &parity, &protection.hashes, &pack);
        assert_eq!(back.as_ref(), Ok(&stored));
        // The other parity block is the only one left that could help.
        blocks[4] = None;
        assert_eq!(
            reconstruct(&blocks, &parity, &protection.hashes, &pack),
            Err(CodecError::RecoveryTooDamaged {
                found: 15,
                needed: 16
            })
        );
    }

    #[test]
    fn a_flipped_bit_in_a_data_block_is_an_erasure() {
        let (stored, protection, mut blocks, parity) = fixture(5 * SHARD_LEN, 1);
        let pack = pack_of(&stored);
        blocks[2].as_mut().unwrap()[0] ^= 0x80;
        let back = reconstruct(&blocks, &parity, &protection.hashes, &pack);
        assert_eq!(back.as_ref(), Ok(&stored));
        blocks[3].as_mut().unwrap()[4095] ^= 1;
        assert!(matches!(
            reconstruct(&blocks, &parity, &protection.hashes, &pack),
            Err(CodecError::RecoveryTooDamaged { .. })
        ));
    }

    #[test]
    fn hashes_that_vouch_for_forged_blocks_fail_the_end_check() {
        let (stored, mut protection, mut blocks, mut parity) = fixture(6 * SHARD_LEN, 2);
        let pack = pack_of(&stored);
        let forged = vec![0x5a; SHARD_LEN];
        protection.hashes[6] = block_hash(&forged);
        parity[0] = Some(forged.clone());
        blocks[1] = None;
        assert_eq!(
            reconstruct(&blocks, &parity, &protection.hashes, &pack),
            Err(CodecError::RecoveryChecksum)
        );
        // The same for a forged data block, where nothing needs decoding.
        let (_, mut protection, mut blocks, parity) = fixture(6 * SHARD_LEN, 2);
        protection.hashes[0] = block_hash(&forged);
        blocks[0] = Some(forged);
        assert_eq!(
            reconstruct(&blocks, &parity, &protection.hashes, &pack),
            Err(CodecError::RecoveryChecksum)
        );
    }

    #[test]
    fn a_wrong_shape_is_refused_before_any_work() {
        let (stored, p, blocks, parity) = fixture(3 * SHARD_LEN, 2);
        let pack = pack_of(&stored);
        let refused =
            |b: &[Option<Vec<u8>>], q: &[Option<Vec<u8>>], h: &[[u8; 8]], e: &ExtentRef| {
                let got = reconstruct(b, q, h, e);
                assert!(matches!(got, Err(CodecError::RecoveryShape(_))), "{got:?}");
            };
        let more = |shards: &Shards, n: usize| -> Shards {
            shards.iter().cloned().cycle().take(n).collect()
        };
        // Data blocks: one short, one over, none for an empty pack.
        refused(&blocks[..2], &parity, &p.hashes, &pack);
        refused(&more(&blocks, 4), &parity, &p.hashes, &pack);
        refused(&[], &parity, &p.hashes, &ExtentRef { len: 0, ..pack });
        // More blocks than a pack can have, with the shape otherwise right.
        let huge = ExtentRef {
            len: 258 * 4096,
            ..pack
        };
        refused(&vec![None; 258], &parity, &vec![[0; 8]; 260], &huge);
        let wrapped = ExtentRef {
            len: 65536 * 4096,
            ..pack
        };
        refused(&[], &parity, &p.hashes[..2], &wrapped);
        // Parity blocks: none, more than k.
        refused(&blocks, &[], &p.hashes[..3], &pack);
        refused(&blocks, &more(&parity, 4), &[[0; 8]; 7], &pack);
        // Hashes: one short, one over.
        refused(&blocks, &parity, &p.hashes[..4], &pack);
        refused(&blocks, &parity, &[[0; 8]; 6], &pack);
        // Blocks of the wrong length, data and parity.
        for len in [0, 4095, 4097] {
            let mut bad = blocks.clone();
            bad[1] = Some(vec![0; len]);
            refused(&bad, &parity, &p.hashes, &pack);
            let mut bad = parity.clone();
            bad[1] = Some(vec![0; len]);
            refused(&blocks, &bad, &p.hashes, &pack);
        }
    }

    #[test]
    fn encode_refuses_what_a_pack_cannot_be() {
        assert!(matches!(encode(&[], 1), Err(CodecError::RecoveryShape(_))));
        let stored = vec![1; 2 * SHARD_LEN];
        assert!(matches!(
            encode(&stored, 0),
            Err(CodecError::RecoveryShape(_))
        ));
        assert!(matches!(
            encode(&stored, 3),
            Err(CodecError::RecoveryShape(_))
        ));
        assert!(encode(&stored, 2).is_ok());
        let largest = vec![1; MAX_PACK_STORED_LEN as usize];
        assert_eq!(encode(&largest, 257).unwrap().hashes.len(), 514);
        let over = vec![1; MAX_PACK_STORED_LEN as usize + 1];
        assert_eq!(encode(&over, 1), Err(CodecError::TooLarge));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Whatever happens to blocks, parity and hashes, an `Ok` is the pack.
        #[test]
        fn a_returned_ok_always_hashes_to_the_checksum(
            len in 1usize..40_000,
            m_seed: u16,
            seed: u64,
            damage in proptest::collection::vec((any::<u16>(), 0u8..4, any::<u16>()), 0..12),
        ) {
            let stored = Lcg(seed).bytes(len);
            let k = data_shards(len as u32);
            let m = m_seed % k + 1;
            let mut protection = encode(&stored, m).unwrap();
            let (mut blocks, mut parity) = split(&stored, &protection);
            let total = usize::from(k + m);
            for (at, kind, byte) in damage {
                let at = usize::from(at) % total;
                let byte = usize::from(byte) % SHARD_LEN;
                let shard = shard_at(&mut blocks, &mut parity, at);
                match kind {
                    0 => *shard = None,
                    1 => {
                        if let Some(block) = shard {
                            block[byte] ^= 1;
                        }
                    }
                    // A forgery the row vouches for.
                    2 => {
                        if let Some(block) = shard {
                            block[byte] ^= 1;
                            protection.hashes[at] = block_hash(block);
                        }
                    }
                    _ => protection.hashes[at][0] ^= 1,
                }
            }
            let pack = pack_of(&stored);
            if let Ok(bytes) = reconstruct(&blocks, &parity, &protection.hashes, &pack) {
                prop_assert_eq!(Checksum::of(&bytes), pack.checksum);
                prop_assert_eq!(bytes, stored);
            }
        }
    }
}
