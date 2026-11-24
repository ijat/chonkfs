//! v2's name cap (D3): how long a name may be, counted in UTF-16 units as both layers count it.
//!
//! The cap is a volume property the layer advertises (`MaxComponentLength`). The mapping refuses a
//! new name longer than the cap before the core is called; it never refuses to find, open or
//! delete an existing one (the layer's driver may). Under `--mapping v1` none of this runs.

use crate::mapper::ListedEntry;

/// Q18's cap: a name the format can store is at most 255 bytes, hence at most 255 UTF-16 units, so
/// this cap loses no name an image can hold.
pub const DEFAULT_NAME_CAP: u32 = 255;

/// The length of `name` (UTF-8, as the core stores it) in UTF-16 units. A name that is not valid
/// UTF-8 counts its lossy form, which is what a layer would show.
pub fn name_units(name: &[u8]) -> usize {
    String::from_utf8_lossy(name).encode_utf16().count()
}

/// Whether `name` is longer than `cap` UTF-16 units.
pub fn exceeds(name: &[u8], cap: u32) -> bool {
    // A UTF-8 name has at most one unit per byte, so a short byte string needs no decoding.
    name.len() > cap as usize && name_units(name) > cap as usize
}

/// The listing a layer that cannot show over-long names gets: the entries within `cap` units, and
/// how many were left out.
pub fn within_cap(entries: Vec<ListedEntry>, cap: u32) -> (Vec<ListedEntry>, u64) {
    let before = entries.len();
    let kept: Vec<ListedEntry> = entries.into_iter().filter(|e| e.name.len() <= cap as usize).collect();
    let skipped = (before - kept.len()) as u64;
    (kept, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attrs::FileInfo;

    #[test]
    fn units_count_utf16_not_bytes() {
        assert_eq!(name_units(b"abc"), 3);
        assert_eq!(name_units("\u{3041}".repeat(85).as_bytes()), 85); // 3 B, 1 unit
        assert_eq!(name_units("\u{1F600}".as_bytes()), 2); // 4 B, 2 units
        assert!(!exceeds("\u{3041}".repeat(85).as_bytes(), 85));
        assert!(exceeds("\u{3041}".repeat(86).as_bytes(), 85));
        assert!(exceeds(&[b'a'; 86], 85));
        assert!(!exceeds(&[b'a'; 85], 85));
    }

    #[test]
    fn listing_filter_drops_exactly_the_names_longer_than_the_cap() {
        let entry = |n: usize| ListedEntry { name: vec![u16::from(b'a'); n], info: FileInfo::default() };
        let (kept, skipped) = within_cap(vec![entry(84), entry(85), entry(86), entry(255)], 85);
        assert_eq!(kept.iter().map(|e| e.name.len()).collect::<Vec<_>>(), [84, 85]);
        assert_eq!(skipped, 2);
        let (kept, skipped) = within_cap(vec![entry(255)], 255);
        assert_eq!((kept.len(), skipped), (1, 0));
    }
}
