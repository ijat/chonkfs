//! The computer's own store for a saved volume key: the macOS Keychain and
//! Windows Credential Manager. Other systems have none here and say so.
//!
//! What is stored is a random secret that opens a key slot of its own, never a
//! volume's master key or a key file. Neither system asks its user before it
//! hands an item to the program that saved it, so chonkfs asks first
//! ([`KeyStore::ask`]): that check is chonkfs's own, not one the store
//! enforces.
//!
//! Only the CLI uses this crate, in the foreground process of a command.

#![deny(unsafe_code)]

mod error;
#[cfg(debug_assertions)]
mod fake;
pub mod platform;

use std::time::Duration;

use chonkfs_crypt::{SavedSecret, SlotId};

pub use error::{KeyStoreError, Result};
#[cfg(debug_assertions)]
pub use fake::FakeStore;

/// The service every saved volume key is stored under.
pub const SERVICE: &str = "dev.izzat.chonkfs.volume-key";

/// How a throwaway item of a test starts.
const THROWAWAY: &str = "chonkfs-test-";

/// The name of one stored key: which slot of which volume it opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    service: String,
    account: String,
}

impl Item {
    /// The item of the slot `slot` of the volume `volume`.
    #[must_use]
    pub fn new(volume: &[u8; 16], slot: SlotId) -> Self {
        let volume: String = volume.iter().map(|b| format!("{b:02x}")).collect();
        Self {
            service: SERVICE.to_owned(),
            account: format!("{volume}.{slot}"),
        }
    }

    /// An item of a test on the real store, under a service of its own that no
    /// volume's item can have; `None` unless `name` starts with
    /// `chonkfs-test-`.
    #[must_use]
    pub fn throwaway(name: &str) -> Option<Self> {
        name.starts_with(THROWAWAY).then(|| Self {
            service: name.to_owned(),
            account: "probe".to_owned(),
        })
    }

    /// The service name.
    #[must_use]
    pub fn service(&self) -> &str {
        &self.service
    }

    /// The account name under the service.
    #[must_use]
    pub fn account(&self) -> &str {
        &self.account
    }
}

/// A computer's store for saved keys, and the question it can put to its user.
pub trait KeyStore: Send + Sync {
    /// Whether this computer can ask its user before a saved key is used.
    /// Shows nothing.
    ///
    /// # Errors
    /// [`KeyStoreError::Unavailable`] with the reason, if it can't.
    fn can_ask(&self) -> Result<()>;

    /// Asks the user to allow the use of a saved key and returns once they
    /// did. `reason` completes "chonkfs wants to …". Gives up after `limit`,
    /// closing the question where the system allows that.
    ///
    /// # Errors
    /// [`KeyStoreError::Cancelled`] or [`KeyStoreError::TimedOut`] if it was
    /// not allowed; [`KeyStoreError::Unavailable`] if nothing can be asked.
    fn ask(&self, reason: &str, limit: Duration) -> Result<()>;

    /// Stores `secret` as `item`.
    ///
    /// # Errors
    /// What the system reports.
    fn save(&self, item: &Item, secret: &SavedSecret) -> Result<()>;

    /// Reads the secret of `item`. The system may show a dialog of its own and
    /// block, so the caller bounds this.
    ///
    /// # Errors
    /// [`KeyStoreError::Missing`], [`KeyStoreError::Refused`], or what else
    /// the system reports.
    fn load(&self, item: &Item) -> Result<SavedSecret>;

    /// Whether `item` is stored here, without reading its secret where the
    /// system can tell so. Shows nothing.
    ///
    /// # Errors
    /// What the system reports.
    fn exists(&self, item: &Item) -> Result<bool>;

    /// Removes `item`. One that isn't stored is removed already.
    ///
    /// # Errors
    /// What the system reports.
    fn delete(&self, item: &Item) -> Result<()>;
}

/// This computer's store. `window` is the handle of an application window a
/// question should belong to, on systems where one is needed (Windows).
#[must_use]
pub fn system(window: Option<u64>) -> Box<dyn KeyStore> {
    platform::system(window)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_item_names_the_volume_and_the_slot() {
        let item = Item::new(&[0xab; 16], SlotId([1, 2, 3, 4, 5, 6, 7, 8]));
        assert_eq!(item.service(), SERVICE);
        assert_eq!(
            item.account(),
            "abababababababababababababababab.0102030405060708"
        );
    }

    #[test]
    fn a_throwaway_item_can_not_be_a_volumes_item() {
        assert!(Item::throwaway(SERVICE).is_none());
        let item = Item::throwaway("chonkfs-test-1").map(|i| i.service().to_owned());
        assert_eq!(item.as_deref(), Some("chonkfs-test-1"));
    }
}
