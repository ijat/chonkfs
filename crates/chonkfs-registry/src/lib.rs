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

pub mod entry;
pub mod figures;
pub mod kv;
pub mod names;
pub mod status;

pub use error::Error;

/// `chonkfs mount` exits with this when it can't confirm the outcome: the
/// volume wasn't ready in time, the serving process vanished without a word,
/// or it reported an error but didn't exit. The mount may or may not exist, so
/// a caller must not retry. Refusals and clean failures exit 2.
pub const MOUNT_EXIT_UNCONFIRMED: u8 = 3;

/// `chonkfs eject` exits with this when the volume is busy (files on it are
/// open) and was left mounted.
pub const EJECT_EXIT_BUSY: u8 = 1;

/// The environment variable that overrides the CLI's preflight deadline, in
/// seconds. An app that wants the CLI's default removes it from its children's
/// environment.
pub const PREFLIGHT_TIMEOUT_VAR: &str = "CHONKFS_PREFLIGHT_TIMEOUT";

/// The longest `chonkfs mount` can take with the default preflight deadline:
/// ready wait + preflight deadline + the preflight child's end-of-life graces +
/// the wait to reap the serving child. A CLI test pins it to the CLI's own
/// timers (plan step 3).
pub const CLI_MOUNT_LONGEST: Duration = Duration::from_secs(104);

/// The longest `chonkfs eject` can take with its default `--timeout`: the wait
/// for the image to close + the `umount` bound. A CLI test pins it to the CLI's
/// own timers (plan step 3).
pub const CLI_EJECT_LONGEST: Duration = Duration::from_secs(70);
