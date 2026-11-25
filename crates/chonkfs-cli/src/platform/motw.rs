//! Mark-of-the-Web: the verdict on an image's `Zone.Identifier` stream (M6 D9).
//!
//! Windows records where a file came from in the NTFS stream
//! `<file>:Zone.Identifier`, an INI-like text with `ZoneId=<n>`: 0 this
//! machine, 1 the local intranet, 2 trusted sites, 3 the Internet, 4
//! restricted sites. A downloaded image is Internet-marked, but everything
//! inside it is attacker-controlled and would come out of the mount unmarked
//! (the Windows twin of macOS's quarantine, security review S2), so a marked
//! image is not mounted until the user unblocks it.
//!
//! The reader (`windows.rs`) hands the stream's bytes here. chonkfs can't see
//! how Windows' attachment manager treats duplicate keys or other sections,
//! so every doubt refuses: the verdict allows an image only when at least one
//! `ZoneId` line exists and every one of them reads `0`, `1` or `2` exactly.

use std::fmt;

/// The most a `Zone.Identifier` stream may hold; a longer one is refused
/// (Windows writes about 100 bytes).
pub(super) const MAX_STREAM_LEN: usize = 64 * 1024;

/// The mark says the image is local, intranet or trusted.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Allowed;

/// Why an image's mark is not accepted.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// A `ZoneId` that isn't 0, 1 or 2. Holds the value as the stream wrote
    /// it when that is a short number, so it can be shown; anything else
    /// (the stream is untrusted text) is `None`.
    Zone(Option<String>),
    /// No `ZoneId` line at all.
    NoZone,
    /// Neither UTF-8 nor UTF-16LE with a byte order mark.
    Encoding,
    /// Longer than [`MAX_STREAM_LEN`].
    TooLong,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Zone(Some(zone)) => write!(f, "zone {zone}"),
            Self::Zone(None) => f.write_str("a zone chonkfs doesn't recognise"),
            Self::NoZone => f.write_str("no readable zone"),
            Self::Encoding => f.write_str("a mark chonkfs can't read"),
            Self::TooLong => f.write_str("a mark longer than 64 KiB"),
        }
    }
}

/// Decides whether the `Zone.Identifier` stream `bytes` lets the image be
/// mounted.
pub(super) fn zone_verdict(bytes: &[u8]) -> Result<Allowed, Refusal> {
    if bytes.len() > MAX_STREAM_LEN {
        return Err(Refusal::TooLong);
    }
    let text = decode(bytes)?;
    let mut seen = false;
    for line in text.split('\n') {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        // A key is `ZoneId` however it is cased or padded (Unicode padding
        // too: a line that might be one is judged as one).
        if !key.trim().eq_ignore_ascii_case("ZoneId") {
            continue;
        }
        seen = true;
        // Only ASCII blanks around the value, and one digit: `+2`, `02` or
        // `2\u{a0}` are not what Windows writes, so they are doubts.
        let value = value.trim_matches([' ', '\t', '\r']);
        if !matches!(value, "0" | "1" | "2") {
            return Err(Refusal::Zone(shown(value)));
        }
    }
    if seen {
        Ok(Allowed)
    } else {
        Err(Refusal::NoZone)
    }
}

/// The stream's text: UTF-16LE after its byte order mark, else UTF-8 (a
/// UTF-8 byte order mark is dropped). Anything else is refused.
fn decode(bytes: &[u8]) -> Result<String, Refusal> {
    if let Some(utf16) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if utf16.len() % 2 != 0 {
            return Err(Refusal::Encoding);
        }
        let units: Vec<u16> = utf16
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|_| Refusal::Encoding);
    }
    let utf8 = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8(utf8.to_vec()).map_err(|_| Refusal::Encoding)
}

/// A zone value that is safe to print: a short run of digits, optionally
/// signed. The stream is untrusted, so nothing else reaches the terminal.
fn shown(value: &str) -> Option<String> {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let plain =
        !digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit());
    plain.then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(text: &str) -> Result<Allowed, Refusal> {
        zone_verdict(text.as_bytes())
    }

    fn utf16(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes
    }

    fn zone(n: &str) -> Refusal {
        Refusal::Zone(Some(n.to_owned()))
    }

    #[test]
    fn local_intranet_and_trusted_zones_are_allowed() {
        for n in ["0", "1", "2"] {
            assert_eq!(
                verdict(&format!("[ZoneTransfer]\r\nZoneId={n}\r\n")),
                Ok(Allowed)
            );
        }
    }

    #[test]
    fn internet_restricted_and_negative_zones_are_refused_naming_the_zone() {
        assert_eq!(verdict("[ZoneTransfer]\r\nZoneId=3\r\n"), Err(zone("3")));
        assert_eq!(verdict("[ZoneTransfer]\r\nZoneId=4\r\n"), Err(zone("4")));
        assert_eq!(verdict("[ZoneTransfer]\r\nZoneId=-1\r\n"), Err(zone("-1")));
    }

    #[test]
    fn blanks_around_the_value_are_trimmed_and_then_judged() {
        assert_eq!(verdict("ZoneId=3 \r\n"), Err(zone("3")));
        assert_eq!(verdict("ZoneId = 3\n"), Err(zone("3")));
        assert_eq!(verdict("ZoneId= 2 \t\n"), Ok(Allowed));
        assert_eq!(verdict("  ZoneId=1\n"), Ok(Allowed));
    }

    #[test]
    fn a_leading_zero_a_sign_or_other_spelling_of_a_number_is_a_doubt() {
        for odd in ["03", "02", "00", "+2", "1.0", "0x2", "2\u{a0}"] {
            assert!(verdict(&format!("ZoneId={odd}\n")).is_err(), "{odd:?}");
        }
        assert_eq!(verdict("ZoneId=03\n"), Err(zone("03")));
    }

    #[test]
    fn one_refused_line_refuses_whatever_else_the_stream_says() {
        assert_eq!(verdict("ZoneId=2\r\nZoneId=3\r\n"), Err(zone("3")));
        assert_eq!(verdict("ZoneId=3\r\nZoneId=2\r\n"), Err(zone("3")));
        assert_eq!(verdict("ZoneId=1\nZoneId=2\n"), Ok(Allowed));
    }

    #[test]
    fn the_key_is_matched_whatever_its_case() {
        assert_eq!(verdict("zoneid=3\n"), Err(zone("3")));
        assert_eq!(verdict("ZONEID=3\n"), Err(zone("3")));
        assert_eq!(verdict("zoneid=1\n"), Ok(Allowed));
    }

    #[test]
    fn a_zone_id_outside_the_zone_transfer_section_still_counts() {
        assert_eq!(verdict("ZoneId=3\n"), Err(zone("3")));
        assert_eq!(
            verdict("[Other]\nZoneId=3\n[ZoneTransfer]\nZoneId=2\n"),
            Err(zone("3"))
        );
    }

    #[test]
    fn no_zone_id_line_is_refused() {
        assert_eq!(verdict(""), Err(Refusal::NoZone));
        assert_eq!(verdict("[ZoneTransfer]\r\n"), Err(Refusal::NoZone));
        assert_eq!(
            verdict("HostUrl=about:internet\r\nReferrerUrl=x\r\n"),
            Err(Refusal::NoZone)
        );
        assert_eq!(verdict("ZoneId\n"), Err(Refusal::NoZone));
    }

    #[test]
    fn an_empty_or_non_numeric_value_is_refused() {
        assert_eq!(verdict("ZoneId=\n"), Err(Refusal::Zone(None)));
        assert_eq!(verdict("ZoneId=abc\n"), Err(Refusal::Zone(None)));
        assert_eq!(verdict("ZoneId=\u{1b}[31m2\n"), Err(Refusal::Zone(None)));
        assert_eq!(verdict("ZoneId=12345678901\n"), Err(Refusal::Zone(None)));
    }

    #[test]
    fn crlf_and_lf_line_endings_read_alike() {
        assert_eq!(verdict("[ZoneTransfer]\r\nZoneId=2\r\n"), Ok(Allowed));
        assert_eq!(verdict("[ZoneTransfer]\nZoneId=2\n"), Ok(Allowed));
        assert_eq!(verdict("[ZoneTransfer]\r\nZoneId=3"), Err(zone("3")));
        // A bare carriage return doesn't end a line: it is a doubt.
        assert!(verdict("ZoneId=2\rZoneId=2\n").is_err());
    }

    #[test]
    fn utf16_with_a_byte_order_mark_is_read() {
        assert_eq!(
            zone_verdict(&utf16("[ZoneTransfer]\r\nZoneId=3\r\n")),
            Err(zone("3"))
        );
        assert_eq!(
            zone_verdict(&utf16("[ZoneTransfer]\r\nZoneId=1\r\n")),
            Ok(Allowed)
        );
    }

    #[test]
    fn a_utf8_byte_order_mark_is_dropped() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"[ZoneTransfer]\r\nZoneId=3\r\n");
        assert_eq!(zone_verdict(&bytes), Err(zone("3")));
        bytes.truncate(3);
        bytes.extend_from_slice(b"ZoneId=0\r\n");
        assert_eq!(zone_verdict(&bytes), Ok(Allowed));
    }

    #[test]
    fn text_that_is_neither_utf8_nor_utf16_is_refused() {
        assert_eq!(
            zone_verdict(b"ZoneId=2\n\xFF\xFE\n"),
            Err(Refusal::Encoding)
        );
        assert_eq!(
            zone_verdict(b"ZoneId=1\n\xC3\x28\n"),
            Err(Refusal::Encoding)
        );
        // UTF-16 without its byte order mark reads as UTF-8 with NULs: no zone.
        let mut no_bom = utf16("ZoneId=1\n");
        no_bom.drain(..2);
        assert!(zone_verdict(&no_bom).is_err());
        // UTF-16 with an odd byte, or an unpaired surrogate.
        let mut odd = utf16("ZoneId=1\n");
        odd.push(0);
        assert_eq!(zone_verdict(&odd), Err(Refusal::Encoding));
        assert_eq!(
            zone_verdict(&[0xFF, 0xFE, 0x00, 0xD8]),
            Err(Refusal::Encoding)
        );
    }

    #[test]
    fn a_stream_over_64_kib_is_refused_even_when_it_says_zone_one() {
        let mut bytes = b"ZoneId=1\n".to_vec();
        bytes.resize(MAX_STREAM_LEN, b'#');
        assert_eq!(zone_verdict(&bytes), Ok(Allowed), "exactly 64 KiB is read");
        bytes.push(b'#');
        assert_eq!(bytes.len(), MAX_STREAM_LEN + 1);
        assert_eq!(zone_verdict(&bytes), Err(Refusal::TooLong));
    }

    #[test]
    fn the_refusal_text_never_carries_the_streams_own_characters() {
        let shown = Refusal::Zone(shown("\u{1b}]0;x\u{7}")).to_string();
        assert!(!shown.contains('\u{1b}'), "{shown}");
        assert_eq!(Refusal::Zone(Some("3".into())).to_string(), "zone 3");
    }
}
