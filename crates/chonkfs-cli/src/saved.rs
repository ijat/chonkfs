//! The key saved on this computer: finding it, asking its owner before it is
//! used, keeping it and forgetting it. The store itself is
//! `chonkfs-keystore`; nothing here blocks for longer than it is told to.
//!
//! Only a command's own foreground process gets here, so every prompt comes
//! before a serving process exists. The secret goes on to the processes that
//! need it like every other key, on their standard input.

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_crypt::{CryptError, SavedSecret, Slot, SlotId, SlotKind, Unlock, Unlocked};
use chonkfs_keystore::{Item, KeyStore, KeyStoreError};
use chonkfs_registry::{EXIT_KEY_CANCELLED, EXIT_SAVED_KEY, UNLOCK_PROMPT_LONGEST};
use chonkfs_store::{PublicHeader, StoreError};

/// Longest wait for a question to the store that shows nothing.
pub(crate) const STORE_QUERY: Duration = Duration::from_secs(5);

/// The exit status of every failure without one of its own.
const EXIT_FAILED: u8 = 2;

/// Past a prompt's own limit, so that the store can close the prompt first.
const PROMPT_GRACE: Duration = Duration::from_secs(3);

/// Debug builds only: a folder that stands in for the computer's store.
#[cfg(debug_assertions)]
const FAKE_VAR: &str = "CHONKFS_TEST_KEYSTORE";

/// A key this computer holds couldn't be used.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SavedError {
    /// The store or the question failed.
    #[error(transparent)]
    Store(#[from] KeyStoreError),
    /// The stored secret opens none of the volume's saved-key slots.
    #[error("the saved key doesn't open this volume")]
    Wrong,
    /// The stored secret is right and the header is not: no other key would
    /// open the volume either.
    #[error(transparent)]
    Header(StoreError),
}

impl SavedError {
    /// The exit status that names it.
    pub(crate) fn code(&self) -> u8 {
        match self {
            Self::Header(_) => EXIT_FAILED,
            Self::Store(KeyStoreError::Cancelled | KeyStoreError::TimedOut { .. }) => {
                EXIT_KEY_CANCELLED
            }
            _ => EXIT_SAVED_KEY,
        }
    }
}

/// The computer's store and the time one unlock may wait for its owner.
pub(crate) struct Saved {
    store: Arc<dyn KeyStore>,
    limit: Duration,
}

/// Runs `op` on a thread of its own and gives up after `limit`. A call that
/// never returns is left behind: the command ends with it.
fn within<T: Send + 'static>(
    limit: Duration,
    op: impl FnOnce() -> Result<T, KeyStoreError> + Send + 'static,
) -> Result<T, KeyStoreError> {
    let (done, result) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("keystore".into())
        .spawn(move || {
            let _ = done.send(op());
        })
        .map_err(|e| KeyStoreError::Os(format!("can't start a thread: {e}")))?;
    result
        .recv_timeout(limit)
        .unwrap_or(Err(KeyStoreError::TimedOut { note: "" }))
}

/// The ids of the saved-key slots among `slots`.
pub(crate) fn saved_slots(slots: &[Slot]) -> Vec<SlotId> {
    slots
        .iter()
        .filter(|s| s.kind() == SlotKind::SAVED)
        .map(Slot::id)
        .collect()
}

impl Saved {
    /// This computer's store. `window` is the application window a prompt
    /// belongs to, where the system needs one.
    pub(crate) fn open(window: Option<u64>) -> Self {
        #[cfg(debug_assertions)]
        if let Some(folder) = std::env::var_os(FAKE_VAR) {
            let fake = chonkfs_keystore::FakeStore::new(folder);
            let limit = fake.limit().unwrap_or(UNLOCK_PROMPT_LONGEST);
            return Self {
                store: Arc::new(fake),
                limit,
            };
        }
        Self {
            store: Arc::from(chonkfs_keystore::system(window)),
            limit: UNLOCK_PROMPT_LONGEST,
        }
    }

    /// Which of `slots` of `volume` this computer holds a key for. Shows
    /// nothing.
    pub(crate) fn here(
        &self,
        volume: &[u8; 16],
        slots: &[SlotId],
    ) -> Result<Vec<SlotId>, KeyStoreError> {
        if slots.is_empty() {
            return Ok(Vec::new());
        }
        let (store, volume, slots) = (self.store.clone(), *volume, slots.to_vec());
        within(STORE_QUERY, move || {
            let mut here = Vec::new();
            for slot in slots {
                if store.exists(&Item::new(&volume, slot))? {
                    here.push(slot);
                }
            }
            Ok(here)
        })
    }

    /// Whether this computer holds a key for one of `slots` of `volume`, and
    /// why none could be saved for it if it couldn't, both within one
    /// [`STORE_QUERY`]. Shows nothing.
    pub(crate) fn describe(&self, volume: &[u8; 16], slots: &[SlotId]) -> (bool, Option<String>) {
        let (store, volume, slots) = (self.store.clone(), *volume, slots.to_vec());
        within(STORE_QUERY, move || {
            // A store that can't be searched holds nothing usable.
            let here = slots
                .iter()
                .any(|&slot| store.exists(&Item::new(&volume, slot)).unwrap_or(false));
            Ok((here, store.can_ask().err().map(|e| e.to_string())))
        })
        .unwrap_or_else(|e| (false, Some(e.to_string())))
    }

    /// Whether a key can be saved here at all. Shows nothing.
    pub(crate) fn can_save(&self) -> Result<(), KeyStoreError> {
        let store = self.store.clone();
        within(STORE_QUERY, move || store.can_ask())
    }

    /// The key this computer holds for the volume of `header`, after its owner
    /// allowed the use: `None` if it holds none. The prompt and whatever the
    /// system asks of its own to hand the item out share one time limit.
    /// Nothing is ever removed. `asked_for`: the command was told to use the
    /// saved key, so a store that can't be searched is a failure and not
    /// merely "none".
    pub(crate) fn unlock(
        &self,
        image: &Path,
        header: &PublicHeader,
        asked_for: bool,
    ) -> Result<Option<(Unlock, Unlocked)>, SavedError> {
        let end = Instant::now() + self.limit;
        let left = || end.saturating_duration_since(Instant::now());
        let volume = header.header().image_uuid;
        let here = match self.here(&volume, &saved_slots(header.slots())) {
            Ok(here) => here,
            Err(e) if !asked_for => {
                tracing::debug!(%e, "can't look for a saved key");
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        if here.is_empty() {
            return Ok(None);
        }
        self.can_save()?;
        let name = image.file_name().map_or_else(
            || image.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        let reason =
            format!("open the encrypted volume {name} with the key saved on this computer");
        let (store, limit) = (self.store.clone(), left());
        within(limit + PROMPT_GRACE, move || store.ask(&reason, limit))?;
        for slot in here {
            let (store, item) = (self.store.clone(), Item::new(&volume, slot));
            let secret = within(left(), move || store.load(&item))?;
            let way = Unlock::Saved(secret);
            match header.try_unlock(&way) {
                Ok(unlocked) => return Ok(Some((way, unlocked))),
                // An item of another volume's life: the next may be right.
                Err(StoreError::Crypt(CryptError::CannotUnlock)) => {}
                Err(e) => return Err(SavedError::Header(e)),
            }
        }
        Err(SavedError::Wrong)
    }

    /// Stores `secret` for the slot `slot` of `volume`, then runs `write`,
    /// which puts the slot in the image; a failure of that removes the item
    /// again.
    pub(crate) fn store_then_write<E: From<KeyStoreError>>(
        &self,
        volume: &[u8; 16],
        slot: SlotId,
        secret: SavedSecret,
        write: impl FnOnce() -> Result<(), E>,
    ) -> Result<(), E> {
        let (store, item) = (self.store.clone(), Item::new(volume, slot));
        within(self.limit, {
            let item = item.clone();
            move || store.save(&item, &secret)
        })?;
        write().inspect_err(|_| {
            for why in self.forget(volume, &[slot]) {
                crate::ui::ui().warning(format_args!("{why}"));
            }
        })
    }

    /// Removes the items of `slots` of `volume` from this computer; returns a
    /// warning for each that couldn't be.
    pub(crate) fn forget(&self, volume: &[u8; 16], slots: &[SlotId]) -> Vec<String> {
        slots
            .iter()
            .filter_map(|&slot| {
                let (store, item) = (self.store.clone(), Item::new(volume, slot));
                within(self.limit, move || store.delete(&item))
                    .err()
                    .map(|e| {
                        format!(
                            "the key saved on this computer for slot {slot} couldn't be removed \
                             ({e}); it opens nothing but an older copy of the volume"
                        )
                    })
            })
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_keystore::FakeStore;
    use chonkfs_registry::CLI_UNLOCK_INFO_LONGEST;

    use super::*;
    use crate::preflight;

    fn fake(folder: &Path) -> Saved {
        Saved {
            store: Arc::new(FakeStore::new(folder)),
            limit: Duration::from_secs(5),
        }
    }

    #[test]
    fn a_failed_slot_write_takes_the_stored_item_away_again() {
        let dir = tempfile::tempdir().unwrap();
        let saved = fake(dir.path());
        let (volume, slot) = ([7; 16], SlotId([1; 8]));
        let secret = SavedSecret::generate().unwrap();
        let written: Result<(), KeyStoreError> =
            saved.store_then_write(&volume, slot, secret, || {
                assert_eq!(
                    saved.here(&volume, &[slot]).unwrap(),
                    [slot],
                    "stored first"
                );
                Err(KeyStoreError::Os("the image can't be written".to_owned()))
            });
        assert!(written.is_err());
        assert!(saved.here(&volume, &[slot]).unwrap().is_empty());
    }

    #[test]
    fn a_call_that_never_returns_is_given_up_on() {
        let started = Instant::now();
        let never: Result<(), _> = within(Duration::from_millis(100), || {
            thread::sleep(Duration::from_secs(60));
            Ok(())
        });
        assert_eq!(never, Err(KeyStoreError::TimedOut { note: "" }));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn cancelled_and_timed_out_have_their_own_code_and_the_rest_is_a_bad_key() {
        for (error, code) in [
            (KeyStoreError::Cancelled, EXIT_KEY_CANCELLED),
            (KeyStoreError::TimedOut { note: "" }, EXIT_KEY_CANCELLED),
            (KeyStoreError::Refused, EXIT_SAVED_KEY),
            (KeyStoreError::Missing, EXIT_SAVED_KEY),
            (KeyStoreError::Os("x".into()), EXIT_SAVED_KEY),
        ] {
            assert_eq!(SavedError::from(error.clone()).code(), code, "{error}");
        }
        assert_eq!(SavedError::Wrong.code(), EXIT_SAVED_KEY);
    }

    #[test]
    fn the_header_read_and_the_store_question_fit_what_the_app_waits_for() {
        let longest = preflight::longest_wait(preflight::HEADER_DEADLINE) + STORE_QUERY;
        assert!(
            longest <= CLI_UNLOCK_INFO_LONGEST,
            "{longest:?} is more than CLI_UNLOCK_INFO_LONGEST {CLI_UNLOCK_INFO_LONGEST:?}"
        );
    }
}
