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
    Volume::open(meta, VolumeOptions::default())?;
    Ok(features)
}
