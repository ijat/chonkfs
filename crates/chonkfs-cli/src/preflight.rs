//! Checks an image can be opened for writing, without writing to it.
//!
//! A writable `Store::open` commits (it marks the image open), and closing it
//! again marks it clean: an image a command then refuses would come out
//! changed, and a crashed one would lose its "not closed cleanly" marker. So
//! commands that write first read the image through a read-only open, and the
//! refusals that depend on its contents (no file system, unknown schema,
//! missing features) happen here, before any writable open.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chonkfs_core::{Volume, VolumeOptions};
use chonkfs_format::FeatureSet;
use chonkfs_meta::Meta;
use chonkfs_store::{FileBacking, OpenOptions, Store};

/// Opens `path` read-only through store, metadata and volume, then closes it
/// again, and returns its feature bits. Takes the shared lock, so an image in
/// use elsewhere is refused here; the lock is gone when this returns.
///
/// What only a writable open can hit (unknown read-only-compatible features,
/// writing orphan purges) still fails in the writable open, which refuses
/// those before it writes.
pub(crate) fn probe(path: &Path) -> Result<FeatureSet> {
    open_read_only(path).map(|(_, features)| features)
}

/// Like [`probe`], but hands over the volume, for refusals that depend on
/// its contents. It holds the shared lock until dropped.
pub(crate) fn open_read_only(path: &Path) -> Result<(Volume, FeatureSet)> {
    let backing =
        FileBacking::open(path, false).with_context(|| format!("can't open {}", path.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .with_context(|| format!("can't open {}", path.display()))?;
    let features = store.features()?;
    let meta = Meta::open(Arc::new(store))?;
    Ok((Volume::open(meta, VolumeOptions::default())?, features))
}

/// Opens `path` for writing through store, metadata and volume, for a
/// command that changes an unmounted image. Call [`probe`] or
/// [`open_read_only`] first. Takes the exclusive lock, so a mounted image is
/// refused. A failure after the store opened closes it again, so the refusal
/// doesn't leave the image looking crashed.
pub(crate) fn open_writable(path: &Path, opts: VolumeOptions) -> Result<Volume> {
    let backing = FileBacking::open(path, true)
        .with_context(|| format!("can't open {} for writing", path.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .with_context(|| format!("can't open {}", path.display()))?;
    let store = Arc::new(store);
    let opened = Meta::open(store.clone())
        .map_err(anyhow::Error::from)
        .and_then(|meta| Ok(Volume::open(meta, opts)?));
    if opened.is_err() {
        // Nothing else holds the store now (meta and volume were dropped).
        if let Some(store) = Arc::into_inner(store) {
            let _ = store.close();
        }
    }
    opened
}
