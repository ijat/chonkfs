//! `chonkfs create`: a new image with an empty file system (root directory
//! owned by the caller).

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chonkfs_core::{Owner, SystemClock, Volume};
use chonkfs_format::{Settings, create_features};
use chonkfs_meta::Meta;
use chonkfs_store::{CreateOptions, FileBacking, Store};

pub(crate) fn run(path: &Path, settings: Settings) -> Result<()> {
    let backing =
        FileBacking::create(path).with_context(|| format!("can't create {}", path.display()))?;
    let res = init(backing, settings);
    if res.is_err() {
        // The file is ours and half-initialised; don't leave it behind.
        let _ = std::fs::remove_file(path);
    }
    res?;
    let len = std::fs::metadata(path).map_or(0, |m| m.len());
    crate::out!("created {} ({})", path.display(), crate::ui::bytes(len));
    crate::out!(
        "settings  compression {}, {}, features {}",
        match settings.level {
            chonkfs_format::Level::None => "none",
            chonkfs_format::Level::Balanced => "balanced",
            chonkfs_format::Level::Max => "max",
        },
        if settings.case_sensitive {
            "case-sensitive"
        } else {
            "case-insensitive"
        },
        create_features(settings.recovery_percent).describe()
    );
    crate::step!(
        "writes are stored as they come; data is compressed later, in the background of a \
         mount once the volume is idle (or now: eject, then `chonkfs squeeze`)"
    );
    Ok(())
}

fn init(backing: FileBacking, settings: Settings) -> Result<()> {
    let store = Store::create(
        backing,
        CreateOptions {
            settings,
            features: create_features(settings.recovery_percent),
            image_uuid: None,
        },
    )?;
    let meta = Meta::create(Arc::new(store))?;
    let owner = Owner {
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    };
    Volume::format(&meta, owner, &SystemClock)?;
    let store = meta.close()?;
    Arc::into_inner(store)
        .context("store still shared after closing metadata")?
        .close()?;
    Ok(())
}
