//! Opening image bytes on a simulated disk, the only backing targets use.

use std::sync::Arc;

use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};

/// Opens `image` on a fresh simulated disk at root `rollback`; the disk comes
/// back too, to read the image after writes.
pub(crate) fn open_store(
    image: Vec<u8>,
    writable: bool,
    rollback: usize,
) -> Option<(Arc<SimDisk>, Arc<Store>)> {
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(disk.clone(), OpenOptions { writable, rollback }).ok()?;
    Some((disk, Arc::new(store)))
}

/// [`open_store`] and the metadata store of its current root.
pub(crate) fn open_meta(image: Vec<u8>, writable: bool) -> Option<(Arc<SimDisk>, Meta)> {
    let (disk, store) = open_store(image, writable, 0)?;
    Some((disk, Meta::open(store).ok()?))
}
