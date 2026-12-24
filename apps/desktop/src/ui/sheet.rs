//! The mount sheet (D21, D25, D36): a modal dialog over the window with a
//! location field, "Choose…", the Mount at start toggle and the two buttons.
//!
//! It opens for an image the App doesn't know (a file Finder or the file panel
//! gave) with Mount, and for "Change location…" with Save. [`Sheet`] is the
//! pure part (what the field's text means, what a confirm sends, how it
//! follows the mount it started); [`draw`] paints it from the toolkit's dialog,
//! form field, text field and toggle.

use std::path::{Path, PathBuf};
use std::time::Duration;

use lune_ui::paint::Rect;
use lune_ui::text::Spec;
use lune_ui::ui::Ui;
use lune_ui::widgets::button::{ButtonKind, ButtonOptions, button_width_with};
use lune_ui::widgets::dialog::{Cancel, Dialog, DialogGlass, DialogOptions, DialogWidth};
use lune_ui::widgets::dropdown::DropdownOptions;
use lune_ui::widgets::field::FieldOptions;
use lune_ui::widgets::form_field::{self, FormField};

use super::images::{Place, fit_place, separator_of, tilde};
use super::menubar::style;
use super::window::Action;
use crate::controller::Remember;
use crate::mountpoint::{self, LettersInUse, LocationError, TargetKind};

/// How long a submitted Mount waits for the controller to show it before the
/// sheet lets the user try again.
const SUBMIT_GRACE: Duration = Duration::from_secs(5);
/// The text field's height.
pub(super) const FIELD_HEIGHT: f32 = 32.0;
/// Between the field and the Choose button.
pub(super) const GAP: f32 = 8.0;
/// Above the Mount at start line.
pub(super) const START_GAP: f32 = 16.0;
/// Between the message and the field's label: the toolkit's body starts right
/// below the message.
pub(super) const MESSAGE_GAP: f32 = 12.0;
/// The Mount at start line: a 20 px title, 2, a 16 px description.
const START_HEIGHT: f32 = 38.0;
/// The toggle's size.
const TOGGLE: (f32, f32) = (40.0, 20.0);
/// How far the field's text sits from its edge.
pub(super) const FIELD_INSET: f32 = 10.0;
/// The field's label.
const LABEL: &str = "Mount location";
/// The hint under the field while there is nothing to complain about.
const HINT: &str = "Leave it empty to use the default.";
/// The Mount at start line's title and description.
const START_TITLE: &str = "Mount at start";
const START_NOTE: &str = "Mount this image when chonkfs starts, also at login.";
/// The Choose… button.
pub(super) const CHOOSE: &str = "Choose\u{2026}";
/// How many letters the list shows before it scrolls.
const LETTER_ROWS: usize = 8;
/// The hint under the letter control while there is nothing to complain about.
const LETTER_HINT: &str = "Pick a free drive letter.";
/// Under the letter control when no letter is free.
const NO_LETTER_NOTE: &str = "No free drive letter. Eject a drive first.";
/// The letter control's value when no letter is free.
pub const NO_LETTER_VALUE: &str = "No free drive letter";

/// What the sheet is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// An image the App doesn't know: mount it, remembering the choices.
    Mount,
    /// A known image: change where it mounts.
    Change,
}

/// What the image the sheet is about is doing, as the sheet follows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Progress {
    /// Nothing is happening (or the App has no row for it yet).
    #[default]
    Idle,
    /// Queued, mounting or ejecting.
    Busy,
    /// Mounted.
    Mounted,
    /// The volume is encrypted and nothing opened it; the serial of that
    /// outcome.
    Locked(u64),
    /// The CLI refused or failed; its line.
    Failed(String),
    /// The CLI's outcome isn't known, or it didn't answer: the row says so.
    Ended,
}

/// Where a submitted Mount is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Editing,
    Submitted {
        since: Duration,
        /// A Waiting or Mounting state has been seen since the submit.
        seen_busy: bool,
        /// The failure the row showed at the submit: not the answer.
        stale: Option<String>,
        /// The locked outcome the row showed at the submit: not it either.
        locked_before: Option<u64>,
    },
}

/// What the App needs to know to open a sheet.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    /// The home folder: `~/` in the field is expanded with it.
    pub home: &'a Path,
    /// The default folder from Settings.
    pub default_folder: Option<&'a Path>,
    /// What a mount point is on this OS: a folder (the text field) or a drive
    /// letter (the free letters, chosen from a list).
    pub target: TargetKind,
    /// The drive letters in use now (the snapshot's).
    pub letters_in_use: LettersInUse,
}

/// The sheet's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sheet {
    /// The image.
    pub image: PathBuf,
    /// Its volume name; the file name when it has none.
    pub name: String,
    /// What it is for.
    pub kind: Kind,
    /// Open the volume in Finder once mounted (the image came from a document
    /// or the file panel).
    pub open_after: bool,
    /// The location field's text.
    pub location: String,
    /// The Mount at start toggle.
    pub mount_at_start: bool,
    /// Where the default puts the image, in words: the field's placeholder.
    pub default_path: String,
    /// The image's path in words.
    pub path_words: String,
    /// The image is mounted now (a new location applies from the next mount).
    pub mounted_now: bool,
    home: PathBuf,
    /// What the sheet started with, so Save sends only what changed.
    original: (Option<PathBuf>, bool),
    phase: Phase,
    refusal: Option<String>,
    focus_field: bool,
    /// What the location is: a folder typed in the field, or a drive letter
    /// chosen from the free ones.
    target: TargetKind,
    /// On drive letters: the drive letters in use now, kept current by
    /// [`Self::set_letters_in_use`].
    letters_in_use: LettersInUse,
    /// On drive letters: the letter chosen; `None` when none is free.
    letter: Option<char>,
    /// On drive letters: the user picked a letter from the list (so Save
    /// stores it).
    picked: bool,
    /// On drive letters: the image's own mounted letter. The snapshot counts
    /// it as in use, but this sheet may keep it.
    own_letter: Option<char>,
    /// On drive letters: the saved letter that was taken, and the letter
    /// chonkfs picked instead.
    moved: Option<(char, char)>,
    /// On drive letters: the list of free letters is showing under the
    /// control. The drawing keeps it; a fixture may open it.
    pub letter_open: bool,
}

/// What a frame of the sheet reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Outcome {
    /// What the sheet asked for.
    pub actions: Vec<Action>,
    /// The sheet is done and goes away.
    pub close: bool,
}

/// The letter a sheet starts on: the nearest free one, else (only `A:`/`B:`
/// free) the first the list offers, so the combo is disabled only when no
/// letter is free at all (D5').
fn suggested_letter(in_use: LettersInUse) -> Option<char> {
    mountpoint::nearest_free_letter(in_use)
        .or_else(|| mountpoint::free_letters(in_use).first().copied())
}

pub(super) fn name_of(image: &Path) -> String {
    chonkfs_registry::names::mount_name(image).unwrap_or_else(|| image.display().to_string())
}

/// The words for a location that isn't accepted.
fn input_words(why: &LocationError) -> &'static str {
    match why {
        LocationError::LineBreak => "A location can't hold a line break.",
        LocationError::Nul => "A location can't hold a NUL character.",
        LocationError::NotAbsolute => "Start the location with / or ~/.",
        LocationError::Root => "The root folder can't be a location.",
    }
}

impl Sheet {
    fn new(image: PathBuf, kind: Kind, ctx: &Context<'_>) -> Self {
        let default_path = match (
            ctx.target,
            mountpoint::default_target(&image, ctx.default_folder),
        ) {
            (TargetKind::DriveLetters, _) => String::new(),
            (TargetKind::Folders, Some(target)) => tilde(&target, ctx.home),
            (TargetKind::Folders, None) => "/Volumes".to_owned(),
        };
        Self {
            name: name_of(&image),
            path_words: tilde(&image, ctx.home),
            image,
            kind,
            open_after: false,
            location: String::new(),
            mount_at_start: false,
            default_path,
            mounted_now: false,
            home: ctx.home.to_owned(),
            original: (None, false),
            phase: Phase::Editing,
            refusal: None,
            focus_field: true,
            target: ctx.target,
            letters_in_use: ctx.letters_in_use,
            letter: match ctx.target {
                TargetKind::Folders => None,
                TargetKind::DriveLetters => suggested_letter(ctx.letters_in_use),
            },
            picked: false,
            own_letter: None,
            moved: None,
            letter_open: false,
        }
    }

    /// The sheet for an image the App doesn't know: Mount, the default place,
    /// Mount at start off. The volume opens in Finder once it is mounted, as a
    /// known image's open does.
    #[must_use]
    pub fn mount(image: PathBuf, ctx: &Context<'_>) -> Self {
        let mut sheet = Self::new(image, Kind::Mount, ctx);
        sheet.open_after = true;
        sheet
    }

    /// The sheet for a known image whose saved drive letter `taken` is in use
    /// now (D5): chonkfs picked the nearest free letter instead and says so;
    /// nothing mounts until Mount is pressed. It keeps the image's Mount at
    /// start. `open_after` is what the mount that sent it here would have done.
    #[must_use]
    pub fn letter_taken(
        image: PathBuf,
        taken: char,
        mount_at_start: bool,
        open_after: bool,
        ctx: &Context<'_>,
    ) -> Self {
        let mut sheet = Self::new(image, Kind::Mount, ctx);
        sheet.open_after = open_after;
        sheet.mount_at_start = mount_at_start;
        sheet.original.1 = mount_at_start;
        sheet.moved = sheet.letter.map(|picked| (taken, picked));
        sheet
    }

    /// The sheet for "Change location…" of a known image, holding what it has
    /// now: `location` (its own, if any) and Mount at start.
    #[must_use]
    pub fn change(
        image: PathBuf,
        location: Option<&Path>,
        mount_at_start: bool,
        mounted_now: bool,
        ctx: &Context<'_>,
    ) -> Self {
        let mut sheet = Self::new(image, Kind::Change, ctx);
        sheet.location = location.map(|l| tilde(l, ctx.home)).unwrap_or_default();
        sheet.mount_at_start = mount_at_start;
        sheet.mounted_now = mounted_now;
        sheet.original = (location.map(Path::to_owned), mount_at_start);
        if sheet.on_letters()
            && let Some(saved) = location.and_then(mountpoint::letter_of)
        {
            // Its own volume holds the letter; that is not "taken".
            sheet.own_letter = mounted_now.then_some(saved);
            if sheet.letter_is_free(saved) {
                sheet.letter = Some(saved);
            } else {
                sheet.moved = sheet.letter.map(|picked| (saved, picked));
            }
        }
        sheet
    }

    // ---- drive letters --------------------------------------------------------------------

    /// This sheet picks a drive letter from a list; a folder is not typed.
    #[must_use]
    pub fn on_letters(&self) -> bool {
        self.target == TargetKind::DriveLetters
    }

    /// Whether `letter` is free for this sheet: free in the snapshot, or the
    /// image's own mounted letter.
    fn letter_is_free(&self, letter: char) -> bool {
        self.own_letter == Some(letter) || !mountpoint::letter_in_use(self.letters_in_use, letter)
    }

    /// The letter chosen; `None` when no letter is free.
    #[must_use]
    pub fn chosen_letter(&self) -> Option<char> {
        self.letter
    }

    /// The letters the list offers: the free ones, `Z:` down, plus the image's
    /// own mounted letter.
    #[must_use]
    pub fn letter_options(&self) -> Vec<char> {
        let in_use = match self.own_letter {
            Some(own) => mountpoint::without_letter(self.letters_in_use, own),
            None => self.letters_in_use,
        };
        mountpoint::free_letters(in_use)
    }

    /// The user picked `letter` from the list. A letter that isn't free now is
    /// ignored.
    pub fn choose_letter(&mut self, letter: char) {
        if self.letter_is_free(letter) {
            self.letter = Some(letter);
            self.picked = true;
            self.refusal = None;
        }
    }

    /// The snapshot's drive letters in use changed. The chosen letter stays
    /// where it is, so a letter that became taken shows as an error rather than
    /// being swapped for another behind the user's back (D5'). With no letter
    /// chosen yet and one free now, the nearest free one is chosen.
    pub fn set_letters_in_use(&mut self, in_use: LettersInUse) {
        self.letters_in_use = in_use;
        if self.on_letters() && self.letter.is_none() {
            self.letter = suggested_letter(in_use);
        }
    }

    /// The location a confirm stores: the chosen letter for a new image or one
    /// the user picked; what the image had otherwise.
    fn letter_location(&self) -> Option<PathBuf> {
        let letter = self.letter?;
        let original = self.original.0.as_deref().and_then(mountpoint::letter_of);
        let stores = self.kind == Kind::Mount
            || self.picked
            || self.moved.is_some()
            || original == Some(letter);
        stores
            .then(|| mountpoint::letter_root(letter))
            .or_else(|| self.original.0.clone())
    }

    /// What a confirm stores as the location, when the sheet may be confirmed:
    /// `None` when it can't be.
    fn pending_location(&self) -> Option<Option<PathBuf>> {
        match self.target {
            TargetKind::Folders => self.input().ok(),
            TargetKind::DriveLetters => self
                .letter
                .filter(|l| self.letter_is_free(*l))
                .map(|_| self.letter_location()),
        }
    }

    /// What the field's text means (D32): the location typed, `None` for the
    /// default, or the reason it isn't accepted.
    ///
    /// # Errors
    /// [`LocationError`], whose words are shown under the field.
    pub fn input(&self) -> Result<Option<PathBuf>, LocationError> {
        mountpoint::parse_location(&self.location, &self.home)
    }

    /// The title.
    #[must_use]
    pub fn title(&self) -> String {
        match self.kind {
            Kind::Mount => format!("Mount \u{201c}{}\u{201d}", self.name),
            Kind::Change => format!("Where \u{201c}{}\u{201d} mounts", self.name),
        }
    }

    /// The message under the title.
    #[must_use]
    pub fn message(&self) -> String {
        match self.kind {
            Kind::Mount if self.moved.is_some() => format!(
                "{} can't mount at its usual drive letter. Choose a letter; chonkfs remembers the choice.",
                self.path_words
            ),
            Kind::Mount => format!(
                "{} is new to chonkfs. Choose where it mounts; chonkfs remembers the choice.",
                self.path_words
            ),
            Kind::Change if self.mounted_now => {
                "chonkfs uses this from the next mount. It stays where it is until then.".to_owned()
            }
            Kind::Change => "chonkfs uses this from the next mount.".to_owned(),
        }
    }

    /// The confirm button's label.
    #[must_use]
    pub fn confirm_label(&self) -> &'static str {
        match (self.kind, self.is_submitted()) {
            (Kind::Mount, true) => "Mounting\u{2026}",
            (Kind::Mount, false) => "Mount",
            (Kind::Change, _) => "Save",
        }
    }

    /// A submitted Mount is waiting for the controller's answer: the field,
    /// Choose… and the toggle are off.
    #[must_use]
    pub fn is_submitted(&self) -> bool {
        matches!(self.phase, Phase::Submitted { .. })
    }

    /// The note under the field and whether it is an error: the reason the
    /// text isn't accepted, else the CLI's refusal of the last mount, else the
    /// hint.
    #[must_use]
    pub fn note(&self) -> (String, bool) {
        if self.on_letters() {
            return self.letter_note();
        }
        if let Err(why) = self.input() {
            return (input_words(&why).to_owned(), true);
        }
        match &self.refusal {
            Some(line) => (format!("Didn't mount: {line}"), true),
            None => (HINT.to_owned(), false),
        }
    }

    /// The note under the letter control and whether it is an error, most
    /// urgent first (D5'): no letter free; the chosen letter taken since; the
    /// CLI's refusal of the last mount; the saved letter that was taken and the
    /// one chonkfs picked; else the hint.
    fn letter_note(&self) -> (String, bool) {
        match self.letter {
            None => (NO_LETTER_NOTE.to_owned(), true),
            // Our own mount is in flight: the CLI mounts the letter before the
            // registry shows it, so a snapshot may say it is taken (not an error).
            Some(letter) if !self.is_submitted() && !self.letter_is_free(letter) => {
                (format!("{letter}: is in use now."), true)
            }
            Some(letter) => match (&self.refusal, self.moved) {
                (Some(line), _) => (format!("Didn't mount: {line}"), true),
                (None, Some((taken, picked))) if picked == letter => (
                    format!("{taken}: is in use now; chonkfs picked {picked}:."),
                    false,
                ),
                _ => (LETTER_HINT.to_owned(), false),
            },
        }
    }

    /// The confirm button can be used: the field says something acceptable (on
    /// drive letters: the chosen letter is free now) and no mount from this
    /// sheet is running.
    #[must_use]
    pub fn can_confirm(&self) -> bool {
        self.pending_location().is_some() && !self.is_submitted()
    }

    /// Sets the field to a folder the panel returned.
    pub fn choose_location(&mut self, folder: &Path) {
        self.location = tilde(folder, &self.home);
        self.refusal = None;
    }

    /// The field was edited: a refusal of an earlier try is no longer about
    /// what it says.
    pub fn edited(&mut self) {
        self.refusal = None;
    }

    /// The confirm: what to send, and whether the sheet closes now. A Mount
    /// stays open, submitted, until its outcome is seen ([`Self::follow`]).
    pub fn confirm(&mut self, now: Duration, progress: &Progress) -> Outcome {
        let Some(location) = self.pending_location() else {
            return Outcome::default();
        };
        if self.is_submitted() {
            return Outcome::default();
        }
        match self.kind {
            Kind::Mount => {
                self.refusal = None;
                self.phase = Phase::Submitted {
                    since: now,
                    seen_busy: false,
                    stale: match progress {
                        Progress::Failed(line) => Some(line.clone()),
                        _ => None,
                    },
                    locked_before: match progress {
                        Progress::Locked(serial) => Some(*serial),
                        _ => None,
                    },
                };
                Outcome {
                    actions: vec![Action::MountRemembering {
                        image: self.image.clone(),
                        open_after: self.open_after,
                        remember: Remember {
                            location,
                            mount_at_start: self.mount_at_start,
                        },
                    }],
                    close: false,
                }
            }
            Kind::Change => {
                let mut actions = Vec::new();
                if location != self.original.0 {
                    actions.push(Action::SetLocation(self.image.clone(), location));
                }
                if self.mount_at_start != self.original.1 {
                    actions.push(Action::SetMountAtStart(
                        self.image.clone(),
                        self.mount_at_start,
                    ));
                }
                Outcome {
                    actions,
                    close: true,
                }
            }
        }
    }

    /// The submitted Mount found the volume locked: what the unlock sheet
    /// that takes this one's place carries over, the location and Mount at
    /// start to remember and whether to open the volume.
    #[must_use]
    pub fn locked(&self, progress: &Progress) -> Option<(Remember, bool)> {
        let Phase::Submitted {
            seen_busy,
            locked_before,
            ..
        } = self.phase
        else {
            return None;
        };
        let Progress::Locked(serial) = *progress else {
            return None;
        };
        if !seen_busy && locked_before == Some(serial) {
            return None;
        }
        let remember = Remember {
            location: self.pending_location()?,
            mount_at_start: self.mount_at_start,
        };
        Some((remember, self.open_after))
    }

    /// Follows the mount a submit started: a refusal comes back to the field,
    /// a mounted image or an outcome the row reports closes the sheet. Returns
    /// whether it closes.
    pub fn follow(&mut self, now: Duration, progress: &Progress) -> bool {
        let Phase::Submitted {
            since,
            seen_busy,
            stale,
            ..
        } = &mut self.phase
        else {
            return false;
        };
        match progress {
            Progress::Mounted | Progress::Ended => true,
            Progress::Busy => {
                *seen_busy = true;
                false
            }
            Progress::Failed(line) if *seen_busy || stale.as_ref() != Some(line) => {
                self.refusal = Some(line.clone());
                self.phase = Phase::Editing;
                false
            }
            Progress::Failed(_) => false,
            Progress::Idle if *seen_busy => true,
            // A new outcome is taken over by the unlock sheet (`locked`); an
            // old one is not an answer.
            Progress::Idle | Progress::Locked(_) => {
                if now.saturating_sub(*since) >= SUBMIT_GRACE {
                    self.phase = Phase::Editing;
                }
                false
            }
        }
    }
}

// ---- drawing ---------------------------------------------------------------------------------

pub(super) const CHOOSE_OPTIONS: ButtonOptions<'static> = ButtonOptions {
    kind: ButtonKind::Secondary,
    small: false,
    icon: None,
};

/// The height of the body for `sheet`: the field with its note, then the
/// Mount at start line.
fn body_height(ui: &mut Ui<'_>, sheet: &Sheet, w: f32) -> f32 {
    let t = *ui.theme();
    let (note, _) = sheet.note();
    let spec = Spec::plain(&note, style(t.font_s, form_field::NOTE_LINE, t.fg_tertiary)).wrapped(w);
    let note_h = ui.painter().measure(&spec).1.max(form_field::NOTE_LINE);
    form_field::LABEL_LINE
        + form_field::GAP
        + FIELD_HEIGHT
        + form_field::GAP
        + note_h
        + START_GAP
        + START_HEIGHT
}

/// Draws `sheet` over the window and reports what it asked for. Call it every
/// frame the sheet is open; `progress` is what the image is doing.
pub fn draw(ui: &mut Ui<'_>, sheet: &mut Sheet, progress: &Progress) -> Outcome {
    let now = ui.time();
    let mut out = Outcome::default();
    if sheet.follow(now, progress) {
        out.close = true;
        return out;
    }
    let t = *ui.theme();
    let glass = DialogGlass::of(&t);
    let width = DialogWidth::Form;
    let body_w = width.px() - 48.0;
    let extra_h = body_height(ui, sheet, body_w) + MESSAGE_GAP;
    let (title, message, confirm) = (sheet.title(), sheet.message(), sheet.confirm_label());
    let enabled = sheet.can_confirm();
    let mut enter = false;
    let mut asks: Vec<Action> = Vec::new();

    let response = ui.dialog_with(
        "mount-sheet",
        &Dialog {
            title: &title,
            message: &message,
            extra_h,
            confirm,
            cancel: Cancel::Default,
        },
        &DialogOptions {
            width,
            scrim_blur: true,
            confirm_enabled: enabled,
        },
        &glass,
        |ui, x, y, w| {
            let off = sheet.is_submitted();
            ui.with_enabled(!off, |ui| {
                enter = body(ui, sheet, Rect::new(x, y + MESSAGE_GAP, w, 0.0), &mut asks);
            });
        },
    );
    if response.cancelled {
        out.close = true;
    } else if response.confirmed || (enter && sheet.can_confirm()) {
        let o = sheet.confirm(now, progress);
        asks.extend(o.actions);
        out.close = o.close;
    }
    out.actions = asks;
    out
}

/// The field's placeholder: the default's path and " (default)", whole, in
/// `width`. The path loses its middle and keeps its last component (step 11's
/// rule); when even that doesn't fit, the last component is cut at its end
/// with an ellipsis. " (default)" is always whole.
pub fn placeholder<H: Copy + PartialEq>(
    p: &mut lune_ui::paint::Painter<'_, H>,
    st: lune_ui::text::Style,
    path: &str,
    width: f32,
) -> String {
    const SUFFIX: &str = " (default)";
    let place = Place {
        prefix: String::new(),
        path: path.to_owned(),
        suffix: SUFFIX.to_owned(),
    };
    let wide =
        |p: &mut lune_ui::paint::Painter<'_, H>, text: &str| p.measure(&Spec::plain(text, st)).0;
    let fitted = fit_place(p, st, &place, width);
    if wide(p, &fitted) <= width {
        return fitted;
    }
    // The last component alone is too long: "…/" and as much of it as fits.
    let sep = separator_of(path);
    let last = path.rsplit(std::path::is_separator).next().unwrap_or(path);
    let chars: Vec<char> = last.chars().collect();
    for keep in (0..chars.len()).rev() {
        let head: String = chars[..keep].iter().collect();
        let line = format!("\u{2026}{sep}{}\u{2026}{SUFFIX}", head.trim_end());
        if wide(p, &line) <= width {
            return line;
        }
    }
    format!("\u{2026}{SUFFIX}")
}

/// The rows of the list under the letter control and the index of the one
/// selected: the free letters, plus the chosen letter as a row that can't be
/// picked when something else took it while the sheet was open (the control
/// still shows it, D5'). Nothing is selected when no letter is chosen.
fn letter_rows(sheet: &Sheet) -> (Vec<(char, bool)>, usize) {
    let mut rows: Vec<(char, bool)> = sheet
        .letter_options()
        .into_iter()
        .map(|l| (l, true))
        .collect();
    let Some(chosen) = sheet.chosen_letter() else {
        return (rows, 0);
    };
    if !rows.iter().any(|(l, _)| *l == chosen) {
        // The list's own order: `Z:` down to `D:`, then `B:` and `A:`.
        let order = mountpoint::free_letters(0);
        let rank = |l: char| order.iter().position(|o| *o == l).unwrap_or(usize::MAX);
        let at = rows
            .iter()
            .position(|(l, _)| rank(*l) > rank(chosen))
            .unwrap_or(rows.len());
        rows.insert(at, (chosen, false));
    }
    let selected = rows.iter().position(|(l, _)| *l == chosen).unwrap_or(0);
    (rows, selected)
}

/// The location row on drive letters (D4'): a combo showing the chosen letter
/// over the list of the free ones. Returns the row's height.
fn letter_row(
    ui: &mut Ui<'_>,
    sheet: &mut Sheet,
    at: Rect,
    note: (&str, bool),
    focus: &mut bool,
) -> f32 {
    let none_free = sheet.chosen_letter().is_none();
    let value = sheet
        .chosen_letter()
        .map_or_else(|| NO_LETTER_VALUE.to_owned(), |l| format!("{l}:"));
    // A sheet whose mount is running, or with nothing to choose, has no list.
    let mut open = sheet.letter_open && !none_free && !sheet.is_submitted();
    let mut anchor = None;
    let (note, is_error) = note;
    let field_h = ui.form_field(
        "location",
        at,
        &FormField {
            label: LABEL,
            hint: (!is_error).then_some(note),
            error: is_error.then_some(note),
            inline: false,
            control_size: (at.w, FIELD_HEIGHT),
        },
        |ui, rect| {
            let combo = ui.with_enabled(!none_free, |ui| {
                ui.combo("location-letter", rect, &value, &mut open, LABEL)
            });
            if std::mem::take(focus) {
                ui.request_focus(combo.id);
            }
            anchor = Some((combo.rect, combo.id));
            combo.id
        },
    );
    if open && let Some((rect, id)) = anchor {
        let (rows, selected) = letter_rows(sheet);
        let options: Vec<(String, bool)> = rows
            .iter()
            .map(|(letter, free)| (format!("{letter}:"), *free))
            .collect();
        let answer = ui.dropdown_with(
            "location-letters",
            rect,
            id,
            &options,
            selected,
            &DropdownOptions {
                max_rows: Some(LETTER_ROWS),
            },
        );
        if let Some(picked) = answer.picked {
            sheet.choose_letter(rows[picked].0);
            open = false;
        } else if answer.dismissed {
            open = false;
        }
    }
    sheet.letter_open = open;
    field_h
}

/// The body: the field with Choose…, the note, the Mount at start line.
/// Returns whether Enter was pressed in the field.
fn body(ui: &mut Ui<'_>, sheet: &mut Sheet, at: Rect, asks: &mut Vec<Action>) -> bool {
    let t = *ui.theme();
    let (note, is_error) = sheet.note();
    let mut entered = false;
    let mut focus = std::mem::take(&mut sheet.focus_field);

    let field_h = if sheet.on_letters() {
        letter_row(ui, sheet, at, (&note, is_error), &mut focus)
    } else {
        let choose_w = button_width_with(ui.painter(), CHOOSE, &CHOOSE_OPTIONS);
        let control_w = at.w - GAP - choose_w;
        let mut edited = false;

        // The placeholder says where the default puts the image; it loses its
        // middle before it is cut.
        let placeholder = placeholder(
            ui.painter(),
            style(t.font_base, 20.0, t.fg_tertiary),
            &sheet.default_path,
            (control_w - 2.0 * FIELD_INSET).max(0.0),
        );

        let hint = (!is_error).then_some(note.as_str());
        let error = is_error.then_some(note.as_str());
        let field_h = ui.form_field(
            "location",
            at,
            &FormField {
                label: LABEL,
                hint,
                error,
                inline: false,
                control_size: (control_w, FIELD_HEIGHT),
            },
            |ui, rect| {
                let resp = ui.text_field_with(
                    "location-text",
                    rect,
                    &mut sheet.location,
                    &FieldOptions {
                        placeholder: &placeholder,
                        error: is_error,
                        label: Some(LABEL),
                        ..FieldOptions::default()
                    },
                );
                entered = resp.submitted;
                edited = resp.response.changed;
                if focus {
                    ui.request_focus(resp.response.id);
                    focus = false;
                }
                resp.response.id
            },
        );
        if edited {
            sheet.edited();
        }
        let choose = Rect::new(
            at.x + at.w - choose_w,
            at.y + form_field::LABEL_LINE + form_field::GAP,
            choose_w,
            FIELD_HEIGHT,
        );
        if ui
            .button_with("choose", choose, CHOOSE, &CHOOSE_OPTIONS)
            .clicked
        {
            asks.push(Action::ChooseLocation);
        }
        field_h
    };

    // Mount at start: the words at the left, the toggle at the right.
    let y = at.y + field_h + START_GAP;
    let text_w = (at.w - TOGGLE.0 - 16.0).max(0.0);
    super::menubar::text(
        ui,
        "start-title",
        (at.x, y),
        text_w,
        START_TITLE,
        style(t.font_base, 20.0, t.fg_primary),
    );
    super::menubar::text(
        ui,
        "start-note",
        (at.x, y + 22.0),
        text_w,
        START_NOTE,
        style(t.font_s, 16.0, t.fg_tertiary),
    );
    let r = Rect::new(
        at.x + at.w - TOGGLE.0,
        y + (START_HEIGHT - TOGGLE.1) / 2.0,
        TOGGLE.0,
        TOGGLE.1,
    );
    let mut on = sheet.mount_at_start;
    if ui.toggle("start", r, &mut on, START_TITLE).changed {
        sheet.mount_at_start = on;
    }
    entered
}

#[cfg(test)]
mod tests {
    use lune_ui::access::{Node, Role, State};
    use lune_ui::input::{Key, NamedKey, PointerButton};
    use lune_ui::testing::UiHarness;

    use super::*;
    use crate::ui::fixtures::SheetFixture;
    use crate::ui::theme::THEME;

    const HOME: &str = "/Users/me";

    fn ctx(default_folder: Option<&Path>) -> Context<'_> {
        Context {
            home: Path::new(HOME),
            default_folder,
            target: TargetKind::Folders,
            letters_in_use: 0,
        }
    }

    fn new_sheet() -> Sheet {
        Sheet::mount(
            PathBuf::from("/Users/me/Downloads/Photos 2024.chonk"),
            &ctx(Some(Path::new("/Users/me/chonk"))),
        )
    }

    fn at(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn each_input_error_has_its_words_and_disables_the_confirm() {
        for (text, words) in [
            ("/a\nb", "A location can't hold a line break."),
            ("/a\0b", "A location can't hold a NUL character."),
            ("Mounts/photos", "Start the location with / or ~/."),
            ("/", "The root folder can't be a location."),
        ] {
            let mut s = new_sheet();
            text.clone_into(&mut s.location);
            assert_eq!(s.note(), (words.to_owned(), true), "{text:?}");
            assert!(!s.can_confirm(), "{text:?}");
            assert_eq!(s.confirm(at(0), &Progress::Idle), Outcome::default());
            assert!(!s.is_submitted());
        }
    }

    // only-on: windows: the sheet's Mac words (~/chonk, /Volumes); the Windows sheet takes drive letters (plan M3 steps 3-4)
    #[cfg(unix)]
    #[test]
    fn an_empty_field_is_the_default_and_its_placeholder_says_where() {
        let s = new_sheet();
        assert_eq!(s.input(), Ok(None));
        assert_eq!(
            s.note(),
            ("Leave it empty to use the default.".to_owned(), false)
        );
        assert!(s.can_confirm());
        assert_eq!(s.default_path, "~/chonk/Photos 2024");
        let s = Sheet::mount(PathBuf::from("/Users/me/Datasets.chonk"), &ctx(None));
        assert_eq!(s.default_path, "/Volumes/Datasets");
    }

    // ---- drive letters ----------------------------------------------------------------

    /// A context on drive letters with `taken` in use (a string of letters).
    fn lctx(taken: &str) -> Context<'static> {
        Context {
            home: Path::new(HOME),
            default_folder: None,
            target: TargetKind::DriveLetters,
            letters_in_use: letters(taken),
        }
    }

    fn letters(taken: &str) -> LettersInUse {
        taken
            .bytes()
            .fold(0, |set, l| set | 1 << (l.to_ascii_uppercase() - b'A'))
    }

    const IMAGE: &str = "C:/Users/me/Downloads/Photos 2024.chonk";

    fn letter_sheet(taken: &str) -> Sheet {
        Sheet::mount(PathBuf::from(IMAGE), &lctx(taken))
    }

    fn location_sent(o: &Outcome) -> Option<PathBuf> {
        match o.actions.as_slice() {
            [Action::MountRemembering { remember, .. }] => remember.location.clone(),
            [Action::SetLocation(_, location)] => location.clone(),
            other => panic!("not one location action: {other:?}"),
        }
    }

    #[test]
    fn a_new_image_on_letters_starts_at_the_nearest_free_letter_and_mount_stores_it() {
        let mut s = letter_sheet("CZ");
        assert!(s.on_letters());
        assert_eq!(s.chosen_letter(), Some('Y'));
        assert_eq!(s.letter_options().first(), Some(&'Y'));
        assert!(!s.letter_options().contains(&'Z') && !s.letter_options().contains(&'C'));
        assert_eq!(s.note(), (LETTER_HINT.to_owned(), false));
        assert!(s.can_confirm());
        let o = s.confirm(at(0), &Progress::Idle);
        assert_eq!(location_sent(&o), Some(PathBuf::from("Y:\\")));
        assert!(!o.close && s.is_submitted());
        match &o.actions[..] {
            [
                Action::MountRemembering {
                    open_after,
                    remember,
                    ..
                },
            ] => assert!(*open_after && !remember.mount_at_start),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn picking_a_letter_chooses_it_and_a_taken_one_is_ignored() {
        let mut s = letter_sheet("CZ");
        s.choose_letter('M');
        assert_eq!(s.chosen_letter(), Some('M'));
        s.choose_letter('Z');
        assert_eq!(s.chosen_letter(), Some('M'), "Z: is taken");
        s.choose_letter('A');
        assert_eq!(s.chosen_letter(), Some('A'), "a free A: is accepted");
        let o = s.confirm(at(0), &Progress::Idle);
        assert_eq!(location_sent(&o), Some(PathBuf::from("A:\\")));
    }

    #[test]
    fn a_chosen_letter_that_becomes_taken_is_an_error_and_is_not_swapped() {
        let mut s = letter_sheet("C");
        assert_eq!(s.chosen_letter(), Some('Z'));
        s.set_letters_in_use(letters("CZ"));
        assert_eq!(s.chosen_letter(), Some('Z'), "no silent switch");
        assert_eq!(s.note(), ("Z: is in use now.".to_owned(), true));
        assert!(!s.can_confirm());
        assert_eq!(s.confirm(at(0), &Progress::Idle), Outcome::default());
        assert!(!s.is_submitted());
        s.choose_letter('Y');
        assert!(s.can_confirm() && !s.note().1);
        // And it frees up again: the same letter is fine without a new pick.
        let mut s = letter_sheet("C");
        s.set_letters_in_use(letters("CZ"));
        s.set_letters_in_use(letters("C"));
        assert!(s.can_confirm());
    }

    #[test]
    fn with_only_a_and_b_free_the_sheet_starts_on_b_and_can_mount() {
        let mut s = letter_sheet("DEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(s.chosen_letter(), Some('B'), "A: and B: stay, C: never");
        assert_eq!(s.letter_options(), ['B', 'A']);
        assert_eq!(s.note(), (LETTER_HINT.to_owned(), false));
        assert!(s.can_confirm());
        assert_eq!(
            location_sent(&s.confirm(at(0), &Progress::Idle)),
            Some(PathBuf::from("B:\\"))
        );
    }

    #[test]
    fn with_no_free_letter_the_sheet_says_so_and_cannot_mount_until_one_frees() {
        let mut s = letter_sheet("ABCDEFGHIJKLMNOPQRSTUVWXYZ");
        assert_eq!(s.chosen_letter(), None);
        assert_eq!(s.letter_options(), Vec::<char>::new());
        assert_eq!(s.note(), (NO_LETTER_NOTE.to_owned(), true));
        assert!(!s.can_confirm());
        assert_eq!(s.confirm(at(0), &Progress::Idle), Outcome::default());
        s.set_letters_in_use(letters("ABCDEFGHIJKLMNOPQRSTUVWXZ"));
        assert_eq!(s.chosen_letter(), Some('Y'), "a letter freed up");
        assert!(s.can_confirm());
    }

    #[test]
    fn the_sheets_own_mount_is_not_reported_as_taken_while_it_runs() {
        let mut s = letter_sheet("");
        assert_eq!(s.chosen_letter(), Some('Z'));
        let _ = s.confirm(at(0), &Progress::Idle);
        assert!(s.is_submitted());
        // The CLI mounted Z: before the registry shows it: the snapshot says taken.
        s.set_letters_in_use(letters("Z"));
        assert_eq!(s.note(), (LETTER_HINT.to_owned(), false));
    }

    #[test]
    fn a_known_image_whose_letter_is_taken_opens_with_the_note_and_the_suggestion() {
        let mut s = Sheet::letter_taken(PathBuf::from(IMAGE), 'Y', true, false, &lctx("CYZ"));
        assert_eq!(s.chosen_letter(), Some('X'));
        assert_eq!(
            s.note(),
            ("Y: is in use now; chonkfs picked X:.".to_owned(), false)
        );
        assert!(
            s.message().contains("usual drive letter"),
            "{}",
            s.message()
        );
        assert!(
            !s.letter_options().contains(&'Y'),
            "the taken one isn't offered"
        );
        // Mount keeps Mount at start, doesn't open, and confirms the letter.
        let o = s.confirm(at(0), &Progress::Idle);
        match &o.actions[..] {
            [
                Action::MountRemembering {
                    open_after,
                    remember,
                    ..
                },
            ] => {
                assert!(!open_after);
                assert!(remember.mount_at_start);
                assert_eq!(remember.location, Some(PathBuf::from("X:\\")));
            }
            other => panic!("{other:?}"),
        }
        // Picking another letter drops the note.
        let mut s = Sheet::letter_taken(PathBuf::from(IMAGE), 'Y', false, true, &lctx("CYZ"));
        s.choose_letter('W');
        assert_eq!(s.note(), (LETTER_HINT.to_owned(), false));
    }

    #[test]
    fn a_refusal_of_a_letter_mount_comes_back_under_the_control() {
        let mut s = letter_sheet("C");
        s.confirm(at(0), &Progress::Idle);
        assert!(!s.follow(
            at(1),
            &Progress::Failed("drive Z: is already in use".into())
        ));
        assert_eq!(
            s.note(),
            ("Didn't mount: drive Z: is already in use".to_owned(), true)
        );
        s.choose_letter('Y');
        assert!(!s.note().1, "a new pick clears it");
    }

    #[test]
    fn change_on_letters_keeps_a_free_saved_letter_and_sends_only_what_changed() {
        let change = |saved: Option<&str>, mounted_now: bool, taken: &str| {
            Sheet::change(
                PathBuf::from(IMAGE),
                saved.map(Path::new),
                false,
                mounted_now,
                &lctx(taken),
            )
        };
        // Free saved letter, nothing touched: nothing to save.
        let mut s = change(Some("Y:\\"), false, "C");
        assert_eq!(s.chosen_letter(), Some('Y'));
        let o = s.confirm(at(0), &Progress::Idle);
        assert!(o.actions.is_empty() && o.close, "{o:?}");
        // Picked another: SetLocation with it.
        let mut s = change(Some("Y:\\"), false, "C");
        s.choose_letter('K');
        assert_eq!(
            location_sent(&s.confirm(at(0), &Progress::Idle)),
            Some(PathBuf::from("K:\\"))
        );
        // No saved letter: the suggestion is only shown until one is picked.
        let mut s = change(None, false, "C");
        assert_eq!(s.chosen_letter(), Some('Z'));
        assert!(s.confirm(at(0), &Progress::Idle).actions.is_empty());
        let mut s = change(None, false, "C");
        s.choose_letter('Z');
        assert_eq!(
            location_sent(&s.confirm(at(0), &Progress::Idle)),
            Some(PathBuf::from("Z:\\"))
        );
    }

    #[test]
    fn change_on_letters_for_a_mounted_image_keeps_its_own_letter() {
        // Y: is in use because this image is mounted there.
        let mut s = Sheet::change(
            PathBuf::from(IMAGE),
            Some(Path::new("Y:\\")),
            false,
            true,
            &lctx("CY"),
        );
        assert_eq!(s.chosen_letter(), Some('Y'));
        assert!(s.can_confirm() && !s.note().1);
        assert!(s.letter_options().contains(&'Y'), "it can go back to it");
        s.choose_letter('K');
        s.choose_letter('Y');
        assert_eq!(s.chosen_letter(), Some('Y'));
    }

    #[test]
    fn change_on_letters_with_a_taken_saved_letter_says_so_and_saves_the_suggestion() {
        let mut s = Sheet::change(
            PathBuf::from(IMAGE),
            Some(Path::new("Y:\\")),
            false,
            false,
            &lctx("CYZ"),
        );
        assert_eq!(s.chosen_letter(), Some('X'));
        assert_eq!(
            s.note(),
            ("Y: is in use now; chonkfs picked X:.".to_owned(), false)
        );
        assert_eq!(
            location_sent(&s.confirm(at(0), &Progress::Idle)),
            Some(PathBuf::from("X:\\"))
        );
    }

    #[test]
    fn a_folder_saved_on_letters_is_kept_unless_a_letter_is_picked() {
        let mut s = Sheet::change(
            PathBuf::from(IMAGE),
            Some(Path::new("/mnt/old")),
            false,
            false,
            &lctx("C"),
        );
        assert!(s.confirm(at(0), &Progress::Idle).actions.is_empty());
    }

    #[test]
    fn a_refusal_comes_back_to_the_field_and_an_edit_clears_it() {
        let mut s = new_sheet();
        s.confirm(at(0), &Progress::Idle);
        assert!(s.is_submitted() && !s.can_confirm());
        assert!(!s.follow(at(1), &Progress::Failed("not empty".into())));
        assert!(!s.is_submitted());
        assert_eq!(s.note(), ("Didn't mount: not empty".to_owned(), true));
        assert!(s.can_confirm(), "Mount can be pressed again");
        s.edited();
        assert!(!s.note().1);
    }

    #[test]
    fn mount_sends_the_parsed_location_and_the_toggle_and_stays_open() {
        let mut s = new_sheet();
        s.location = "~/Mounts/photos".to_owned();
        s.mount_at_start = true;
        let o = s.confirm(at(0), &Progress::Idle);
        assert!(!o.close);
        let want = Action::MountRemembering {
            image: PathBuf::from("/Users/me/Downloads/Photos 2024.chonk"),
            open_after: true,
            remember: Remember {
                location: Some(PathBuf::from("/Users/me/Mounts/photos")),
                mount_at_start: true,
            },
        };
        assert_eq!(o.actions, std::slice::from_ref(&want));
        assert_eq!(
            want.command(),
            Some(crate::controller::Command::Mount {
                image: PathBuf::from("/Users/me/Downloads/Photos 2024.chonk"),
                open_after: true,
                remember: Some(Remember {
                    location: Some(PathBuf::from("/Users/me/Mounts/photos")),
                    mount_at_start: true,
                }),
            })
        );
        assert_eq!(s.confirm_label(), "Mounting\u{2026}");
        // A second confirm while it runs sends nothing.
        assert_eq!(s.confirm(at(1), &Progress::Busy), Outcome::default());
    }

    #[test]
    fn the_sheet_follows_its_mount_to_the_end() {
        let submit = || {
            let mut s = new_sheet();
            s.confirm(at(0), &Progress::Idle);
            s
        };
        assert!(submit().follow(at(1), &Progress::Mounted));
        assert!(submit().follow(at(1), &Progress::Ended));
        let mut s = submit();
        assert!(!s.follow(at(1), &Progress::Busy));
        assert!(s.follow(at(2), &Progress::Idle), "busy, then nothing: done");
        // Nothing seen yet: wait, then let the user try again.
        let mut s = submit();
        assert!(!s.follow(at(1), &Progress::Idle));
        assert!(s.is_submitted());
        assert!(!s.follow(at(6), &Progress::Idle));
        assert!(!s.is_submitted());
        // A failure the row already showed at the submit is not the answer.
        let mut s = Sheet::mount(PathBuf::from("/Users/me/x.chonk"), &ctx(None));
        s.confirm(at(0), &Progress::Failed("old".into()));
        assert!(!s.follow(at(1), &Progress::Failed("old".into())));
        assert!(s.is_submitted());
        assert!(!s.follow(at(2), &Progress::Failed("new".into())));
        assert_eq!(s.note().0, "Didn't mount: new");
    }

    #[test]
    fn save_sends_the_location_and_the_toggle_only_when_they_changed() {
        let image = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        let backup = PathBuf::from("/Users/me/Mounts/backup");
        let change = || Sheet::change(image.clone(), Some(&backup), true, false, &ctx(None));
        let s = change();
        assert_eq!(s.location, "~/Mounts/backup");
        assert_eq!(s.confirm_label(), "Save");
        let o = {
            let mut s = change();
            s.confirm(at(0), &Progress::Idle)
        };
        assert_eq!(
            o,
            Outcome {
                actions: vec![],
                close: true
            },
            "nothing changed"
        );
        let mut s = change();
        s.location.clear();
        s.mount_at_start = false;
        assert_eq!(
            s.confirm(at(0), &Progress::Idle),
            Outcome {
                actions: vec![
                    Action::SetLocation(image.clone(), None),
                    Action::SetMountAtStart(image.clone(), false),
                ],
                close: true,
            }
        );
        let mut s = change();
        s.location = "/Volumes/else".to_owned();
        assert_eq!(
            s.confirm(at(0), &Progress::Idle).actions,
            [Action::SetLocation(
                image,
                Some(PathBuf::from("/Volumes/else"))
            )]
        );
    }

    #[test]
    fn the_words_of_the_title_and_message() {
        let s = new_sheet();
        assert_eq!(s.title(), "Mount \u{201c}Photos 2024\u{201d}");
        assert_eq!(
            s.message(),
            "~/Downloads/Photos 2024.chonk is new to chonkfs. Choose where it mounts; chonkfs remembers the choice."
        );
        let image = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        let mut s = Sheet::change(image, None, false, false, &ctx(None));
        assert_eq!(s.title(), "Where \u{201c}Old laptop backup\u{201d} mounts");
        assert_eq!(s.message(), "chonkfs uses this from the next mount.");
        s.mounted_now = true;
        assert_eq!(
            s.message(),
            "chonkfs uses this from the next mount. It stays where it is until then."
        );
    }

    #[test]
    fn a_folder_from_the_panel_fills_the_field_and_clears_the_refusal() {
        let mut s = new_sheet();
        s.confirm(at(0), &Progress::Idle);
        s.follow(at(1), &Progress::Failed("x".into()));
        s.choose_location(Path::new("/Users/me/Mounts/photos"));
        assert_eq!(s.location, "~/Mounts/photos");
        assert!(!s.note().1);
        s.choose_location(Path::new("/Volumes/else"));
        assert_eq!(s.location, "/Volumes/else");
    }

    // only-on: windows: the sheet's Mac words (~/chonk, /Volumes); the Windows sheet takes drive letters (plan M3 steps 3-4)
    #[cfg(unix)]
    #[test]
    fn a_long_placeholder_loses_its_middle_then_its_end_and_keeps_default_whole() {
        let mut text = crate::ui::fonts::text_cache();
        let win = Rect::new(0.0, 0.0, 4096.0, 4096.0);
        let mut p = lune_ui::paint::Painter::<()>::new(2.0, win, &mut text, None, THEME);
        let st = style(THEME.font_base, 20.0, THEME.fg_tertiary);
        let choose = button_width_with(&mut p, CHOOSE, &CHOOSE_OPTIONS);
        let width = 552.0 - GAP - choose - 2.0 * FIELD_INSET;
        let wide =
            |p: &mut lune_ui::paint::Painter<'_, ()>, t: &str| p.measure(&Spec::plain(t, st)).0;
        // S6: the last folder is itself longer than the field.
        let long = SheetFixture::NoDefault.sheet().default_path;
        let got = placeholder(&mut p, st, &long, width);
        assert!(got.ends_with(" (default)"), "{got}");
        assert!(got.contains('\u{2026}'), "{got}");
        assert!(
            wide(&mut p, &got) <= width,
            "{got} is {}",
            wide(&mut p, &got)
        );
        // A short one is left alone; a long path with a short end loses its middle.
        assert_eq!(
            placeholder(&mut p, st, "~/chonk/Photos 2024", width),
            "~/chonk/Photos 2024 (default)"
        );
        let deep = "/Users/me/Documents/Projects/Clients/2019/Archive/Scans/Originals before the restoration/Mount here";
        let got = placeholder(&mut p, st, deep, width);
        assert!(
            got.ends_with("/Mount here (default)") && got.contains("/\u{2026}/"),
            "{got}"
        );
        assert!(wide(&mut p, &got) <= width);
    }

    // ---- the drawn sheet (headless frame loop) ----

    struct Rig {
        h: UiHarness,
        sheet: Sheet,
        progress: Progress,
        closed: bool,
    }

    impl Rig {
        fn new(sheet: Sheet) -> Self {
            let mut h = UiHarness::new((900.0, 580.0));
            h.theme = THEME;
            Self {
                h,
                sheet,
                progress: Progress::Idle,
                closed: false,
            }
        }

        fn frame(&mut self, ms: u64) -> (Outcome, Vec<Node>) {
            self.h.at_ms(ms);
            let (sheet, progress) = (&mut self.sheet, &self.progress);
            let mut out = Outcome::default();
            let (_, f) = self.h.frame(|ui| out = draw(ui, sheet, progress));
            self.closed |= out.close;
            (out, f.tree.nodes.clone())
        }

        fn settle(&mut self) -> Vec<Node> {
            let mut nodes = Vec::new();
            for ms in [0, 100, 200, 400, 800] {
                nodes = self.frame(ms).1;
            }
            nodes
        }

        fn click(&mut self, role: Role, name: &str) -> Outcome {
            let nodes = self.settle();
            let b = nodes
                .iter()
                .find(|n| n.role == role && n.name == name)
                .unwrap_or_else(|| panic!("no {role:?} {name:?}"))
                .bounds;
            self.h.input.pointer_to(b.x + b.w / 2.0, b.y + b.h / 2.0);
            self.frame(900);
            self.h.input.click(PointerButton::Primary);
            self.frame(1000).0
        }
    }

    fn disabled(nodes: &[Node], role: Role, name: &str) -> bool {
        nodes
            .iter()
            .find(|n| n.role == role && n.name == name)
            .unwrap_or_else(|| panic!("no {role:?} {name:?}"))
            .states
            .contains(State::Disabled)
    }

    #[test]
    fn mounting_turns_the_field_choose_and_the_toggle_off_and_the_confirm_reads_mounting() {
        let mut r = Rig::new(SheetFixture::Mounting.sheet());
        let nodes = r.settle();
        assert!(
            nodes
                .iter()
                .any(|n| n.role == Role::Button && n.name == "Mounting\u{2026}")
        );
        assert!(disabled(&nodes, Role::Button, "Mounting\u{2026}"));
        assert!(disabled(&nodes, Role::Button, CHOOSE));
        assert!(disabled(&nodes, Role::Switch, START_TITLE));
        let field: Vec<&Node> = nodes
            .iter()
            .filter(|n| n.name == LABEL && n.role != Role::Group)
            .collect();
        assert!(!field.is_empty(), "the field has a node");
        assert!(field.iter().all(|n| n.states.contains(State::Disabled)));
        assert!(!disabled(&nodes, Role::Button, "Cancel"), "Cancel stays");
        // Cancel closes the sheet; the mount goes on without it.
        r.click(Role::Button, "Cancel");
        assert!(r.closed);
    }

    #[test]
    fn typing_enter_choose_and_the_toggle_work() {
        let mut r = Rig::new(new_sheet());
        r.settle();
        // The field has the focus when the sheet opens.
        for c in ["~", "/", "x"] {
            r.h.input.key_down(Key::Character(c.to_owned()), Some(c));
            r.frame(900);
        }
        assert_eq!(r.sheet.location, "~/x");
        r.h.input.key_down(Key::Named(NamedKey::Enter), None);
        let (out, _) = r.frame(1000);
        assert_eq!(out.actions.len(), 1, "{out:?}");
        assert!(r.sheet.is_submitted());

        let mut r = Rig::new(new_sheet());
        assert_eq!(
            r.click(Role::Button, CHOOSE).actions,
            [Action::ChooseLocation]
        );
        let mut r = Rig::new(new_sheet());
        r.click(Role::Switch, START_TITLE);
        assert!(r.sheet.mount_at_start);
        let mut r = Rig::new(new_sheet());
        r.click(Role::Button, "Cancel");
        assert!(r.closed);
        let mut r = Rig::new(new_sheet());
        let out = r.click(Role::Button, "Mount");
        assert!(matches!(out.actions[..], [Action::MountRemembering { .. }]));
    }

    #[test]
    fn a_bad_location_disables_mount_and_a_refused_one_shows_its_line() {
        let mut r = Rig::new(SheetFixture::InputError.sheet());
        let nodes = r.settle();
        assert!(disabled(&nodes, Role::Button, "Mount"));
        let mut r = Rig::new(SheetFixture::Refused.sheet());
        r.progress = Progress::Failed("mount point /Users/me/chonk/Music is not empty".into());
        let nodes = r.settle();
        assert!(!disabled(&nodes, Role::Button, "Mount"));
        assert!(!r.sheet.is_submitted());
        assert_eq!(
            r.sheet.note().0,
            "Didn't mount: mount point /Users/me/chonk/Music is not empty"
        );
    }

    // ---- the drawn drop-down (drive letters) -------------------------------------------

    use lune_ui::access::Action as Access;

    fn combo(nodes: &[Node]) -> &Node {
        let all: Vec<&Node> = nodes.iter().filter(|n| n.role == Role::ComboBox).collect();
        assert_eq!(all.len(), 1, "exactly one combo: {all:?}");
        all[0]
    }

    fn items(nodes: &[Node]) -> Vec<&Node> {
        nodes.iter().filter(|n| n.role == Role::ListItem).collect()
    }

    fn press(r: &mut Rig, key: NamedKey, ms: u64) -> Outcome {
        r.h.input.key_down(Key::Named(key), None);
        r.frame(ms).0
    }

    #[test]
    fn closed_the_letter_row_is_one_combo_with_the_chosen_letter_and_no_choose_button() {
        let mut r = Rig::new(letter_sheet("C"));
        let nodes = r.settle();
        let c = combo(&nodes);
        assert_eq!(c.name, LABEL);
        assert_eq!(c.value, Some(lune_ui::access::Value::Text("Z:".into())));
        assert!(c.states.contains(State::Focusable) && !c.states.contains(State::Expanded));
        assert!(!c.states.contains(State::Disabled));
        assert!(c.actions.contains(Access::Expand) && c.actions.contains(Access::Default));
        assert!(items(&nodes).is_empty(), "the list is closed");
        assert!(
            !nodes.iter().any(|n| n.name == CHOOSE),
            "no Choose\u{2026} button on letters"
        );
        assert!(
            !nodes.iter().any(|n| n.role == Role::TextInput),
            "no text field either"
        );
        // Mount, Cancel and the toggle are there as before.
        assert!(!disabled(&nodes, Role::Button, "Mount"));
        assert!(
            nodes
                .iter()
                .any(|n| n.role == Role::Switch && n.name == START_TITLE)
        );
    }

    #[test]
    fn a_click_opens_the_list_of_free_letters_with_the_chosen_one_selected() {
        let mut r = Rig::new(letter_sheet("CY"));
        r.click(Role::ComboBox, LABEL);
        assert!(r.sheet.letter_open);
        let nodes = r.settle();
        assert!(combo(&nodes).states.contains(State::Expanded));
        assert!(
            nodes
                .iter()
                .any(|n| n.role == Role::List && n.name == LABEL),
            "a list named for the combo"
        );
        let rows = items(&nodes);
        let names: Vec<&str> = rows.iter().map(|n| n.name.as_str()).collect();
        let free: Vec<String> = r
            .sheet
            .letter_options()
            .iter()
            .map(|l| format!("{l}:"))
            .collect();
        assert_eq!(names, free.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(
            !names.contains(&"Y:") && !names.contains(&"C:"),
            "taken ones aren't offered"
        );
        assert_eq!(names.first(), Some(&"Z:"));
        let selected: Vec<&str> = rows
            .iter()
            .filter(|n| n.states.contains(State::Selected))
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(selected, ["Z:"]);
    }

    #[test]
    fn picking_a_row_chooses_that_letter_closes_the_list_and_mount_sends_it() {
        let mut r = Rig::new(letter_sheet("C"));
        r.click(Role::ComboBox, LABEL);
        r.click(Role::ListItem, "W:");
        assert_eq!(r.sheet.chosen_letter(), Some('W'));
        assert!(!r.sheet.letter_open, "closed by the pick");
        let nodes = r.settle();
        assert_eq!(
            combo(&nodes).value,
            Some(lune_ui::access::Value::Text("W:".into()))
        );
        assert!(items(&nodes).is_empty());
        let out = r.click(Role::Button, "Mount");
        assert_eq!(location_sent(&out), Some(PathBuf::from("W:\\")));
    }

    #[test]
    fn the_keyboard_opens_the_list_and_down_then_enter_picks_the_next_free_letter() {
        let mut r = Rig::new(letter_sheet("CY"));
        r.settle();
        // The combo has the focus when the sheet opens; Enter opens it and
        // does not confirm the sheet.
        let out = press(&mut r, NamedKey::Enter, 900);
        assert!(out.actions.is_empty() && !out.close, "{out:?}");
        assert!(r.sheet.letter_open, "Enter opened the list");
        assert!(!r.sheet.is_submitted());
        r.h.input.key_up(Key::Named(NamedKey::Enter));
        r.frame(950);
        // Down moves the highlight from Z: to X: (Y: is taken); Enter picks it.
        press(&mut r, NamedKey::ArrowDown, 1000);
        r.h.input.key_up(Key::Named(NamedKey::ArrowDown));
        r.frame(1050);
        let out = press(&mut r, NamedKey::Enter, 1100);
        assert!(
            out.actions.is_empty() && !out.close,
            "the pick isn't a confirm: {out:?}"
        );
        assert_eq!(r.sheet.chosen_letter(), Some('X'));
        assert!(!r.sheet.letter_open && !r.sheet.is_submitted());
    }

    #[test]
    fn space_and_down_open_the_list_too() {
        for key in [NamedKey::Space, NamedKey::ArrowDown] {
            let mut r = Rig::new(letter_sheet("C"));
            r.settle();
            let out = press(&mut r, key, 900);
            assert!(out.actions.is_empty() && !out.close, "{key:?}: {out:?}");
            assert!(r.sheet.letter_open, "{key:?} opened the list");
        }
    }

    #[test]
    fn escape_closes_the_list_without_a_change_and_does_not_cancel_the_sheet() {
        let mut r = Rig::new(letter_sheet("C"));
        r.click(Role::ComboBox, LABEL);
        r.settle();
        assert!(r.sheet.letter_open);
        let out = press(&mut r, NamedKey::Escape, 1500);
        assert!(
            !out.close && out.actions.is_empty(),
            "the dialog stayed: {out:?}"
        );
        r.h.input.key_up(Key::Named(NamedKey::Escape));
        r.frame(1550);
        assert!(!r.sheet.letter_open, "the list closed");
        assert_eq!(r.sheet.chosen_letter(), Some('Z'), "no change");
        assert!(!r.closed);
        // A second Escape, with the list closed, cancels the sheet as before.
        let out = press(&mut r, NamedKey::Escape, 1600);
        assert!(
            out.close || r.closed,
            "Escape on the closed sheet cancels it"
        );
    }

    #[test]
    fn a_press_outside_the_list_closes_it_without_a_change() {
        let mut r = Rig::new(letter_sheet("C"));
        r.click(Role::ComboBox, LABEL);
        r.settle();
        r.h.input.pointer_to(5.0, 5.0);
        r.frame(2000);
        r.h.input.click(PointerButton::Primary);
        r.frame(2100);
        r.frame(2200);
        assert!(!r.sheet.letter_open);
        assert_eq!(r.sheet.chosen_letter(), Some('Z'));
    }

    #[test]
    fn with_no_free_letter_the_combo_is_disabled_and_shows_its_words_and_cannot_open() {
        let mut r = Rig::new(letter_sheet("ABCDEFGHIJKLMNOPQRSTUVWXYZ"));
        let nodes = r.settle();
        let c = combo(&nodes);
        assert!(c.states.contains(State::Disabled));
        assert_eq!(
            c.value,
            Some(lune_ui::access::Value::Text(NO_LETTER_VALUE.into()))
        );
        assert!(disabled(&nodes, Role::Button, "Mount"));
        r.sheet.letter_open = true;
        let nodes = r.settle();
        assert!(
            items(&nodes).is_empty() && !r.sheet.letter_open,
            "nothing to open"
        );
        let out = press(&mut r, NamedKey::Enter, 2000);
        assert!(out.actions.is_empty(), "{out:?}");
    }

    #[test]
    fn a_chosen_letter_that_became_taken_shows_in_the_combo_with_its_error_and_a_row_that_cannot_be_picked()
     {
        let mut r = Rig::new(letter_sheet("C"));
        r.sheet.set_letters_in_use(letters("CZ"));
        let nodes = r.settle();
        assert_eq!(
            combo(&nodes).value,
            Some(lune_ui::access::Value::Text("Z:".into()))
        );
        assert!(disabled(&nodes, Role::Button, "Mount"));
        assert_eq!(r.sheet.note(), ("Z: is in use now.".to_owned(), true));
        r.sheet.letter_open = true;
        let nodes = r.settle();
        let rows = items(&nodes);
        let z = rows
            .iter()
            .find(|n| n.name == "Z:")
            .expect("the chosen row");
        assert!(z.states.contains(State::Disabled) && z.states.contains(State::Selected));
        assert_eq!(
            rows.first().map(|n| n.name.as_str()),
            Some("Z:"),
            "in its place"
        );
        assert!(
            rows.iter()
                .filter(|n| n.name != "Z:")
                .all(|n| !n.states.contains(State::Disabled))
        );
    }

    #[test]
    fn the_folder_sheet_is_unchanged_it_has_a_text_field_and_choose_and_no_combo() {
        let mut r = Rig::new(new_sheet());
        let nodes = r.settle();
        assert!(!nodes.iter().any(|n| n.role == Role::ComboBox));
        assert!(
            nodes
                .iter()
                .any(|n| n.role == Role::Button && n.name == CHOOSE)
        );
    }

    #[test]
    fn the_letter_fixtures_are_the_states_they_are_named_for() {
        use SheetFixture as F;
        let sheet = |f: F| {
            let mut s = f.sheet();
            s.set_letters_in_use(f.snapshot().letters_in_use);
            s
        };
        assert_eq!(sheet(F::LettersNew).chosen_letter(), Some('Z'));
        assert!(!sheet(F::LettersNew).letter_open);
        let open = sheet(F::LettersOpen);
        assert!(
            open.letter_open && open.letter_options().len() <= 8,
            "{:?}",
            open.letter_options()
        );
        let scroll = sheet(F::LettersScroll);
        assert!(scroll.letter_open && scroll.letter_options().len() > 8);
        assert!(
            sheet(F::LettersTaken)
                .note()
                .0
                .starts_with("Y: is in use now; chonkfs picked Z:")
        );
        let late = sheet(F::LettersBecameTaken);
        assert_eq!(
            (late.chosen_letter(), late.note().1, late.can_confirm()),
            (Some('Z'), true, false)
        );
        let none = sheet(F::LettersNone);
        assert_eq!((none.chosen_letter(), none.can_confirm()), (None, false));
        assert_eq!(F::for_target(TargetKind::Folders), F::ALL.to_vec());
        assert_eq!(
            F::for_target(TargetKind::DriveLetters).len(),
            F::ALL.len() + 6
        );
    }
}
