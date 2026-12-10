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
//!
//! Where the OS mounts on drive letters ([`TargetKind::DriveLetters`]) the
//! letter rules live here too, pure: the OS only answers which letters are in
//! use now (a [`LettersInUse`] bit set), and the suggestion, the list a sheet
//! offers and the check of a saved letter are functions of it.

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

/// The drive letters in use now, as a bit set: bit 0 is `A:`, bit 25 is `Z:`.
/// Where the OS has no drive letters it is 0 and never consulted.
pub type LettersInUse = u32;

/// The bit of `letter` (`A`..=`Z`, either case); 0 for anything else.
fn bit(letter: char) -> LettersInUse {
    if letter.is_ascii_alphabetic() {
        1 << (letter.to_ascii_uppercase() as u32 - u32::from(b'A'))
    } else {
        0
    }
}

/// Whether `letter` is in `in_use`. Anything that is not a letter counts as in
/// use, like the Windows query (it fails closed).
#[must_use]
pub fn letter_in_use(in_use: LettersInUse, letter: char) -> bool {
    bit(letter) == 0 || in_use & bit(letter) != 0
}

/// `in_use` without `letter`.
#[must_use]
pub fn without_letter(in_use: LettersInUse, letter: char) -> LettersInUse {
    in_use & !bit(letter)
}

/// The suggestion: the free letter nearest `Z:`, among `D:`..`Z:`. `A:`, `B:`
/// and `C:` are never suggested (floppy drives and the system drive).
#[must_use]
pub fn nearest_free_letter(in_use: LettersInUse) -> Option<char> {
    ('D'..='Z').rev().find(|l| !letter_in_use(in_use, *l))
}

/// The letters a sheet offers, in order: every free one from `Z:` down to
/// `D:`, then `B:` and `A:`. `C:` is never offered: it is the system drive on
/// a running Windows, and a "free" reading of it is not to be trusted.
#[must_use]
pub fn free_letters(in_use: LettersInUse) -> Vec<char> {
    ('D'..='Z')
        .rev()
        .chain(['B', 'A'])
        .filter(|l| !letter_in_use(in_use, *l))
        .collect()
}

/// The mount point `X:\` of `letter`, as the registry spells it.
#[must_use]
pub fn letter_root(letter: char) -> PathBuf {
    PathBuf::from(format!("{}:\\", letter.to_ascii_uppercase()))
}

/// The letter of a stored location, when it is exactly a drive root `X:\`
/// (upper or lower case); `None` for a folder or anything else.
#[must_use]
pub fn letter_of(location: &Path) -> Option<char> {
    let text = location.to_str()?;
    let mut chars = text.chars();
    let letter = chars.next().filter(char::is_ascii_alphabetic)?;
    (chars.as_str() == ":\\").then(|| letter.to_ascii_uppercase())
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
    /// The image's saved drive letter is taken by something else.
    #[error("drive {}: is in use now", .0)]
    LetterInUse(char),
    /// Every drive letter the App may pick is taken.
    #[error("no free drive letter")]
    NoFreeLetter,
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

/// The mount point for `image` on drive letters: its saved letter when that is
/// free, else the free letter nearest `Z:`. The default folder is not
/// consulted (a folder is no mount point here). Pure naming, no I/O.
///
/// A location that is not a drive root (a hand-edited file) is treated as no
/// location.
///
/// # Errors
/// [`ResolveError::NoName`] as [`resolve`]; [`ResolveError::LetterInUse`] when
/// the saved letter is taken (the caller asks the user, nothing mounts
/// elsewhere on its own); [`ResolveError::NoFreeLetter`] when there is none.
pub fn resolve_letter(
    image: &Path,
    location: Option<&Path>,
    in_use: LettersInUse,
) -> Result<Target, ResolveError> {
    names::mount_name(image).ok_or_else(|| ResolveError::NoName(image.to_owned()))?;
    match location.and_then(letter_of) {
        Some(letter) if letter_in_use(in_use, letter) => Err(ResolveError::LetterInUse(letter)),
        Some(letter) => Ok(Target::Explicit(letter_root(letter))),
        None => nearest_free_letter(in_use)
            .map(|letter| Target::Explicit(letter_root(letter)))
            .ok_or(ResolveError::NoFreeLetter),
    }
}

/// [`resolve`] or [`resolve_letter`], by what a mount point is on this OS.
///
/// # Errors
/// As the one it calls.
pub fn resolve_for(
    kind: TargetKind,
    in_use: LettersInUse,
    image: &Path,
    location: Option<&Path>,
    default_folder: Option<&Path>,
) -> Result<Target, ResolveError> {
    match kind {
        TargetKind::Folders => resolve(image, location, default_folder),
        TargetKind::DriveLetters => resolve_letter(image, location, in_use),
    }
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

    // ---- drive letters --------------------------------------------------------------------

    /// The bit set with exactly `letters` in use.
    fn used(letters: &str) -> LettersInUse {
        letters.chars().fold(0, |set, l| set | bit(l))
    }

    /// Every letter `from..=to` in use.
    fn range(from: char, to: char) -> LettersInUse {
        (from..=to).fold(0, |set, l| set | bit(l))
    }

    #[test]
    fn the_suggestion_is_the_free_letter_nearest_z() {
        assert_eq!(nearest_free_letter(0), Some('Z'));
        assert_eq!(nearest_free_letter(used("Z")), Some('Y'));
        assert_eq!(nearest_free_letter(used("ZYX")), Some('W'));
        assert_eq!(nearest_free_letter(used("CZ")), Some('Y'));
        assert_eq!(nearest_free_letter(range('D', 'Y')), Some('Z'));
        assert_eq!(nearest_free_letter(range('D', 'Z') & !bit('M')), Some('M'));
    }

    #[test]
    fn with_d_to_z_all_used_or_only_a_b_c_free_there_is_no_suggestion() {
        assert_eq!(nearest_free_letter(range('D', 'Z')), None);
        assert_eq!(nearest_free_letter(range('D', 'Z') | bit('C')), None);
        assert_eq!(nearest_free_letter(!0), None);
    }

    #[test]
    fn the_offered_letters_run_z_to_d_then_b_and_a_and_never_c() {
        let all = free_letters(0);
        assert_eq!(all.len(), 25, "every letter but C");
        assert_eq!(all.first(), Some(&'Z'));
        assert_eq!(&all[all.len() - 3..], ['D', 'B', 'A']);
        assert!(!all.contains(&'C'));
        assert_eq!(free_letters(used("ZYCA")).first(), Some(&'X'));
        assert_eq!(free_letters(used("ZYCA")).last(), Some(&'B'));
        assert_eq!(free_letters(range('A', 'Z') & !bit('Q')), ['Q']);
        assert!(free_letters(!0).is_empty());
    }

    #[test]
    fn a_stored_letter_is_exactly_a_drive_root() {
        assert_eq!(letter_of(Path::new("Y:\\")), Some('Y'));
        assert_eq!(letter_of(Path::new("y:\\")), Some('Y'));
        for no in [
            "Y:",
            "Y:/",
            "Y:\\dir",
            "YZ:\\",
            "1:\\",
            "/Volumes/x",
            "\\\\?\\Y:\\",
            "",
        ] {
            assert_eq!(letter_of(Path::new(no)), None, "{no:?}");
        }
        assert_eq!(letter_root('y'), Path::new("Y:\\"));
        assert_eq!(letter_of(&letter_root('q')), Some('Q'));
    }

    #[test]
    fn a_non_letter_counts_as_in_use() {
        assert!(letter_in_use(0, '1'));
        assert!(letter_in_use(0, ':'));
        assert!(!letter_in_use(0, 'y'));
        assert!(letter_in_use(used("Y"), 'y'));
    }

    #[test]
    fn on_drive_letters_a_free_saved_letter_is_the_target() {
        let image = Path::new("/img/Photos.chonk");
        let t = resolve_letter(image, Some(Path::new("Y:\\")), used("ZC"));
        assert_eq!(t, Ok(Target::Explicit("Y:\\".into())));
    }

    #[test]
    fn on_drive_letters_a_taken_saved_letter_is_an_error_not_another_letter() {
        let image = Path::new("/img/Photos.chonk");
        let t = resolve_letter(image, Some(Path::new("Y:\\")), used("Y"));
        assert_eq!(t, Err(ResolveError::LetterInUse('Y')));
        assert_eq!(
            ResolveError::LetterInUse('Y').to_string(),
            "drive Y: is in use now"
        );
    }

    #[test]
    fn on_drive_letters_no_saved_letter_gets_the_nearest_free_one() {
        let image = Path::new("/img/Photos.chonk");
        assert_eq!(
            resolve_letter(image, None, used("ZY")),
            Ok(Target::Explicit("X:\\".into()))
        );
        // Not a drive root: the same as none.
        assert_eq!(
            resolve_letter(image, Some(Path::new("/mnt/x")), 0),
            Ok(Target::Explicit("Z:\\".into()))
        );
    }

    #[test]
    fn on_drive_letters_none_free_is_an_error_and_the_default_folder_is_ignored() {
        let image = Path::new("/img/Photos.chonk");
        let full = range('D', 'Z');
        assert_eq!(
            resolve_letter(image, None, full),
            Err(ResolveError::NoFreeLetter)
        );
        assert_eq!(
            ResolveError::NoFreeLetter.to_string(),
            "no free drive letter"
        );
        let t = resolve_for(
            TargetKind::DriveLetters,
            0,
            image,
            None,
            Some(Path::new("/vols")),
        );
        assert_eq!(t, Ok(Target::Explicit("Z:\\".into())));
        assert_eq!(
            resolve_letter(Path::new("/"), None, 0),
            Err(ResolveError::NoName("/".into()))
        );
    }

    #[test]
    fn on_folders_resolve_for_is_resolve_and_ignores_the_letters() {
        let image = Path::new("/a/Photos.chonk");
        let all = used("ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        for (loc, folder) in [
            (None, None),
            (Some("/m"), None),
            (None, Some("/f")),
            (Some("/m"), Some("/f")),
        ] {
            let (loc, folder) = (loc.map(Path::new), folder.map(Path::new));
            assert_eq!(
                resolve_for(TargetKind::Folders, all, image, loc, folder),
                resolve(image, loc, folder)
            );
        }
    }
}
