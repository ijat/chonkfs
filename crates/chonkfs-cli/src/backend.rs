//! The mount backends this build knows, by name (`chonkfs mount --backend`).
//!
//! Which backends exist is per OS (`platform::BACKENDS`); adding one means
//! adding it there. `chonkfs mount` handles both kinds: a
//! [`ServingBackend`] runs in the (background) mount process, a
//! `SystemBackend` is asked to mount and leaves serving to the system.

use anyhow::{Result, bail};
use chonkfs_vfs::MountBackend;

use crate::platform;

/// The backend used when none is named.
pub(crate) const DEFAULT: &str = platform::DEFAULT_BACKEND;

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
    fn the_default_is_a_serving_backend() {
        assert!(matches!(by_name(DEFAULT), Ok(MountBackend::Serving(_))));
    }

    #[test]
    fn an_unknown_backend_lists_the_known_ones() {
        let err = by_name("nfs").unwrap_err().to_string();
        let known: Vec<_> = platform::BACKENDS.iter().map(MountBackend::name).collect();
        assert_eq!(
            err,
            format!("unknown mount backend 'nfs' (known: {})", known.join(", "))
        );
        assert!(known.contains(&DEFAULT));
    }
}
