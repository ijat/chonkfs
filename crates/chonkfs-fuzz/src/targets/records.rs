//! Target `records`: the two structures stored in mirrored extents.

use chonkfs_format::{AllocState, MetaPageTable};

/// `[selector][record bytes]`: an even selector decodes an allocator state, an
/// odd one a metadata page table (kind 2 or 3).
pub fn records(data: &[u8]) {
    let Some((&sel, bytes)) = data.split_first() else {
        return;
    };
    if sel % 2 == 0 {
        let _ = AllocState::decode(bytes);
    } else {
        let _ = MetaPageTable::decode(bytes);
    }
}
