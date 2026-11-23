//! What differs per operating system in where the registry keeps its files
//! and where a volume mounts by default. `macos.rs`-style fallback: every
//! non-Linux target uses the macOS places.

use std::path::{Path, PathBuf};

/// `<home>/Library/Application Support/chonkfs/mounts`.
#[cfg(not(target_os = "linux"))]
pub(crate) fn mounts_dir_in(home: &Path) -> PathBuf {
    home.join("Library/Application Support/chonkfs/mounts")
}

/// `<home>/Library/Logs/chonkfs`, where background mounts log.
#[cfg(not(target_os = "linux"))]
pub(crate) fn logs_dir_in(home: &Path) -> PathBuf {
    home.join("Library/Logs/chonkfs")
}

/// As [`mounts_dir_in`], for the running process: macOS has one place per
/// user, whatever the environment says.
#[cfg(not(target_os = "linux"))]
pub(crate) fn mounts_dir(home: &Path) -> PathBuf {
    mounts_dir_in(home)
}

/// As [`logs_dir_in`], for the running process.
#[cfg(not(target_os = "linux"))]
pub(crate) fn logs_dir(home: &Path) -> PathBuf {
    logs_dir_in(home)
}

/// Where `name` mounts when no mount point is given: macOS lists volumes
/// under `/Volumes`, where macFUSE creates the mount point itself.
#[cfg(not(target_os = "linux"))]
pub(crate) fn default_mountpoint(name: &str) -> Option<PathBuf> {
    Some(Path::new("/Volumes").join(name))
}

/// The per-user state directory of chonkfs on Linux: `$XDG_STATE_HOME/chonkfs`
/// when that variable is set, non-empty and absolute (the XDG Base Directory
/// rule: a relative value must be ignored), else `<home>/.local/state/chonkfs`.
/// `xdg_state_home` is the variable's value, so the rule is testable without
/// touching the process environment.
#[cfg(target_os = "linux")]
pub(crate) fn state_dir_from(home: &Path, xdg_state_home: Option<&std::ffi::OsStr>) -> PathBuf {
    match xdg_state_home.map(Path::new) {
        Some(dir) if dir.is_absolute() => dir.join("chonkfs"),
        _ => home.join(".local/state/chonkfs"),
    }
}

/// `<state dir>/mounts` for `home` alone (no environment): the same place
/// whatever `XDG_STATE_HOME` says.
#[cfg(target_os = "linux")]
pub(crate) fn mounts_dir_in(home: &Path) -> PathBuf {
    state_dir_from(home, None).join("mounts")
}

/// `<state dir>/logs` for `home` alone (no environment).
#[cfg(target_os = "linux")]
pub(crate) fn logs_dir_in(home: &Path) -> PathBuf {
    state_dir_from(home, None).join("logs")
}

/// `<state dir>/mounts`, honouring `XDG_STATE_HOME`.
#[cfg(target_os = "linux")]
pub(crate) fn mounts_dir(home: &Path) -> PathBuf {
    state_dir_from(home, std::env::var_os("XDG_STATE_HOME").as_deref()).join("mounts")
}

/// `<state dir>/logs`, honouring `XDG_STATE_HOME`.
#[cfg(target_os = "linux")]
pub(crate) fn logs_dir(home: &Path) -> PathBuf {
    state_dir_from(home, std::env::var_os("XDG_STATE_HOME").as_deref()).join("logs")
}

/// Linux has no place where volumes appear on their own: the user names the
/// mount point (plan D4).
#[cfg(target_os = "linux")]
pub(crate) fn default_mountpoint(_name: &str) -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    mod linux {
        use std::ffi::OsStr;
        use std::path::Path;

        use super::super::*;

        const HOME: &str = "/home/u";

        #[test]
        fn an_absolute_xdg_state_home_is_used() {
            assert_eq!(
                state_dir_from(Path::new(HOME), Some(OsStr::new("/var/state"))),
                Path::new("/var/state/chonkfs")
            );
        }

        #[test]
        fn unset_empty_or_relative_falls_back_to_local_state() {
            let want = Path::new("/home/u/.local/state/chonkfs");
            for xdg in [None, Some(""), Some("state"), Some("./x")] {
                assert_eq!(
                    state_dir_from(Path::new(HOME), xdg.map(OsStr::new)),
                    want,
                    "{xdg:?}"
                );
            }
        }

        #[test]
        fn mounts_and_logs_sit_side_by_side() {
            assert_eq!(
                mounts_dir_in(Path::new(HOME)),
                Path::new("/home/u/.local/state/chonkfs/mounts")
            );
            assert_eq!(
                logs_dir_in(Path::new(HOME)),
                Path::new("/home/u/.local/state/chonkfs/logs")
            );
        }

        #[test]
        fn linux_has_no_default_mount_point() {
            assert_eq!(default_mountpoint("Photos"), None);
        }
    }

    #[cfg(not(target_os = "linux"))]
    mod macos {
        use std::path::Path;

        use super::super::*;

        #[test]
        fn the_places_are_under_library_and_volumes() {
            let home = Path::new("/h");
            assert_eq!(
                mounts_dir_in(home),
                Path::new("/h/Library/Application Support/chonkfs/mounts")
            );
            assert_eq!(logs_dir_in(home), Path::new("/h/Library/Logs/chonkfs"));
            assert_eq!(mounts_dir(home), mounts_dir_in(home));
            assert_eq!(logs_dir(home), logs_dir_in(home));
            assert_eq!(
                default_mountpoint("My Vol"),
                Some(Path::new("/Volumes/My Vol").to_path_buf())
            );
        }
    }
}
