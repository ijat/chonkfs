//! The words of the surfaces: sizes, ratios, states and the sentences about
//! them, in one place so the menu bar surface and the window say the same thing.
//!
//! Pure functions of the model; nothing here draws.

use std::path::PathBuf;

use chonkfs_registry::convert::{
    CODE_LEFT, CODE_VOID, COMPLETE, KEY_FILE_HINT, MOVED, NEW_ELSEWHERE, NEW_STAYS, NEW_SUFFIX,
    NEW_UNSEEN, UNCHANGED, UNCLEAR,
};
use chonkfs_registry::figures;
use chonkfs_registry::names;
use chonkfs_registry::status::Squeeze;
use lune_ui::widgets::tone::Tone;

use crate::model::{
    After, Attention, ConvertKind, ConvertStep, Converting, EjectNote, Lock, Locked, Menu, Row,
    RowState, Snapshot, SqueezeView, WayKind,
};
use crate::platform::profile::Words;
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
    mounted_line(state, Length::Short)
}

/// How much the squeeze phrase says: the menu bar row is elided at its width,
/// so it keeps to one short clause; the window's row wraps and says it all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Length {
    Short,
    Full,
}

fn mounted_line(state: &RowState, length: Length) -> Option<Line> {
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
            EjectNote::KeyNotSaved(_) => Line::toned("no key was saved", Tone::Warn),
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
            Squeeze::Waiting => parts.extend(waiting_phrase(s, length)),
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

/// The volume has had a request more recently than this: it is in use right
/// now, so the daemon's idle countdown keeps restarting (D3).
const BUSY_BELOW_MS: u64 = 2_000;

/// An "ago" under this reads "just now".
const JUST_NOW_BELOW_MS: u64 = 5_000;

/// How a length of time is written: the window has room for words, the menu
/// bar row, elided at its width, takes the compact unit letters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Units {
    Words,
    Compact,
}

/// A length of time in its largest whole unit, rounded down: "18 s" under a
/// minute, then "3 min", "2 h", "2 d"; compact, "18s", "3m", "2h", "2d".
fn span(ms: u64, units: Units) -> String {
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;
    let secs = ms / 1000;
    let (n, words, compact) = match secs {
        0..MIN => (secs, "s", "s"),
        MIN..HOUR => (secs / MIN, "min", "m"),
        HOUR..DAY => (secs / HOUR, "h", "h"),
        _ => (secs / DAY, "d", "d"),
    };
    match units {
        Units::Words => format!("{n} {words}"),
        Units::Compact => format!("{n}{compact}"),
    }
}

/// How long ago something was: "just now" under 5 s, else "<span> ago".
fn ago(ms: u64, units: Units) -> String {
    if ms < JUST_NOW_BELOW_MS {
        "just now".to_owned()
    } else {
        format!("{} ago", span(ms, units))
    }
}

/// A countdown under this reads "starting": `span` rounds down, so it would
/// otherwise say "0 s".
const STARTING_BELOW_MS: u64 = 1_000;

/// The volume is in use and the daemon's wait is the idle time, which every
/// request restarts (D3): a number would bounce back up, so the words say it
/// waits for quiet instead. A wait longer than the idle time (the cold-age wait
/// after a pass) is real and stays a countdown. Without both numbers the wait
/// can't be told apart, so busy alone decides.
fn held_by_activity(s: &SqueezeView) -> bool {
    let busy = s.idle_ms.is_some_and(|ms| ms < BUSY_BELOW_MS);
    busy && match (s.next_in_ms, s.cfg_idle_ms) {
        (Some(next), Some(idle)) => next <= idle,
        _ => true,
    }
}

/// What a waiting squeeze says, in order of its parts (D2, D3); empty parts are
/// left out. Without the daemon's countdown (an older chonkfs, or a number that
/// doesn't parse) it falls back to the plain "squeeze waiting".
fn waiting_phrase(s: &SqueezeView, length: Length) -> Vec<String> {
    let last = s.last_pass_ago_ms;
    let held = held_by_activity(s);
    match length {
        Length::Short => {
            let phrase = if s.caught_up {
                last.map_or_else(
                    || "up to date".to_owned(),
                    |ms| format!("squeezed {}", ago(ms, Units::Compact)),
                )
            } else if held {
                "squeeze on hold".to_owned()
            } else {
                match s.next_in_ms {
                    None => "squeeze waiting".to_owned(),
                    Some(ms) if ms < STARTING_BELOW_MS => "squeeze starting".to_owned(),
                    Some(ms) => format!("squeeze in {}", span(ms, Units::Compact)),
                }
            };
            vec![phrase]
        }
        Length::Full if s.caught_up => {
            let mut parts = vec!["up to date".to_owned()];
            parts.extend(last.map(|ms| format!("last squeeze {}", ago(ms, Units::Words))));
            let held_for = s.cfg_idle_ms.filter(|_| held);
            parts.extend(match (held_for, s.next_in_ms) {
                (Some(idle), _) => Some(format!(
                    "next check after {} without file activity",
                    span(idle, Units::Words)
                )),
                (None, Some(ms)) if ms < STARTING_BELOW_MS => {
                    Some("next check starting".to_owned())
                }
                (None, Some(ms)) => Some(format!("next check in {}", span(ms, Units::Words))),
                (None, None) => None,
            });
            parts
        }
        Length::Full => {
            let first = last.is_none();
            let next = match s.cfg_idle_ms.filter(|_| held) {
                Some(idle) => Some(format!(
                    "next squeeze after {} without file activity",
                    span(idle, Units::Words)
                )),
                None => s.next_in_ms.map(|ms| countdown(ms, first)),
            };
            let Some(next) = next else {
                return vec!["squeeze waiting".to_owned()];
            };
            let mut parts = vec![next];
            parts.extend(last.map(|ms| format!("last {}", ago(ms, Units::Words))));
            parts
        }
    }
}

/// The window's countdown to a pass that may start once the volume is quiet.
fn countdown(ms: u64, first: bool) -> String {
    match (ms < STARTING_BELOW_MS, first) {
        (true, _) => "squeeze starting".to_owned(),
        (false, true) => format!("first squeeze in {} if idle", span(ms, Units::Words)),
        (false, false) => format!("next squeeze in {} if idle", span(ms, Units::Words)),
    }
}

/// What a row of the window's Images list says about its state, in one line
/// (the line may wrap in the list; the words are the same).
///
/// A line in a tone is drawn whole in it; the words carry the meaning.
#[must_use]
pub fn row_state(state: &RowState, words: &Words) -> Line {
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
                    EjectNote::KeyNotSaved(line) => Line::toned(
                        with_reason("Mounted, but no key was saved", plain_reason(line)),
                        Tone::Warn,
                    ),
                };
            }
            match mounted_line(state, Length::Full) {
                Some(Line { text, tone }) => Line {
                    text: format!("Mounted \u{b7} {text}"),
                    tone,
                },
                None => Line::plain("Mounted"),
            }
        }
        RowState::NotMounted { last_figures } | RowState::ConvertStopped { last_figures, .. } => {
            let known = last_figures
                .filter(|t| t.logical_bytes == 0 || t.image_bytes > 0)
                .map(|t| format!(" \u{b7} {} when last mounted", ratio(&t)));
            Line::plain(format!("Not mounted{}", known.unwrap_or_default()))
        }
        RowState::Waiting => Line::plain("Waiting to mount"),
        RowState::Mounting => Line::plain("Mounting\u{2026}"),
        RowState::Ejecting => Line::plain("Ejecting\u{2026}"),
        RowState::Locked(locked) => locked_line(locked, words),
        RowState::Converting(converting) => converting_line(converting),
        RowState::Converted { kind, .. } => Line::plain(match kind {
            ConvertKind::Encrypt => "Encrypted",
            ConvertKind::Decrypt => "Decrypted",
        }),
        RowState::ConvertFailed {
            kind, line, after, ..
        } => {
            if *after == After::AlreadyEncrypted {
                // The CLI's line is about its commands.
                return Line::toned(
                    "Already encrypted, keep its key file and recovery code",
                    Tone::Warn,
                );
            }
            // "Didn't" is said only where that is known (`After`).
            let encrypt = *kind == ConvertKind::Encrypt;
            let (what, tone) = if after.converted(*kind) {
                let what = if encrypt {
                    "Encrypted, but not as planned"
                } else {
                    "Decrypted, but not as planned"
                };
                (what, Tone::Warn)
            } else if after.unknown() {
                // Not known: what may open the volume is not to be lost.
                let what = if encrypt {
                    "Encryption not confirmed, keep the key file and recovery code"
                } else {
                    "Decryption not confirmed, keep the key file and recovery code"
                };
                (what, Tone::Warn)
            } else if encrypt {
                ("Didn't encrypt", Tone::Err)
            } else {
                ("Didn't decrypt", Tone::Err)
            };
            Line::toned(with_reason(what, plain_reason(line)), tone)
        }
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

/// Why a locked volume isn't mounted, in the App's own words: the CLI's line
/// names command-line options, so it goes to the log only.
fn locked_line(locked: &Locked, words: &Words) -> Line {
    let warn = |text: &str| Line::toned(text, Tone::Warn);
    match locked.why {
        Lock::NeedsKey | Lock::Cancelled => Line::plain("Locked"),
        Lock::WrongKey => warn(match locked.tried {
            Some(WayKind::KeyFile) => "Locked: that key file doesn't open it",
            Some(WayKind::RecoveryCode) => "Locked: that recovery code doesn't open it",
            _ => "Locked: that didn't open it",
        }),
        Lock::KeyFile => warn("Locked: its key file can't be read"),
        Lock::SavedKey => Line::toned(
            format!("Locked: the key saved on {} can't be used", words.computer),
            Tone::Warn,
        ),
        Lock::Downgraded => warn("Not mounted: it was encrypted before and isn't now"),
    }
}

/// What a CLI line says once the parts meant for a terminal are cut.
///
/// - A line that says which file is which ([`UNCLEAR`], [`COMPLETE`]) is shown
///   whole but for the option and for what a code opens: one of the files in it
///   may be the only whole volume, and half of what it says can point at the
///   wrong one.
/// - Of others the image's own "is unchanged" is cut, and the key file and code
///   that were left behind, which the App names itself. What may be left of an
///   unfinished new volume stays: nothing else says it.
///
/// `None` when what is left still reads like a command line; the names of
/// files and folders in it don't count, they are the user's own.
///
/// For showing only: whether the volume is as it was is never read from a
/// line ([`After`]).
#[must_use]
pub fn plain_reason(line: &str) -> Option<String> {
    if line.contains(UNCLEAR) || line.contains(COMPLETE) {
        // "Opens nothing" is the App's to say, on proof.
        let whole = line
            .replace(&format!(" {KEY_FILE_HINT}"), "")
            .replace(&format!("; {CODE_VOID}"), "");
        return Some(without_os_error(&whole));
    }
    let Some((_, rest)) = line
        .split_once(UNCHANGED)
        .or_else(|| line.split_once(MOVED))
    else {
        return cause_of(line);
    };
    let (left, mut rest) = split_left(rest);
    for kept in [CODE_VOID, CODE_LEFT, KEY_FILE_HINT] {
        if let Some((_, cause)) = rest.split_once(kept) {
            rest = cause;
            break;
        }
    }
    // Otherwise more of what was left behind, and no cause: the line was cut.
    let cause = rest.strip_prefix(':').and_then(cause_of);
    match (left, cause) {
        (Some(left), Some(cause)) => Some(format!("{left}: {cause}")),
        (Some(left), None) => Some(left.to_owned()),
        (None, cause) => cause,
    }
}

/// What a line says after "is unchanged": the sentence that something may be
/// left of the new volume, if it comes first there, and the rest. The name in
/// [`NEW_STAYS`] can be any text: it ends with [`NEW_SUFFIX`].
fn split_left(rest: &str) -> (Option<&str>, &str) {
    let Some(said) = rest.strip_prefix("; ") else {
        return (None, rest);
    };
    let fixed = [NEW_ELSEWHERE, NEW_UNSEEN]
        .into_iter()
        .find(|words| said.starts_with(words))
        .map(str::len);
    let end = fixed.or_else(|| {
        said.strip_prefix(NEW_STAYS)?;
        said.match_indices(NEW_SUFFIX)
            .map(|(at, suffix)| at + suffix.len())
            .find(|&end| {
                let after = &said[end..];
                after.is_empty() || after.starts_with([';', ':'])
            })
            // The line was cut within the name.
            .or(Some(said.len()))
    });
    match end {
        Some(end) => (Some(&said[..end]), &said[end..]),
        None => (None, rest),
    }
}

/// `line` for a person, if it is for one.
fn cause_of(line: &str) -> Option<String> {
    let rest = without_os_error(line.trim());
    let jargon = ["slot", "master key", "header", "cipher", "unlock-info"];
    let words = without_paths(&rest);
    let technical = rest.contains('`')
        || rest.split_whitespace().any(is_option)
        || jargon.iter().any(|word| words.contains(word));
    (!rest.is_empty() && !technical).then_some(rest)
}

/// Whether `word` names a command-line option (`--key-file`, or in brackets or
/// before a comma). A part of a file name can start with dashes too, but then
/// more of the path follows it, or it isn't made of lower-case words.
fn is_option(word: &str) -> bool {
    let bare = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
    bare.strip_prefix("--").is_some_and(|name| {
        name.starts_with(|c: char| c.is_ascii_lowercase())
            && name
                .split('=')
                .next()
                .is_some_and(|name| name.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
    })
}

/// `line` without the absolute paths in it. A path may hold spaces, so one ends
/// where the CLI's sentence goes on: at one of the few things that follow a
/// path in its messages.
fn without_paths(line: &str) -> String {
    const AFTER: [&str; 14] = [
        ": ",
        "; ",
        ", ",
        " (",
        "\" ",
        " is ",
        " has ",
        " was ",
        " can't ",
        " doesn't ",
        " belongs ",
        " changed ",
        " keeps ",
        " and ",
    ];
    let starts = |rest: &str| {
        let b = rest.as_bytes();
        matches!(b, [b'/', ..] | [b'\\', b'\\', ..])
            || matches!(b, [d, b':', b'\\' | b'/', ..] if d.is_ascii_alphabetic())
    };
    let mut out = String::new();
    let mut rest = line;
    let mut at_word = true;
    while let Some(c) = rest.chars().next() {
        if at_word && starts(rest) {
            let end = AFTER.iter().filter_map(|a| rest.find(a)).min();
            rest = &rest[end.unwrap_or(rest.len())..];
            at_word = false;
            continue;
        }
        at_word = !c.is_alphanumeric();
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `line` without the OS's error numbers, " (os error 28)", which say nothing
/// to the person reading.
fn without_os_error(line: &str) -> String {
    const OPEN: &str = " (os error ";
    let mut out = String::new();
    let mut rest = line;
    while let Some((head, tail)) = rest.split_once(OPEN) {
        out.push_str(head);
        match tail.split_once(')') {
            Some((number, after))
                if !number.is_empty()
                    && number.bytes().all(|b| b.is_ascii_digit() || b == b'-') =>
            {
                rest = after;
            }
            _ => {
                out.push_str(OPEN);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `reason` as a sentence of its own: it starts with a capital and ends with a
/// stop.
#[must_use]
pub fn sentence(reason: &str) -> String {
    let mut chars = reason.chars();
    let mut out: String = chars
        .next()
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default();
    out.extend(chars);
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

fn with_reason(what: &str, reason: Option<String>) -> String {
    reason.map_or_else(|| what.to_owned(), |reason| format!("{what}: {reason}"))
}

/// The line of the menu bar surface for the volumes a Mount at start left
/// locked, and which they are: nothing is wrong, so it isn't an attention
/// item.
#[must_use]
pub fn locked_at_start(snapshot: &Snapshot) -> Option<(String, Vec<PathBuf>)> {
    let locked: Vec<&Row> = snapshot
        .rows
        .iter()
        .filter(|row| {
            matches!(&row.state, RowState::Locked(l) if l.at_start && l.why != Lock::Downgraded)
        })
        .collect();
    let line = match locked.as_slice() {
        [] => return None,
        [one] => format!("\u{201c}{}\u{201d} is locked", one.name),
        many => format!("{} volumes are locked", many.len()),
    };
    Some((line, locked.iter().map(|row| row.image.clone()).collect()))
}

fn converting_line(converting: &Converting) -> Line {
    if converting.cancelling {
        return Line::plain("Stopping\u{2026}");
    }
    let verb = match converting.kind {
        ConvertKind::Encrypt => "Encrypting",
        ConvertKind::Decrypt => "Decrypting",
    };
    match converting.step {
        ConvertStep::Preparing => Line::plain(format!("{verb}\u{2026}")),
        ConvertStep::SaveCode(_) => Line::plain("Waiting for you to save the recovery code"),
        ConvertStep::Working { total: 0, .. } => Line::plain(format!("{verb}\u{2026}")),
        ConvertStep::Working { done, total } => {
            let percent = percent(done, total);
            Line::plain(format!("{verb}\u{2026} {percent} %"))
        }
    }
}

/// `done` of `total` in whole percent; `total` isn't 0.
#[must_use]
pub fn percent(done: u64, total: u64) -> u128 {
    u128::from(done.min(total)) * 100 / u128::from(total.max(1))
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
    use crate::model::{ConvertKind, ConvertStep, Converting, Lock, Locked, WayKind};
    use crate::platform::profile::MACOS;

    /// A row state in the Mac's words.
    fn said(state: &RowState) -> Line {
        row_state(state, &MACOS.words)
    }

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
            said(&mounted(None, false)).text,
            "Mounted \u{b7} 3.2\u{d7} smaller"
        );
        assert_eq!(
            said(&mounted(None, true)),
            Line::toned("Mounted \u{b7} status not updating", Tone::Warn)
        );
        assert_eq!(
            said(&mounted(Some(EjectNote::Busy("x".into())), false)),
            Line::toned(
                "Still in use: close its files, then eject again",
                Tone::Warn
            )
        );
        assert_eq!(
            said(&mounted(Some(EjectNote::Failed("busy".into())), false)),
            Line::toned("Didn't eject: busy", Tone::Err)
        );
        assert_eq!(
            said(&mounted(Some(EjectNote::NoAnswer), false)),
            Line::toned("Eject didn't respond", Tone::Warn)
        );
        let last = |l, i| RowState::NotMounted {
            last_figures: Some(t(l, i)),
        };
        assert_eq!(
            said(&last(3_100, 1_000)).text,
            "Not mounted \u{b7} 3.1\u{d7} smaller when last mounted"
        );
        assert_eq!(said(&last(5, 0)).text, "Not mounted");
        assert_eq!(
            said(&RowState::NotMounted { last_figures: None }).text,
            "Not mounted"
        );
        assert_eq!(said(&RowState::Waiting).text, "Waiting to mount");
        assert_eq!(
            said(&RowState::Failed {
                line: "no".into(),
                at_start: true
            }),
            Line::toned("Didn't mount at start: no", Tone::Err)
        );
        assert_eq!(
            said(&RowState::Unconfirmed {
                line: "?".into(),
                at_start: false
            }),
            Line::toned("Mount not confirmed: ?", Tone::Warn)
        );
        let gone = said(&RowState::NoAnswer { at_start: true });
        assert!(
            gone.text
                .starts_with("Didn't respond at start, so chonkfs won't try again now.")
        );
        assert!(gone.text.ends_with("Quit and reopen chonkfs to try again."));
        assert_eq!(gone.tone, Some(Tone::Warn));
    }

    #[test]
    fn span_rounds_down_to_the_largest_whole_unit() {
        let cases = [
            (0, "0 s", "0s"),
            (999, "0 s", "0s"),
            (4_999, "4 s", "4s"),
            (18_000, "18 s", "18s"),
            (59_999, "59 s", "59s"),
            (60_000, "1 min", "1m"),
            (179_999, "2 min", "2m"),
            (59 * 60_000, "59 min", "59m"),
            (60 * 60_000, "1 h", "1h"),
            (23 * 3_600_000 + 3_599_999, "23 h", "23h"),
            (24 * 3_600_000, "1 d", "1d"),
            (3 * 24 * 3_600_000, "3 d", "3d"),
            (30 * 24 * 3_600_000, "30 d", "30d"),
        ];
        for (ms, words, compact) in cases {
            assert_eq!(span(ms, Units::Words), words, "{ms} ms");
            assert_eq!(span(ms, Units::Compact), compact, "{ms} ms");
        }
        assert!(span(u64::MAX, Units::Words).ends_with(" d"));
        assert!(span(u64::MAX, Units::Compact).ends_with('d'));
    }

    #[test]
    fn ago_says_just_now_under_five_seconds() {
        for units in [Units::Words, Units::Compact] {
            assert_eq!(ago(0, units), "just now");
            assert_eq!(ago(4_999, units), "just now");
        }
        assert_eq!(ago(5_000, Units::Words), "5 s ago");
        assert_eq!(ago(180_000, Units::Words), "3 min ago");
        assert_eq!(ago(24 * 3_600_000, Units::Words), "1 d ago");
        assert_eq!(ago(5_000, Units::Compact), "5s ago");
        assert_eq!(ago(30 * 60_000, Units::Compact), "30m ago");
        assert_eq!(ago(24 * 3_600_000, Units::Compact), "1d ago");
    }

    fn waiting() -> SqueezeView {
        SqueezeView {
            state: Squeeze::Waiting,
            phase: None,
            done: None,
            total: None,
            detail: None,
            caught_up: false,
            last_pass_ago_ms: None,
            next_in_ms: None,
            idle_ms: None,
            cfg_idle_ms: None,
        }
    }

    /// The menu bar's and the window's lines for a mounted image with `squeeze`
    /// (figures 3.2x, so the first part is "3.2x smaller").
    fn lines(squeeze: SqueezeView) -> (String, String) {
        let state = RowState::Mounted {
            at: "/m".into(),
            figures: Some(Totals {
                logical_bytes: 3_200,
                image_bytes: 1_000,
                at: None,
            }),
            squeeze: Some(Box::new(squeeze)),
            stale: false,
            healed: 0,
            degraded: 0,
            eject: None,
        };
        let short = mounted_detail(&state).expect("mounted").text;
        let full = said(&state).text;
        let full = full
            .strip_prefix("Mounted \u{b7} ")
            .expect("prefix")
            .to_owned();
        (short, full)
    }

    fn with(squeeze: SqueezeView, short: &str, full: &str) {
        let (s, f) = lines(squeeze);
        assert_eq!(s, format!("3.2\u{d7} smaller \u{b7} {short}"));
        assert_eq!(f, format!("3.2\u{d7} smaller \u{b7} {full}"));
    }

    #[test]
    fn a_caught_up_squeeze_says_so_and_when() {
        let up = SqueezeView {
            caught_up: true,
            last_pass_ago_ms: Some(180_000),
            next_in_ms: Some(120_000),
            idle_ms: Some(40_000),
            cfg_idle_ms: Some(30_000),
            ..waiting()
        };
        with(
            up.clone(),
            "squeezed 3m ago",
            "up to date \u{b7} last squeeze 3 min ago \u{b7} next check in 2 min",
        );
        // Busy with a countdown the idle time governs: it would only restart.
        let busy_up = SqueezeView {
            idle_ms: Some(10),
            next_in_ms: Some(29_000),
            ..up.clone()
        };
        with(
            busy_up.clone(),
            "squeezed 3m ago",
            "up to date \u{b7} last squeeze 3 min ago \u{b7} next check after 30 s without file activity",
        );
        // Busy but the wait is longer than the idle time (cold age): it is real.
        with(
            SqueezeView {
                next_in_ms: Some(120_000),
                ..busy_up.clone()
            },
            "squeezed 3m ago",
            "up to date \u{b7} last squeeze 3 min ago \u{b7} next check in 2 min",
        );
        // Without the configured idle time the countdown shows.
        with(
            SqueezeView {
                cfg_idle_ms: None,
                ..busy_up
            },
            "squeezed 3m ago",
            "up to date \u{b7} last squeeze 3 min ago \u{b7} next check in 29 s",
        );
        // Under a second to go reads "starting", not "0 s".
        with(
            SqueezeView {
                next_in_ms: Some(999),
                ..up.clone()
            },
            "squeezed 3m ago",
            "up to date \u{b7} last squeeze 3 min ago \u{b7} next check starting",
        );
        with(
            SqueezeView {
                last_pass_ago_ms: Some(2_000),
                next_in_ms: Some(0),
                ..up.clone()
            },
            "squeezed just now",
            "up to date \u{b7} last squeeze just now \u{b7} next check starting",
        );
        with(
            SqueezeView {
                last_pass_ago_ms: None,
                next_in_ms: None,
                ..up
            },
            "up to date",
            "up to date",
        );
    }

    #[test]
    fn a_pending_squeeze_counts_down() {
        let pending = SqueezeView {
            last_pass_ago_ms: Some(180_000),
            next_in_ms: Some(18_000),
            idle_ms: Some(12_000),
            cfg_idle_ms: Some(30_000),
            ..waiting()
        };
        with(
            pending.clone(),
            "squeeze in 18s",
            "next squeeze in 18 s if idle \u{b7} last 3 min ago",
        );
        with(
            SqueezeView {
                last_pass_ago_ms: Some(1_000),
                ..pending.clone()
            },
            "squeeze in 18s",
            "next squeeze in 18 s if idle \u{b7} last just now",
        );
        with(
            SqueezeView {
                next_in_ms: Some(0),
                ..pending.clone()
            },
            "squeeze starting",
            "squeeze starting \u{b7} last 3 min ago",
        );
        // Under a second to go reads "starting", not "0 s".
        with(
            SqueezeView {
                next_in_ms: Some(999),
                ..pending
            },
            "squeeze starting",
            "squeeze starting \u{b7} last 3 min ago",
        );
    }

    #[test]
    fn a_squeeze_that_never_ran_says_first() {
        let first = SqueezeView {
            next_in_ms: Some(18_000),
            idle_ms: Some(12_000),
            cfg_idle_ms: Some(30_000),
            ..waiting()
        };
        with(
            first.clone(),
            "squeeze in 18s",
            "first squeeze in 18 s if idle",
        );
        with(
            SqueezeView {
                next_in_ms: Some(0),
                ..first
            },
            "squeeze starting",
            "squeeze starting",
        );
    }

    #[test]
    fn a_busy_volume_says_it_is_on_hold() {
        let busy = SqueezeView {
            last_pass_ago_ms: Some(180_000),
            next_in_ms: Some(29_000),
            idle_ms: Some(1_999),
            cfg_idle_ms: Some(30_000),
            ..waiting()
        };
        with(
            busy.clone(),
            "squeeze on hold",
            "next squeeze after 30 s without file activity \u{b7} last 3 min ago",
        );
        // Quiet for 2 s is no longer busy: the countdown shows.
        with(
            SqueezeView {
                idle_ms: Some(2_000),
                ..busy.clone()
            },
            "squeeze in 29s",
            "next squeeze in 29 s if idle \u{b7} last 3 min ago",
        );
        // A wait longer than the idle time is not the activity's: it counts down.
        with(
            SqueezeView {
                next_in_ms: Some(120_000),
                ..busy.clone()
            },
            "squeeze in 2m",
            "next squeeze in 2 min if idle \u{b7} last 3 min ago",
        );
        // Without the configured idle time the window falls back to the countdown.
        with(
            SqueezeView {
                cfg_idle_ms: None,
                ..busy
            },
            "squeeze on hold",
            "next squeeze in 29 s if idle \u{b7} last 3 min ago",
        );
    }

    #[test]
    fn a_waiting_squeeze_without_times_keeps_the_plain_words() {
        with(waiting(), "squeeze waiting", "squeeze waiting");
    }

    #[test]
    fn running_failed_and_off_squeezes_keep_their_words() {
        let running = SqueezeView {
            state: Squeeze::Running,
            done: Some(42),
            total: Some(100),
            ..waiting()
        };
        with(running, "squeezing 42 %", "squeezing 42 %");
        let failed = SqueezeView {
            state: Squeeze::Failed,
            ..waiting()
        };
        with(failed.clone(), "squeeze failed", "squeeze failed");
        let state = |squeeze, stale, eject| RowState::Mounted {
            at: "/m".into(),
            figures: None,
            squeeze: Some(Box::new(squeeze)),
            stale,
            healed: 0,
            degraded: 0,
            eject,
        };
        assert_eq!(
            mounted_detail(&state(failed, false, None)).map(|l| l.tone),
            Some(Some(Tone::Err))
        );
        let off = SqueezeView {
            state: Squeeze::Off,
            ..waiting()
        };
        let (short, full) = lines(off);
        assert_eq!(short, "3.2\u{d7} smaller");
        assert_eq!(full, "3.2\u{d7} smaller");
    }

    #[test]
    fn stale_and_eject_notes_win_over_the_squeeze_timing() {
        let timed = SqueezeView {
            caught_up: true,
            last_pass_ago_ms: Some(180_000),
            next_in_ms: Some(120_000),
            ..waiting()
        };
        let state = |stale, eject| RowState::Mounted {
            at: "/m".into(),
            figures: None,
            squeeze: Some(Box::new(timed.clone())),
            stale,
            healed: 0,
            degraded: 0,
            eject,
        };
        assert_eq!(
            mounted_detail(&state(true, None)),
            Some(Line::toned("status not updating", Tone::Warn))
        );
        assert_eq!(
            said(&state(true, None)),
            Line::toned("Mounted \u{b7} status not updating", Tone::Warn)
        );
        assert_eq!(
            mounted_detail(&state(true, Some(EjectNote::Busy("x".into())))),
            Some(Line::toned("still in use, not ejected", Tone::Warn))
        );
        assert_eq!(
            said(&state(true, Some(EjectNote::NoAnswer))),
            Line::toned("Eject didn't respond", Tone::Warn)
        );
    }

    fn locked(why: Lock, tried: Option<WayKind>) -> RowState {
        RowState::Locked(Locked {
            why,
            line: Some("chonkfs: give --key-file".into()),
            info: None,
            open_after: false,
            at_start: false,
            serial: 1,
            tried,
        })
    }

    #[test]
    fn a_locked_row_is_said_in_the_apps_words() {
        let warn = |text: &str| Line::toned(text, Tone::Warn);
        for (why, tried, want) in [
            (Lock::NeedsKey, None, Line::plain("Locked")),
            (Lock::Cancelled, None, Line::plain("Locked")),
            (
                Lock::WrongKey,
                Some(WayKind::KeyFile),
                warn("Locked: that key file doesn't open it"),
            ),
            (
                Lock::WrongKey,
                Some(WayKind::RecoveryCode),
                warn("Locked: that recovery code doesn't open it"),
            ),
            (Lock::WrongKey, None, warn("Locked: that didn't open it")),
            (
                Lock::KeyFile,
                None,
                warn("Locked: its key file can't be read"),
            ),
            (
                Lock::SavedKey,
                None,
                warn("Locked: the key saved on this Mac can't be used"),
            ),
            (
                Lock::Downgraded,
                None,
                warn("Not mounted: it was encrypted before and isn't now"),
            ),
        ] {
            assert_eq!(said(&locked(why, tried)), want, "{why:?} {tried:?}");
        }
    }

    #[test]
    fn a_reason_keeps_what_a_person_can_read() {
        let kept = "/a.chonk is unchanged; the key file /k was made and is kept \
                    (--use-key-file takes it next time)";
        assert_eq!(
            plain_reason(&format!("{kept}: No space left on device")).as_deref(),
            Some("No space left on device")
        );
        assert_eq!(
            plain_reason(&format!(
                "{kept}; the recovery code just shown opens nothing: disk gone"
            ))
            .as_deref(),
            Some("disk gone")
        );
        assert_eq!(
            plain_reason("/a.chonk is unchanged: not enough free space").as_deref(),
            Some("not enough free space")
        );
        for line in [
            "already encrypted; `chonkfs key` changes it",
            "pass --recovery",
            "no free key slot",
            "",
        ] {
            assert_eq!(plain_reason(line), None, "{line:?}");
        }
        assert_eq!(
            plain_reason("No space left on device (os error 28)").as_deref(),
            Some("No space left on device")
        );
        assert_eq!(
            plain_reason("a (os error 5): b (os error 112) (os error x)").as_deref(),
            Some("a: b (os error x)")
        );
        assert_eq!(sentence("disk gone"), "Disk gone.");
        assert_eq!(sentence("Disk gone."), "Disk gone.");
    }

    /// The CLI's own refusals (its `tests/convert.rs` says each of them), from
    /// folders whose names look like the words that are kept from people.
    #[test]
    fn the_clis_refusals_are_shown_or_not_whatever_the_folder_is_called() {
        let listed = include_str!("../../../../crates/chonkfs-cli/tests/refusals.txt");
        let mut seen = [0, 0];
        for line in listed.lines().filter(|l| !l.starts_with('#')) {
            let (what, line) = line.split_once('|').expect("shown or hidden");
            let shown = what == "shown";
            assert!(shown || what == "hidden", "{what}");
            seen[usize::from(shown)] += 1;
            for dir in [
                "/Users/me",
                "/Users/me/photos--2024",
                "/Users/me/slots",
                "/Users/me/My header --files/old slot",
                "C:\\Users\\me\\master key slots",
                "\\\\server\\header files\\cipher",
            ] {
                let line = line.replace("{dir}", dir);
                let reason = plain_reason(&line);
                assert_eq!(reason.is_some(), shown, "{line}");
                // The reason alone, or all of a line that is one.
                assert!(reason.is_none_or(|r| line.ends_with(&r)), "{line}");
            }
        }
        assert!(seen.iter().all(|&n| n >= 2), "{seen:?}");
        for hidden in [
            "can't open /a/b.chonk: no valid chonkfs header found",
            "/a/b.chonk was left (pass --recovery, or --size=5)",
            "the key file /a/slots/k was made and is kept, but no slot is free",
        ] {
            assert_eq!(plain_reason(hidden), None, "{hidden}");
        }
    }

    /// What is shown of the real CLI's last lines (its tests/outcomes.txt):
    /// the cause alone where the rest is said by the App, and all of a line
    /// that says which file is which.
    #[test]
    fn the_clis_last_lines_are_shown_as_a_cause_or_whole() {
        use crate::model::said;
        let shown = |name| {
            let said = said::outcome(name, "/Users/me");
            (plain_reason(&said.err), said.err)
        };
        let cause = Some("a test made it fail at checked".to_owned());
        assert_eq!(shown("failed").0, cause);
        assert_eq!(shown("decrypt-failed").0, cause);
        assert_eq!(shown("stopped").0, None);
        assert_eq!(shown("stopped-early").0, None);
        assert_eq!(shown("stopped-left").0.as_deref(), Some(NEW_ELSEWHERE));
        // With a cause, any name, a line that was cut, and a line that is shown
        // whole.
        let left = |name: &str| format!("{NEW_STAYS}{name}.converting");
        let kept = format!("the key file /k was made and is kept {KEY_FILE_HINT}; {CODE_LEFT}");
        for name in [
            "v.chonk",
            "a `--b` header; the key file: c",
            "x.converting.chonk",
        ] {
            let left = left(name);
            for (line, want) in [
                (
                    format!("/v{UNCHANGED}; {left}; {kept}: no room"),
                    format!("{left}: no room"),
                ),
                (
                    format!("/v{UNCHANGED}; {left}: no room"),
                    format!("{left}: no room"),
                ),
                (
                    format!("/v{MOVED}; {left}; {kept}: bad header"),
                    left.clone(),
                ),
                (format!("/v{UNCHANGED}; {left}; the key fi"), left.clone()),
                (format!("/v{UNCHANGED}; {left}"), left.clone()),
            ] {
                assert_eq!(plain_reason(&line), Some(want), "{line}");
            }
        }
        for left in [NEW_ELSEWHERE, NEW_UNSEEN] {
            let line = format!("/v{UNCHANGED}; {left}; {kept}: no room");
            assert_eq!(plain_reason(&line), Some(format!("{left}: no room")));
        }
        let cut = format!("/v{UNCHANGED}; {NEW_STAYS}v.cho");
        assert_eq!(plain_reason(&cut), Some(format!("{NEW_STAYS}v.cho")));
        for whole in ["half-way", "taken-over"] {
            let (reason, line) = shown(whole);
            assert_eq!(reason, Some(line), "{whole}");
        }
        // With paths that look like the words kept from people, too.
        let moved = format!(
            "/a/slots/v.chonk{MOVED}; the key file /k was made and is kept {KEY_FILE_HINT}; \
             {CODE_LEFT}: it was changed or replaced meanwhile by something else"
        );
        assert_eq!(
            plain_reason(&moved).as_deref(),
            Some("it was changed or replaced meanwhile by something else")
        );
    }

    /// A line that says which file is which loses nothing but the option and
    /// what the code opens: here the volume as it was has the name the new one
    /// was made with, and no half of the line may call that one unfinished.
    #[test]
    fn a_line_that_says_which_file_is_which_is_shown_whole() {
        use crate::model::said;
        for name in ["image-moved", "both-moved"] {
            let line = said::outcome(name, "/Users/me").err;
            assert!(line.contains(KEY_FILE_HINT), "{line}");
            let shown = plain_reason(&line).expect("shown");
            let start = "/Users/me/v.chonk was not converted as planned: the volume as it was is \
                         called /Users/me/v.chonk.converting now; ";
            assert!(shown.starts_with(start), "{shown}");
            for part in [
                "the key file /Users/me/keys/v.key was made and is kept",
                "was replaced meanwhile by something else, which is left as it is",
            ] {
                assert!(shown.contains(part), "no {part:?} in {shown}");
            }
            for wrong in ["--use-key-file", "opens nothing", NEW_STAYS] {
                assert!(!shown.contains(wrong), "{wrong}: {shown}");
            }
            assert_eq!(shown.contains(NEW_ELSEWHERE), name == "both-moved");
        }
        // Whatever the cause, and whatever the names are.
        for line in [
            format!("/a `b` --c{UNCLEAR}: the volume as it was is called /d now: bad header"),
            format!("keep /a header{COMPLETE}nothing has the volume's own name: `x`"),
            format!("/a{UNCLEAR}: something else put it there; keep the key file /k{UNCHANGED}"),
        ] {
            assert_eq!(plain_reason(&line), Some(line));
        }
    }

    /// A row says "Didn't" only where that is known.
    #[test]
    fn a_failed_conversions_row_says_only_what_is_known() {
        let row = |kind, after| {
            said(&RowState::ConvertFailed {
                kind,
                line: crate::model::NO_WORD.into(),
                why: None,
                after,
                made_key: None,
            })
            .text
        };
        let found = |encrypted| After::Found { encrypted };
        for (after, encrypt, decrypt) in [
            (After::AsItWas, "Didn't encrypt", "Didn't decrypt"),
            (After::NotBegun, "Didn't encrypt", "Didn't decrypt"),
            (
                After::Looking,
                "Encryption not confirmed, keep the key file and recovery code",
                "Decryption not confirmed, keep the key file and recovery code",
            ),
            (
                After::NotKnown,
                "Encryption not confirmed, keep the key file and recovery code",
                "Decryption not confirmed, keep the key file and recovery code",
            ),
            (
                After::Unresolved,
                "Encryption not confirmed, keep the key file and recovery code",
                "Decryption not confirmed, keep the key file and recovery code",
            ),
            (
                found(true),
                "Encrypted, but not as planned",
                "Didn't decrypt",
            ),
            (
                found(false),
                "Didn't encrypt",
                "Decrypted, but not as planned",
            ),
        ] {
            for (kind, what) in [
                (ConvertKind::Encrypt, encrypt),
                (ConvertKind::Decrypt, decrypt),
            ] {
                assert_eq!(
                    row(kind, after),
                    format!("{what}: stopped unexpectedly"),
                    "{after:?}"
                );
            }
        }
        assert_eq!(
            row(ConvertKind::Encrypt, After::AlreadyEncrypted),
            "Already encrypted, keep its key file and recovery code"
        );
        // A stop the CLI proved harmless leaves the row as it was before.
        let stopped = RowState::ConvertStopped {
            kind: ConvertKind::Encrypt,
            made_key: None,
            last_figures: None,
        };
        assert_eq!(said(&stopped).text, "Not mounted");
    }

    #[test]
    fn a_conversion_says_its_percentage_and_that_it_stops() {
        let row = |step, cancelling| {
            said(&RowState::Converting(Converting {
                kind: ConvertKind::Encrypt,
                step,
                cancelling,
            }))
            .text
        };
        let working = ConvertStep::Working {
            done: 42,
            total: 100,
        };
        assert_eq!(row(working.clone(), false), "Encrypting\u{2026} 42 %");
        assert_eq!(row(working, true), "Stopping\u{2026}");
        assert_eq!(row(ConvertStep::Preparing, false), "Encrypting\u{2026}");
    }
}
