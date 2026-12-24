//! What `chonkfs unlock-info IMAGE` prints: what an image needs to be opened,
//! read from its header alone, without a key and without a dialog. The CLI
//! writes it and an app reads it through [`UnlockInfo`], so there is one
//! parser.
//!
//! Nothing in it is proven: an image's header is only checked once a key opens
//! it, so an app uses this to decide what to ask for, never what to trust.

use thiserror::Error;

use crate::Error;
use crate::kv::{self, Malformed};

const ENCRYPTED: &str = "encrypted";
const WAYS: &str = "ways";
const SAVED_KEY: &str = "saved_key";
const CAN_SAVE: &str = "can_save";
const CAN_SAVE_REASON: &str = "can_save_reason";
const YES: &str = "yes";
const NO: &str = "no";

/// A kind of way into an encrypted image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WayKind {
    /// A key file.
    KeyFile,
    /// A recovery code.
    RecoveryCode,
    /// A password (reserved; no build opens one yet).
    Password,
    /// A key saved on a computer.
    SavedKey,
    /// A kind this build doesn't know.
    Other,
}

impl WayKind {
    /// The word `unlock-info` prints for this kind.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KeyFile => "key-file",
            Self::RecoveryCode => "recovery-code",
            Self::Password => "password",
            Self::SavedKey => "saved-key",
            Self::Other => "other",
        }
    }

    fn parse(word: &str) -> Self {
        [
            Self::KeyFile,
            Self::RecoveryCode,
            Self::Password,
            Self::SavedKey,
        ]
        .into_iter()
        .find(|k| k.as_str() == word)
        .unwrap_or(Self::Other)
    }
}

/// The answer of `unlock-info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlockInfo {
    /// Whether the image needs a key.
    pub encrypted: bool,
    /// The ways into it, one per key slot; empty if it isn't encrypted.
    pub ways: Vec<WayKind>,
    /// Whether this computer holds a saved key for the image.
    pub saved_key: bool,
    /// Why this computer can't save a key; `None` if it can. The answer is
    /// about the computer, so it is given for an image that isn't encrypted
    /// too.
    pub cannot_save: Option<String>,
}

/// Why a text is not an `unlock-info` answer.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BadUnlockInfo {
    /// Not in the `key=value` format.
    #[error("not an unlock-info answer: {0}")]
    Malformed(#[from] Malformed),
    /// A key is missing or doesn't hold `yes` or `no`.
    #[error("not an unlock-info answer: {0} is missing or isn't yes or no")]
    Flag(&'static str),
}

fn flag(value: bool) -> &'static str {
    if value { YES } else { NO }
}

impl UnlockInfo {
    /// The lines `unlock-info` prints.
    pub fn encode(&self) -> Result<String, Error> {
        let ways = self
            .ways
            .iter()
            .map(|w| w.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let mut pairs = vec![
            (ENCRYPTED, flag(self.encrypted)),
            (WAYS, ways.as_str()),
            (SAVED_KEY, flag(self.saved_key)),
            (CAN_SAVE, flag(self.cannot_save.is_none())),
        ];
        if let Some(reason) = &self.cannot_save {
            pairs.push((CAN_SAVE_REASON, reason));
        }
        kv::encode(&pairs)
    }

    /// Reads what [`encode`](Self::encode) wrote. Unknown keys are ignored and
    /// an unknown way reads as [`WayKind::Other`], so a newer CLI can say more.
    pub fn decode(text: &str) -> Result<Self, BadUnlockInfo> {
        let fields = kv::decode(text)?;
        let yes_no = |key| match fields.get(key) {
            Some(YES) => Ok(true),
            Some(NO) => Ok(false),
            _ => Err(BadUnlockInfo::Flag(key)),
        };
        let can_save = yes_no(CAN_SAVE)?;
        Ok(Self {
            encrypted: yes_no(ENCRYPTED)?,
            ways: fields
                .get(WAYS)
                .unwrap_or_default()
                .split(',')
                .filter(|w| !w.is_empty())
                .map(WayKind::parse)
                .collect(),
            saved_key: yes_no(SAVED_KEY)?,
            cannot_save: (!can_save)
                .then(|| fields.get(CAN_SAVE_REASON).unwrap_or_default().to_owned()),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_reads_back_as_written() {
        for info in [
            UnlockInfo {
                encrypted: true,
                ways: vec![WayKind::KeyFile, WayKind::RecoveryCode, WayKind::Other],
                saved_key: false,
                cannot_save: Some("not in this version".into()),
            },
            UnlockInfo {
                encrypted: false,
                ways: Vec::new(),
                saved_key: true,
                cannot_save: None,
            },
        ] {
            let text = info.encode().unwrap();
            assert_eq!(UnlockInfo::decode(&text).unwrap(), info, "{text}");
        }
    }

    #[test]
    fn a_newer_answer_reads_and_a_broken_one_does_not() {
        let text =
            "encrypted=yes\nways=key-file,hardware-token\nsaved_key=no\ncan_save=yes\nextra=1\n";
        let info = UnlockInfo::decode(text).unwrap();
        assert_eq!(info.ways, [WayKind::KeyFile, WayKind::Other]);
        assert_eq!(info.cannot_save, None);
        assert!(UnlockInfo::decode("encrypted=maybe\nsaved_key=no\ncan_save=no\n").is_err());
        assert!(UnlockInfo::decode("ways=\n").is_err());
        assert!(UnlockInfo::decode("encrypted=yes").is_err());
    }
}
