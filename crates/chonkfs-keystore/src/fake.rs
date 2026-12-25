//! A store kept in a folder, for tests: no system dialog, and the answers are
//! whatever the test wrote. Compiled away in release builds.
//!
//! `<folder>/behaviour` holds words that change what happens: `cannot-ask`,
//! `cancel`, `hang-ask`, `refuse-load`, `hang-load`, `fail-save`,
//! `fail-delete`. `<folder>/limit-ms`, if present, replaces the time a prompt
//! may take. Every call is noted in `<folder>/calls`.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use chonkfs_crypt::SavedSecret;

use crate::error::{KeyStoreError, Result};
use crate::{Item, KeyStore};

/// Longer than any test waits, so that only the caller's bound ends it.
const HANG: Duration = Duration::from_secs(600);

/// A [`KeyStore`] in a folder.
#[derive(Debug, Clone)]
pub struct FakeStore {
    folder: PathBuf,
}

fn os(e: &std::io::Error) -> KeyStoreError {
    KeyStoreError::Os(e.to_string())
}

impl FakeStore {
    /// The store of `folder`, which is created when first written.
    #[must_use]
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    /// The time a prompt may take, if the folder says so.
    #[must_use]
    pub fn limit(&self) -> Option<Duration> {
        let text = fs::read_to_string(self.folder.join("limit-ms")).ok()?;
        text.trim().parse().ok().map(Duration::from_millis)
    }

    fn does(&self, word: &str) -> bool {
        fs::read_to_string(self.folder.join("behaviour"))
            .is_ok_and(|text| text.split_whitespace().any(|w| w == word))
    }

    fn note(&self, call: &str) -> Result<()> {
        fs::create_dir_all(&self.folder).map_err(|e| os(&e))?;
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.folder.join("calls"))
            .map_err(|e| os(&e))?;
        writeln!(log, "{call}").map_err(|e| os(&e))
    }

    fn file(&self, item: &Item) -> PathBuf {
        self.folder
            .join(format!("item-{}-{}", item.service(), item.account()))
    }
}

impl KeyStore for FakeStore {
    fn can_ask(&self) -> Result<()> {
        if self.does("cannot-ask") {
            return Err(KeyStoreError::Unavailable(
                "this computer can't ask (a test says so)".to_owned(),
            ));
        }
        Ok(())
    }

    fn ask(&self, reason: &str, _limit: Duration) -> Result<()> {
        self.note(&format!("ask {reason}"))?;
        if self.does("hang-ask") {
            thread::sleep(HANG);
        }
        if self.does("cancel") {
            return Err(KeyStoreError::Cancelled);
        }
        Ok(())
    }

    fn save(&self, item: &Item, secret: &SavedSecret) -> Result<()> {
        self.note(&format!("save {}", item.account()))?;
        if self.does("fail-save") {
            return Err(KeyStoreError::Os("a test made saving fail".to_owned()));
        }
        fs::write(self.file(item), secret.expose_secret()).map_err(|e| os(&e))
    }

    fn load(&self, item: &Item) -> Result<SavedSecret> {
        self.note(&format!("load {}", item.account()))?;
        if self.does("hang-load") {
            thread::sleep(HANG);
        }
        if self.does("refuse-load") {
            return Err(KeyStoreError::Refused);
        }
        match fs::read(self.file(item)) {
            Ok(bytes) => SavedSecret::from_bytes(&bytes)
                .map_err(|_| KeyStoreError::Os("the saved key is damaged".to_owned())),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(KeyStoreError::Missing),
            Err(e) => Err(os(&e)),
        }
    }

    fn exists(&self, item: &Item) -> Result<bool> {
        self.file(item).try_exists().map_err(|e| os(&e))
    }

    fn delete(&self, item: &Item) -> Result<()> {
        self.note(&format!("delete {}", item.account()))?;
        if self.does("fail-delete") {
            return Err(KeyStoreError::Os("a test made removing fail".to_owned()));
        }
        match fs::remove_file(self.file(item)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(os(&e)),
            _ => Ok(()),
        }
    }
}
