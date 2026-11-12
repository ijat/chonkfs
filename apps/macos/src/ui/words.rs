//! The words of the surfaces: sizes, ratios, states and the sentences about
//! them, in one place so the menu bar surface and the window say the same thing.
//!
//! Pure functions of the model; nothing here draws.

use chonkfs_registry::figures;
use chonkfs_registry::names;
use chonkfs_registry::status::Squeeze;
use lune_ui::widgets::tone::Tone;

use crate::model::{Attention, EjectNote, Menu, RowState, Snapshot};
use crate::state::images::Totals;

/// A ratio under this is "no saving": the image is no smaller than its contents.
const NO_SAVING_BELOW: f64 = 1.05;

/// A byte count as Finder writes it: decimal units (1 GB = 10^9 B: B, kB, MB,
/// GB, TB), one decimal under 10 ("8.5 GB"), none from 10 ("41 GB").
#[must_use]
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let b = u128::from(bytes);
    let mut unit: u128 = 1000;
    for (k, name) in UNITS.iter().enumerate().skip(1) {
        // Rounded half up in integers, so 9.95 GB reads "10 GB", not "9.9 GB".
        let tenths = (b * 10 + unit / 2) / unit;
        if tenths < 100 {
            return format!("{}.{} {name}", tenths / 10, tenths % 10);
        }
        let whole = (b + unit / 2) / unit;
        if whole < 1000 || k == UNITS.len() - 1 {
            return format!("{whole} {name}");
        }
        unit *= 1000;
    }
    // Provably not reached: the last unit returns above.
    format!("{bytes} B")
}

/// How the image compares with what it holds: "3.2× smaller", "no saving"
/// (under 1.05), "empty" (nothing in it) or "counting…" (no size yet).
#[must_use]
pub fn ratio(totals: &Totals) -> String {
    if totals.logical_bytes == 0 {
        return "empty".to_owned();
    }
    match figures::ratio(totals.logical_bytes, totals.image_bytes) {
        None => "counting…".to_owned(),
        Some(r) if r < NO_SAVING_BELOW => "no saving".to_owned(),
        Some(r) => format!("{r:.1}\u{d7} smaller"),
    }
}

/// The status of the menu bar: "Nothing mounted", "1 mounted" or
/// "5 mounted · 41 GB saved" (the saving is left out when it is 0 or not known).
#[must_use]
pub fn header_status(menu: &Menu) -> String {
    if menu.mounted == 0 {
        return "Nothing mounted".to_owned();
    }
    if menu.saved == 0 {
        format!("{} mounted", menu.mounted)
    } else {
        format!("{} mounted \u{b7} {} saved", menu.mounted, size(menu.saved))
    }
}

/// A line of words and the tone it is drawn whole in, if it has one. The words
/// say the meaning; the tone only backs them up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The words.
    pub text: String,
    /// `Some` for a warning or an error.
    pub tone: Option<Tone>,
}

impl Line {
    /// A line with no tone.
    #[must_use]
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tone: None,
        }
    }

    /// A line in `tone`.
    #[must_use]
    pub fn toned(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone: Some(tone),
        }
    }
}

/// What a mounted image says about itself under its name: the ratio and the
/// squeeze, or the one thing that needs saying instead.
///
/// Order of what wins: a refused or failed eject, a stale status, then the
/// ratio with the squeeze and any damage. `None` for a row that isn't mounted.
#[must_use]
pub fn mounted_detail(state: &RowState) -> Option<Line> {
    let RowState::Mounted {
        figures,
        squeeze,
        stale,
        healed,
        degraded,
        eject,
        ..
    } = state
    else {
        return None;
    };
    if let Some(note) = eject {
        return Some(match note {
            EjectNote::Busy(_) => Line::toned("still in use, not ejected", Tone::Warn),
            EjectNote::Failed(line) => Line::toned(line.clone(), Tone::Err),
            EjectNote::NoAnswer => Line::toned("eject didn't answer", Tone::Err),
        });
    }
    if *stale {
        return Some(Line::toned("status not updating", Tone::Warn));
    }
    let mut parts = vec![
        figures
            .as_ref()
            .map_or_else(|| "counting\u{2026}".to_owned(), ratio),
    ];
    let mut tone = None;
    if let Some(s) = squeeze {
        match s.state {
            Squeeze::Running => parts.push(
                s.percent()
                    .map_or_else(|| "squeezing".to_owned(), |p| format!("squeezing {p} %")),
            ),
            Squeeze::Waiting => parts.push("squeeze waiting".to_owned()),
            Squeeze::Off => {}
            Squeeze::Failed => {
                parts.push("squeeze failed".to_owned());
                tone = Some(Tone::Err);
            }
        }
    }
    if healed.saturating_add(*degraded) > 0 {
        parts.push("damage repaired on read".to_owned());
        tone = tone.or(Some(Tone::Warn));
    }
    Some(Line {
        text: parts.join(" \u{b7} "),
        tone,
    })
}

/// What a row of the window's Images list says about its state, in one line
/// (the line may wrap in the list; the words are the same).
///
/// A line in a tone is drawn whole in it; the words carry the meaning.
#[must_use]
pub fn row_state(state: &RowState) -> Line {
    match state {
        RowState::Mounted { eject, .. } => {
            if let Some(note) = eject {
                return match note {
                    EjectNote::Busy(_) => Line::toned(
                        "Still in use: close its files, then eject again",
                        Tone::Warn,
                    ),
                    EjectNote::Failed(line) => {
                        Line::toned(format!("Didn't eject: {line}"), Tone::Err)
                    }
                    EjectNote::NoAnswer => Line::toned("Eject didn't respond", Tone::Warn),
                };
            }
            match mounted_detail(state) {
                Some(Line { text, tone }) => Line {
                    text: format!("Mounted \u{b7} {text}"),
                    tone,
                },
                None => Line::plain("Mounted"),
            }
        }
        RowState::NotMounted { last_figures } => {
            let known = last_figures
                .filter(|t| t.logical_bytes == 0 || t.image_bytes > 0)
                .map(|t| format!(" \u{b7} {} when last mounted", ratio(&t)));
            Line::plain(format!("Not mounted{}", known.unwrap_or_default()))
        }
        RowState::Waiting => Line::plain("Waiting to mount"),
        RowState::Mounting => Line::plain("Mounting\u{2026}"),
        RowState::Ejecting => Line::plain("Ejecting\u{2026}"),
        RowState::Failed { line, at_start } => Line::toned(
            format!(
                "Didn't mount{}: {line}",
                if *at_start { " at start" } else { "" }
            ),
            Tone::Err,
        ),
        RowState::Unconfirmed { line, at_start } => Line::toned(
            format!(
                "Mount{} not confirmed: {line}",
                if *at_start { " at start" } else { "" }
            ),
            Tone::Warn,
        ),
        RowState::NoAnswer { at_start } => Line::toned(
            format!(
                "Didn't respond{}, so chonkfs won't try again now. Quit and reopen chonkfs to try again.",
                if *at_start { " at start" } else { "" }
            ),
            Tone::Warn,
        ),
    }
}

/// The one line of the menu bar surface that opens the window: the sentence of
/// the only item, or "<n> things need a look". `None` when nothing needs it.
#[must_use]
pub fn attention_line(snapshot: &Snapshot) -> Option<String> {
    let name = |image: &std::path::Path| {
        names::mount_name(image).unwrap_or_else(|| image.display().to_string())
    };
    match snapshot.attention.as_slice() {
        [] => None,
        [one] => Some(match one {
            Attention::StartFailures { count: 1 } => "1 image didn't mount at start".to_owned(),
            Attention::StartFailures { count } => format!("{count} images didn't mount at start"),
            Attention::Damage { image, .. } => {
                format!("{} had damage, repaired on read", name(image))
            }
            Attention::StaleStatus { image } => format!("{} stopped reporting status", name(image)),
            Attention::SqueezeFailed { image } => {
                format!("{}'s squeeze stopped after an error", name(image))
            }
        }),
        many => Some(format!("{} things need a look", many.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_decimal_units_with_one_decimal_under_ten() {
        let cases = [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.0 kB"),
            (8_500_000_000, "8.5 GB"),
            (9_949_999_999, "9.9 GB"),
            (9_950_000_000, "10 GB"),
            (10_000_000_000, "10 GB"),
            (41_400_000_000, "41 GB"),
            (999_400_000, "999 MB"),
            (999_600_000, "1.0 GB"),
            (12_000_000_000_000, "12 TB"),
        ];
        for (bytes, want) in cases {
            assert_eq!(size(bytes), want, "{bytes}");
        }
        // The top of the range doesn't overflow or panic.
        assert!(size(u64::MAX).ends_with(" TB"));
    }

    fn totals(logical: u64, image: u64) -> Totals {
        Totals {
            logical_bytes: logical,
            image_bytes: image,
            at: None,
        }
    }

    #[test]
    fn ratio_words_at_their_boundaries() {
        assert_eq!(ratio(&totals(3_200, 1_000)), "3.2\u{d7} smaller");
        assert_eq!(ratio(&totals(1_049, 1_000)), "no saving");
        assert_eq!(ratio(&totals(1_050, 1_000)), "1.1\u{d7} smaller");
        assert_eq!(ratio(&totals(0, 1_000)), "empty");
        assert_eq!(ratio(&totals(0, 0)), "empty");
        assert_eq!(ratio(&totals(5, 0)), "counting\u{2026}");
    }

    #[test]
    fn the_header_status_by_count_and_saving() {
        let menu = |mounted, saved| Menu { mounted, saved };
        assert_eq!(header_status(&menu(0, 0)), "Nothing mounted");
        assert_eq!(header_status(&menu(1, 0)), "1 mounted");
        assert_eq!(
            header_status(&menu(1, 8_500_000_000)),
            "1 mounted \u{b7} 8.5 GB saved"
        );
        assert_eq!(
            header_status(&menu(5, 41_000_000_000)),
            "5 mounted \u{b7} 41 GB saved"
        );
    }

    #[test]
    fn the_windows_state_lines() {
        use crate::model::{EjectNote, RowState};
        let t = |l, i| Totals {
            logical_bytes: l,
            image_bytes: i,
            at: None,
        };
        let mounted = |eject, stale| RowState::Mounted {
            at: "/m".into(),
            figures: Some(t(3_200, 1_000)),
            squeeze: None,
            stale,
            healed: 0,
            degraded: 0,
            eject,
        };
        assert_eq!(
            row_state(&mounted(None, false)).text,
            "Mounted \u{b7} 3.2\u{d7} smaller"
        );
        assert_eq!(
            row_state(&mounted(None, true)),
            Line::toned("Mounted \u{b7} status not updating", Tone::Warn)
        );
        assert_eq!(
            row_state(&mounted(Some(EjectNote::Busy("x".into())), false)),
            Line::toned(
                "Still in use: close its files, then eject again",
                Tone::Warn
            )
        );
        assert_eq!(
            row_state(&mounted(Some(EjectNote::Failed("busy".into())), false)),
            Line::toned("Didn't eject: busy", Tone::Err)
        );
        assert_eq!(
            row_state(&mounted(Some(EjectNote::NoAnswer), false)),
            Line::toned("Eject didn't respond", Tone::Warn)
        );
        let last = |l, i| RowState::NotMounted {
            last_figures: Some(t(l, i)),
        };
        assert_eq!(
            row_state(&last(3_100, 1_000)).text,
            "Not mounted \u{b7} 3.1\u{d7} smaller when last mounted"
        );
        assert_eq!(row_state(&last(5, 0)).text, "Not mounted");
        assert_eq!(
            row_state(&RowState::NotMounted { last_figures: None }).text,
            "Not mounted"
        );
        assert_eq!(row_state(&RowState::Waiting).text, "Waiting to mount");
        assert_eq!(
            row_state(&RowState::Failed {
                line: "no".into(),
                at_start: true
            }),
            Line::toned("Didn't mount at start: no", Tone::Err)
        );
        assert_eq!(
            row_state(&RowState::Unconfirmed {
                line: "?".into(),
                at_start: false
            }),
            Line::toned("Mount not confirmed: ?", Tone::Warn)
        );
        let gone = row_state(&RowState::NoAnswer { at_start: true });
        assert!(
            gone.text
                .starts_with("Didn't respond at start, so chonkfs won't try again now.")
        );
        assert!(gone.text.ends_with("Quit and reopen chonkfs to try again."));
        assert_eq!(gone.tone, Some(Tone::Warn));
    }
}
