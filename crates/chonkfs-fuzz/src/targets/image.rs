//! Target `image`: a whole image file.

use chonkfs_core::fsck;
use chonkfs_format::HEADER_SIZE;

use super::seal::reseal_image_headers;
use super::sim::open_store;
use chonkfs_meta::Meta;

/// Rollback depths the flag byte selects among: the ring holds 8 roots, so
/// 0..=7 are real and 8 is one past the oldest (`NoSuchRoot`).
const ROLLBACKS: u8 = 9;

/// `[flags][image bytes]`: bit 0 opens writable, the rest pick the rollback
/// depth. An image big enough to hold both header slots and a tail copy gets
/// their checksums recomputed first, so the fuzzer reaches the root, allocator
/// and page-table parsing behind them. Then open the store, the metadata, and
/// (read-only) check the file system.
pub fn image(data: &[u8]) {
    let Some((&flags, bytes)) = data.split_first() else {
        return;
    };
    let mut image = bytes.to_vec();
    if image.len() >= 3 * HEADER_SIZE {
        reseal_image_headers(&mut image);
    }
    let writable = flags & 1 != 0;
    let rollback = usize::from((flags >> 1) % ROLLBACKS);
    let Some((_, store)) = open_store(image, writable, rollback) else {
        return;
    };
    let Ok(mut meta) = Meta::open(store) else {
        return;
    };
    if !writable {
        let _ = fsck(&mut meta);
    }
}
