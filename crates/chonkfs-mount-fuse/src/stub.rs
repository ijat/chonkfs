//! The build without libfuse3: the backend exists but can't mount.

use chonkfs_vfs::MountError;

/// Why this build has no FUSE support, as `build.rs` found it.
const REASON: &str = env!("CHONKFS_FUSE_STUB_REASON");

pub(crate) fn unavailable() -> MountError {
    MountError::Unavailable {
        reason: REASON.into(),
    }
}
