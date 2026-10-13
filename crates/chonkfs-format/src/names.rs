//! File names and the directory name keys derived from them (FORMAT.md →
//! File system → Names).
//!
//! A directory entry is stored under a *name key*, not under the name the
//! user typed. Two names that the volume treats as the same file get the same
//! key; the original name is stored next to it and handed back unchanged.

use thiserror::Error;
use unicase::UniCase;
use unicode_normalization::UnicodeNormalization;

/// Longest file name, in bytes of UTF-8.
pub const MAX_NAME_LEN: usize = 255;

/// Why a byte string is not a valid file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NameError {
    /// Zero bytes.
    #[error("empty name")]
    Empty,
    /// More than [`MAX_NAME_LEN`] bytes.
    #[error("name longer than {MAX_NAME_LEN} bytes")]
    TooLong,
    /// Not valid UTF-8 (the volume rejects such names, like APFS).
    #[error("name is not valid UTF-8")]
    NotUtf8,
    /// Contains `/`.
    #[error("name contains '/'")]
    Slash,
    /// Contains a NUL byte.
    #[error("name contains NUL")]
    Nul,
    /// `.` or `..`, which the volume never stores.
    #[error("'.' and '..' are reserved")]
    Reserved,
}

/// Checks `name` against the rules every stored name obeys: 1..=255 bytes of
/// UTF-8, no `/`, no NUL, not `.` or `..`.
///
/// Checks run in the order of [`NameError`]'s variants, so a name that breaks
/// several rules reports the first.
pub fn validate_name(name: &[u8]) -> Result<&str, NameError> {
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.len() > MAX_NAME_LEN {
        return Err(NameError::TooLong);
    }
    let s = std::str::from_utf8(name).map_err(|_| NameError::NotUtf8)?;
    if s.contains('/') {
        return Err(NameError::Slash);
    }
    if s.contains('\0') {
        return Err(NameError::Nul);
    }
    if s == "." || s == ".." {
        return Err(NameError::Reserved);
    }
    Ok(s)
}

/// The directory key of `name` (name-key algorithm 1).
///
/// - Case-sensitive images: `NFD(name)`.
/// - Case-insensitive images: `NFD(casefold(NFD(name)))`, Unicode's canonical
///   caseless match (D145), with *full* case folding (`ß` → `ss`).
///
/// Both modes ignore Unicode normalization, as APFS does: `é` typed as one
/// code point or as `e` + U+0301 is one file. `name` must already have passed
/// [`validate_name`]. The algorithm is defined by the pinned `unicode-normalization`
/// and `unicase` versions; changing either changes keys on disk.
pub fn name_key(name: &str, case_sensitive: bool) -> Vec<u8> {
    let decomposed: String = name.nfd().collect();
    if case_sensitive {
        return decomposed.into_bytes();
    }
    let folded = UniCase::new(decomposed.as_str()).to_folded_case();
    folded.nfd().collect::<String>().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn key(name: &str, case_sensitive: bool) -> Vec<u8> {
        name_key(name, case_sensitive)
    }

    #[test]
    fn valid_names() {
        assert_eq!(validate_name(b"a"), Ok("a"));
        assert_eq!(validate_name("caf\u{e9}".as_bytes()), Ok("caf\u{e9}"));
        assert_eq!(validate_name(b"..."), Ok("..."));
        assert_eq!(validate_name(&[b'x'; 255]).map(str::len), Ok(255));
    }

    #[test]
    fn invalid_names() {
        assert_eq!(validate_name(b""), Err(NameError::Empty));
        assert_eq!(validate_name(&[b'x'; 256]), Err(NameError::TooLong));
        assert_eq!(validate_name(&[0xff, b'a']), Err(NameError::NotUtf8));
        assert_eq!(validate_name(b"a/b"), Err(NameError::Slash));
        assert_eq!(validate_name(b"a\0b"), Err(NameError::Nul));
        assert_eq!(validate_name(b"."), Err(NameError::Reserved));
        assert_eq!(validate_name(b".."), Err(NameError::Reserved));
    }

    #[test]
    fn length_counts_bytes_not_characters() {
        // 128 two-byte characters = 256 bytes.
        let long = "\u{e9}".repeat(128);
        assert_eq!(validate_name(long.as_bytes()), Err(NameError::TooLong));
        let ok = "\u{e9}".repeat(127);
        assert!(validate_name(ok.as_bytes()).is_ok());
    }

    #[test]
    fn normalization_forms_share_a_key_in_both_modes() {
        for cs in [true, false] {
            assert_eq!(key("caf\u{e9}", cs), key("cafe\u{301}", cs), "cs={cs}");
        }
    }

    #[test]
    fn full_case_folding() {
        assert_eq!(key("Stra\u{df}e", false), key("STRASSE", false));
        assert_ne!(key("Stra\u{df}e", true), key("STRASSE", true));
    }

    #[test]
    fn case_matters_only_when_case_sensitive() {
        assert_ne!(key("A", true), key("a", true));
        assert_eq!(key("A", false), key("a", false));
    }

    #[test]
    fn kelvin_sign_is_k() {
        // U+212A decomposes canonically to "K", so it is "K" even case-sensitively.
        assert_eq!(key("\u{212a}", true), key("K", true));
        assert_eq!(key("\u{212a}", false), key("K", false));
        assert_eq!(key("\u{212a}", false), key("k", false));
        assert_ne!(key("\u{212a}", true), key("k", true));
    }

    #[test]
    fn sigmas_and_titlecase_digraphs_fold_together() {
        assert_eq!(key("\u{3c2}", false), key("\u{3c3}", false));
        assert_eq!(key("\u{1c5}", false), key("\u{1c6}", false));
        assert_ne!(key("\u{3c2}", true), key("\u{3c3}", true));
    }

    #[test]
    fn keys_are_the_utf8_of_a_normalised_string() {
        assert_eq!(key("abc", true), b"abc");
        assert_eq!(key("ABC", false), b"abc");
        assert_eq!(key("\u{e9}", true), "e\u{301}".as_bytes());
    }

    proptest! {
        #[test]
        fn nfc_and_nfd_spellings_always_agree(s in "\\PC{1,40}") {
            let nfc: String = s.nfc().collect();
            let nfd: String = s.nfd().collect();
            for cs in [true, false] {
                prop_assert_eq!(name_key(&nfc, cs), name_key(&nfd, cs));
            }
        }

        #[test]
        fn case_insensitive_ignores_ascii_case(s in "[ -~]{1,40}") {
            prop_assert_eq!(
                name_key(&s.to_uppercase(), false),
                name_key(&s.to_lowercase(), false)
            );
        }

        #[test]
        fn validate_never_panics(b in proptest::collection::vec(any::<u8>(), 0..300)) {
            let _ = validate_name(&b);
        }
    }
}
