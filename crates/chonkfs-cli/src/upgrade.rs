//! `chonkfs upgrade`: the only way an existing image gains feature bits.
//! Opening or mounting never does (FORMAT.md → Feature bits).

use std::path::Path;

use anyhow::{Context, Result};
use chonkfs_format::{CREATE_FEATURES, FeatureSet, INCOMPAT_COMPRESSED_META, INCOMPAT_PACKED};
use chonkfs_store::{FileBacking, OpenOptions, Store};

/// Each `incompat` bit `create` sets, with the oldest chonkfs that can open
/// an image that has it. A new bit gets a row here when it joins
/// [`CREATE_FEATURES`] (a test keeps the two in step).
const FIRST_VERSIONS: [(u64, &str); 2] = [
    (INCOMPAT_PACKED, "0.2.0"),
    (INCOMPAT_COMPRESSED_META, "0.3.0"),
];

/// What enabling `add` means for older chonkfs, one line per bit.
fn consequences(add: &FeatureSet) -> Vec<String> {
    FIRST_VERSIONS
        .iter()
        .filter(|(bit, _)| add.incompat & bit != 0)
        .map(|&(bit, version)| {
            let name = FeatureSet {
                incompat: bit,
                ..FeatureSet::default()
            }
            .describe();
            format!("{name}: chonkfs older than {version} will no longer open this image")
        })
        .collect()
}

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
    let consequences = consequences(&add);
    if dry_run {
        crate::out!("would enable {names} on {}", path.display());
        for c in &consequences {
            crate::out!("{c}");
        }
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
    for c in &consequences {
        crate::out!("{c}");
    }
    if add.has_compressed_meta() {
        crate::out!(
            "metadata is stored compressed as it changes; `chonkfs squeeze --compact` converts the rest now"
        );
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every bit `create` sets names the version that introduced it.
    #[test]
    fn every_created_bit_has_a_first_version() {
        let named = FIRST_VERSIONS.iter().fold(0, |acc, (bit, _)| acc | bit);
        assert_eq!(named, CREATE_FEATURES.incompat);
        assert_eq!((CREATE_FEATURES.compat, CREATE_FEATURES.ro_compat), (0, 0));
        assert_eq!(
            consequences(&CREATE_FEATURES),
            [
                "packed: chonkfs older than 0.2.0 will no longer open this image",
                "compressed-meta: chonkfs older than 0.3.0 will no longer open this image",
            ]
        );
    }
}
