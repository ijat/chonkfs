//! Target `meta_block`: one stored metadata block.

use chonkfs_meta::decode_coded_block;

/// `[codec u16 LE][transform u16 LE][stored bytes]`: the limits check and the
/// read-time decode a metadata page read does.
pub fn meta_block(data: &[u8]) {
    let Some((head, stored)) = data.split_at_checked(4) else {
        return;
    };
    let codec = u16::from_le_bytes([head[0], head[1]]);
    let transform = u16::from_le_bytes([head[2], head[3]]);
    let _ = decode_coded_block(codec, transform, stored);
}
