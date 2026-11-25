//! macOS places (and every Unix that isn't Linux): the registry under
//! `~/Library`, volumes under `/Volumes`.

use std::path::{Path, PathBuf};

/// `<home>/Library/Application Support/chonkfs/mounts`.
pub(crate) fn mounts_dir_in(home: &Path) -> PathBuf {
    home.join("Library/Application Support/chonkfs/mounts")
}

/// `<home>/Library/Logs/chonkfs`, where background mounts log.
pub(crate) fn logs_dir_in(home: &Path) -> PathBuf {
    home.join("Library/Logs/chonkfs")
}

/// As [`mounts_dir_in`], for the running process: macOS has one place per
/// user, whatever the environment says.
pub(crate) fn mounts_dir(home: &Path) -> PathBuf {
    mounts_dir_in(home)
}

/// As [`logs_dir_in`], for the running process.
pub(crate) fn logs_dir(home: &Path) -> PathBuf {
    logs_dir_in(home)
}

/// Where `name` mounts when no mount point is given: macOS lists volumes
/// under `/Volumes`, where macFUSE creates the mount point itself.
pub(crate) fn default_mountpoint(name: &str) -> Option<PathBuf> {
    Some(Path::new("/Volumes").join(name))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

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
