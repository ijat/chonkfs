use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Why a key operation failed. No variant carries a secret or says which part
/// of an unlock or a sealed piece was wrong.
#[derive(Debug, Error)]
pub enum CryptError {
    /// The operating system gave no random bytes.
    #[error("the system's random number generator failed")]
    Rng,
    /// The cryptography library refused an input chonkfs built itself.
    #[error("the encryption library refused its input")]
    Refused,
    /// A sealed piece doesn't open, or isn't in the one form sealing writes.
    #[error("an encrypted piece is damaged or belongs to another volume")]
    Damaged,
    /// A sealed piece holds, or would hold, more than the caller allows.
    #[error("an encrypted piece is too large")]
    TooLarge,
    /// A key slot record is too short for its kind.
    #[error("a key slot record is too short")]
    SlotCorrupt,
    /// No slot opens with what was given.
    #[error("this key or code doesn't open the volume")]
    CannotUnlock,
    /// The bytes aren't a key file chonkfs made.
    #[error("not a chonkfs key file")]
    NotAKeyFile,
    /// The recovery code has a wrong character or a wrong length. Nothing was
    /// tried against the volume.
    #[error("the recovery code is mistyped")]
    CodeMistyped,
    /// A secret handed over from elsewhere has the wrong length or kind.
    #[error("not a key of this kind")]
    BadSecret,
    /// A slot label doesn't fit its field.
    #[error("a key label is at most {} bytes", crate::MAX_LABEL_LEN)]
    LabelTooLong,
    /// Reading or creating a key file failed.
    #[error("can't {action} the key file {}", path.display())]
    KeyFileIo {
        /// What was being done: `read` or `create`.
        action: &'static str,
        /// The key file.
        path: PathBuf,
        /// What the system said.
        #[source]
        source: io::Error,
    },
    /// Creating a key file failed, and what was made of it is still there.
    #[error(
        "the key file {} is unfinished and can't be removed ({left}), delete it yourself",
        path.display()
    )]
    KeyFileLeft {
        /// The key file.
        path: PathBuf,
        /// Why it can't be removed.
        left: io::Error,
        /// Why it is unfinished.
        #[source]
        source: Box<CryptError>,
    },
}

impl From<lunecrypto::Error> for CryptError {
    fn from(error: lunecrypto::Error) -> Self {
        match error {
            lunecrypto::Error::Rng => Self::Rng,
            _ => Self::Refused,
        }
    }
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, CryptError>;
