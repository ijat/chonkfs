//! Serving a [`Filesystem`](crate::Filesystem) through an operating system.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

use crate::Filesystem;

/// What a backend needs to know to mount a volume.
#[derive(Debug, Clone)]
pub struct MountOptions {
    /// Directory to mount on; it must exist unless the backend creates it.
    pub mountpoint: PathBuf,
    /// Name shown to the user (Finder, `df`).
    pub volume_name: String,
    /// Refuse all changes at the mount, whatever the volume says.
    pub read_only: bool,
    /// How long the kernel may cache attributes, for backends that honour it.
    pub attr_timeout: Duration,
    /// How long the kernel may cache name lookups, for backends that honour it.
    pub entry_timeout: Duration,
    /// Extended attributes `(name, value)` every item reports in place of
    /// any value stored in the image under that name: an overlay that is
    /// never stored. Setting the name on an item through the mount keeps that
    /// value in memory for the rest of the mount (it then wins); removing it
    /// reverts to the inherited value. Used to carry a downloaded image's
    /// quarantine (`com.apple.quarantine`) onto everything inside it, so
    /// Gatekeeper checks what the image contains and a crafted image can't
    /// choose the quarantine its items report (security review S4).
    pub inherited_xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Why mounting or serving failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MountError {
    /// This backend can't run here: not built in, or its system component is missing.
    #[error("mount backend unavailable: {reason}")]
    Unavailable {
        /// What is missing.
        reason: String,
    },
    /// The operating system refused the mount.
    #[error("mount failed: {detail}")]
    Mount {
        /// What the system said.
        detail: String,
    },
    /// The mount succeeded but serving stopped abnormally.
    #[error("serving failed: {detail}")]
    Serve {
        /// What went wrong.
        detail: String,
    },
}

/// One way of putting a volume in front of the operating system.
///
/// FUSE is the first; NFS loopback, an own FSKit extension or WinFsp would be
/// further implementations. Detaching into the background is the caller's job
/// (`chonkfs mount` re-executes itself), not the backend's.
pub trait MountBackend: Send + Sync {
    /// Short stable name for logs and `--backend` flags.
    fn name(&self) -> &'static str;

    /// Mounts `fs` and serves it in the calling thread until the system has
    /// unmounted it. Calls [`Filesystem::init`] once the mount is live and
    /// [`Filesystem::destroy`] when no kernel references remain.
    ///
    /// Returns only after the kernel has unmounted the volume: the serving
    /// process must not exit while the mount is still listed, or the mount is
    /// left pointing at a dead daemon.
    fn mount(&self, fs: Arc<dyn Filesystem>, opts: &MountOptions) -> Result<(), MountError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_texts() {
        assert_eq!(
            MountError::Unavailable {
                reason: "libfuse3 not found".into()
            }
            .to_string(),
            "mount backend unavailable: libfuse3 not found"
        );
        assert_eq!(
            MountError::Mount {
                detail: "busy".into()
            }
            .to_string(),
            "mount failed: busy"
        );
        assert_eq!(
            MountError::Serve {
                detail: "eio".into()
            }
            .to_string(),
            "serving failed: eio"
        );
    }

    #[test]
    fn trait_objects_are_send_and_sync() {
        fn assert_send_sync<T: ?Sized + Send + Sync>() {}
        assert_send_sync::<dyn Filesystem>();
        assert_send_sync::<dyn MountBackend>();
    }
}
