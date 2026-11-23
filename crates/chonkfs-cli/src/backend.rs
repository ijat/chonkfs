//! The mount backends this build knows, by name (`chonkfs mount --backend`).
//!
//! Adding a backend means adding it to [`ALL`]; `chonkfs mount` handles both
//! kinds: a [`ServingBackend`](chonkfs_vfs::ServingBackend) runs in the
//! (background) mount process, a [`SystemBackend`] is asked to mount and
//! leaves serving to the system.

use std::path::Path;

use anyhow::{Result, bail};
use chonkfs_mount_fuse::FuseBackend;
use chonkfs_vfs::{MountBackend, MountError, MountOptions, ServingBackend, SystemBackend};

/// The backend used when none is named.
pub(crate) const DEFAULT: &str = "fuse";

/// Every backend, in the order `--help` lists them.
const ALL: [MountBackend; 2] = [
    MountBackend::Serving(&FuseBackend),
    MountBackend::System(&FskitBackend),
];

/// The serving backend that ends mounts here: `chonkfs eject` unmounts through
/// it, since registry entries record no backend and each OS has one serving
/// backend (an OS with two would have to record it in the entry).
pub(crate) fn serving_default() -> &'static dyn ServingBackend {
    &FuseBackend
}

/// The backend called `name`.
pub(crate) fn by_name(name: &str) -> Result<MountBackend> {
    match ALL.into_iter().find(|b| b.name() == name) {
        Some(b) => Ok(b),
        None => {
            let known: Vec<_> = ALL.iter().map(MountBackend::name).collect();
            bail!(
                "unknown mount backend '{name}' (known: {})",
                known.join(", ")
            )
        }
    }
}

/// An own FSKit extension (DESIGN.md §3 → Native FSKit). Not built: signing
/// an extension with the FSKit entitlement takes a paid Apple Developer
/// Program membership, so this entry only says why it can't mount.
struct FskitBackend;

impl FskitBackend {
    fn unavailable() -> MountError {
        MountError::Unavailable {
            reason: "chonkfs has no FSKit extension yet (signing one needs a paid Apple \
                     Developer Program membership); use the default backend, fuse"
                .into(),
        }
    }
}

impl SystemBackend for FskitBackend {
    fn name(&self) -> &'static str {
        "fskit"
    }

    fn check_available(&self) -> Result<(), MountError> {
        Err(Self::unavailable())
    }

    fn mount(&self, _image: &Path, _opts: &MountOptions) -> Result<(), MountError> {
        Err(Self::unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backends_are_found_by_name() {
        assert!(matches!(by_name("fuse"), Ok(MountBackend::Serving(_))));
        assert!(matches!(by_name("fskit"), Ok(MountBackend::System(_))));
        assert!(by_name(DEFAULT).is_ok());
        let err = by_name("nfs").unwrap_err().to_string();
        assert!(err.contains("known: fuse, fskit"), "{err}");
    }

    #[test]
    fn the_serving_default_is_the_default_backend() {
        assert_eq!(serving_default().name(), DEFAULT);
    }

    #[test]
    fn fskit_explains_why_it_is_unavailable() {
        let err = by_name("fskit").unwrap().check_available().unwrap_err();
        assert!(
            err.to_string().contains("paid Apple Developer Program"),
            "{err}"
        );
    }
}
