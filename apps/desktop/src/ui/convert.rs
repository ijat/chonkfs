//! The conversion sheet: encrypt or decrypt an unmounted volume. One sheet
//! whose page follows the row: the form, the recovery code, the progress, the
//! result or the failure.
//!
//! The recovery code is never kept here: it is read from the row for the frame
//! that draws it, and leaves the sheet when the page does.
//!
//! The dialog can't tell Cancel from Escape and a click outside, so the two
//! pages where a stray click would cost something (the code, the progress)
//! have no Cancel: Escape hides the sheet, and stopping is a button of its
//! own.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lune_ui::access::{Node, Role, Value};
use lune_ui::paint::Rect;
use lune_ui::text::{Spec, Style};
use lune_ui::ui::Ui;
use lune_ui::widgets::button::{ButtonKind, ButtonOptions, SMALL_PADDING, button_width_with};
use lune_ui::widgets::callout::CalloutOptions;
use lune_ui::widgets::dialog::{Cancel, Dialog, DialogGlass, DialogOptions, DialogWidth};
use lune_ui::widgets::field::FieldOptions;
use lune_ui::widgets::form_field;
use lune_ui::widgets::progress::ProgressOptions;
use lune_ui::widgets::tone::Tone;

use super::images::{Item, Place, fit_place, tilde};
use super::menubar::{style, text};
use super::sheet::{CHOOSE, CHOOSE_OPTIONS, FIELD_HEIGHT, GAP, MESSAGE_GAP, START_GAP};
use super::unlock::{
    Ink, KEEP, KEEP_NOTE, TICK_GAP, WayPicker, note, note_height, save_words, tick, tick_height,
    typed_path,
};
use super::window::Action;
use super::words::{percent, plain_reason, sentence};
use crate::controller::Command;
use crate::model::{After, ConvertKind, ConvertStep, EncryptKey, Lock, RowState, Secret, WayKind};
use crate::platform::profile::OsProfile;

/// What a key file is named, after the volume. (`.key` opens in Keynote.)
const KEY_SUFFIX: &str = ".chonk-key";
/// How long a submitted form waits for the controller to show it.
const SUBMIT_GRACE: Duration = Duration::from_secs(5);
/// How long Copy reads "Copied".
const COPIED_FOR: Duration = Duration::from_secs(2);
/// The dialog's footer: how far its buttons sit under the body, and their
/// height (`Ui::dialog_with` lays a card out as body, 24, then 18 to the
/// buttons).
const FOOTER_DROP: f32 = 24.0 + 18.0;
const BUTTON_HEIGHT: f32 = 32.0;
/// The box the recovery code is shown in.
const BOX_PAD: f32 = 16.0;
const CODE_SIZE: f32 = 20.0;
const CODE_LINE: f32 = 32.0;
const CODE_COLUMNS: usize = 4;
const CODE_ROWS: usize = 2;
/// Under the box: the note about other apps reading the clipboard.
const COPY_NOTE: &str = "Other apps can read what you copy. Copy something else when you're done.";
const ENCRYPT_MESSAGE: &str = "chonkfs makes an encrypted copy, checks it, then replaces the old file. This needs free space of about the volume's size and can take a while.";
const DECRYPT_MESSAGE: &str = "chonkfs makes a readable copy, checks it, then replaces the encrypted file. This needs free space of about the volume's size and can take a while.";
const DECRYPT_AFTER: &str = "Afterwards anyone who can read the file can read the volume.";
const WORKING_MESSAGE: &str = "You can hide this and go on working. Keep chonkfs open; the volume can't be mounted until this is done.";
const STOP_NOTE: &str = "If you stop, the volume stays as it was.";
const STOPPING_NOTE: &str = "This can take a moment.";
const OLD_COPIES: &str = "Older copies are not encrypted. Backups, snapshots, cloud versions and other copies of this file can still be read, and so may traces on this disk. For sensitive files, encrypt a volume before you put them in it.";
const DECRYPTED_MESSAGE: &str = "Anyone who can read the file can now read the volume. Older, encrypted copies still open with its key file and recovery code, so keep those as long as you keep the copies.";
/// Said only where the volume is proven to be as it was ([`After::AsItWas`]).
const AS_IT_WAS: &str = "The volume is as it was.";
/// Said only with that proof too.
const CODE_VOID: &str =
    "The recovery code you saved opens nothing. Throw it away; the next try makes a new one.";
const CODE_KEEP: &str =
    "Keep the recovery code you saved until a new try has worked; that try makes a new one.";
const LOOKING: &str = "Checking what the volume is now\u{2026}";
const NOT_KNOWN: &str = "chonkfs can't tell what the volume is now. Mount it to see.";
const NOT_BEGUN: &str = "chonkfs stopped before it began.";
/// The page for a refusal, so the volume is one that an earlier encryption made.
const ALREADY: &str = "chonkfs made nothing new.";
const ALREADY_KEEP: &str = "It opens with the key file and recovery code from when it was encrypted. Keep them: the volume may open with nothing else.";
/// Of the code of a try that left nothing, while an earlier one still counts.
const LAST_CODE_VOID: &str = "The last recovery code you saved opens nothing.";
const DECRYPT_KEEP: &str =
    "Keep its key file and recovery code: the volume may still open with nothing else.";
const NAME_TAKEN: &str =
    "Didn't start: there is already a file with this name. Choose another name.";
const NEW_KEY_NOTE: &str = "chonkfs makes this file. It opens the volume; there is no password.";
const BESIDE_NOTE: &str = "This is next to the volume. Anyone who gets both files can open it.";
const AGAIN_NOTE: &str = "Made in the last try. chonkfs uses it again.";
const RECOVERY: &str = "Make a recovery code";
const RECOVERY_NOTE: &str = "A second way in if you lose the key file.";
const NO_RECOVERY_NOTE: &str =
    "Without one, losing the key file means losing everything in this volume.";
const SAVED_IT: &str = "I saved the recovery code";

/// The page the sheet is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    /// Where the key goes (or, to decrypt, what opens it).
    Form,
    /// The recovery code, to be saved.
    Code,
    /// Copying and checking.
    Working,
    /// It worked.
    Done {
        /// Saving a key on this computer was asked for and didn't happen.
        save_failed: bool,
    },
    /// The CLI didn't say that it worked, or it was stopped.
    Failed {
        /// The user pressed Stop.
        stopped: bool,
        /// Why, in words; `None` when the CLI's line says nothing for a person.
        reason: Option<String>,
        /// What is known of the volume. Only [`After::AsItWas`] lets the page
        /// say that it is as it was and that the code opens nothing; while it
        /// isn't known, the page says to keep what may open it.
        after: After,
    },
}

/// A submitted form.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sent {
    since: Duration,
    /// The row's failure at the submit: not the answer.
    stale: Option<String>,
    /// The row said Converted at the submit: not the answer either.
    was_done: bool,
    /// A running conversion has been seen.
    seen: bool,
    /// The key file named to the CLI.
    key: Option<PathBuf>,
    /// The way used to decrypt.
    tried: Option<WayKind>,
    /// The row said that a conversion was stopped at the submit: not the
    /// answer.
    stale_stop: Option<Box<RowState>>,
}

/// What may open the volume after tries that ended without anybody knowing
/// what they made of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Keep {
    keys: BTreeSet<PathBuf>,
    /// How many recovery codes were shown.
    codes: usize,
    /// There may be a code that no sheet saw.
    maybe_code: bool,
}

impl Keep {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Every one of them, by name.
    fn words(&self, home: &Path) -> String {
        let mut parts: Vec<String> = self
            .keys
            .iter()
            .map(|key| format!("the key file at {}", tilde(key, home)))
            .collect();
        if parts.is_empty() {
            parts.push("the key file".to_owned());
        }
        match (self.codes, self.maybe_code) {
            (0, false) => {}
            (0, true) => parts.push("the recovery code, if you saved one".to_owned()),
            (1, _) => parts.push("the recovery code you saved".to_owned()),
            _ => parts.push("all recovery codes you saved".to_owned()),
        }
        parts.join(" and ")
    }
}

/// What a frame of the sheet reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// What the sheet asked for.
    pub actions: Vec<Action>,
    /// The sheet is done and goes away.
    pub close: bool,
    /// The sheet is hidden; the job goes on and the row brings it back.
    pub hide: bool,
}

/// The conversion sheet's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sheet {
    /// The image.
    pub image: PathBuf,
    /// Its volume name.
    pub name: String,
    /// Which way it converts.
    pub kind: ConvertKind,
    home: PathBuf,
    /// The key file field's text (Encrypt).
    pub key_path: String,
    /// The key file a failed try made, which the next one uses.
    existing: Option<PathBuf>,
    /// Make a recovery code.
    pub recovery_code: bool,
    /// Remember where the key file is (D17).
    pub keep_key_file: bool,
    /// Save a key on this computer too.
    pub save_key: bool,
    /// This computer can save a key ([`Self::set_can_save`]).
    can_save: bool,
    /// The CLI's reason why no key can be saved here, once it said so.
    save_refused: Option<String>,
    /// The way into an encrypted volume (Decrypt).
    pub picker: WayPicker,
    /// Why the last submit didn't start, in red under the field.
    pub note: Option<String>,
    sent: Option<Sent>,
    page: Page,
    /// The key file was made (Encrypt).
    made: bool,
    /// The recovery code was shown.
    code_shown: bool,
    /// Made anew for a running conversion: whether its first sheet showed a
    /// code isn't known.
    lost: bool,
    /// The user pressed Stop.
    stopped: bool,
    /// It was stopped from the form: if nothing was made there is nothing to
    /// show.
    stopped_early: bool,
    /// What the tries before this one left that is still to be kept.
    keep: Keep,
    /// The "I saved it" tick.
    pub saved_it: bool,
    /// When Copy was pressed.
    copied: Option<Duration>,
    focus_copy: bool,
    focus_field: bool,
}

impl Sheet {
    /// The form for `item`, converting it `kind`'s way.
    #[must_use]
    pub fn new(item: &Item, kind: ConvertKind, home: &Path) -> Self {
        let info = match &item.row {
            RowState::Locked(locked) => locked.info.as_ref(),
            _ => None,
        };
        Self {
            image: item.image.clone(),
            name: item.name.clone(),
            kind,
            home: home.to_owned(),
            key_path: String::new(),
            existing: None,
            recovery_code: true,
            keep_key_file: false,
            save_key: false,
            can_save: false,
            save_refused: None,
            picker: WayPicker::new(info, item.saved_key, item.key_file.as_deref(), home),
            note: None,
            sent: None,
            page: Page::Form,
            made: false,
            code_shown: false,
            lost: false,
            stopped: false,
            stopped_early: false,
            keep: Keep::default(),
            saved_it: false,
            copied: None,
            focus_copy: false,
            focus_field: true,
        }
    }

    /// The sheet of a conversion that is running and has none (Show… after the
    /// window's state was lost).
    #[must_use]
    pub fn running(item: &Item, kind: ConvertKind, home: &Path, now: Duration) -> Self {
        let mut sheet = Self::new(item, kind, home);
        sheet.sent = Some(Sent {
            since: now,
            stale: None,
            was_done: false,
            seen: true,
            key: item.key_file.clone(),
            tried: None,
            stale_stop: None,
        });
        sheet.page = Page::Working;
        sheet.lost = true;
        sheet
    }

    /// The page shown.
    #[must_use]
    pub fn page(&self) -> &Page {
        &self.page
    }

    /// The form was sent and the controller hasn't said how it went.
    #[must_use]
    pub fn is_submitted(&self) -> bool {
        self.sent.is_some() && self.page == Page::Form
    }

    /// The sheet's job has ended: it shows its result, even when it was hidden.
    #[must_use]
    pub fn has_result(&self) -> bool {
        matches!(self.page, Page::Done { .. } | Page::Failed { .. })
    }

    /// The key file the form names, when it names one.
    #[must_use]
    pub fn key_file(&self) -> Option<PathBuf> {
        let typed = typed_path(&self.key_path, &self.home)?;
        if self.existing.as_ref() == Some(&typed) {
            return Some(typed);
        }
        // A folder typed without a name gets the suggested one.
        if self.key_path.trim_end().ends_with(std::path::is_separator) {
            return Some(typed.join(self.suggested_name()));
        }
        Some(typed)
    }

    /// Whether this computer can save a key, as the snapshot says now. Until it
    /// is known none is offered.
    pub fn set_can_save(&mut self, can_save: Option<bool>) {
        self.can_save = can_save == Some(true);
        if !self.can_save && self.sent.is_none() {
            self.save_key = false;
        }
    }

    /// The form has the box to save a key. A refusal that came after all keeps
    /// it, dimmed, with the reason.
    fn offers_save(&self) -> bool {
        self.can_save || self.save_refused.is_some()
    }

    fn suggested_name(&self) -> String {
        format!("{}{KEY_SUFFIX}", self.name)
    }

    /// The folder panel picked `folder` for the key file.
    pub fn picked_folder(&mut self, folder: &Path) {
        self.key_path = tilde(&folder.join(self.suggested_name()), &self.home);
        self.note = None;
    }

    /// The file panel picked `path` to open the volume with.
    pub fn picked_key_file(&mut self, path: &Path) {
        self.picker.picked(path, &self.home);
        self.note = None;
    }

    /// Encrypt or Decrypt can be pressed.
    #[must_use]
    pub fn can_confirm(&self) -> bool {
        if self.sent.is_some() {
            return false;
        }
        match self.kind {
            ConvertKind::Encrypt => self.key_file().is_some(),
            ConvertKind::Decrypt => self.picker.way(&self.home).is_some(),
        }
    }

    /// The form's confirm: what to send.
    pub fn confirm(&mut self, now: Duration, row: &RowState) -> Outcome {
        if !self.can_confirm() {
            return Outcome::default();
        }
        let (command, key, tried) = match self.kind {
            ConvertKind::Encrypt => {
                let Some(path) = self.key_file() else {
                    return Outcome::default();
                };
                let key = if self.existing.as_ref() == Some(&path) {
                    EncryptKey::Existing(path.clone())
                } else {
                    EncryptKey::New(path.clone())
                };
                let command = Command::Encrypt {
                    image: self.image.clone(),
                    key,
                    recovery_code: self.recovery_code,
                    keep_key_file: self.keep_key_file,
                    save_key: self.save_key,
                };
                (command, Some(path), None)
            }
            ConvertKind::Decrypt => {
                let Some(way) = self.picker.way(&self.home) else {
                    return Outcome::default();
                };
                let tried = Some(match way {
                    crate::model::Way::KeyFile(_) => WayKind::KeyFile,
                    crate::model::Way::RecoveryCode(_) => WayKind::RecoveryCode,
                    crate::model::Way::SavedKey => WayKind::SavedKey,
                });
                let command = Command::Decrypt {
                    image: self.image.clone(),
                    way,
                };
                (command, None, tried)
            }
        };
        self.note = None;
        self.sent = Some(Sent {
            since: now,
            stale: match row {
                RowState::ConvertFailed { line, .. } => Some(line.clone()),
                _ => None,
            },
            was_done: matches!(row, RowState::Converted { .. }),
            seen: false,
            key,
            tried,
            stale_stop: matches!(row, RowState::ConvertStopped { .. })
                .then(|| Box::new(row.clone())),
        });
        Outcome {
            actions: vec![Action::Send(command)],
            ..Outcome::default()
        }
    }

    /// The code page's Encrypt: the user has the code.
    pub fn go_on(&mut self) -> Outcome {
        if self.page != Page::Code || !self.saved_it {
            return Outcome::default();
        }
        self.page = Page::Working;
        self.copied = None;
        Outcome {
            actions: vec![Action::Send(Command::ConfirmCodeSaved {
                image: self.image.clone(),
            })],
            ..Outcome::default()
        }
    }

    /// Stop: the CLI is told to cancel; the sheet shows that it is stopping.
    pub fn stop(&mut self) -> Outcome {
        if self.stopped || self.has_result() {
            return Outcome::default();
        }
        self.stopped = true;
        self.stopped_early = self.page == Page::Form;
        self.page = Page::Working;
        self.copied = None;
        Outcome {
            actions: vec![Action::Send(Command::CancelConvert {
                image: self.image.clone(),
            })],
            ..Outcome::default()
        }
    }

    /// The failure page's Try again: back to the form.
    pub fn try_again(&mut self) {
        if let Page::Failed { after, .. } = &self.page
            && after.unknown()
        {
            self.keep = self.to_keep();
        }
        if self.made
            && let Some(path) = self.sent.as_ref().and_then(|s| s.key.clone())
        {
            self.key_path = tilde(&path, &self.home);
            self.existing = Some(path);
        }
        self.sent = None;
        self.page = Page::Form;
        self.note = None;
        self.made = false;
        self.code_shown = false;
        self.stopped = false;
        self.stopped_early = false;
        self.saved_it = false;
        self.copied = None;
        self.picker.code.clear();
        self.focus_field = true;
    }

    /// What may open the volume while it isn't known what this try, and those
    /// before it, made of it.
    fn to_keep(&self) -> Keep {
        let mut keep = self.keep.clone();
        if self.kind == ConvertKind::Encrypt {
            keep.keys
                .extend(self.sent.as_ref().and_then(|s| s.key.clone()));
            keep.codes += usize::from(self.code_shown);
            keep.maybe_code |= self.lost;
        }
        keep
    }

    /// The CLI said that it made this key file: it stays, whatever became of
    /// the rest.
    fn made_key(&mut self, path: Option<&PathBuf>) {
        if let (Some(path), Some(sent)) = (path, &mut self.sent) {
            sent.key = Some(path.clone());
            self.made = true;
        }
    }

    /// Follows the row; returns whether there is nothing left to show.
    pub fn observe(&mut self, now: Duration, row: &RowState) -> bool {
        match &mut self.page {
            Page::Done { save_failed } => {
                if let RowState::Converted {
                    kind,
                    save_failed: now,
                } = row
                    && *kind == self.kind
                {
                    *save_failed = *now;
                }
                return false;
            }
            Page::Failed { after, .. } => {
                // The App's own look at the volume ends after the conversion.
                if *after == After::Looking {
                    *after = match row {
                        RowState::ConvertFailed {
                            kind, after: now, ..
                        } if *kind == self.kind => *now,
                        // The row moved on before the look was seen to end.
                        _ => After::NotKnown,
                    };
                }
                return false;
            }
            _ => {}
        }
        let Some(sent) = &mut self.sent else {
            return false;
        };
        match row {
            RowState::Converting(converting) if converting.kind == self.kind => {
                sent.seen = true;
                let encrypting = self.kind == ConvertKind::Encrypt;
                match converting.step {
                    ConvertStep::SaveCode(_) => {
                        self.code_shown = true;
                        self.made = true;
                        if self.page == Page::Form {
                            self.page = Page::Code;
                            self.focus_copy = true;
                        }
                    }
                    ConvertStep::Working { .. } => {
                        self.made |= encrypting;
                        self.page = Page::Working;
                    }
                    ConvertStep::Preparing => {}
                }
                if converting.cancelling && self.page != Page::Form {
                    self.page = Page::Working;
                }
            }
            RowState::Converted { kind, save_failed }
                if *kind == self.kind && (sent.seen || !sent.was_done) =>
            {
                self.page = Page::Done {
                    save_failed: *save_failed,
                };
            }
            RowState::ConvertFailed {
                kind,
                line,
                why,
                after,
                made_key,
            } if *kind == self.kind && (sent.seen || sent.stale.as_ref() != Some(line)) => {
                self.made_key(made_key.as_ref());
                self.failed(line, *why, *after);
            }
            RowState::ConvertStopped { kind, made_key, .. }
                if *kind == self.kind && (sent.seen || sent.stale_stop.as_deref() != Some(row)) =>
            {
                // Stopped, and the controller has the proof.
                self.made_key(made_key.as_ref());
                let nothing_made = self.stopped_early && !self.made;
                if self.kind == ConvertKind::Decrypt || nothing_made {
                    return true;
                }
                self.page = Page::Failed {
                    stopped: true,
                    reason: None,
                    after: After::AsItWas,
                };
            }
            _ if sent.seen => {
                // The row no longer says anything about it, so nothing is
                // known of how it ended.
                if self.stopped && self.kind == ConvertKind::Encrypt {
                    self.page = Page::Failed {
                        stopped: true,
                        reason: None,
                        after: After::NotKnown,
                    };
                } else {
                    return true;
                }
            }
            _ => {
                if now.saturating_sub(sent.since) >= SUBMIT_GRACE {
                    if self.stopped {
                        return true;
                    }
                    // The controller refused to start it (the volume is in use).
                    self.sent = None;
                    self.page = Page::Form;
                }
            }
        }
        false
    }

    /// The CLI ended without saying that it converted.
    fn failed(&mut self, line: &str, why: Option<Lock>, after: After) {
        let tried = self.sent.as_ref().and_then(|s| s.tried);
        // It had been told to go, and what it did then isn't proven undone.
        let begun = !matches!(after, After::AsItWas | After::NotBegun | After::Unresolved);
        if self.page != Page::Form || self.made || begun {
            self.page = Page::Failed {
                stopped: self.stopped,
                reason: plain_reason(line),
                after,
            };
            return;
        }
        // Refused before anything was made: back on the form.
        self.sent = None;
        self.focus_field = true;
        if let Some(why) = why.filter(|_| self.kind == ConvertKind::Decrypt) {
            self.picker.refused(why, tried);
            return;
        }
        match Refusal::of(line) {
            Refusal::NameTaken => self.note = Some(NAME_TAKEN.to_owned()),
            Refusal::CannotSave(reason) => {
                self.save_key = false;
                self.save_refused = Some(reason);
            }
            Refusal::Other(reason) => {
                self.note = Some(reason.map_or_else(
                    || "Didn't start.".to_owned(),
                    |r| format!("Didn't start: {r}"),
                ));
            }
        }
    }

    /// The note under the key file field and its colour (Encrypt).
    fn key_note(&self) -> (String, Ink) {
        if let Some(note) = &self.note {
            return (note.clone(), Ink::Err);
        }
        let file = self.key_file();
        if file.is_some() && file == self.existing {
            return (AGAIN_NOTE.to_owned(), Ink::Hint);
        }
        if file
            .as_deref()
            .is_some_and(|f| f.parent() == self.image.parent())
        {
            return (BESIDE_NOTE.to_owned(), Ink::Warn);
        }
        (NEW_KEY_NOTE.to_owned(), Ink::Hint)
    }

    fn save_tick(&self, profile: &OsProfile) -> (String, String, Ink) {
        let (label, note) = save_words(&profile.words);
        match &self.save_refused {
            Some(reason) => {
                let why = profile
                    .words
                    .cannot_save
                    .map_or_else(|| reason.clone(), str::to_owned);
                (label, why, Ink::Hint)
            }
            None => (label, note, Ink::Hint),
        }
    }
}

/// Why the CLI refused before it made anything.
enum Refusal {
    NameTaken,
    /// A key can't be saved on this computer; the CLI's reason.
    CannotSave(String),
    Other(Option<String>),
}

impl Refusal {
    fn of(line: &str) -> Self {
        const NO_SAVE: &str = "can't save a key on this computer: ";
        if line.contains("can't create the key file")
            && [
                "os error 17",
                "File exists",
                "os error 80",
                "already exists",
            ]
            .iter()
            .any(|s| line.contains(s))
        {
            return Self::NameTaken;
        }
        if let Some((_, reason)) = line.rsplit_once(NO_SAVE) {
            let reason = plain_reason(reason)
                .map_or_else(|| "No key can be saved here.".to_owned(), |r| sentence(&r));
            return Self::CannotSave(reason);
        }
        Self::Other(plain_reason(line))
    }
}

/// The recovery code without what groups it, in groups of four.
fn groups(code: &Secret) -> Vec<String> {
    let bare: Vec<char> = code
        .expose()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    bare.chunks(4).map(|g| g.iter().collect()).collect()
}

// ---- drawing ---------------------------------------------------------------------------------

/// What the pages draw with.
struct Ctx<'a> {
    row: &'a RowState,
    profile: &'static OsProfile,
}

/// Draws `sheet` over the window and reports what it asked for. `row` is what
/// the image is doing now.
pub fn draw(
    ui: &mut Ui<'_>,
    sheet: &mut Sheet,
    row: &RowState,
    profile: &'static OsProfile,
) -> Outcome {
    let now = ui.time();
    if sheet.observe(now, row) {
        return Outcome {
            close: true,
            ..Outcome::default()
        };
    }
    let ctx = Ctx { row, profile };
    match sheet.page.clone() {
        Page::Form => form(ui, sheet, &ctx),
        Page::Code => code(ui, sheet, &ctx),
        Page::Working => working(ui, sheet, &ctx),
        Page::Done { save_failed } => done(ui, sheet, &ctx, save_failed),
        Page::Failed {
            stopped,
            reason,
            after,
        } => failed(ui, sheet, stopped, reason.as_deref(), after),
    }
}

/// The dialog every page is: the Form width, the blurred scrim.
#[allow(clippy::too_many_arguments)]
fn dialog(
    ui: &mut Ui<'_>,
    title: &str,
    message: &str,
    extra_h: f32,
    confirm: &str,
    cancel: Cancel<'_>,
    enabled: bool,
    body: impl FnOnce(&mut Ui<'_>, f32, f32, f32),
) -> lune_ui::widgets::dialog::DialogResponse {
    let t = *ui.theme();
    ui.dialog_with(
        "convert-sheet",
        &Dialog {
            title,
            message,
            extra_h,
            confirm,
            cancel,
        },
        &DialogOptions {
            width: DialogWidth::Form,
            scrim_blur: true,
            confirm_enabled: enabled,
        },
        &DialogGlass::of(&t),
        body,
    )
}

fn body_width() -> f32 {
    DialogWidth::Form.px() - 48.0
}

/// The button that stops the job, at the footer's left edge; drawn like the
/// dialog's Cancel. Returns whether it was pressed.
fn stop_button(ui: &mut Ui<'_>, x: f32, y: f32, enabled: bool) -> bool {
    const LABEL: &str = "Stop";
    let opts = ButtonOptions {
        kind: ButtonKind::Secondary,
        small: false,
        icon: None,
    };
    // A small button's padding, started that far left of the margin, so the
    // word lines up with the text above (as the row's "Check setup…" does).
    let narrow = ButtonOptions {
        small: true,
        ..opts
    };
    let w = button_width_with(ui.painter(), LABEL, &narrow);
    let r = Rect::new(x - SMALL_PADDING, y, w, BUTTON_HEIGHT);
    ui.with_enabled(enabled, |ui| {
        ui.button_with("stop", r, LABEL, &opts).clicked
    })
}

// ---- E1 and D1 -------------------------------------------------------------------------------

/// The height of the encrypt form's body.
fn encrypt_height(ui: &mut Ui<'_>, sheet: &Sheet, profile: &OsProfile, w: f32) -> f32 {
    let (note, _) = sheet.key_note();
    let field = form_field::LABEL_LINE
        + form_field::GAP
        + FIELD_HEIGHT
        + form_field::GAP
        + note_height(ui, &note, w);
    let (_, recovery) = recovery_tick(sheet);
    let save = if sheet.offers_save() {
        let (_, save, _) = sheet.save_tick(profile);
        TICK_GAP + tick_height(ui, Some(&save), w)
    } else {
        0.0
    };
    MESSAGE_GAP
        + field
        + START_GAP
        + tick_height(ui, Some(recovery.0), w)
        + TICK_GAP
        + tick_height(ui, Some(KEEP_NOTE), w)
        + save
}

fn recovery_tick(sheet: &Sheet) -> (&'static str, (&'static str, Ink)) {
    let note = if sheet.recovery_code {
        (RECOVERY_NOTE, Ink::Hint)
    } else {
        (NO_RECOVERY_NOTE, Ink::Warn)
    };
    (RECOVERY, note)
}

/// The key file row, then the ticks. Returns whether Enter was pressed
/// in the field.
fn encrypt_body(
    ui: &mut Ui<'_>,
    sheet: &mut Sheet,
    profile: &OsProfile,
    at: Rect,
    asks: &mut Vec<Action>,
) -> bool {
    let t = *ui.theme();
    let mut y = at.y;
    ui.painter().text(
        &Spec::plain(
            "Key file",
            style(t.font_base, form_field::LABEL_LINE, t.fg_secondary),
        ),
        at.x,
        y,
    );
    y += form_field::LABEL_LINE + form_field::GAP;
    let choose_w = button_width_with(ui.painter(), CHOOSE, &CHOOSE_OPTIONS) + GAP;
    let rect = Rect::new(at.x, y, at.w - choose_w, FIELD_HEIGHT);
    let (key_note, ink) = sheet.key_note();

    // A path longer than the field shows its end: that is where the name is.
    let response = ui.text_field_with(
        "new-key",
        rect,
        &mut sheet.key_path,
        &FieldOptions {
            placeholder: "Choose a folder for the key file",
            error: ink == Ink::Err,
            label: Some("Key file"),
            ..FieldOptions::default()
        },
    );
    if std::mem::take(&mut sheet.focus_field) {
        ui.request_focus(response.response.id);
    }
    if response.response.changed {
        sheet.note = None;
    }
    if ink == Ink::Err {
        ui.painter()
            .ring(rect, t.item_radius, form_field::RING, t.err, false);
    }
    if ui
        .button_with(
            "choose-folder",
            Rect::new(
                at.x + at.w - choose_w + GAP,
                y,
                choose_w - GAP,
                FIELD_HEIGHT,
            ),
            CHOOSE,
            &CHOOSE_OPTIONS,
        )
        .clicked
    {
        asks.push(Action::ChooseKeyFolder);
    }
    y += FIELD_HEIGHT + form_field::GAP;
    y += note(ui, "key-note", (at.x, y), at.w, &key_note, ink) + START_GAP;

    let (label, (text, ink)) = recovery_tick(sheet);
    let h = tick_height(ui, Some(text), at.w);
    tick(
        ui,
        "recovery",
        Rect::new(at.x, y, at.w, h),
        &mut sheet.recovery_code,
        (label, true),
        Some((text, ink)),
    );
    y += h + TICK_GAP;
    let h = tick_height(ui, Some(KEEP_NOTE), at.w);
    tick(
        ui,
        "keep",
        Rect::new(at.x, y, at.w, h),
        &mut sheet.keep_key_file,
        (KEEP, true),
        Some((KEEP_NOTE, Ink::Hint)),
    );
    if !sheet.offers_save() {
        return response.submitted;
    }
    y += h + TICK_GAP;
    let (label, text, ink) = sheet.save_tick(profile);
    let h = tick_height(ui, Some(&text), at.w);
    let offered = sheet.save_refused.is_none();
    tick(
        ui,
        "save",
        Rect::new(at.x, y, at.w, h),
        &mut sheet.save_key,
        (&label, offered),
        Some((&text, ink)),
    );
    response.submitted
}

fn form(ui: &mut Ui<'_>, sheet: &mut Sheet, ctx: &Ctx<'_>) -> Outcome {
    let now = ui.time();
    let profile = ctx.profile;
    let t = *ui.theme();
    let w = body_width();
    let encrypting = sheet.kind == ConvertKind::Encrypt;
    let (title, message, confirm) = if encrypting {
        (
            format!("Encrypt \u{201c}{}\u{201d}", sheet.name),
            ENCRYPT_MESSAGE,
            "Encrypt",
        )
    } else {
        (
            format!("Decrypt \u{201c}{}\u{201d}", sheet.name),
            DECRYPT_MESSAGE,
            "Decrypt",
        )
    };
    let submitted = sheet.is_submitted();
    let confirm = if submitted {
        "Preparing\u{2026}"
    } else {
        confirm
    };
    let extra_h = if encrypting {
        encrypt_height(ui, sheet, profile, w)
    } else {
        MESSAGE_GAP
            + sheet.picker.height(ui, w, &profile.words)
            + START_GAP
            + note_height(ui, DECRYPT_AFTER, w)
    };
    let enabled = sheet.can_confirm();
    let mut enter = false;
    let mut asks = Vec::new();
    let response = dialog(
        ui,
        &title,
        message,
        extra_h,
        confirm,
        Cancel::Default,
        enabled,
        |ui, x, y, w| {
            ui.with_enabled(!submitted, |ui| {
                let y = y + MESSAGE_GAP;
                if encrypting {
                    enter = encrypt_body(ui, sheet, profile, Rect::new(x, y, w, 0.0), &mut asks);
                    return;
                }
                let h = sheet.picker.height(ui, w, &profile.words);
                enter = sheet
                    .picker
                    .draw(ui, Rect::new(x, y, w, h), &profile.words, &mut asks);
                let spec = Spec::plain(
                    DECRYPT_AFTER,
                    style(t.font_s, form_field::NOTE_LINE, t.fg_secondary),
                );
                let at = (x, y + h + START_GAP);
                ui.painter().text(&spec, at.0, at.1);
                let id = ui.id("after");
                let r = Rect::new(at.0, at.1, w, form_field::NOTE_LINE);
                ui.node(Node::new(id, Role::StaticText, DECRYPT_AFTER, r));
            });
        },
    );
    let mut out = Outcome::default();
    if response.cancelled {
        if submitted {
            // It stays until it is known whether a key file was made.
            out = sheet.stop();
        } else {
            out.close = true;
        }
    } else if response.confirmed || (enter && sheet.can_confirm()) {
        out = sheet.confirm(now, ctx.row);
    }
    out.actions.extend(asks);
    out
}

// ---- E2 --------------------------------------------------------------------------------------

fn code(ui: &mut Ui<'_>, sheet: &mut Sheet, ctx: &Ctx<'_>) -> Outcome {
    let words = &ctx.profile.words;
    let secret = match ctx.row {
        RowState::Converting(c) => match &c.step {
            ConvertStep::SaveCode(secret) => Some(secret.clone()),
            _ => None,
        },
        _ => None,
    };
    let Some(secret) = secret else {
        // The row moved on; the next frame follows it.
        return Outcome::default();
    };
    let message = format!(
        "It opens \u{201c}{}\u{201d} if you lose the key file. chonkfs shows it only this once. Write it down or print it, and keep it away from {}.",
        sheet.name, words.computer
    );
    let box_h = 2.0 * BOX_PAD + CODE_ROWS as f32 * CODE_LINE;
    let extra_h = MESSAGE_GAP
        + box_h
        + form_field::GAP
        + form_field::NOTE_LINE
        + START_GAP
        + tick_height(ui, None, body_width());
    let ready = sheet.saved_it;
    let mut stop = false;
    let response = dialog(
        ui,
        "Save the recovery code",
        &message,
        extra_h,
        "Encrypt",
        Cancel::None,
        ready,
        |ui, x, y, w| {
            let y = y + MESSAGE_GAP;
            code_box(ui, sheet, &secret, Rect::new(x, y, w, box_h));
            let mut below = y + box_h + form_field::GAP;
            if sheet.copied.is_some() {
                note(ui, "copy-note", (x, below), w, COPY_NOTE, Ink::Hint);
            }
            below += form_field::NOTE_LINE + START_GAP;
            let h = tick_height(ui, None, w);
            tick(
                ui,
                "saved-it",
                Rect::new(x, below, w, h),
                &mut sheet.saved_it,
                (SAVED_IT, true),
                None,
            );
            // Last, so that Tab goes Copy, tick, Stop, Encrypt.
            stop = stop_button(ui, x, y - MESSAGE_GAP + extra_h + FOOTER_DROP, true);
        },
    );
    if stop {
        sheet.stop()
    } else if response.cancelled {
        Outcome {
            hide: true,
            ..Outcome::default()
        }
    } else if response.confirmed {
        sheet.go_on()
    } else {
        Outcome::default()
    }
}

/// The code, two lines of four groups in equal columns, with Copy at the
/// box's right.
fn code_box(ui: &mut Ui<'_>, sheet: &mut Sheet, secret: &Secret, r: Rect) {
    let t = *ui.theme();
    let now = ui.time();
    let p = ui.painter();
    p.fill(r, 6.0, t.surface_input);
    p.ring(r, 6.0, 1.0, t.border_subtle, false);
    let groups = groups(secret);
    let opts = ButtonOptions {
        kind: ButtonKind::Secondary,
        small: false,
        icon: None,
    };
    let copy_w = ["Copy", "Copied"]
        .iter()
        .map(|l| button_width_with(ui.painter(), l, &opts))
        .fold(0.0, f32::max);
    let copy = Rect::new(
        r.right() - BOX_PAD - copy_w,
        r.y + (r.h - BUTTON_HEIGHT) / 2.0,
        copy_w,
        BUTTON_HEIGHT,
    );
    let column = (copy.x - BOX_PAD - r.x - BOX_PAD) / CODE_COLUMNS as f32;
    let code_style = Style {
        line: CODE_LINE,
        ..Style::ui(CODE_SIZE, t.fg_primary).medium()
    };
    for (i, group) in groups.iter().take(CODE_COLUMNS * CODE_ROWS).enumerate() {
        ui.painter().text(
            &Spec::plain(group, code_style),
            r.x + BOX_PAD + (i % CODE_COLUMNS) as f32 * column,
            r.y + BOX_PAD + (i / CODE_COLUMNS) as f32 * CODE_LINE,
        );
    }
    let grouped = groups.join("-");
    let id = ui.id("code");
    let mut node = Node::new(
        id,
        Role::StaticText,
        "Recovery code",
        Rect::new(r.x, r.y, copy.x - r.x, r.h),
    );
    node.value = Some(Value::Text(grouped.clone()));
    ui.node(node);

    let pressed_lately = sheet
        .copied
        .is_some_and(|at| now.saturating_sub(at) < COPIED_FOR);
    if let Some(at) = sheet.copied.filter(|_| pressed_lately) {
        ui.request_repaint_at(at + COPIED_FOR);
    }
    let label = if pressed_lately { "Copied" } else { "Copy" };
    let response = ui.button_with("copy", copy, label, &opts);
    if std::mem::take(&mut sheet.focus_copy) {
        ui.request_focus(response.id);
    }
    if response.clicked {
        ui.clipboard_write(grouped);
        sheet.copied = Some(now);
    }
}

// ---- E3 --------------------------------------------------------------------------------------

/// What the progress page says for one step: the stage, the fraction (`None`
/// while there are no figures) and the percentage.
fn stage(sheet: &Sheet, row: &RowState) -> (&'static str, Option<f32>, Option<u128>) {
    if sheet.stopped {
        return ("Stopping\u{2026}", None, None);
    }
    let step = match row {
        RowState::Converting(c) if c.cancelling => {
            return ("Stopping\u{2026}", None, None);
        }
        RowState::Converting(c) => Some(&c.step),
        _ => None,
    };
    match step {
        Some(&ConvertStep::Working { done, total }) if total > 0 => {
            let p = percent(done, total);
            let stage = if done.saturating_mul(2) < total {
                "Copying\u{2026}"
            } else {
                "Checking the new copy\u{2026}"
            };
            (stage, Some(p as f32 / 100.0), Some(p))
        }
        _ => ("Starting\u{2026}", None, None),
    }
}

fn working(ui: &mut Ui<'_>, sheet: &mut Sheet, ctx: &Ctx<'_>) -> Outcome {
    let t = *ui.theme();
    let verb = match sheet.kind {
        ConvertKind::Encrypt => "Encrypting",
        ConvertKind::Decrypt => "Decrypting",
    };
    let title = format!("{verb} \u{201c}{}\u{201d}", sheet.name);
    let (stage, fraction, p) = stage(sheet, ctx.row);
    let stopping = sheet.stopped || matches!(ctx.row, RowState::Converting(c) if c.cancelling);
    let extra_h = MESSAGE_GAP + 20.0 + 8.0 + 4.0 + 8.0 + form_field::NOTE_LINE;
    let mut stop = false;
    let response = dialog(
        ui,
        &title,
        WORKING_MESSAGE,
        extra_h,
        "Hide",
        Cancel::None,
        true,
        |ui, x, y, w| {
            let mut at = y + MESSAGE_GAP;
            text(
                ui,
                "stage",
                (x, at),
                w - 48.0,
                stage,
                style(t.font_base, 20.0, t.fg_primary),
            );
            if let Some(p) = p {
                let figure = format!("{p} %");
                let st = style(t.font_base, 20.0, t.fg_secondary);
                let fw = ui.painter().measure(&Spec::plain(&figure, st)).0;
                text(ui, "figure", (x + w - fw, at), fw, &figure, st);
            }
            at += 20.0 + 8.0;
            let h = ui.progress(
                "bar",
                Rect::new(x, at, w, 4.0),
                &ProgressOptions {
                    value: fraction,
                    tone: Tone::Neutral,
                    head: None,
                    name: stage,
                },
            );
            at += h + 8.0;
            let after = if stopping { STOPPING_NOTE } else { STOP_NOTE };
            note(ui, "stop-note", (x, at), w, after, Ink::Hint);
            stop = stop_button(ui, x, y + extra_h + FOOTER_DROP, !stopping);
        },
    );
    if stop {
        sheet.stop()
    } else if response.cancelled || response.confirmed {
        Outcome {
            hide: true,
            ..Outcome::default()
        }
    } else {
        Outcome::default()
    }
}

// ---- E4 --------------------------------------------------------------------------------------

fn done(ui: &mut Ui<'_>, sheet: &mut Sheet, ctx: &Ctx<'_>, save_failed: bool) -> Outcome {
    let t = *ui.theme();
    let w = body_width();
    let words = &ctx.profile.words;
    let encrypted = sheet.kind == ConvertKind::Encrypt;
    let (title, message) = if encrypted {
        let lead = "Keep a copy of its key file on another disk. ";
        let tail = if sheet.code_shown {
            "Without the key file or the recovery code, nothing in this volume can ever be read."
        } else {
            "Without it, this volume can never be read."
        };
        (
            format!("\u{201c}{}\u{201d} is encrypted", sheet.name),
            format!("{lead}{tail}"),
        )
    } else {
        (
            format!("\u{201c}{}\u{201d} is not encrypted any more", sheet.name),
            DECRYPTED_MESSAGE.to_owned(),
        )
    };
    let key = sheet.sent.as_ref().and_then(|s| s.key.clone());
    let failed_save = format!(
        "No key was saved on {}. You can try again when you unlock the volume.",
        words.computer
    );
    let callout = CalloutOptions {
        tone: Tone::Warn,
        icon: lune_ui::icon::WARNING,
        text: OLD_COPIES,
        figure: None,
        action: None,
        announce: false,
    };
    let path_h = form_field::LABEL_LINE + form_field::GAP + 20.0;
    let save_h = if save_failed {
        form_field::GAP + note_height(ui, &failed_save, w)
    } else {
        0.0
    };
    let extra_h = if encrypted {
        MESSAGE_GAP + path_h + save_h + START_GAP + callout_height(ui, OLD_COPIES, w)
    } else {
        0.0
    };
    let response = dialog(
        ui,
        &title,
        &message,
        extra_h,
        "Done",
        Cancel::None,
        true,
        |ui, x, y, w| {
            if !encrypted {
                return;
            }
            let mut at = y + MESSAGE_GAP;
            text(
                ui,
                "key-label",
                (x, at),
                w,
                "Key file",
                style(t.font_base, form_field::LABEL_LINE, t.fg_secondary),
            );
            at += form_field::LABEL_LINE + form_field::GAP;
            if let Some(key) = &key {
                let st = style(t.font_base, 20.0, t.fg_primary);
                let place = Place {
                    prefix: String::new(),
                    path: tilde(key, &sheet.home),
                    suffix: String::new(),
                };
                let shown = fit_place(ui.painter(), st, &place, w);
                text(ui, "key-path", (x, at), w, &shown, st);
                super::images::tip(
                    ui,
                    "key-path-tip",
                    Rect::new(x, at, w, 20.0),
                    &key.display().to_string(),
                );
            }
            at += 20.0;
            if save_failed {
                at += form_field::GAP;
                at += note(ui, "save-failed", (x, at), w, &failed_save, Ink::Warn);
            }
            at += START_GAP;
            ui.callout("old-copies", Rect::new(x, at, w, 0.0), &callout);
        },
    );
    Outcome {
        close: response.confirmed || response.cancelled,
        ..Outcome::default()
    }
}

/// The height [`lune_ui::widgets::callout`] gives `text` with an icon and no
/// action, `width` wide.
fn callout_height(ui: &mut Ui<'_>, words: &str, width: f32) -> f32 {
    use lune_ui::widgets::callout::{BORDER, GAP, LINE, PAD_X, PAD_Y, SLOT_W};
    let t = *ui.theme();
    let text_w = width - 2.0 * (BORDER + PAD_X) - SLOT_W - GAP;
    let spec = Spec::plain(words, style(t.font_base, LINE, t.fg_primary)).wrapped(text_w);
    ui.painter().measure(&spec).1.max(LINE) + 2.0 * (BORDER + PAD_Y)
}

// ---- E5 --------------------------------------------------------------------------------------

/// The title, the message and the lines under it of the page for a conversion
/// that didn't end with the CLI's `done`.
///
/// The rule of [`After`] in words: "as it was" and "opens nothing" are said
/// for [`After::AsItWas`] alone. A look finds only what is under the volume's
/// name, so that is what is said of it, and to keep what may open it. While
/// nothing is known, the page says to keep the key file and the code, those of
/// earlier tries too.
fn failed_words(
    sheet: &Sheet,
    stopped: bool,
    reason: Option<&str>,
    after: After,
) -> (String, String, Vec<String>) {
    let encrypting = sheet.kind == ConvertKind::Encrypt;
    let converted = after.converted(sheet.kind);
    let name = &sheet.name;
    let title = match (after, encrypting) {
        (After::AsItWas, true) if stopped => "Encryption stopped".to_owned(),
        (After::AsItWas, false) if stopped => "Decryption stopped".to_owned(),
        (After::AlreadyEncrypted, _) => format!("\u{201c}{name}\u{201d} is already encrypted"),
        (_, true) if converted => format!("\u{201c}{name}\u{201d} is encrypted"),
        (_, false) if converted => format!("\u{201c}{name}\u{201d} is not encrypted any more"),
        (_, true) if after.unknown() => "Encryption not confirmed".to_owned(),
        (_, false) if after.unknown() => "Decryption not confirmed".to_owned(),
        (_, true) => format!("\u{201c}{name}\u{201d} wasn't encrypted"),
        (_, false) => format!("\u{201c}{name}\u{201d} wasn't decrypted"),
    };
    let found = match after {
        After::AsItWas => AS_IT_WAS,
        After::NotBegun => "",
        After::Looking => LOOKING,
        After::NotKnown | After::Unresolved => NOT_KNOWN,
        After::AlreadyEncrypted => ALREADY,
        After::Found { encrypted: true } if encrypting => {
            "The file with the volume's name is encrypted now."
        }
        After::Found { encrypted: true } => "The file with the volume's name is still encrypted.",
        After::Found { encrypted: false } if encrypting => {
            "The file with the volume's name is not encrypted."
        }
        After::Found { encrypted: false } => {
            "The file with the volume's name is not encrypted now. Anyone who can read it can read what is in it."
        }
    };
    // A refusal's line is about commands.
    let told = (stopped && after == After::AsItWas) || after == After::AlreadyEncrypted;
    let reason = reason.filter(|_| !told);
    let message = match reason {
        Some(reason) if found.is_empty() => sentence(reason),
        Some(reason) => format!("{} {found}", sentence(reason)),
        None if found.is_empty() => NOT_BEGUN.to_owned(),
        None => found.to_owned(),
    };
    let key = sheet.sent.as_ref().and_then(|s| s.key.as_ref());
    let key = key.map(|path| tilde(path, &sheet.home));
    let mut lines = Vec::new();
    if !encrypting {
        // Encrypted by a try before this one, or still: its keys count.
        if after.unknown() {
            lines.push(DECRYPT_KEEP.to_owned());
        }
    } else if after == After::AlreadyEncrypted {
        lines.push(if sheet.keep.is_empty() {
            ALREADY_KEEP.to_owned()
        } else {
            keep_line("Keep", &sheet.keep, sheet)
        });
    } else if after.unknown() || converted {
        // The new volume is, or may be, the only one: what opens it is named
        // whether or not this sheet saw it made.
        lines.push(keep_line("Keep", &sheet.to_keep(), sheet));
    } else {
        if sheet.made
            && let Some(key) = key
        {
            lines.push(format!(
                "The key file stays at {key}. Trying again uses it."
            ));
        }
        if sheet.code_shown {
            let code = match after {
                After::AsItWas if sheet.keep.codes > 0 || sheet.keep.maybe_code => LAST_CODE_VOID,
                After::AsItWas => CODE_VOID,
                _ => CODE_KEEP,
            };
            lines.push(code.to_owned());
        }
        if !sheet.keep.is_empty() {
            lines.push(keep_line("From before, keep", &sheet.keep, sheet));
        }
    }
    (title, message, lines)
}

fn keep_line(lead: &str, keep: &Keep, sheet: &Sheet) -> String {
    format!(
        "{lead} {}: the volume may open with nothing else.",
        keep.words(&sheet.home)
    )
}

fn failed(
    ui: &mut Ui<'_>,
    sheet: &mut Sheet,
    stopped: bool,
    reason: Option<&str>,
    after: After,
) -> Outcome {
    let t = *ui.theme();
    let w = body_width();
    let (title, message, lines) = failed_words(sheet, stopped, reason, after);
    // Found converted all the same: there is nothing to try again.
    let converted = after.converted(sheet.kind);
    let para = |ui: &mut Ui<'_>, words: &str| {
        let spec = Spec::plain(words, style(t.font_base, 20.0, t.fg_secondary)).wrapped(w);
        ui.painter().measure(&spec).1.max(20.0)
    };
    let heights: Vec<f32> = lines.iter().map(|l| para(ui, l)).collect();
    let extra_h = if lines.is_empty() {
        0.0
    } else {
        MESSAGE_GAP + heights.iter().sum::<f32>() + 8.0 * (lines.len() - 1) as f32
    };
    let (confirm, cancel) = if converted {
        ("Done", Cancel::None)
    } else {
        ("Try again", Cancel::Label("Close"))
    };
    let response = dialog(
        ui,
        &title,
        &message,
        extra_h,
        confirm,
        cancel,
        true,
        |ui, x, y, w| {
            let mut at = y + MESSAGE_GAP;
            for (i, (words, h)) in lines.iter().zip(&heights).enumerate() {
                let spec = Spec::plain(words, style(t.font_base, 20.0, t.fg_secondary)).wrapped(w);
                ui.painter().text(&spec, x, at);
                let id = ui.id(("line", i));
                ui.node(Node::new(
                    id,
                    Role::StaticText,
                    words,
                    Rect::new(x, at, w, *h),
                ));
                at += h + 8.0;
            }
        },
    );
    if response.confirmed && !converted {
        sheet.try_again();
    }
    Outcome {
        close: response.cancelled || (converted && response.confirmed),
        ..Outcome::default()
    }
}

#[cfg(test)]
mod tests {
    use lune_ui::access::{Role, State as NodeState, Value};
    use lune_ui::input::{Key, NamedKey};

    use super::*;
    use crate::model::{Converting, NO_WORD, said};
    use crate::platform::profile::{MACOS, WINDOWS};
    use crate::ui::fixtures::{MADE_UP_CODE, SealFixture, on_this_os};
    use crate::ui::unlock::tests::{Rig, node};
    use crate::ui::window::Modal;

    const KEY: &str = "/Users/me/Keys/Photos 2024.chonk-key";

    fn sheet(r: &Rig) -> &Sheet {
        match &r.state.modal {
            Some(Modal::Convert(sheet)) => sheet,
            other => panic!("no conversion sheet: {other:?}"),
        }
    }

    fn disabled(r: &mut Rig, name: &str) -> bool {
        node(&r.settle(), name).states.contains(NodeState::Disabled)
    }

    fn commands(actions: &[Action]) -> Vec<&Command> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Send(command) => Some(command),
                _ => None,
            })
            .collect()
    }

    /// The row of the sheet's image says `state` from now on.
    fn row_says(r: &mut Rig, state: RowState) {
        r.view.images.items[0].row = state;
    }

    /// Everything on the sheet, as one text; paths in it with `/` on every OS.
    fn all_said(r: &mut Rig) -> String {
        let nodes = r.settle();
        let said = nodes
            .iter()
            .flat_map(|n| [Some(n.name.as_str()), n.description.as_deref()])
            .flatten();
        let said = said.collect::<Vec<_>>().join("\n");
        said.replace(std::path::MAIN_SEPARATOR, "/")
    }

    /// The sheet of a conversion that has shown its code, if it makes one,
    /// and is half way; stopped by the user if `stop`.
    fn half_way(kind: ConvertKind, stop: bool) -> Rig {
        let fixture = match kind {
            ConvertKind::Encrypt => SealFixture::CodeCopiedTicked,
            ConvertKind::Decrypt => SealFixture::Decrypting,
        };
        let mut r = Rig::new(fixture, &MACOS);
        r.settle();
        row_says(
            &mut r,
            RowState::Converting(Converting {
                kind,
                step: ConvertStep::Working {
                    done: 42,
                    total: 100,
                },
                cancelling: false,
            }),
        );
        r.settle();
        if stop {
            r.click("Stop");
        }
        r
    }

    /// The row the controller shows for a conversion that ended as the real
    /// CLI did in `outcome` (its tests/outcomes.txt), with what the
    /// controller knows of the volume then.
    fn ended_as(kind: ConvertKind, outcome: &str, after: After) -> RowState {
        let said = said::outcome(outcome, "/Users/me");
        // As the controller does: only a CLI that ended by itself gave an
        // account of itself.
        let line = match said.end {
            "killed" => NO_WORD.to_owned(),
            _ => said.err,
        };
        RowState::ConvertFailed {
            kind,
            line,
            why: None,
            after,
            made_key: (kind == ConvertKind::Encrypt).then(|| on_this_os(KEY)),
        }
    }

    /// What the page may say only on proof.
    const ON_PROOF_ONLY: [&str; 4] = ["as it was", "opens nothing", "Throw it away", " stopped"];

    #[test]
    fn encrypt_waits_for_a_key_file_and_names_it_after_the_volume() {
        let mut r = Rig::new(SealFixture::EncryptEmpty, &MACOS);
        assert!(disabled(&mut r, "Encrypt"));
        r.state.picked_key_folder(&on_this_os("/Users/me/Keys"));
        assert!(sheet(&r).key_path.ends_with("Photos 2024.chonk-key"));
        assert_eq!(sheet(&r).key_file(), Some(on_this_os(KEY)));
        let actions = r.click("Encrypt");
        assert!(
            matches!(
                commands(&actions)[..],
                [Command::Encrypt {
                    key: EncryptKey::New(path),
                    recovery_code: true,
                    keep_key_file: false,
                    save_key: false,
                    ..
                }] if *path == on_this_os(KEY)
            ),
            "{actions:?}"
        );
        assert!(disabled(&mut r, "Preparing\u{2026}"));
    }

    #[test]
    fn a_taken_name_and_a_refused_save_come_back_to_the_form() {
        let mut r = Rig::new(SealFixture::EncryptRefused, &MACOS);
        let nodes = r.settle();
        assert_eq!(sheet(&r).page(), &Page::Form);
        node(&nodes, NAME_TAKEN);

        let mut r = Rig::new(SealFixture::EncryptCannotSave, &MACOS);
        let nodes = r.settle();
        assert_eq!(sheet(&r).page(), &Page::Form);
        assert!(!sheet(&r).save_key);
        node(
            &nodes,
            "This Mac can't ask for Touch ID or your login password now.",
        );
        assert!(disabled(&mut r, "Save a key on this Mac"));

        // Elsewhere the CLI's reason says what to do.
        let mut r = Rig::new(SealFixture::EncryptCannotSave, &WINDOWS);
        let nodes = r.settle();
        node(
            &nodes,
            "Windows Hello is not set up for this account (Settings > Accounts > Sign-in options).",
        );
    }

    #[test]
    fn a_failed_try_that_made_the_key_file_uses_it_again() {
        let mut r = Rig::new(SealFixture::EncryptAgain, &MACOS);
        let nodes = r.settle();
        node(&nodes, AGAIN_NOTE);
        let actions = r.click("Encrypt");
        assert!(
            matches!(
                commands(&actions)[..],
                [Command::Encrypt { key: EncryptKey::Existing(path), .. }] if *path == on_this_os(KEY)
            ),
            "{actions:?}"
        );
    }

    #[test]
    fn nothing_goes_on_from_the_code_before_the_tick() {
        let mut r = Rig::new(SealFixture::Code, &MACOS);
        assert!(disabled(&mut r, "Encrypt"));
        assert!(commands(&r.click("Encrypt")).is_empty());
        assert!(commands(&r.key(NamedKey::Enter)).is_empty());
        assert_eq!(sheet(&r).page(), &Page::Code);
        let nodes = r.settle();
        let code = node(&nodes, "Recovery code");
        assert_eq!(code.value, Some(Value::Text(MADE_UP_CODE.to_owned())));
        assert!(!format!("{:?}", r.state).contains(&MADE_UP_CODE[..9]));

        r.click(SAVED_IT);
        let actions = r.click("Encrypt");
        assert!(
            matches!(commands(&actions)[..], [Command::ConfirmCodeSaved { .. }]),
            "{actions:?}"
        );
        // The code leaves the page, though the row still carries it.
        let nodes = r.settle();
        assert!(
            !nodes
                .iter()
                .any(|n| n.value == Some(Value::Text(MADE_UP_CODE.into())))
        );
        assert!(!format!("{:?}", r.state).contains(&MADE_UP_CODE[..9]));
    }

    #[test]
    fn copy_puts_the_code_with_its_dashes_on_the_clipboard() {
        let mut r = Rig::new(SealFixture::Code, &MACOS);
        let nodes = r.settle();
        let b = node(&nodes, "Copy").bounds;
        r.h.input.pointer_to(b.x + b.w / 2.0, b.y + b.h / 2.0);
        r.frame();
        r.h.input.click(lune_ui::input::PointerButton::Primary);
        let (view, state) = (&r.view, &mut r.state);
        r.h.at_ms(10_000);
        let (_, out) = r.h.frame(|ui| {
            let area = ui.painter().window;
            crate::ui::window::draw(ui, area, view, state);
        });
        assert!(
            matches!(
                out.clipboard.as_slice(),
                [lune_ui::input::ClipboardRequest::Write(text)] if text == MADE_UP_CODE
            ),
            "{:?}",
            out.clipboard.len()
        );
    }

    #[test]
    fn escape_on_the_code_and_progress_pages_only_hides_the_sheet() {
        for fixture in [SealFixture::Code, SealFixture::Copying] {
            let mut r = Rig::new(fixture, &MACOS);
            r.settle();
            assert!(commands(&r.key(NamedKey::Escape)).is_empty(), "{fixture:?}");
            assert!(r.state.modal.is_none(), "{fixture:?}");
            assert!(!format!("{:?}", r.state).contains(&MADE_UP_CODE[..9]));
        }
    }

    #[test]
    fn a_click_outside_hides_the_progress_page_without_stopping() {
        let mut r = Rig::new(SealFixture::Copying, &MACOS);
        r.settle();
        r.h.input.pointer_to(10.0, 10.0);
        r.frame();
        r.h.input.click(lune_ui::input::PointerButton::Primary);
        assert!(commands(&r.frame().0).is_empty());
        assert!(r.state.modal.is_none());
    }

    #[test]
    fn stop_cancels_and_the_bar_moves_on_without_a_stop_button() {
        let mut r = Rig::new(SealFixture::Copying, &MACOS);
        let actions = r.click("Stop");
        assert!(
            matches!(commands(&actions)[..], [Command::CancelConvert { .. }]),
            "{actions:?}"
        );
        assert!(disabled(&mut r, "Stop"));
        let nodes = r.settle();
        assert!(nodes.iter().any(|n| n.name == "Stopping\u{2026}"));
        // Stopped, and proven as it was by the CLI.
        let stopped = RowState::ConvertStopped {
            kind: ConvertKind::Encrypt,
            made_key: None,
            last_figures: None,
        };
        row_says(&mut r, stopped);
        let said = all_said(&mut r);
        assert_eq!(
            sheet(&r).page(),
            &Page::Failed {
                stopped: true,
                reason: None,
                after: After::AsItWas
            }
        );
        for part in ["Encryption stopped", AS_IT_WAS, "Trying again uses it."] {
            assert!(said.contains(part), "no {part:?} in {said}");
        }
    }

    /// A row that merely says nothing of the conversion any more is no proof
    /// of anything.
    #[test]
    fn a_stop_without_the_clis_proof_is_not_called_as_it_was() {
        let mut r = half_way(ConvertKind::Encrypt, true);
        row_says(&mut r, RowState::NotMounted { last_figures: None });
        let said = all_said(&mut r);
        assert_eq!(
            sheet(&r).page(),
            &Page::Failed {
                stopped: true,
                reason: None,
                after: After::NotKnown
            }
        );
        for wrong in ON_PROOF_ONLY {
            assert!(!said.contains(wrong), "{wrong}: {said}");
        }
        assert!(said.contains(NOT_KNOWN), "{said}");
    }

    /// The positive case: the CLI's proof, and the words it allows.
    #[test]
    fn with_the_clis_proof_the_page_says_as_it_was_and_voids_the_code() {
        let mut r = half_way(ConvertKind::Encrypt, false);
        let row = ended_as(ConvertKind::Encrypt, "failed", After::AsItWas);
        row_says(&mut r, row);
        let said = all_said(&mut r);
        for part in [
            "\u{201c}Photos 2024\u{201d} wasn't encrypted",
            "A test made it fail at checked. The volume is as it was.",
            "The key file stays at ~/Keys/Photos 2024.chonk-key. Trying again uses it.",
            CODE_VOID,
            "Try again",
        ] {
            assert!(said.contains(part), "no {part:?} in {said}");
        }
    }

    /// Each end of the real CLI that proves nothing, with what the controller
    /// then found: the page says that, never that the volume is as it was,
    /// and never sends the user away from what may open it.
    #[test]
    fn without_proof_the_page_says_what_was_found_and_to_keep_what_opens_it() {
        let name = "\u{201c}Photos 2024\u{201d}";
        let keep = "Keep the key file at ~/Keys/Photos 2024.chonk-key and the recovery code you \
                    saved";
        let found = |encrypted| After::Found { encrypted };
        let moved = "/Users/me/v.chonk was not converted as planned: the volume as it was is \
                     called /Users/me/v.chonk.converting now; ";
        let cases: [(&str, After, Vec<String>); 8] = [
            (
                // Something else gave the image the new file's name.
                "image-moved",
                After::NotKnown,
                vec![moved.into(), NOT_KNOWN.into()],
            ),
            (
                // The new file had been moved away before.
                "both-moved",
                After::NotKnown,
                vec![
                    format!(
                        "{moved}something may be left of the unfinished new volume, under another name; "
                    ),
                    NOT_KNOWN.into(),
                ],
            ),
            (
                // Killed after the swap, a warning as its last line.
                "killed-swapped",
                found(true),
                vec![
                    format!("{name} is encrypted"),
                    "Stopped unexpectedly. The file with the volume's name is encrypted now."
                        .into(),
                    format!("{keep}: the volume may open with nothing else."),
                    "Done".into(),
                ],
            ),
            (
                // Killed before it.
                "killed-copied",
                found(false),
                vec![
                    format!("{name} wasn't encrypted"),
                    "Stopped unexpectedly. The file with the volume's name is not encrypted."
                        .into(),
                    "The key file stays at ~/Keys/Photos 2024.chonk-key. Trying again uses it."
                        .into(),
                    CODE_KEEP.into(),
                    "Try again".into(),
                ],
            ),
            (
                // The last step went half way; the image has no name.
                "half-way",
                After::NotKnown,
                vec![
                    "Encryption not confirmed".into(),
                    "Keep /Users/me/v.chonk.converting, which opens with the key file".into(),
                    NOT_KNOWN.into(),
                    format!("{keep}: the volume may open with nothing else."),
                ],
            ),
            (
                // Something else moved the new file over the image.
                "taken-over",
                found(true),
                vec![
                    format!("{name} is encrypted"),
                    "something else put the new volume under its name after it had passed its \
                     check"
                        .into(),
                    "The file with the volume's name is encrypted now.".into(),
                    format!("{keep}: the volume may open with nothing else."),
                ],
            ),
            (
                // Nothing found yet.
                "killed-swapped",
                After::Looking,
                vec![
                    "Encryption not confirmed".into(),
                    LOOKING.into(),
                    format!("{keep}: the volume may open with nothing else."),
                ],
            ),
            (
                // The line was written, and then a signal ended it.
                "failed",
                found(false),
                vec![format!("{name} wasn't encrypted"), CODE_KEEP.into()],
            ),
        ];
        for stop in [false, true] {
            for (outcome, after, parts) in &cases {
                let mut r = half_way(ConvertKind::Encrypt, stop);
                let mut row = ended_as(ConvertKind::Encrypt, outcome, *after);
                if let ("failed", RowState::ConvertFailed { line, .. }) = (*outcome, &mut row) {
                    NO_WORD.clone_into(line);
                }
                row_says(&mut r, row);
                let said = all_said(&mut r);
                for part in parts {
                    assert!(
                        said.contains(part.as_str()),
                        "{outcome}: no {part:?} in {said}"
                    );
                }
                // The CLI's name for the old file, not a word on the image.
                let said = said.replace("the volume as it was is called", "it is called");
                for wrong in ON_PROOF_ONLY {
                    assert!(!said.contains(wrong), "{outcome}: {wrong}: {said}");
                }
                assert_eq!(
                    said.contains("Try again"),
                    !after.converted(ConvertKind::Encrypt),
                    "{outcome}: {said}"
                );
            }
        }
    }

    /// The App's look ends after the conversion: the page follows it, and a
    /// volume found converted has nothing to try again.
    #[test]
    fn the_page_follows_the_look_at_the_volume() {
        let mut r = half_way(ConvertKind::Encrypt, false);
        let row = |after| ended_as(ConvertKind::Encrypt, "killed-swapped", after);
        row_says(&mut r, row(After::Looking));
        assert!(all_said(&mut r).contains(LOOKING));
        row_says(&mut r, row(After::Found { encrypted: true }));
        let said = all_said(&mut r);
        assert!(
            said.contains("The file with the volume's name is encrypted now."),
            "{said}"
        );
        assert!(!said.contains(LOOKING), "{said}");
        r.click("Done");
        assert!(r.state.modal.is_none());

        // A row that moves on before the look was seen to end leaves the
        // page saying that it can't tell, not that it is still looking.
        let mut r = half_way(ConvertKind::Encrypt, false);
        row_says(&mut r, row(After::Looking));
        r.settle();
        row_says(&mut r, RowState::Mounting);
        let said = all_said(&mut r);
        assert!(
            said.contains(NOT_KNOWN) && !said.contains(LOOKING),
            "{said}"
        );
    }

    /// A child that broke after it showed the code and before it was told to
    /// go: it didn't begin, and the page still claims no more than that.
    #[test]
    fn an_end_before_go_with_the_code_shown_claims_nothing() {
        let mut r = Rig::new(SealFixture::CodeCopiedTicked, &MACOS);
        r.settle();
        let ended = ended_as(ConvertKind::Encrypt, "killed-copied", After::NotBegun);
        row_says(&mut r, ended);
        let said = all_said(&mut r);
        for part in [
            "wasn't encrypted",
            "Stopped unexpectedly.",
            "Trying again uses it.",
            CODE_KEEP,
        ] {
            assert!(said.contains(part), "no {part:?} in {said}");
        }
        assert!(!said.contains("Stopped unexpectedly. "), "{said}");
        for wrong in ON_PROOF_ONLY {
            assert!(!said.contains(wrong), "{wrong}: {said}");
        }
    }

    /// A decryption that was killed: a volume found readable by anyone is
    /// said to be so, and while nothing is known its keys are to be kept.
    #[test]
    fn a_decryption_without_proof_says_what_the_volume_is_now() {
        let row = |after| ended_as(ConvertKind::Decrypt, "decrypt-killed-swapped", after);
        for (after, parts) in [
            (
                After::Found { encrypted: false },
                vec![
                    "\u{201c}Photos 2024\u{201d} is not encrypted any more",
                    "Anyone who can read it can read what is in it.",
                    "Done",
                ],
            ),
            (
                After::Found { encrypted: true },
                vec![
                    "wasn't decrypted",
                    "The file with the volume's name is still encrypted.",
                ],
            ),
            (
                After::Looking,
                vec!["Decryption not confirmed", DECRYPT_KEEP],
            ),
            (After::NotKnown, vec![NOT_KNOWN, DECRYPT_KEEP]),
        ] {
            let mut r = half_way(ConvertKind::Decrypt, false);
            row_says(&mut r, row(after));
            let said = all_said(&mut r);
            for part in parts {
                assert!(said.contains(part), "{after:?}: no {part:?} in {said}");
            }
            assert!(!said.contains("as it was"), "{after:?}: {said}");
        }
        let mut r = half_way(ConvertKind::Decrypt, false);
        let failed = ended_as(ConvertKind::Decrypt, "decrypt-failed", After::AsItWas);
        row_says(&mut r, failed);
        let said = all_said(&mut r);
        assert!(
            said.contains("A test made it fail at checked. The volume is as it was."),
            "{said}"
        );
    }

    /// A conversion that had begun never goes back to the form as if it had
    /// not started, even if the sheet never saw it run.
    #[test]
    fn an_end_after_go_is_not_shown_as_a_refusal() {
        let mut r = Rig::new(SealFixture::EncryptFilled, &MACOS);
        r.click("Encrypt");
        let ended = ended_as(ConvertKind::Encrypt, "killed-swapped", After::Looking);
        row_says(&mut r, ended);
        let said = all_said(&mut r);
        assert!(matches!(sheet(&r).page(), Page::Failed { .. }), "{said}");
        assert!(!said.contains("Didn't start"), "{said}");

        // Before `go`, with nothing made, it is a refusal, and the form says
        // only that.
        let mut r = Rig::new(SealFixture::EncryptFilled, &MACOS);
        r.click("Encrypt");
        let mut ended = ended_as(ConvertKind::Encrypt, "killed-swapped", After::NotBegun);
        if let RowState::ConvertFailed { made_key, .. } = &mut ended {
            *made_key = None;
        }
        row_says(&mut r, ended);
        let said = all_said(&mut r);
        assert_eq!(sheet(&r).page(), &Page::Form);
        assert!(
            said.contains("Didn't start: stopped unexpectedly"),
            "{said}"
        );
    }

    /// The row of a conversion that was stopped, with the CLI's proof.
    fn stopped_row(kind: ConvertKind, made_key: Option<PathBuf>) -> RowState {
        RowState::ConvertStopped {
            kind,
            made_key,
            last_figures: None,
        }
    }

    /// Cancel on the form that was sent waits for the end, and names the key
    /// file if one was made meanwhile; with nothing made there is nothing to
    /// show.
    #[test]
    fn a_cancel_while_it_prepares_names_the_key_file_it_made() {
        let preparing = |cancelling| {
            RowState::Converting(Converting {
                kind: ConvertKind::Encrypt,
                step: ConvertStep::Preparing,
                cancelling,
            })
        };
        // The end may come before a frame sees the conversion run.
        for seen in [true, false] {
            for made in [Some(on_this_os(KEY)), None] {
                let mut r = Rig::new(SealFixture::EncryptFilled, &MACOS);
                r.click("Encrypt");
                if seen {
                    row_says(&mut r, preparing(false));
                }
                let actions = r.click("Cancel");
                assert!(
                    matches!(commands(&actions)[..], [Command::CancelConvert { .. }]),
                    "{actions:?}"
                );
                if seen {
                    row_says(&mut r, preparing(true));
                }
                assert!(all_said(&mut r).contains("Stopping\u{2026}"));
                row_says(&mut r, stopped_row(ConvertKind::Encrypt, made.clone()));
                if made.is_none() {
                    r.settle();
                    assert!(r.state.modal.is_none());
                    continue;
                }
                let said = all_said(&mut r);
                for part in [
                    "Encryption stopped",
                    AS_IT_WAS,
                    "The key file stays at ~/Keys/Photos 2024.chonk-key. Trying again uses it.",
                ] {
                    assert!(said.contains(part), "no {part:?} in {said}");
                }
                assert!(!said.contains("recovery code"), "{said}");
                r.click("Try again");
                node(&r.settle(), AGAIN_NOTE);
                // The row still says how the last one ended: no answer to this.
                r.click("Encrypt");
                r.settle();
                assert!(sheet(&r).is_submitted());
            }
        }
        // A cancel nobody answers doesn't keep the sheet.
        let mut r = Rig::new(SealFixture::DecryptThreeWays, &MACOS);
        r.click("Decrypt");
        r.click("Cancel");
        row_says(&mut r, stopped_row(ConvertKind::Decrypt, None));
        r.settle();
        assert!(r.state.modal.is_none());
    }

    /// The page after a try whose end nobody knows, and then the next try.
    fn again_after_unknown(after: After) -> Rig {
        let mut r = half_way(ConvertKind::Encrypt, false);
        row_says(
            &mut r,
            ended_as(ConvertKind::Encrypt, "killed-swapped", after),
        );
        r.click("Try again");
        r.click("Encrypt");
        r
    }

    /// The next try finds the volume encrypted: that is said, and what the try
    /// before it made is still to be kept.
    #[test]
    fn a_volume_found_encrypted_by_the_next_try_is_called_that() {
        let already = || {
            let mut row = ended_as(ConvertKind::Encrypt, "already", After::AlreadyEncrypted);
            if let RowState::ConvertFailed { made_key, .. } = &mut row {
                *made_key = None;
            }
            row
        };
        for unknown in [After::NotKnown, After::Looking] {
            let mut r = again_after_unknown(unknown);
            row_says(&mut r, already());
            let said = all_said(&mut r);
            for part in [
                "\u{201c}Photos 2024\u{201d} is already encrypted",
                ALREADY,
                "Keep the key file at ~/Keys/Photos 2024.chonk-key and the recovery code you \
                 saved: the volume may open with nothing else.",
                "Done",
            ] {
                assert!(said.contains(part), "no {part:?} in {said}");
            }
            for wrong in ["Didn't start", "Try again", "chonkfs key"] {
                assert!(!said.contains(wrong), "{wrong}: {said}");
            }
            r.click("Done");
            assert!(r.state.modal.is_none());
        }
        // Encrypted by somebody else: nothing of this sheet opens it.
        let mut r = Rig::new(SealFixture::EncryptFilled, &MACOS);
        r.click("Encrypt");
        row_says(&mut r, already());
        let said = all_said(&mut r);
        assert!(said.contains(ALREADY_KEEP), "{said}");
        assert!(!said.contains("Photos 2024.chonk-key"), "{said}");
    }

    /// What an unknown try left stays named until the volume is known: the
    /// proof for the next try is none for it, and its code isn't void.
    #[test]
    fn what_an_unknown_try_left_is_named_after_the_next_one() {
        let working = RowState::Converting(Converting {
            kind: ConvertKind::Encrypt,
            step: ConvertStep::SaveCode(Secret::new(MADE_UP_CODE)),
            cancelling: false,
        });
        for (after, outcome, parts) in [
            (
                After::AsItWas,
                "failed",
                vec![
                    LAST_CODE_VOID,
                    "From before, keep the key file at ~/Keys/Photos 2024.chonk-key and the \
                     recovery code you saved: the volume may open with nothing else.",
                ],
            ),
            (
                After::NotKnown,
                "killed-swapped",
                vec!["Photos 2024.chonk-key and all recovery codes you saved: the volume may"],
            ),
            (
                After::Unresolved,
                "killed-copied",
                vec![
                    "Encryption not confirmed",
                    "Photos 2024.chonk-key and all recovery codes you saved: the volume may",
                ],
            ),
        ] {
            let mut r = again_after_unknown(After::NotKnown);
            row_says(&mut r, working.clone());
            r.settle();
            row_says(&mut r, ended_as(ConvertKind::Encrypt, outcome, after));
            let said = all_said(&mut r);
            for part in parts {
                assert!(said.contains(part), "{after:?}: no {part:?} in {said}");
            }
            assert!(!said.contains("Throw it away"), "{said}");
        }
    }

    #[test]
    fn a_hidden_conversion_shows_its_result_once() {
        let mut r = Rig::new(SealFixture::Copying, &MACOS);
        r.settle();
        r.key(NamedKey::Escape);
        assert!(r.state.modal.is_none());
        r.settle();
        assert!(r.state.modal.is_none(), "still running");
        row_says(
            &mut r,
            RowState::Converted {
                kind: ConvertKind::Encrypt,
                save_failed: false,
            },
        );
        r.settle();
        assert_eq!(sheet(&r).page(), &Page::Done { save_failed: false });
        r.click("Done");
        assert!(r.state.modal.is_none());
        r.settle();
        assert!(r.state.modal.is_none(), "once");
    }

    #[test]
    fn the_progress_page_names_the_stage_and_the_percentage() {
        for (fixture, stage, figure) in [
            (SealFixture::Copying, "Copying\u{2026}", Some("42 %")),
            (
                SealFixture::Checking,
                "Checking the new copy\u{2026}",
                Some("71 %"),
            ),
            (SealFixture::Starting, "Starting\u{2026}", None),
        ] {
            let nodes = Rig::new(fixture, &MACOS).settle();
            assert!(nodes.iter().any(|n| n.name == stage), "{fixture:?}");
            if let Some(figure) = figure {
                assert!(nodes.iter().any(|n| n.name == figure), "{fixture:?}");
            }
            assert!(nodes.iter().any(|n| n.role == Role::Progress));
        }
    }

    #[test]
    fn a_key_is_offered_to_be_saved_only_where_the_computer_can() {
        let label = "Save a key on this Mac";
        let offered = |r: &mut Rig| r.settle().iter().any(|n| n.name == label);
        let mut r = Rig::new(SealFixture::EncryptFilled, &MACOS);
        assert!(offered(&mut r));
        r.click(label);
        assert!(sheet(&r).save_key);
        for unknown_or_not in [None, Some(false)] {
            r.view.images.can_save = unknown_or_not;
            assert!(!offered(&mut r), "{unknown_or_not:?}");
        }
        assert!(!sheet(&r).save_key, "a tick nobody sees counts for nothing");
        let actions = r.click("Encrypt");
        assert!(matches!(
            commands(&actions)[..],
            [Command::Encrypt {
                save_key: false,
                ..
            }]
        ));
    }

    #[test]
    fn tab_goes_round_the_form_and_the_code_page() {
        let mut r = Rig::new(SealFixture::EncryptFilled, &MACOS);
        assert_eq!(
            r.tab_order(8),
            [
                "Key file",
                CHOOSE,
                RECOVERY,
                KEEP,
                "Save a key on this Mac",
                "Cancel",
                "Encrypt",
                "Key file",
            ]
        );
        let mut r = Rig::new(SealFixture::CodeCopiedTicked, &MACOS);
        r.click(SAVED_IT);
        r.h.input.key_down(Key::Named(NamedKey::Tab), None);
        r.frame();
        r.h.input.key_up(Key::Named(NamedKey::Tab));
        assert_eq!(r.tab_order(4), ["Stop", "Encrypt", "Copy", SAVED_IT]);
    }

    #[test]
    fn the_result_says_what_older_copies_still_hold() {
        let nodes = Rig::new(SealFixture::Encrypted, &MACOS).settle();
        assert!(
            nodes
                .iter()
                .any(|n| n.name.contains("Older copies are not encrypted"))
        );
        let nodes = Rig::new(SealFixture::Decrypted, &MACOS).settle();
        assert!(nodes.iter().any(|n| {
            n.name.contains("Older, encrypted copies still open")
                || n.description
                    .as_deref()
                    .is_some_and(|d| d.contains("Older, encrypted copies still open"))
        }));
    }
}
