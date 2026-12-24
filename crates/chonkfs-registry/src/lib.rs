//! What the `chonkfs` CLI and the apps that drive it agree on: the mount
//! registry, the daemon's status file, the `key=value` format both use, the
//! naming of volumes and the constants of the CLI's behaviour the apps rely
//! on (plan D38).
//!
//! A leaf crate: no workspace dependency and nothing that links libfuse, so an
//! app can depend on it without pulling in the mount layer.

use std::time::Duration;

mod error;
mod platform;

pub mod convert;
pub mod entry;
pub mod figures;
pub mod kv;
pub mod names;
pub mod status;
pub mod unlock;

pub use error::Error;

/// `chonkfs mount` exits with this when it can't confirm the outcome: the
/// volume wasn't ready in time, the serving process vanished without a word,
/// or it reported an error but didn't exit. The mount may or may not exist, so
/// a caller must not retry. Refusals and clean failures exit 2.
pub const MOUNT_EXIT_UNCONFIRMED: u8 = 3;

/// `chonkfs eject` exits with this when the volume is busy (files on it are
/// open) and was left mounted.
pub const EJECT_EXIT_BUSY: u8 = 1;

/// Every command that opens an image exits with this when the image is
/// encrypted and no key was given.
pub const EXIT_KEY_NEEDED: u8 = 20;

/// The key file or recovery code given doesn't open the image (a mistyped
/// code too).
pub const EXIT_WRONG_KEY: u8 = 21;

/// The key wasn't given: the prompt was closed or timed out.
pub const EXIT_KEY_CANCELLED: u8 = 22;

/// The key file is missing, unreadable or not a chonkfs key file.
pub const EXIT_KEY_FILE: u8 = 23;

/// The key saved on this computer can't be used.
pub const EXIT_SAVED_KEY: u8 = 24;

/// The longest `chonkfs unlock-info` can take: the deadline of the child that
/// reads the header, plus its end-of-life graces, plus the question to this
/// computer's key store. A CLI test pins it to the CLI's own timers.
pub const CLI_UNLOCK_INFO_LONGEST: Duration = Duration::from_secs(20);

/// The longest one unlock with a saved key waits for its owner: chonkfs's own
/// prompt and the system's (the Keychain's "allow" dialog) share it. At the
/// limit the command ends with [`EXIT_KEY_CANCELLED`], before any serving
/// process was started. An app that lets a command prompt waits this long on
/// top of its usual bound.
pub const UNLOCK_PROMPT_LONGEST: Duration = Duration::from_secs(60);

/// The environment variable that overrides the CLI's preflight deadline, in
/// seconds. An app that wants the CLI's default removes it from its children's
/// environment.
pub const PREFLIGHT_TIMEOUT_VAR: &str = "CHONKFS_PREFLIGHT_TIMEOUT";

/// The longest `chonkfs mount` can take with the default preflight deadline,
/// when nothing prompts (see [`UNLOCK_PROMPT_LONGEST`]): the header read (its
/// deadline and the child's end-of-life graces, 14 s) + ready wait + preflight
/// deadline + the preflight child's end-of-life graces +
/// the wait to reap the serving child. A CLI test pins it to the CLI's own
/// timers.
pub const CLI_MOUNT_LONGEST: Duration = Duration::from_secs(118);

/// The longest `chonkfs eject` can take with its default `--timeout`: the wait
/// for the image to close + the `umount` bound. A CLI test pins it to the CLI's
/// own timers (plan step 3).
pub const CLI_EJECT_LONGEST: Duration = Duration::from_secs(70);
