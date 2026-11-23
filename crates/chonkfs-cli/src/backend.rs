//! The mount backends this build knows, by name (`chonkfs mount --backend`).
//!
//! Which backends exist is per OS (`platform::BACKENDS`); adding one means
//! adding it there. `chonkfs mount` handles both kinds: a
//! [`ServingBackend`] runs in the (background) mount process, a
//! `SystemBackend` is asked to mount and leaves serving to the system.

use anyhow::{Result, bail};
use chonkfs_mount_fuse::FuseBackend;
use chonkfs_vfs::{MountBackend, ServingBackend};

use crate::platform;

/// The backend used when none is named.
pub(crate) const DEFAULT: &str = "fuse";

/// The serving backend that ends mounts here: `chonkfs eject` unmounts through
/// it, since registry entries record no backend and each OS has one serving
/// backend (an OS with two would have to record it in the entry).
pub(crate) fn serving_default() -> &'static dyn ServingBackend {
    &FuseBackend
}

/// The backend called `name`.
pub(crate) fn by_name(name: &str) -> Result<MountBackend> {
    match platform::BACKENDS
        .iter()
        .copied()
        .find(|b| b.name() == name)
    {
        Some(b) => Ok(b),
        None => {
            let known: Vec<_> = platform::BACKENDS.iter().map(MountBackend::name).collect();
            bail!(
                "unknown mount backend '{name}' (known: {})",
                known.join(", ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backends_are_found_by_name() {
        assert!(matches!(by_name("fuse"), Ok(MountBackend::Serving(_))));
        assert!(by_name(DEFAULT).is_ok());
        let err = by_name("nfs").unwrap_err().to_string();
        assert!(err.contains("(known: fuse"), "{err}");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn macos_knows_fskit_too() {
        assert!(matches!(by_name("fskit"), Ok(MountBackend::System(_))));
        let err = by_name("nfs").unwrap_err().to_string();
        assert!(err.contains("known: fuse, fskit"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_has_no_fskit() {
        let err = by_name("fskit").unwrap_err().to_string();
        assert_eq!(err, "unknown mount backend 'fskit' (known: fuse)");
    }

    #[test]
    fn the_serving_default_is_the_default_backend() {
        assert_eq!(serving_default().name(), DEFAULT);
    }
}
