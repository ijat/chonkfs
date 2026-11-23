//! Serving a [`Filesystem`](crate::Filesystem) through an operating system.

use std::path::{Path, PathBuf};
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

/// Longest a [`ServingBackend::unmount`] call may take (CLAUDE.md T3).
pub const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(10);

/// How one [`ServingBackend::unmount`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnmountOutcome {
    /// The system released the mount point.
    Done,
    /// Files on the volume are in use; nothing changed.
    Busy,
    /// The unmount failed for another reason (the tool's message, or its
    /// exit status).
    Failed(String),
    /// The unmount tool didn't return within [`UNMOUNT_TIMEOUT`]: the mount
    /// may be wedged. The tool is left running, never waited for or killed;
    /// this is its pid. Callers never retry.
    Stuck {
        /// Process id of the abandoned tool.
        pid: u32,
    },
}

/// A backend that serves the volume from this process: chonkfs opens the
/// image and answers every request the system sends. FUSE is one; NFS
/// loopback and WinFsp would be others.
///
/// Detaching into the background is the caller's job (`chonkfs mount`
/// re-executes itself), not the backend's. The caller hands over the
/// [`Filesystem`] to serve, already wrapped in any mount-wide policy (such as
/// the inherited quarantine), so backends carry no policy of their own.
pub trait ServingBackend: Send + Sync {
    /// Short stable name for logs and the `--backend` flag.
    fn name(&self) -> &'static str;

    /// Whether this build can serve at all (`Unavailable` when the backend
    /// isn't built in or its system component is missing), so callers fail
    /// before opening anything.
    fn check_available(&self) -> Result<(), MountError>;

    /// Mounts `fs` and serves it in the calling thread until the system has
    /// unmounted it. Calls [`Filesystem::init`] once the mount is live and
    /// [`Filesystem::destroy`] when no kernel references remain.
    ///
    /// Returns only after the kernel has unmounted the volume: the serving
    /// process must not exit while the mount is still listed, or the mount is
    /// left pointing at a dead daemon.
    fn serve(&self, fs: Arc<dyn Filesystem>, opts: &MountOptions) -> Result<(), MountError>;

    /// Asks the backend to unmount what it serves in this process, the way an
    /// unmount by the system would (the running [`serve`](Self::serve) then
    /// returns). False when it can't right now; the caller must then not stop
    /// the process some other way, or the mount is left wedged.
    fn request_unmount(&self) -> bool;

    /// Unmounts the volume this backend serves at `mountpoint`, from any
    /// process, the way the system's own unmount tool does; `force` also ends
    /// a busy mount (how far is up to the OS: a lazy detach on Linux, an
    /// immediate end on macOS). The one implementation both the serving
    /// daemon's signal path and `chonkfs eject` use.
    ///
    /// Callers call it only while the serving daemon is verifiably alive
    /// (registry `Liveness::Alive`): an unmount of a dead daemon's mount can
    /// hang. It waits at most [`UNMOUNT_TIMEOUT`]; [`UnmountOutcome::Stuck`]
    /// means the tool was abandoned, and the caller must not retry it.
    fn unmount(&self, mountpoint: &Path, force: bool) -> UnmountOutcome;
}

/// A backend whose file-system code the operating system runs itself, such
/// as an own FSKit extension: that code opens the image and serves it (and
/// must wrap it in the same mount-wide policy a [`ServingBackend`]'s caller
/// applies). chonkfs only asks for the mount; unmounting is the system's
/// ordinary unmount.
pub trait SystemBackend: Send + Sync {
    /// Short stable name for logs and the `--backend` flag.
    fn name(&self) -> &'static str;

    /// Whether the system's component is installed and usable here.
    fn check_available(&self) -> Result<(), MountError>;

    /// Asks the system to mount `image` as `opts` says; returns once the
    /// volume is mounted.
    fn mount(&self, image: &Path, opts: &MountOptions) -> Result<(), MountError>;
}

/// One way of putting a volume in front of the operating system. The two
/// kinds differ in who runs the file system: this process, or the system.
#[derive(Clone, Copy)]
pub enum MountBackend {
    /// This process serves the volume.
    Serving(&'static dyn ServingBackend),
    /// The operating system runs the file system and opens the image itself.
    System(&'static dyn SystemBackend),
}

impl MountBackend {
    /// The backend's short stable name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Serving(b) => b.name(),
            Self::System(b) => b.name(),
        }
    }

    /// Whether the backend can mount here.
    pub fn check_available(&self) -> Result<(), MountError> {
        match self {
            Self::Serving(b) => b.check_available(),
            Self::System(b) => b.check_available(),
        }
    }
}

impl std::fmt::Debug for MountBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Serving(_) => "Serving",
            Self::System(_) => "System",
        };
        write!(f, "{kind}({})", self.name())
    }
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
        assert_send_sync::<dyn ServingBackend>();
        assert_send_sync::<dyn SystemBackend>();
    }

    #[test]
    fn the_unmount_bound_is_ten_seconds() {
        assert_eq!(UNMOUNT_TIMEOUT, Duration::from_secs(10));
    }
}
