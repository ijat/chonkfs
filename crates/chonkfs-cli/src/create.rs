//! `chonkfs create`: a new image with an empty file system (root directory
//! owned by the caller).

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chonkfs_core::{Owner, SystemClock, Volume};
use chonkfs_format::{CREATE_FEATURES, Settings};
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
    println!("created {}", path.display());
    Ok(())
}

fn init(backing: FileBacking, settings: Settings) -> Result<()> {
    let store = Store::create(
        backing,
        CreateOptions {
            settings,
            features: CREATE_FEATURES,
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
