//! No saved keys: Linux has no one store this version uses, and no prompt.

use std::time::Duration;

use chonkfs_crypt::SavedSecret;

use crate::error::{KeyStoreError, Result};
use crate::{Item, KeyStore};

struct NoStore;

fn not_here() -> KeyStoreError {
    KeyStoreError::Unavailable("saved keys are not available on Linux".to_owned())
}

pub(crate) fn system(_window: Option<u64>) -> Box<dyn KeyStore> {
    Box::new(NoStore)
}

impl KeyStore for NoStore {
    fn can_ask(&self) -> Result<()> {
        Err(not_here())
    }

    fn ask(&self, _reason: &str, _limit: Duration) -> Result<()> {
        Err(not_here())
    }

    fn save(&self, _item: &Item, _secret: &SavedSecret) -> Result<()> {
        Err(not_here())
    }

    fn load(&self, _item: &Item) -> Result<SavedSecret> {
        Err(not_here())
    }

    fn exists(&self, _item: &Item) -> Result<bool> {
        Ok(false)
    }

    fn delete(&self, _item: &Item) -> Result<()> {
        Ok(())
    }
}
