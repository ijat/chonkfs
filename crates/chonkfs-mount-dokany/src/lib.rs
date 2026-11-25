//! Serves a chonkfs volume through Dokany 2 on Windows.
//!
//! [`mapping`] is the Windows-facing half that needs no Windows: paths, names, DOS attributes,
//! NTSTATUS values, the `ZwCreateFile` disposition table and the operations over
//! [`chonkfs_vfs::Filesystem`]. It compiles and is tested on every OS, and a different Windows
//! file-system layer could reuse it unchanged.
//!
//! [`DokanyBackend`] implements [`ServingBackend`]. On Windows with Dokany's SDK at build time it
//! serves through a small C shim (`csrc/dokany_shim.c`) that loads `dokan2.dll` from System32
//! only and resolves every function itself (plan D2); Rust and C talk through plain types
//! (`ffi`), the callbacks land in `glue`, and the mount's lifecycle is `session`. Every `unsafe`
//! block of the crate is in those three modules. Without the SDK, and on every other OS, the
//! backend is a stub that reports [`MountError::Unavailable`]; it is registered only on Windows.
//!
//! The adapter serves in the calling process and never detaches; that is the caller's job.

pub mod mapping;

#[cfg(chonkfs_dokany)]
mod ffi;
#[cfg(chonkfs_dokany)]
mod glue;
#[cfg(chonkfs_dokany)]
mod session;
#[cfg(not(chonkfs_dokany))]
mod stub;

use std::path::Path;
use std::sync::Arc;

use chonkfs_vfs::{Filesystem, MountError, MountOptions, ServingBackend, UnmountOutcome};

/// Tells the adapter this process has finished with the image it served: call it after
/// [`DokanyBackend::serve`] returned and the image was closed (its final commit and clean mark).
///
/// Closing a foreground mount's console ends the process as soon as chonkfs's console handler
/// returns, so the handler waits (up to the ~5 s Windows allows) until this is called or the
/// process exits; releasing it at the stop would end the process before the image is closed.
/// Unregisters the handler, so Ctrl+C has its default effect again. A no-op when nothing was
/// served, and in the stub build.
pub fn console_finished() {
    #[cfg(chonkfs_dokany)]
    session::console_release();
}

/// Dokany 2.x (`dokan2.dll` from System32 and its kernel driver).
///
/// Mount points are drive letters only (`X:`, `x:` or `X:\`, plan D4); a directory is refused.
/// One mount per process at a time: the stop event (`Local\chonkfs-stop-<pid>`) and the console
/// handler are per process. Only the mounting user and LocalSystem may open files on the volume
/// (D5).
#[derive(Debug, Clone, Copy, Default)]
pub struct DokanyBackend;

impl ServingBackend for DokanyBackend {
    fn name(&self) -> &'static str {
        "dokany"
    }

    /// Loads `dokan2.dll` (once per process) and checks it is Dokany 2.x with a driver that
    /// answers; `Unavailable` with the reason otherwise, and always in the stub build.
    fn check_available(&self) -> Result<(), MountError> {
        #[cfg(chonkfs_dokany)]
        return session::check_available();
        #[cfg(not(chonkfs_dokany))]
        return Err(stub::unavailable());
    }

    /// Creates this process's stop event, starts the volume, mounts it on the drive letter and
    /// serves until the stop event is set, the console asks to stop (a foreground mount), or the
    /// volume is removed from outside. Returns after Dokany closed the volume and the volume's
    /// `destroy` ran.
    fn serve(&self, fs: Arc<dyn Filesystem>, opts: &MountOptions) -> Result<(), MountError> {
        #[cfg(chonkfs_dokany)]
        return session::serve(fs, opts);
        #[cfg(not(chonkfs_dokany))]
        {
            let _ = (fs, opts);
            Err(stub::unavailable())
        }
    }

    /// Sets this process's stop event; false when nothing in this process listens on it.
    fn request_unmount(&self) -> bool {
        #[cfg(chonkfs_dokany)]
        return session::request_unmount();
        #[cfg(not(chonkfs_dokany))]
        return false;
    }

    /// `DokanRemoveMountPoint` on the drive letter, from any process, bounded by
    /// [`UNMOUNT_TIMEOUT`](chonkfs_vfs::UNMOUNT_TIMEOUT); the serving daemon sees the volume
    /// removed from outside and stops cleanly. Dokany ends open files either way (they lose
    /// access), so `force` changes nothing and the answer is never `Busy`; a call that doesn't
    /// return in time is `Failed` and left alone. Never touches the volume through the file
    /// system.
    fn unmount(&self, mountpoint: &Path, force: bool) -> UnmountOutcome {
        let _ = force;
        #[cfg(chonkfs_dokany)]
        return session::unmount(mountpoint);
        #[cfg(not(chonkfs_dokany))]
        {
            let _ = mountpoint;
            UnmountOutcome::Failed(stub::unavailable().to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_is_named_dokany() {
        assert_eq!(DokanyBackend.name(), "dokany");
    }

    #[cfg(not(chonkfs_dokany))]
    #[test]
    fn stub_build_is_unavailable() {
        assert!(matches!(
            DokanyBackend.check_available(),
            Err(MountError::Unavailable { .. })
        ));
        assert!(!DokanyBackend.request_unmount(), "nothing to unmount");
        assert!(matches!(
            DokanyBackend.unmount(Path::new("X:"), false),
            UnmountOutcome::Failed(_)
        ));
    }

    #[cfg(not(chonkfs_dokany))]
    #[test]
    fn stub_serve_mounts_nothing_and_never_starts_the_volume() {
        let fx = chonkfs_core::testing::fixture(false);
        let opts = MountOptions {
            mountpoint: "X:".into(),
            volume_name: "stub".into(),
            read_only: false,
            attr_timeout: std::time::Duration::from_secs(1),
            entry_timeout: std::time::Duration::from_secs(1),
        };
        assert!(matches!(
            DokanyBackend.serve(Arc::new(fx.vol), &opts),
            Err(MountError::Unavailable { .. })
        ));
    }
}
