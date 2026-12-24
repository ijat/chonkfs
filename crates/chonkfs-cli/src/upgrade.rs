//! `chonkfs upgrade`: the only way an existing image gains feature bits.
//! Opening or mounting never does (FORMAT.md → Feature bits).

use std::path::Path;

use anyhow::{Context, Result};
use chonkfs_crypt::Unlock;
use chonkfs_format::{
    FeatureSet, INCOMPAT_COMPRESSED_META, INCOMPAT_PACKED, RO_COMPAT_RECOVERY, create_features,
};
use chonkfs_store::{FileBacking, OpenOptions};

use crate::preflight;

/// Each bit `create` can set, with the oldest chonkfs that can still use an
/// image that has it. A new bit gets a row here when it joins
/// `CREATE_FEATURES` (a test keeps the two in step).
const FIRST_VERSIONS: [(FeatureSet, &str); 3] = [
    (
        FeatureSet {
            compat: 0,
            ro_compat: 0,
            incompat: INCOMPAT_PACKED,
        },
        "0.2.0",
    ),
    (
        FeatureSet {
            compat: 0,
            ro_compat: 0,
            incompat: INCOMPAT_COMPRESSED_META,
        },
        "0.3.0",
    ),
    (
        FeatureSet {
            compat: 0,
            ro_compat: RO_COMPAT_RECOVERY,
            incompat: 0,
        },
        "0.4.0",
    ),
];

/// What enabling `add` means for older chonkfs, one line per bit: an older
/// build refuses an `incompat` bit outright, and only reads with a
/// `ro_compat` one.
fn consequences(add: &FeatureSet) -> Vec<String> {
    FIRST_VERSIONS
        .iter()
        .filter(|(bit, _)| add.contains(bit))
        .map(|(bit, version)| {
            let name = bit.describe();
            if bit.incompat != 0 {
                format!("{name}: chonkfs older than {version} will no longer open this image")
            } else {
                format!(
                    "{name}: chonkfs older than {version} can then open this image read-only only"
                )
            }
        })
        .collect()
}

/// What `upgrade` will do to an image.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    /// The bits to set.
    add: FeatureSet,
    /// The image stays without `recovery` because its percentage is 0.
    recovery_stays_off: bool,
}

impl Plan {
    /// The plan for an image with the bits `have` at `recovery_percent`.
    fn new(have: &FeatureSet, recovery_percent: u8) -> Self {
        Self {
            add: create_features(recovery_percent).difference(have),
            recovery_stays_off: recovery_percent == 0 && !have.has_recovery(),
        }
    }

    /// What to say about recovery, whatever else the run does.
    fn recovery_note(&self) -> Option<&'static str> {
        if self.recovery_stays_off {
            Some(
                "recovery stays off: this image was created with `--recovery 0`, so it has \
                 nothing to protect, and it stays writable by older chonkfs",
            )
        } else if self.add.has_recovery() {
            Some("the next `chonkfs squeeze` adds the recovery data")
        } else {
            None
        }
    }
}

pub(crate) fn run(path: &Path, dry_run: bool, way: Option<&Unlock>) -> Result<u8> {
    let plan = read_plan(path, way)?;
    let add = plan.add;
    if add.is_empty() {
        crate::out!(
            "nothing to do: {} already has every feature this chonkfs sets on it",
            path.display()
        );
        if let Some(note) = plan.recovery_note() {
            crate::out!("{note}");
        }
        return Ok(0);
    }
    let names = add.describe();
    let consequences = consequences(&add);
    if dry_run {
        crate::out!("would enable {names} on {}", path.display());
        for c in &consequences {
            crate::out!("{c}");
        }
        if let Some(note) = plan.recovery_note() {
            crate::out!("{note}");
        }
        crate::out!("dry run: nothing was written");
        return Ok(0);
    }

    let backing = FileBacking::open(path, true)
        .with_context(|| format!("can't open {} for writing", path.display()))?;
    let (store, _) = preflight::open_store(
        backing,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
        way,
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
    if let Some(note) = plan.recovery_note() {
        crate::out!("{note}");
    }
    Ok(0)
}

/// What the image lacks of what `create` would give it. Reads it without
/// opening it for writing, so a dry run (or nothing to do) leaves the file
/// untouched, and an image in use elsewhere is refused here, like `check` does.
fn read_plan(path: &Path, way: Option<&Unlock>) -> Result<Plan> {
    let backing =
        FileBacking::open(path, false).with_context(|| format!("can't open {}", path.display()))?;
    let (store, _) = preflight::open_store(
        backing,
        OpenOptions {
            writable: false,
            rollback: 0,
        },
        way,
    )?;
    let percent = store.header()?.settings.recovery_percent;
    Ok(Plan::new(&store.features()?, percent))
}

#[cfg(test)]
mod tests {
    use chonkfs_format::CREATE_FEATURES;

    use super::*;

    /// Every bit `create` sets, in any of the sets, names the version that
    /// introduced it.
    #[test]
    fn every_created_bit_has_a_first_version() {
        let named = FIRST_VERSIONS
            .iter()
            .fold(FeatureSet::default(), |acc, (bit, _)| acc.union(bit));
        assert_eq!(named, CREATE_FEATURES);
        for percent in [0, 5] {
            assert!(named.contains(&create_features(percent)));
        }
        assert_eq!(
            consequences(&CREATE_FEATURES),
            [
                "packed: chonkfs older than 0.2.0 will no longer open this image",
                "compressed-meta: chonkfs older than 0.3.0 will no longer open this image",
                "recovery: chonkfs older than 0.4.0 can then open this image read-only only",
            ]
        );
    }

    #[test]
    fn a_zero_percent_image_gets_everything_but_recovery_and_is_told_why() {
        let plan = Plan::new(&FeatureSet::default(), 0);
        assert_eq!(plan.add, create_features(0));
        assert!(
            plan.recovery_note()
                .unwrap()
                .starts_with("recovery stays off")
        );

        let plan = Plan::new(&create_features(0), 0);
        assert!(plan.add.is_empty());
        assert!(
            plan.recovery_note()
                .unwrap()
                .starts_with("recovery stays off")
        );
    }

    #[test]
    fn a_nonzero_image_gains_recovery_once() {
        let plan = Plan::new(&create_features(0), 5);
        assert_eq!(plan.add.describe(), "recovery");
        assert!(
            plan.recovery_note()
                .unwrap()
                .contains("next `chonkfs squeeze`")
        );

        let plan = Plan::new(&CREATE_FEATURES, 5);
        assert!(plan.add.is_empty());
        assert_eq!(plan.recovery_note(), None);
    }

    /// The bit can't come off, so an image that has it isn't told it's off.
    #[test]
    fn a_zero_percent_image_with_the_bit_has_nothing_to_hear() {
        let plan = Plan::new(&CREATE_FEATURES, 0);
        assert!(plan.add.is_empty());
        assert_eq!(plan.recovery_note(), None);
    }
}
