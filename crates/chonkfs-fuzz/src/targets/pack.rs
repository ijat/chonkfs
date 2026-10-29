//! Target `pack`: one pack's stored bytes under its record.

use chonkfs_core::testing::decode_pack_stored;
use chonkfs_format::PackRecord;

/// `[60-byte pack record][stored bytes]`: the record's caps apply, then the
/// transform and codec are undone as a read of the pack would. The stored
/// bytes must be as long as the record's extent says, as a read of the extent
/// would return them.
pub fn pack(data: &[u8]) {
    let Some((head, stored)) = data.split_at_checked(PackRecord::ENCODED_LEN) else {
        return;
    };
    let Ok(rec) = PackRecord::decode(head) else {
        return;
    };
    if u64::try_from(stored.len()) != Ok(u64::from(rec.extent.len)) {
        return;
    }
    let _ = decode_pack_stored(&rec, stored);
}
