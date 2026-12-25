//! Windows Credential Manager for the secret, Windows Hello for the question.
//! Both calls live in `chonkfs-win32`.

use std::io;
use std::time::Duration;

use chonkfs_crypt::SavedSecret;
use chonkfs_win32::consent::{self, Answer, Availability};
use chonkfs_win32::credential;

use crate::error::{KeyStoreError, Result};
use crate::{Item, KeyStore};

/// `ERROR_NO_SUCH_LOGON_SESSION`: a network logon (SSH) has no credential set.
const NO_CREDENTIAL_SET: i32 = 1312;

const NOT_SET_UP: &str = "Windows Hello is not set up for this account \
     (Settings > Accounts > Sign-in options)";

/// Said when the time ran out: Windows leaves the prompt on screen.
const LEFT_ON_SCREEN: &str = " (the Windows Hello prompt may still be on screen: \
     answering it now does nothing, so press Cancel)";

struct Windows {
    window: Option<u64>,
}

pub(crate) fn system(window: Option<u64>) -> Box<dyn KeyStore> {
    Box::new(Windows { window })
}

fn target(item: &Item) -> String {
    format!("{}:{}", item.service(), item.account())
}

fn failed(e: &io::Error) -> KeyStoreError {
    if e.raw_os_error() == Some(NO_CREDENTIAL_SET) {
        return KeyStoreError::Unavailable(
            "this kind of session has no credential store (a remote shell?)".to_owned(),
        );
    }
    KeyStoreError::Os(e.to_string())
}

impl KeyStore for Windows {
    fn can_ask(&self) -> Result<()> {
        let why = match consent::availability().map_err(|e| KeyStoreError::Os(e.to_string()))? {
            Availability::Available => return Ok(()),
            Availability::NotSetUp => NOT_SET_UP,
            Availability::Disabled => "Windows Hello is turned off by policy",
            Availability::Busy => "Windows Hello is busy",
        };
        Err(KeyStoreError::Unavailable(why.to_owned()))
    }

    fn ask(&self, reason: &str, limit: Duration) -> Result<()> {
        let message = format!("chonkfs wants to {reason}");
        let answer = consent::request(&message, self.window, limit)
            .map_err(|e| KeyStoreError::Unavailable(e.to_string()))?;
        match answer {
            Answer::Verified => Ok(()),
            Answer::Cancelled => Err(KeyStoreError::Cancelled),
            Answer::TimedOut => Err(KeyStoreError::TimedOut {
                note: LEFT_ON_SCREEN,
            }),
            Answer::NotSetUp => Err(KeyStoreError::Unavailable(NOT_SET_UP.to_owned())),
            Answer::Refused => Err(KeyStoreError::Refused),
        }
    }

    fn save(&self, item: &Item, secret: &SavedSecret) -> Result<()> {
        credential::write(&target(item), item.account(), secret.expose_secret())
            .map_err(|e| failed(&e))
    }

    fn load(&self, item: &Item) -> Result<SavedSecret> {
        let secret = credential::read(&target(item))
            .map_err(|e| failed(&e))?
            .ok_or(KeyStoreError::Missing)?;
        SavedSecret::from_bytes(secret.expose())
            .map_err(|_| KeyStoreError::Os("the saved key is damaged".to_owned()))
    }

    fn exists(&self, item: &Item) -> Result<bool> {
        // Credential Manager has no query that leaves the secret out; the copy
        // is wiped as soon as it is dropped.
        credential::read(&target(item))
            .map(|found| found.is_some())
            .map_err(|e| failed(&e))
    }

    fn delete(&self, item: &Item) -> Result<()> {
        credential::delete(&target(item)).map_err(|e| failed(&e))
    }
}
