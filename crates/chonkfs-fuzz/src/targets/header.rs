//! Target `header`: one header copy.

use std::hint::black_box;

use chonkfs_format::{HEADER_SIZE, Header};

use super::seal::reseal_header;

/// Decodes `data` (at most one header's 4096 bytes, zero-padded) as a header
/// copy, as it is and with its checksum recomputed, and reads everything the
/// store reads from a header that decodes.
pub fn header(data: &[u8]) {
    let mut copy = [0u8; HEADER_SIZE];
    let n = data.len().min(HEADER_SIZE);
    copy[..n].copy_from_slice(&data[..n]);
    read(&copy);
    reseal_header(&mut copy);
    read(&copy);
}

fn read(copy: &[u8]) {
    let Ok(h) = Header::decode(copy) else {
        return;
    };
    black_box(h.current_root());
    for root in &h.roots {
        black_box((root.seq, root.data_end, root.alloc, root.meta));
    }
}
