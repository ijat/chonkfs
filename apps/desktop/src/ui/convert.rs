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
use crate::model::{
    ConvertKind, ConvertStep, EncryptKey, Lock, RowState, Secret, WayKind, as_it_was,
};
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
const CODE_VOID: &str =
    "The recovery code you saved opens nothing. Throw it away; the next try makes a new one.";
const NOT_AS_IT_WAS: &str =
    "Something else moved or changed the volume's file meanwhile. It is left as it is now.";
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
    /// It didn't, or it was stopped.
    Failed {
        /// The user pressed Stop.
        stopped: bool,
        /// Why, in words; `None` when the CLI's line says nothing for a person.
        reason: Option<String>,
        /// The volume is as it was. If not, the reason says what is known, and
        /// what was made for it may be needed.
        as_it_was: bool,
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
    /// The user pressed Stop.
    stopped: bool,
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
            stopped: false,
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
        });
        sheet.page = Page::Working;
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
        let key = self.sent.as_ref().and_then(|s| s.key.clone());
        self.existing = key.filter(|_| self.made);
        if let Some(path) = &self.existing {
            self.key_path = tilde(path, &self.home);
        }
        self.sent = None;
        self.page = Page::Form;
        self.note = None;
        self.made = false;
        self.code_shown = false;
        self.stopped = false;
        self.saved_it = false;
        self.copied = None;
        self.picker.code.clear();
        self.focus_field = true;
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
            Page::Failed { .. } => return false,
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
            RowState::ConvertFailed { kind, line, why }
                if *kind == self.kind && (sent.seen || sent.stale.as_ref() != Some(line)) =>
            {
                let (line, why) = (line.clone(), *why);
                self.failed(&line, why);
            }
            _ if sent.seen => {
                // The row no longer says anything about it: cancelled.
                if self.stopped && self.kind == ConvertKind::Encrypt {
                    self.page = Page::Failed {
                        stopped: true,
                        reason: None,
                        as_it_was: true,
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

    /// The CLI ended without converting.
    fn failed(&mut self, line: &str, why: Option<Lock>) {
        self.made |= line.contains("was made and is kept");
        let tried = self.sent.as_ref().and_then(|s| s.tried);
        if self.page != Page::Form || self.made {
            self.page = Page::Failed {
                stopped: self.stopped,
                reason: plain_reason(line),
                as_it_was: as_it_was(line),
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
            as_it_was,
        } => failed(ui, sheet, stopped, reason.as_deref(), as_it_was),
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
            out.actions = sheet.stop().actions;
        }
        out.close = true;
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

fn failed(
    ui: &mut Ui<'_>,
    sheet: &mut Sheet,
    stopped: bool,
    reason: Option<&str>,
    as_it_was: bool,
) -> Outcome {
    let t = *ui.theme();
    let w = body_width();
    let encrypting = sheet.kind == ConvertKind::Encrypt;
    let title = match (stopped && as_it_was, encrypting) {
        (true, true) => "Encryption stopped".to_owned(),
        (true, false) => "Decryption stopped".to_owned(),
        (false, true) => format!("\u{201c}{}\u{201d} wasn't encrypted", sheet.name),
        (false, false) => format!("\u{201c}{}\u{201d} wasn't decrypted", sheet.name),
    };
    let message = match (as_it_was, reason) {
        (true, Some(reason)) if !stopped => {
            format!("{} The volume is as it was.", sentence(reason))
        }
        (true, _) => "The volume is as it was.".to_owned(),
        (false, Some(reason)) => sentence(reason),
        (false, None) => NOT_AS_IT_WAS.to_owned(),
    };
    let mut lines = Vec::new();
    if sheet.made
        && let Some(path) = sheet.sent.as_ref().and_then(|s| s.key.as_ref())
    {
        let again = if as_it_was {
            " Trying again uses it."
        } else {
            ""
        };
        lines.push(format!(
            "The key file stays at {}.{again}",
            tilde(path, &sheet.home)
        ));
    }
    // Otherwise the code may open what the message names.
    if sheet.code_shown && as_it_was {
        lines.push(CODE_VOID.to_owned());
    }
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
    let response = dialog(
        ui,
        &title,
        &message,
        extra_h,
        "Try again",
        Cancel::Label("Close"),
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
    if response.confirmed {
        sheet.try_again();
    }
    Outcome {
        close: response.cancelled,
        ..Outcome::default()
    }
}

#[cfg(test)]
mod tests {
    use lune_ui::access::{Role, State as NodeState, Value};
    use lune_ui::input::{Key, NamedKey};

    use super::*;
    use crate::model::Converting;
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
        row_says(&mut r, RowState::NotMounted { last_figures: None });
        r.settle();
        assert!(matches!(
            sheet(&r).page(),
            Page::Failed { stopped: true, .. }
        ));
    }

    /// A last step that went half way: the message has to say which file is
    /// which, and must not send the user away from the code that opens it.
    #[test]
    fn a_failure_that_left_something_else_is_not_called_as_it_was() {
        for stopped in [false, true] {
            let mut r = Rig::new(SealFixture::CodeCopiedTicked, &MACOS);
            r.settle();
            row_says(
                &mut r,
                RowState::Converting(Converting {
                    kind: ConvertKind::Encrypt,
                    step: ConvertStep::Working {
                        done: 42,
                        total: 100,
                    },
                    cancelling: false,
                }),
            );
            r.settle();
            if stopped {
                r.click("Stop");
            }
            row_says(
                &mut r,
                RowState::ConvertFailed {
                    kind: ConvertKind::Encrypt,
                    line: "/v.chonk was not converted as planned: nothing is called /v.chonk any \
                           more, and the converted volume is complete and is called \
                           /v.chonk.converting: keep that file: disk gone"
                        .into(),
                    why: None,
                },
            );
            let nodes = r.settle();
            let said: Vec<&str> = nodes
                .iter()
                .flat_map(|n| [Some(n.name.as_str()), n.description.as_deref()])
                .flatten()
                .collect();
            let said = said.join("\n");
            assert!(said.contains("is called /v.chonk.converting"), "{said}");
            assert!(said.contains("wasn't encrypted"), "{said}");
            for wrong in ["as it was", "opens nothing", "stopped", "Trying again"] {
                assert!(!said.contains(wrong), "{wrong}: {said}");
            }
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
