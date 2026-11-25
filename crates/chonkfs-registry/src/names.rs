//! How an image's file name becomes a volume name and a default mount point.

use std::path::{Path, PathBuf};

use crate::platform;

/// The volume name of `image`: its file name without extension (lossy),
/// `None` when that is empty. Also names the mount's log file.
#[must_use]
pub fn mount_name(image: &Path) -> Option<String> {
    image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
}

/// Where `image` mounts when no mount point is given, for systems that have
/// such a place (macOS: a folder named after the volume); `None` when the image has no name
/// or the system has none (Linux). Pure naming, no I/O, so it is safe for any
/// image path.
#[must_use]
pub fn default_mountpoint(image: &Path) -> Option<PathBuf> {
    mount_name(image).and_then(|name| platform::default_mountpoint(&name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_name_is_the_file_stem() {
        assert_eq!(
            mount_name(Path::new("/a/My Vol.chonk")).as_deref(),
            Some("My Vol")
        );
        assert_eq!(
            mount_name(Path::new("/a/x.tar.chonk")).as_deref(),
            Some("x.tar")
        );
        assert_eq!(mount_name(Path::new("/a/noext")).as_deref(), Some("noext"));
    }

    #[test]
    fn no_name_means_no_mount_point() {
        assert_eq!(mount_name(Path::new("/")), None);
        assert_eq!(default_mountpoint(Path::new("/")), None);
        assert_eq!(mount_name(Path::new("")), None);
    }

    // only-on: macos: the only system with a place where volumes appear
    #[cfg(all(unix, not(target_os = "linux")))]
    #[test]
    fn the_default_mount_point_is_under_volumes() {
        assert_eq!(
            default_mountpoint(Path::new("/a/My Vol.chonk")),
            Some(PathBuf::from("/Volumes/My Vol"))
        );
    }

    // only-on: linux: only Linux has no default mount point (D4); macOS has /Volumes
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_has_no_default_mount_point() {
        assert_eq!(default_mountpoint(Path::new("/a/My Vol.chonk")), None);
    }

    // only-on: windows: no mount point form is fixed before a mount layer exists (C5)
    #[cfg(windows)]
    #[test]
    fn windows_has_no_default_mount_point() {
        assert_eq!(default_mountpoint(Path::new("C:\\a\\My Vol.chonk")), None);
    }

    // only-on: macos, linux: a non-UTF-8 path can only be built from bytes on Unix
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_name_is_read_lossily() {
        use std::os::unix::ffi::OsStrExt;
        let image = Path::new(std::ffi::OsStr::from_bytes(b"/a/\xff.chonk"));
        assert_eq!(mount_name(image).as_deref(), Some("\u{fffd}"));
    }
}
