//! The build without Dokany (no SDK headers at build time, or not Windows): the backend exists
//! but can't mount.

use chonkfs_vfs::MountError;

/// Why this build has no Dokany support, as `build.rs` found it.
const REASON: &str = env!("CHONKFS_DOKANY_STUB_REASON");

pub(crate) fn unavailable() -> MountError {
    MountError::Unavailable {
        reason: REASON.into(),
    }
}
