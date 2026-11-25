//! Paths and names from any local process: the one place UTF-16 becomes the core's UTF-8 names.
//!
//! A path arrives as `\a\b\c` (UTF-16, rooted, no drive letter). It is split into components
//! and every component is checked before the core hears of it. Refused, with
//! `STATUS_OBJECT_NAME_INVALID`: an empty component (`\a\\b`, a trailing `\`), `.` and `..`, a
//! `:` (the volume has no alternate data streams), `/` and NUL (names the core refuses), a path
//! that is not rooted, and a component with an unpaired surrogate. A name that is *created* or
//! *renamed to* is also checked against the cap; an existing long name stays reachable.

use crate::mapping::status::{STATUS_OBJECT_NAME_INVALID, St};

/// The longest name a volume advertises (`MaximumComponentLength`), in UTF-16 units (D10).
pub const NAME_CAP_UNITS: usize = 255;
/// The longest name the format stores, in UTF-8 bytes.
pub const NAME_MAX_BYTES: usize = 255;

const SEPARATOR: u16 = b'\\' as u16;

/// Splits a rooted UTF-16 path into the UTF-8 components the core walks.
///
/// `\` is the root and gives no component. Never panics, for any input.
///
/// # Errors
/// `STATUS_OBJECT_NAME_INVALID` for any form listed in the module documentation.
pub fn split_path(path: &[u16]) -> St<Vec<Vec<u8>>> {
    let Some((&first, rest)) = path.split_first() else {
        return Err(STATUS_OBJECT_NAME_INVALID);
    };
    if first != SEPARATOR {
        return Err(STATUS_OBJECT_NAME_INVALID);
    }
    if rest.is_empty() {
        return Ok(Vec::new());
    }
    rest.split(|&c| c == SEPARATOR).map(component).collect()
}

/// One component as the core's bytes, after the checks of the module documentation.
fn component(units: &[u16]) -> St<Vec<u8>> {
    if units.is_empty() || units == [u16::from(b'.')] || units == [u16::from(b'.'), u16::from(b'.')]
    {
        return Err(STATUS_OBJECT_NAME_INVALID);
    }
    // `\` cannot occur here (it split the path); the others are refused one by one.
    if units.iter().any(|&c| matches!(c, 0 | 0x2F | 0x3A)) {
        return Err(STATUS_OBJECT_NAME_INVALID);
    }
    String::from_utf16(units)
        .map(String::into_bytes)
        .map_err(|_| STATUS_OBJECT_NAME_INVALID)
}

/// Whether a name about to be created is within the cap, in UTF-16 units and in the bytes the
/// format stores.
///
/// # Errors
/// `STATUS_OBJECT_NAME_INVALID` when it is longer than either limit.
pub fn check_new_name(name: &[u8]) -> St<()> {
    // A UTF-8 name has at most one unit per byte, so a name within the byte limit is within the
    // unit cap too; the unit count is still computed for a name over it, to say which limit it broke.
    if name.len() > NAME_MAX_BYTES
        || String::from_utf8_lossy(name).encode_utf16().count() > NAME_CAP_UNITS
    {
        return Err(STATUS_OBJECT_NAME_INVALID);
    }
    Ok(())
}

/// Whether a directory may list the stored name `name`: only when it is one a path could name,
/// exactly as [`split_path`] would read it back. The core stores any UTF-8 without `/` or NUL, so
/// an image written elsewhere may hold `..\x`, `a:b` or `a\b`; listed, a tool that joins the
/// listed name onto a destination path would write outside it (security review S2), and none
/// of them opens anyway. `.` and `..` are the caller's to list.
#[must_use]
pub fn listable(name: &[u8]) -> bool {
    let wide = to_wide(name);
    !wide.contains(&SEPARATOR) && component(&wide).is_ok_and(|bytes| bytes == name)
}

/// A name from the core as the UTF-16 a layer shows.
#[must_use]
pub fn to_wide(name: &[u8]) -> Vec<u16> {
    String::from_utf8_lossy(name).encode_utf16().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn only_names_a_path_can_name_are_listable() {
        for ok in [
            "a", "a b", "é", "😀", "a.b", "..a", "a..", "...", "x*?<>|\"",
        ] {
            assert!(listable(ok.as_bytes()), "{ok:?}");
        }
        for bad in [
            "a\\b",
            "..\\x",
            "..\\..\\AppData\\x.cmd",
            "\\",
            "a:b",
            ":",
            "a\0b",
            ".",
            "..",
            "",
        ] {
            assert!(!listable(bad.as_bytes()), "{bad:?}");
        }
        // Not UTF-8: listed it would read back as other bytes.
        assert!(!listable(b"a\xffb"));
    }

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn comps(s: &str) -> Vec<Vec<u8>> {
        split_path(&w(s)).unwrap()
    }

    #[test]
    fn root_has_no_components_and_paths_split_at_backslashes() {
        assert!(comps("\\").is_empty());
        assert_eq!(comps("\\a"), [b"a".to_vec()]);
        assert_eq!(
            comps("\\a\\b c\\d.txt"),
            [b"a".to_vec(), b"b c".to_vec(), b"d.txt".to_vec()]
        );
        assert_eq!(
            comps("\\\u{3041}\\\u{1F600}"),
            [
                "\u{3041}".as_bytes().to_vec(),
                "\u{1F600}".as_bytes().to_vec()
            ]
        );
    }

    #[test]
    fn every_forbidden_form_is_refused() {
        let bad: [&str; 15] = [
            "",           // no root
            "a",          // not rooted
            "a\\b",       // not rooted
            "\\\\",       // empty component
            "\\a\\\\b",   // empty component inside
            "\\a\\",      // trailing separator
            "\\.",        // dot
            "\\..",       // dot-dot
            "\\a\\.\\b",  // dot inside
            "\\a\\..\\b", // dot-dot inside
            "\\a:b",      // stream
            "\\a\\b:stream:$DATA",
            "\\:",
            "\\a/b",  // forward slash
            "\\a\0b", // NUL
        ];
        for p in bad {
            assert_eq!(split_path(&w(p)), Err(STATUS_OBJECT_NAME_INVALID), "{p:?}");
        }
        // Names that merely contain dots are fine.
        assert!(split_path(&w("\\...")).is_ok());
        assert!(split_path(&w("\\.a\\a.\\..a")).is_ok());
    }

    #[test]
    fn unpaired_surrogates_are_refused_and_pairs_are_kept() {
        let mut lone_high = w("\\a");
        lone_high.push(0xD800);
        let mut lone_low = w("\\a");
        lone_low.push(0xDC00);
        let mut reversed = w("\\");
        reversed.extend([0xDC00, 0xD800]);
        for p in [lone_high, lone_low, reversed] {
            assert_eq!(split_path(&p), Err(STATUS_OBJECT_NAME_INVALID), "{p:x?}");
        }
        let mut pair = w("\\");
        pair.extend([0xD83D, 0xDE00]); // U+1F600
        assert_eq!(
            split_path(&pair).unwrap(),
            ["\u{1F600}".as_bytes().to_vec()]
        );
    }

    #[test]
    fn utf16_and_utf8_agree_for_bmp_and_astral_names() {
        for s in [
            "plain",
            "caf\u{e9}",
            "\u{3041}\u{3042}",
            "\u{1F600}x\u{10FFFF}",
            "\u{FFFD}",
        ] {
            let bytes = split_path(&w(&format!("\\{s}"))).unwrap().remove(0);
            assert_eq!(bytes, s.as_bytes());
            assert_eq!(to_wide(&bytes), w(s));
        }
    }

    /// The cap is 255 UTF-16 units and 255 UTF-8 bytes, and both are checked for each width of character.
    #[test]
    fn the_cap_holds_for_ascii_three_byte_and_four_byte_characters() {
        let name = |c: char, n: usize| c.to_string().repeat(n).into_bytes();
        // ASCII: 1 unit, 1 byte.
        assert!(check_new_name(&name('a', 255)).is_ok());
        assert_eq!(
            check_new_name(&name('a', 256)),
            Err(STATUS_OBJECT_NAME_INVALID)
        );
        // Kana: 1 unit, 3 bytes. 85 is 255 bytes; 86 is 86 units but 258 bytes.
        assert!(check_new_name(&name('\u{3041}', 85)).is_ok());
        assert_eq!(
            check_new_name(&name('\u{3041}', 86)),
            Err(STATUS_OBJECT_NAME_INVALID)
        );
        // Emoji: 2 units, 4 bytes. 63 is 126 units and 252 bytes; 64 is 128 units and 256 bytes.
        assert!(check_new_name(&name('\u{1F600}', 63)).is_ok());
        assert_eq!(
            check_new_name(&name('\u{1F600}', 64)),
            Err(STATUS_OBJECT_NAME_INVALID)
        );
        // A name is not checked on lookup: a 300-unit path component still splits.
        assert!(split_path(&w(&format!("\\{}", "a".repeat(300)))).is_ok());
    }

    fn valid_name() -> impl Strategy<Value = String> {
        // Any scalar values, minus what a component may not contain, minus the two dot names.
        proptest::collection::vec(any::<char>(), 1..12)
            .prop_map(|cs| cs.into_iter().collect::<String>())
            .prop_filter("forbidden form", |s| {
                s != "." && s != ".." && !s.contains(['\\', '/', ':', '\0'])
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]

        /// Joining valid names with `\` and splitting gives them back byte for byte.
        #[test]
        fn path_split_round_trips_valid_names(names in proptest::collection::vec(valid_name(), 0..6)) {
            let mut path = vec![SEPARATOR];
            for (i, n) in names.iter().enumerate() {
                if i > 0 {
                    path.push(SEPARATOR);
                }
                path.extend(n.encode_utf16());
            }
            let got = split_path(&path).unwrap();
            let want: Vec<Vec<u8>> = names.iter().map(|n| n.clone().into_bytes()).collect();
            prop_assert_eq!(got, want);
        }

        /// Any `u16` sequence gets an answer; an `Ok` one holds only components that pass the rules.
        #[test]
        fn arbitrary_units_never_panic_and_ok_means_clean(
            units in proptest::collection::vec(prop_oneof![
                Just(SEPARATOR), Just(u16::from(b'.')), Just(u16::from(b':')), Just(0u16), Just(0x2Fu16),
                Just(0xD800u16), Just(0xDC00u16), 0x20u16..0x7F, any::<u16>(),
            ], 0..24)
        ) {
            if let Ok(parts) = split_path(&units) {
                prop_assert_eq!(units.first(), Some(&SEPARATOR));
                for p in parts {
                    let s = String::from_utf8(p).unwrap();
                    prop_assert!(!s.is_empty() && s != "." && s != ".." && !s.contains(['\\', '/', ':', '\0']));
                }
            }
        }
    }
}
