//! `chonkfs upgrade`: the only way an existing image gains feature bits.
//! Opening or mounting never does (FORMAT.md → Feature bits).

use std::path::Path;

use anyhow::{Context, Result};
use chonkfs_format::{CREATE_FEATURES, FeatureSet};
use chonkfs_store::{FileBacking, OpenOptions, Store};

/// Oldest chonkfs that can open an image with [`CREATE_FEATURES`].
const FIRST_VERSION: &str = "0.2.0";

pub(crate) fn run(path: &Path, dry_run: bool) -> Result<u8> {
    let add = features_to_add(path)?;
    if add.is_empty() {
        crate::out!(
            "nothing to do: {} already has every feature this chonkfs sets",
            path.display()
        );
        return Ok(0);
    }
    let names = add.describe();
    let consequence = format!("chonkfs older than {FIRST_VERSION} will no longer open this image");
    if dry_run {
        crate::out!("would enable {names} on {}", path.display());
        crate::out!("{consequence}");
        crate::out!("dry run: nothing was written");
        return Ok(0);
    }

    let backing = FileBacking::open(path, true)
        .with_context(|| format!("can't open {} for writing", path.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )?;
    store.enable_features(add)?;
    store.close()?;
    crate::out!("enabled {names} on {}", path.display());
    crate::out!("{consequence}");
    Ok(0)
}

/// What the image lacks of [`CREATE_FEATURES`]. Reads it without opening it
/// for writing, so a dry run (or nothing to do) leaves the file untouched,
/// and an image in use elsewhere is refused here, like `check` does.
fn features_to_add(path: &Path) -> Result<FeatureSet> {
    let backing =
        FileBacking::open(path, false).with_context(|| format!("can't open {}", path.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )?;
    Ok(CREATE_FEATURES.difference(&store.features()?))
}
