//! `chonkfs create`: a new image with an empty file system (root directory
//! owned by the caller).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chonkfs_core::{SystemClock, Volume};
use chonkfs_crypt::{NewKeys, Unlock};
use chonkfs_format::{INCOMPAT_ENCRYPTED, Settings, create_features};
use chonkfs_meta::Meta;
use chonkfs_store::{CreateOptions, FileBacking, Store};

use crate::key;
use crate::saved::Saved;
use crate::unlock::Wiped;

/// `create --encrypt`.
pub(crate) struct Encrypt {
    /// Where the volume's first key file is made.
    pub(crate) new_key_file: PathBuf,
    /// Whether the volume gets a recovery code too.
    pub(crate) recovery_code: bool,
    /// Whether this computer keeps a key of its own for it.
    pub(crate) save_key: bool,
}

/// The keys of a volume about to be made, and what its owner is to be told.
struct Keys {
    keys: NewKeys,
    key_file: PathBuf,
    /// The recovery code as text, printed once the volume exists.
    code: Option<Wiped>,
}

pub(crate) fn run(path: &Path, settings: Settings, encrypt: Option<&Encrypt>) -> Result<()> {
    // Before anything is created, so that a refusal leaves nothing behind.
    let saved = encrypt
        .filter(|e| e.save_key)
        .map(|_| {
            let saved = Saved::open(None);
            key::check_can_save(&saved).map(|()| saved)
        })
        .transpose()?;
    // The key file is durable before the image exists: an image whose key was
    // lost on the way could never be opened.
    let keys = encrypt.map(|e| new_keys(path, e)).transpose()?;
    let kept = keys
        .as_ref()
        .map(|k| format!("the key file {} was made and is kept", k.key_file.display()));
    let (new, key_file, code) = match keys {
        None => (None, None, None),
        Some(k) => (Some(k.keys), Some(k.key_file), k.code),
    };
    let made = make(path, settings, new);
    if let Some(kept) = kept {
        made.context(kept)?;
    } else {
        made?;
    }
    let len = std::fs::metadata(path).map_or(0, |m| m.len());
    let mut features = create_features(settings.recovery_percent);
    if key_file.is_some() {
        features.incompat |= INCOMPAT_ENCRYPTED;
    }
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
        features.describe()
    );
    if let Some(key_file) = key_file {
        crate::out!(
            "key file  {} (keep a copy somewhere safe)",
            key_file.display()
        );
        let without = match code {
            Some(code) => {
                key::print_code(&code)?;
                "the key file or the recovery code"
            }
            None => "the key file",
        };
        crate::out!("note      without {without}, nothing in this volume can ever be read");
        if let Some(saved) = &saved {
            key::save_new_volume(saved, path, &key_file);
        }
    }
    crate::step!(
        "writes are stored as they come; data is compressed later, in the background of a \
         mount once the volume is idle (or now: eject, then `chonkfs squeeze`)"
    );
    Ok(())
}

/// Makes the key file and the keys of an encrypted volume at `image`.
fn new_keys(image: &Path, encrypt: &Encrypt) -> Result<Keys> {
    // Before a key file is made for an image that can't be.
    if std::fs::symlink_metadata(image).is_ok() {
        bail!("can't create {}: it already exists", image.display());
    }
    let key_file = &encrypt.new_key_file;
    if std::path::absolute(key_file)? == std::path::absolute(image)? {
        bail!("the key file and the image can't be the same file");
    }
    let mut keys = NewKeys::generate()?;
    let key = key::make_key_file(key_file, image)?;
    keys.add(Unlock::KeyFile(key), key::file_label(key_file)?);
    let code = encrypt
        .recovery_code
        .then(|| key::add_recovery_code(&mut keys))
        .transpose()?;
    Ok(Keys {
        keys,
        key_file: key_file.clone(),
        code,
    })
}

/// Creates the image; a failure leaves none.
fn make(path: &Path, settings: Settings, keys: Option<NewKeys>) -> Result<()> {
    let backing =
        FileBacking::create(path).with_context(|| format!("can't create {}", path.display()))?;
    let res = init(backing, settings, keys);
    if res.is_err() {
        // The file is ours and half-initialised; don't leave it behind.
        let _ = std::fs::remove_file(path);
    }
    res
}

fn init(backing: FileBacking, settings: Settings, keys: Option<NewKeys>) -> Result<()> {
    let opts = CreateOptions {
        settings,
        features: create_features(settings.recovery_percent),
        image_uuid: None,
    };
    let store = match keys {
        None => Store::create(backing, opts)?,
        Some(keys) => Store::create_encrypted(backing, opts, keys)?,
    };
    let meta = Meta::create(Arc::new(store))?;
    Volume::format(&meta, crate::platform::volume_owner(), &SystemClock)?;
    let store = meta.close()?;
    Arc::into_inner(store)
        .context("store still shared after closing metadata")?
        .close()?;
    Ok(())
}
