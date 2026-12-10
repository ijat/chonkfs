//! Where an image mounts, decided without touching the file system (D21).
//!
//! Nothing here stats, lists or opens a path: a dead mount point hangs whoever
//! touches it (C1), so the App only names paths and hands them to the CLI or a
//! bounded worker. The three ways an image gets its mount point:
//!
//! 1. its own *location* (a per-image choice);
//! 2. else *the default folder* from Settings plus `/<image name>`, which the
//!    controller creates (one level, mode 0755) before mounting;
//! 3. else none: the CLI uses `/Volumes/<image name>`.

use std::path::{Path, PathBuf};

use chonkfs_registry::names;

/// What a mount point is on this OS: a folder (macOS), or a drive letter
/// (Windows: DECISIONS.md D96, the CLI takes no other).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// A folder; the CLI has a default place for an image without one.
    Folders,
    /// A drive letter, `X:\`; there is no default place, so the App picks a
    /// free letter.
    DriveLetters,
}

/// Where one mount goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The image's own location: passed to the CLI as the mount point.
    Explicit(PathBuf),
    /// `<default folder>/<image name>`: the controller creates `dir`, one
    /// level, then passes it as the mount point.
    InFolder {
        /// The directory to create and mount on.
        dir: PathBuf,
    },
    /// No mount-point argument: the CLI's own default.
    CliDefault,
}

impl Target {
    /// The path to show for this target: where the mount will appear.
    /// `None` when `image` has no name (a [`Target::CliDefault`] can't say).
    #[must_use]
    pub fn shown(&self, image: &Path) -> Option<PathBuf> {
        match self {
            Target::Explicit(path) => Some(path.clone()),
            Target::InFolder { dir } => Some(dir.clone()),
            Target::CliDefault => names::default_mountpoint(image),
        }
    }
}

/// Why a mount point can't be decided.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ResolveError {
    /// The image's file name gives no volume name.
    #[error("can't derive a name from {}", .0.display())]
    NoName(PathBuf),
}

/// The mount point for `image`: its `location`, else the `default_folder`'s
/// `<name>`, else the CLI's default. Pure naming, no I/O.
///
/// # Errors
/// [`ResolveError::NoName`] when `image` has no usable file name (the CLI
/// refuses that image too, so the error comes before any child is started).
pub fn resolve(
    image: &Path,
    location: Option<&Path>,
    default_folder: Option<&Path>,
) -> Result<Target, ResolveError> {
    let name = names::mount_name(image).ok_or_else(|| ResolveError::NoName(image.to_owned()))?;
    Ok(match (location, default_folder) {
        (Some(location), _) => Target::Explicit(location.to_owned()),
        (None, Some(folder)) => Target::InFolder {
            dir: folder.join(name),
        },
        (None, None) => Target::CliDefault,
    })
}

/// Where `image` mounts when it has no location of its own: the default
/// folder's `<name>`, else the CLI's default (macOS: under `/Volumes`; Linux
/// has none, so `None`). `None` too when it has no name.
#[must_use]
pub fn default_target(image: &Path, default_folder: Option<&Path>) -> Option<PathBuf> {
    resolve(image, None, default_folder)
        .ok()
        .and_then(|target| target.shown(image))
}

/// Why a typed location isn't accepted (the reason is shown next to the field).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LocationError {
    /// The text holds a line break, which the registry can't store (D28).
    #[error("a location can't hold a line break")]
    LineBreak,
    /// The text holds a NUL, which no path can.
    #[error("a location can't hold a NUL character")]
    Nul,
    /// The text names no absolute path.
    #[error("start the location with / or ~/")]
    NotAbsolute,
    /// The text is the root directory.
    #[error("the root folder can't be a location")]
    Root,
}

/// Reads a location typed in the mount sheet (D32, D28): a path that starts
/// with `/`, or with `~/` (expanded with `home`); one trailing `/` is dropped;
/// empty means none (use the default). Text is taken as typed, spaces
/// included: a folder name may hold them.
///
/// # Errors
/// [`LocationError`] with the reason, for anything else.
pub fn parse_location(input: &str, home: &Path) -> Result<Option<PathBuf>, LocationError> {
    if input.is_empty() {
        return Ok(None);
    }
    if input.contains(['\n', '\r']) {
        return Err(LocationError::LineBreak);
    }
    if input.contains('\0') {
        return Err(LocationError::Nul);
    }
    let expanded = if let Some(rest) = input.strip_prefix("~/") {
        let home = home.to_str().ok_or(LocationError::NotAbsolute)?;
        format!("{}/{rest}", home.trim_end_matches('/'))
    } else if input.starts_with('/') {
        input.to_owned()
    } else {
        return Err(LocationError::NotAbsolute);
    };
    if !expanded.starts_with('/') {
        return Err(LocationError::NotAbsolute);
    }
    let trimmed = expanded.strip_suffix('/').unwrap_or(&expanded);
    if trimmed.is_empty() {
        return Err(LocationError::Root);
    }
    Ok(Some(PathBuf::from(trimmed)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/me";

    fn parse(input: &str) -> Result<Option<PathBuf>, LocationError> {
        parse_location(input, Path::new(HOME))
    }

    #[test]
    fn a_location_wins_over_the_default_folder() {
        let t = resolve(
            Path::new("/a/Photos.chonk"),
            Some(Path::new("/mnt/photos")),
            Some(Path::new("/vols")),
        );
        assert_eq!(t, Ok(Target::Explicit("/mnt/photos".into())));
    }

    #[test]
    fn the_default_folder_gives_a_directory_named_for_the_image() {
        let t = resolve(Path::new("/a/Photos.chonk"), None, Some(Path::new("/vols")));
        assert_eq!(
            t,
            Ok(Target::InFolder {
                dir: "/vols/Photos".into()
            })
        );
    }

    #[test]
    fn with_neither_the_cli_decides_and_a_default_folder_wins() {
        let image = Path::new("/a/Photos.chonk");
        let t = resolve(image, None, None).expect("resolve");
        assert_eq!(t, Target::CliDefault);
        assert_eq!(
            default_target(image, Some(Path::new("/vols"))),
            Some("/vols/Photos".into())
        );
    }

    // only-on: macos: the CLI's default mount point is /Volumes/<name> only on macOS
    #[cfg(target_vendor = "apple")]
    #[test]
    fn with_neither_the_default_is_shown() {
        let image = Path::new("/a/Photos.chonk");
        let t = resolve(image, None, None).expect("resolve");
        assert_eq!(t.shown(image), Some(PathBuf::from("/Volumes/Photos")));
        assert_eq!(default_target(image, None), Some("/Volumes/Photos".into()));
    }

    // only-on: linux: only Linux has no default mount point (D4); macOS shows /Volumes/<name>
    #[cfg(target_os = "linux")]
    #[test]
    fn with_neither_no_default_is_shown_on_linux() {
        let image = Path::new("/a/Photos.chonk");
        let t = resolve(image, None, None).expect("resolve");
        assert_eq!(t.shown(image), None);
        assert_eq!(default_target(image, None), None);
    }

    #[test]
    fn an_image_without_a_name_is_an_error_in_every_case() {
        for (loc, folder) in [
            (None, None),
            (Some("/m"), None),
            (None, Some("/f")),
            (Some("/m"), Some("/f")),
        ] {
            let r = resolve(Path::new("/"), loc.map(Path::new), folder.map(Path::new));
            assert_eq!(r, Err(ResolveError::NoName("/".into())));
        }
        assert_eq!(default_target(Path::new("/"), None), None);
    }

    #[test]
    fn location_inputs() {
        assert_eq!(parse("~/x"), Ok(Some("/Users/me/x".into())));
        assert_eq!(parse("/x/"), Ok(Some("/x".into())));
        assert_eq!(parse("x"), Err(LocationError::NotAbsolute));
        assert_eq!(parse("-x"), Err(LocationError::NotAbsolute));
        assert_eq!(parse("/a\nb"), Err(LocationError::LineBreak));
        assert_eq!(parse("/a\rb"), Err(LocationError::LineBreak));
        assert_eq!(parse(""), Ok(None));
    }

    #[test]
    fn location_edge_cases() {
        assert_eq!(parse("/"), Err(LocationError::Root));
        assert_eq!(parse("~"), Err(LocationError::NotAbsolute));
        assert_eq!(parse("~/"), Ok(Some(HOME.into())));
        assert_eq!(parse("/x//"), Ok(Some("/x/".into())), "only one slash goes");
        assert_eq!(parse("/a b/"), Ok(Some("/a b".into())), "spaces stay");
        assert_eq!(parse(" /x"), Err(LocationError::NotAbsolute));
        assert_eq!(parse("/a\0b"), Err(LocationError::Nul));
        assert_eq!(
            parse_location("~/x", Path::new("/Users/me/")),
            Ok(Some("/Users/me/x".into())),
            "a home with a trailing slash doesn't double it"
        );
        assert_eq!(
            parse_location("~/x", Path::new("relative")),
            Err(LocationError::NotAbsolute)
        );
    }

    #[test]
    fn every_error_has_a_reason_for_the_field() {
        assert!(LocationError::NotAbsolute.to_string().contains("/ or ~/"));
        assert!(LocationError::LineBreak.to_string().contains("line break"));
    }
}
