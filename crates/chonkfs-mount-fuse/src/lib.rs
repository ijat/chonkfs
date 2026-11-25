//! Serves a chonkfs volume through libfuse3's low-level API: on macOS
//! through macFUSE's FSKit backend, on Linux through the kernel's FUSE
//! (libfuse >= 3.17). [`FuseBackend`] implements [`ServingBackend`] for any
//! [`Filesystem`](chonkfs_vfs::Filesystem).
//!
//! All libfuse calls live in a small C shim (`csrc/chonkfs_fuse.c`); Rust and
//! C talk through a chonkfs-defined ABI of plain structs (`abi`), the same on
//! every OS, and every `unsafe` block of the workspace is in this crate. What
//! differs between the OSes on the Rust side lives in `os`. When libfuse3
//! isn't available at build time (CI runners), the crate builds a stub whose
//! backend reports [`MountError::Unavailable`].
//!
//! The adapter serves in the calling process and never forks or daemonizes;
//! detaching is the caller's job (`chonkfs mount` re-executes itself).
//!
//! The crate is empty on Windows: its mount layer is a later milestone and
//! has its own adapter.

#![cfg(unix)]

mod abi;
mod errno;
#[cfg(chonkfs_fuse)]
mod ffi;
mod os;
#[cfg(chonkfs_fuse)]
mod session;
#[cfg(not(chonkfs_fuse))]
mod stub;

use std::path::Path;
use std::sync::Arc;

use chonkfs_vfs::{Filesystem, MountError, MountOptions, ServingBackend, UnmountOutcome};

/// libfuse3: macFUSE's FSKit backend on macOS, the kernel's FUSE on Linux.
///
/// One mount per process at a time: the backend installs process-wide
/// SIGINT/SIGTERM/SIGHUP handlers while it serves, which turn the signal into
/// an unmount of its own mount point (the process exits only after the kernel
/// unmounted the volume).
#[derive(Debug, Clone, Copy, Default)]
pub struct FuseBackend;

impl ServingBackend for FuseBackend {
    fn name(&self) -> &'static str {
        "fuse"
    }

    /// `Unavailable` in the stub build (no libfuse3 at build time).
    fn check_available(&self) -> Result<(), MountError> {
        #[cfg(chonkfs_fuse)]
        return Ok(());
        #[cfg(not(chonkfs_fuse))]
        return Err(stub::unavailable());
    }

    fn serve(&self, fs: Arc<dyn Filesystem>, opts: &MountOptions) -> Result<(), MountError> {
        #[cfg(chonkfs_fuse)]
        return session::run(fs, opts);
        #[cfg(not(chonkfs_fuse))]
        {
            let _ = (fs, opts);
            Err(stub::unavailable())
        }
    }

    /// Sends this process a SIGTERM, which the backend's handler turns into
    /// an unmount of its own mount point; only while that handler is
    /// installed, since otherwise SIGTERM would kill the serving process and
    /// leave the mount wedged (plan D21 T1).
    fn request_unmount(&self) -> bool {
        if !signal_handlers_active() {
            return false;
        }
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::TERM)
            .is_ok()
    }

    /// The OS's unmount tool (`/sbin/umount`, `fusermount3 -u`), the bounded
    /// run the daemon's own signal path uses too. On Linux, a "not found"
    /// for a mount the table no longer lists (an earlier lazy detach) counts
    /// as done here only. In the stub build there is nothing to unmount:
    /// `Failed` with the build's reason.
    fn unmount(&self, mountpoint: &Path, force: bool) -> UnmountOutcome {
        #[cfg(chonkfs_fuse)]
        return os::eject_unmount(mountpoint, force);
        #[cfg(not(chonkfs_fuse))]
        {
            let _ = (mountpoint, force);
            UnmountOutcome::Failed(stub::unavailable().to_string())
        }
    }
}

/// Whether chonkfs's signal handler is the current SIGTERM disposition, i.e.
/// whether a SIGTERM now unmounts instead of killing the process. Tests check
/// this before signalling an in-process daemon: killing it would leave the
/// mount wedged.
#[doc(hidden)]
pub fn signal_handlers_active() -> bool {
    #[cfg(chonkfs_fuse)]
    return session::signal_handlers_active();
    #[cfg(not(chonkfs_fuse))]
    return false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_is_named_fuse() {
        assert_eq!(FuseBackend.name(), "fuse");
    }

    #[cfg(not(chonkfs_fuse))]
    #[test]
    fn stub_build_is_unavailable() {
        assert!(matches!(
            FuseBackend.check_available(),
            Err(MountError::Unavailable { .. })
        ));
        assert!(!signal_handlers_active());
        assert!(!FuseBackend.request_unmount(), "nothing to unmount");
        assert!(matches!(
            FuseBackend.unmount(std::path::Path::new("/nonexistent"), false),
            chonkfs_vfs::UnmountOutcome::Failed(_)
        ));
    }

    #[cfg(chonkfs_fuse)]
    #[test]
    fn fuse_build_is_available() {
        assert_eq!(FuseBackend.check_available(), Ok(()));
    }
}
