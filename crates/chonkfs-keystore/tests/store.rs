//! The store interface against its folder stand-in, and, ignored by default,
//! against the computer's own store with throwaway items.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use chonkfs_crypt::SavedSecret;
use chonkfs_keystore::{Item, KeyStore, KeyStoreError};

/// Save, look, load, remove, and remove what is gone already.
fn keeps_and_forgets(store: &dyn KeyStore, item: &Item) {
    assert_eq!(
        store.exists(item),
        Ok(false),
        "a leftover of an earlier run"
    );
    assert_eq!(store.load(item).err(), Some(KeyStoreError::Missing));
    let secret = SavedSecret::generate().unwrap();
    store.save(item, &secret).unwrap();
    let found = store.exists(item);
    let loaded = store.load(item).map(|s| *s.expose_secret());
    // Removed before anything is asserted, so a failure leaves no item.
    let deleted = store.delete(item);
    assert_eq!(found, Ok(true));
    assert_eq!(loaded, Ok(*secret.expose_secret()));
    assert_eq!(deleted, Ok(()));
    assert_eq!(store.exists(item), Ok(false));
    assert_eq!(store.delete(item), Ok(()));
}

#[cfg(debug_assertions)]
#[test]
fn the_stand_in_keeps_and_forgets() {
    let dir = tempfile::tempdir().unwrap();
    let store = chonkfs_keystore::FakeStore::new(dir.path().join("store"));
    let item = Item::throwaway("chonkfs-test-fake").unwrap();
    assert_eq!(store.can_ask(), Ok(()));
    keeps_and_forgets(&store, &item);
}

/// Real items: the login keychain, or the credential set of a desktop
/// session. Run only when announced:
/// `cargo test -p chonkfs-keystore --test store -- --ignored`.
// only-on: macos, windows: Linux has no store
#[cfg(any(target_os = "macos", windows))]
#[test]
#[ignore = "touches the computer's own key store"]
fn the_computers_store_keeps_and_forgets() {
    // No dialog may come up: a store that wanted one fails instead.
    #[cfg(target_os = "macos")]
    let _quiet =
        security_framework::os::macos::keychain::SecKeychain::disable_user_interaction().unwrap();
    let name = format!("chonkfs-test-{}", std::process::id());
    let item = Item::throwaway(&name).unwrap();
    let store = chonkfs_keystore::system(None);
    keeps_and_forgets(store.as_ref(), &item);
}
