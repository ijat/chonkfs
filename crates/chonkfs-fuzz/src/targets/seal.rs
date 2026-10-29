//! Recomputing header checksums, so a mutated header gets past the one check
//! a fuzzer can't satisfy by chance and reaches the field parsing behind it.

use chonkfs_format::{Checksum, HEADER_SIZE, MAGIC};

/// Where a header copy's BLAKE3 checksum starts (FORMAT.md → Header): the
/// last 32 bytes, covering all before them.
const CHECKSUM_OFFSET: usize = HEADER_SIZE - 32;

/// Rewrites the checksum of the header copy in `copy` (exactly
/// [`HEADER_SIZE`] bytes; anything else is left alone).
pub fn reseal_header(copy: &mut [u8]) {
    if copy.len() != HEADER_SIZE {
        return;
    }
    let sum = Checksum::of(&copy[..CHECKSUM_OFFSET]);
    copy[CHECKSUM_OFFSET..].copy_from_slice(&sum.0);
}

/// Reseals header slots A and B and the tail copy of a whole image, each only
/// if it starts with the magic: a chunk that isn't a header stays as it is,
/// so extent data under a missing tail copy is never rewritten.
pub fn reseal_image_headers(image: &mut [u8]) {
    let Some(tail_at) = image.len().checked_sub(HEADER_SIZE) else {
        return;
    };
    for at in [0, HEADER_SIZE, tail_at] {
        if let Some(copy) = image.get_mut(at..at + HEADER_SIZE)
            && copy.starts_with(&MAGIC)
        {
            reseal_header(copy);
        }
    }
}
