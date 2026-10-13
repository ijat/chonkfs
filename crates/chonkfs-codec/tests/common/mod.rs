//! Deterministic inputs shared by the integration tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

use chonkfs_codec::CodecRegistry;
use chonkfs_format::CodecId;

/// Every codec the build ships, as `(id, name)`.
pub const CODECS: [(CodecId, &str); 3] = [
    (CodecId::RAW, "raw"),
    (CodecId::ZSTD, "zstd"),
    (CodecId::XZ, "xz"),
];

/// The sizes the plan names: one byte, one block, a whole pack.
pub const SIZES: [usize; 3] = [1, 4096, 1 << 20];

pub fn registry() -> CodecRegistry {
    CodecRegistry::builtin()
}

/// xorshift bytes: incompressible for every codec here.
pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Repetitive English-ish text: compresses well, and is text.
pub fn text(len: usize) -> Vec<u8> {
    let line = b"the quick brown fox jumps over the lazy dog, again and again; ";
    line.iter().copied().cycle().take(len).collect()
}

pub fn zeros(len: usize) -> Vec<u8> {
    vec![0; len]
}

/// The three input shapes at one size.
pub fn inputs(len: usize) -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("text", text(len)),
        ("noise", noise(len, 7)),
        ("zeros", zeros(len)),
    ]
}
