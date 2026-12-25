//! The unlock sheet: what opens a locked volume, and the word the App wants
//! before it mounts one that was encrypted and isn't any more (D4).
//!
//! It also holds the pieces the conversion sheet shares with it: the way
//! chooser ([`WayPicker`]), the note and the tick line.
//!
//! The CLI's own lines name command-line options, so what the sheet says about
//! a refusal is the App's own words, chosen from the [`Lock`].

use std::fmt;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lune_ui::access::{Node, Role};
use lune_ui::paint::Rect;
use lune_ui::text::{Spec, Style};
use lune_ui::ui::Ui;
use lune_ui::widgets::button::button_width_with;
use lune_ui::widgets::dialog::{Cancel, Dialog, DialogGlass, DialogOptions, DialogWidth};
use lune_ui::widgets::field::FieldOptions;
use lune_ui::widgets::form_field;
use lune_ui::widgets::radio_group::{ROW_HEIGHT, RadioOption};

use super::images::{Item, tilde};
use super::menubar::style;
use super::sheet::{CHOOSE, CHOOSE_OPTIONS, FIELD_HEIGHT, GAP, MESSAGE_GAP, Outcome, START_GAP};
use super::window::Action;
use crate::controller::{Command, Remember};
use crate::model::{Lock, Locked, RowState, Secret, UnlockInfo, Way, WayKind};
use crate::platform::profile::Words;

/// Between the radios and what belongs to the chosen one.
const RADIO_GAP: f32 = 8.0;
/// Between two tick lines.
pub(super) const TICK_GAP: f32 = 8.0;
/// A tick line without its note: the box and its label.
const TICK_LINE: f32 = 20.0;
/// Where a tick's label starts, and so its note.
const TICK_INDENT: f32 = 24.0;
/// The radio rows' own left padding: the group starts this far left, so its
/// circles line up with the field and the boxes.
const RADIO_INSET: f32 = 8.0;
/// How long a submitted Unlock waits for the controller to show it before the
/// sheet lets the user try again.
const SUBMIT_GRACE: Duration = Duration::from_secs(5);

/// The code field's placeholder: eight groups of four.
pub(super) const CODE_PLACEHOLDER: &str = "XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX";
const KEY_FILE_LABEL: &str = "Key file";
const CODE_LABEL: &str = "Recovery code";
const KEY_FILE_PLACEHOLDER: &str = "Choose the key file";
const CODE_HINT: &str = "Capitals, spaces and dashes don't matter.";
const WRONG_KEY_FILE: &str = "This key file doesn't open this volume.";
const WRONG_CODE: &str = "This code doesn't open this volume. Check each character.";
const UNREADABLE_KEY_FILE: &str = "chonkfs can't read this key file. Is its disk connected?";
const CANCELLED: &str = "The request was cancelled or timed out. Nothing was unlocked.";
const KEEP_TITLE: &str = "Remember where the key file is";
pub(super) const KEEP_NOTE: &str =
    "chonkfs keeps its location, not the key. Mount at start needs this or a saved key.";

/// The title and note of the "save a key" tick.
#[must_use]
pub(super) fn save_words(words: &Words) -> (String, String) {
    (
        format!("Save a key on {}", words.computer),
        format!(
            "Keep the key file or recovery code too. Asks for {} each time.",
            words.asks_with
        ),
    )
}

/// The title of the tick that remembers the key file's place.
pub(super) const KEEP: &str = KEEP_TITLE;

/// A typed path made whole: `~/` is the home folder, and only an absolute path
/// is one.
#[must_use]
pub(super) fn typed_path(text: &str, home: &Path) -> Option<PathBuf> {
    let text = text.trim();
    let path = match text.strip_prefix("~/") {
        Some(rest) if !home.as_os_str().is_empty() => home.join(rest),
        _ => PathBuf::from(text),
    };
    path.is_absolute().then_some(path)
}

// ---- pieces ----------------------------------------------------------------------------------

/// The colour a note is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ink {
    /// A hint.
    Hint,
    /// Something to read, not a problem.
    Plain,
    /// Something to think about.
    Warn,
    /// Something that didn't work.
    Err,
}

/// The height `text` takes as a note `width` wide.
pub(super) fn note_height(ui: &mut Ui<'_>, text: &str, width: f32) -> f32 {
    let t = *ui.theme();
    let spec = Spec::plain(text, note_style(ui, Ink::Hint, t.font_s)).wrapped(width);
    ui.painter().measure(&spec).1.max(form_field::NOTE_LINE)
}

fn note_style(ui: &Ui<'_>, ink: Ink, size: f32) -> Style {
    let t = ui.theme();
    let color = match ink {
        Ink::Hint => t.fg_tertiary,
        Ink::Plain => t.fg_secondary,
        Ink::Warn => t.warn,
        Ink::Err => t.err,
    };
    style(size, form_field::NOTE_LINE, color)
}

/// A note at `at`, `width` wide, with its accessible node; returns its height.
pub(super) fn note(
    ui: &mut Ui<'_>,
    key: impl Hash,
    at: (f32, f32),
    width: f32,
    text: &str,
    ink: Ink,
) -> f32 {
    let size = ui.theme().font_s;
    let spec = Spec::plain(text, note_style(ui, ink, size)).wrapped(width);
    let h = ui.painter().measure(&spec).1.max(form_field::NOTE_LINE);
    ui.painter().text(&spec, at.0, at.1);
    let id = ui.id(key);
    ui.node(Node::new(
        id,
        Role::StaticText,
        text,
        Rect::new(at.0, at.1, width, h),
    ));
    h
}

/// The height of a tick line `width` wide, with or without a note.
pub(super) fn tick_height(ui: &mut Ui<'_>, text: Option<&str>, width: f32) -> f32 {
    TICK_LINE + text.map_or(0.0, |text| note_height(ui, text, width - TICK_INDENT))
}

/// A tick box with its label and, under the label, its note, which is also its
/// accessible description. A box that isn't `enabled` is dimmed with its
/// label; the note, which then says why, stays readable. Returns whether it
/// was flipped.
pub(super) fn tick(
    ui: &mut Ui<'_>,
    key: &str,
    at: Rect,
    on: &mut bool,
    (label, enabled): (&str, bool),
    text: Option<(&str, Ink)>,
) -> bool {
    let id = ui.id((key, "group"));
    let mut group = Node::new(id, Role::Group, label, at);
    group.description = text.map(|(text, _)| text.to_owned());
    ui.node_container(group, |ui| {
        let changed = ui.with_enabled(enabled, |ui| {
            ui.checkbox(key, Rect::new(at.x, at.y, at.w, TICK_LINE), on, label)
                .changed
        });
        if let Some((text, ink)) = text {
            note(
                ui,
                (key, "note"),
                (at.x + TICK_INDENT, at.y + TICK_LINE),
                at.w - TICK_INDENT,
                text,
                ink,
            );
        }
        changed
    })
}

/// A way the chooser offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// The key saved on this computer.
    Saved,
    /// A key file.
    KeyFile,
    /// The recovery code.
    Code,
}

impl Choice {
    fn key(self) -> u64 {
        match self {
            Choice::Saved => 0,
            Choice::KeyFile => 1,
            Choice::Code => 2,
        }
    }

    fn label(self, words: &Words) -> String {
        match self {
            Choice::Saved => format!("Key saved on {}", words.computer),
            Choice::KeyFile => KEY_FILE_LABEL.to_owned(),
            Choice::Code => CODE_LABEL.to_owned(),
        }
    }
}

/// The way into an encrypted volume, as the user is choosing it.
#[derive(Clone, PartialEq, Eq)]
pub struct WayPicker {
    offered: Vec<Choice>,
    selected: Choice,
    /// The key file field's text.
    pub key_file: String,
    /// The recovery code field's text.
    pub code: String,
    /// What the CLI refused, and about which way.
    wrong: Option<(Choice, &'static str)>,
    /// The prompt for the saved key was cancelled.
    cancelled: bool,
    /// Move the focus into the field at the next frame.
    pub(super) focus: bool,
}

impl fmt::Debug for WayPicker {
    /// Never the code.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WayPicker")
            .field("offered", &self.offered)
            .field("selected", &self.selected)
            .field("key_file", &self.key_file)
            .field("wrong", &self.wrong)
            .finish_non_exhaustive()
    }
}

impl WayPicker {
    /// The ways the volume has: `info` says which, and whether a key is saved
    /// here (`saved` says it too, when there is no `info`). The saved key is
    /// preselected, else the key file, which starts with the remembered one.
    #[must_use]
    pub fn new(
        info: Option<&UnlockInfo>,
        saved: bool,
        remembered: Option<&Path>,
        home: &Path,
    ) -> Self {
        let mut offered = Vec::new();
        if info.map_or(saved, |info| info.saved_key) {
            offered.push(Choice::Saved);
        }
        let has = |kind| info.is_none_or(|info| info.ways.contains(&kind));
        if has(WayKind::KeyFile) {
            offered.push(Choice::KeyFile);
        }
        if has(WayKind::RecoveryCode) {
            offered.push(Choice::Code);
        }
        // Only ways this build doesn't know: the two it has may still open it.
        if offered.iter().all(|c| *c == Choice::Saved) && info.is_some_and(|i| !i.saved_key) {
            offered.extend([Choice::KeyFile, Choice::Code]);
        }
        let selected = offered.first().copied().unwrap_or(Choice::KeyFile);
        Self {
            offered,
            selected,
            key_file: remembered.map(|p| tilde(p, home)).unwrap_or_default(),
            code: String::new(),
            wrong: None,
            cancelled: false,
            focus: true,
        }
    }

    /// The ways offered, in order.
    #[must_use]
    pub fn offered(&self) -> &[Choice] {
        &self.offered
    }

    /// The way chosen.
    #[must_use]
    pub fn selected(&self) -> Choice {
        self.selected
    }

    /// Chooses `way`; the code typed for another way is dropped.
    pub fn choose(&mut self, way: Choice) {
        if way != self.selected && self.offered.contains(&way) {
            self.selected = way;
            self.code.clear();
            self.focus = true;
        }
    }

    /// Shows that a key file was picked in the panel.
    pub fn picked(&mut self, path: &Path, home: &Path) {
        self.key_file = tilde(path, home);
        self.edited();
    }

    fn edited(&mut self) {
        self.wrong = None;
    }

    /// The volume stayed locked: what to say and which way to show. `tried` is
    /// the way that was used, when one was.
    pub fn refused(&mut self, why: Lock, tried: Option<WayKind>) {
        let tried = tried.map(|kind| match kind {
            WayKind::RecoveryCode => Choice::Code,
            WayKind::SavedKey => Choice::Saved,
            _ => Choice::KeyFile,
        });
        self.wrong = None;
        self.cancelled = false;
        let has = |c| self.offered.contains(&c);
        let other = if has(Choice::KeyFile) {
            Choice::KeyFile
        } else {
            Choice::Code
        };
        match why {
            Lock::WrongKey => {
                let way = tried.filter(|c| has(*c)).unwrap_or(self.selected);
                self.selected = way;
                let words = if way == Choice::Code {
                    WRONG_CODE
                } else {
                    WRONG_KEY_FILE
                };
                self.wrong = Some((way, words));
            }
            Lock::KeyFile => {
                self.selected = other;
                self.wrong = Some((other, UNREADABLE_KEY_FILE));
            }
            Lock::Cancelled => self.cancelled = true,
            Lock::SavedKey => self.selected = other,
            Lock::NeedsKey | Lock::Downgraded => {}
        }
        self.focus = true;
    }

    /// The way the fields say, when they say one.
    #[must_use]
    pub fn way(&self, home: &Path) -> Option<Way> {
        match self.selected {
            Choice::Saved => Some(Way::SavedKey),
            Choice::KeyFile => typed_path(&self.key_file, home).map(Way::KeyFile),
            Choice::Code => {
                let code = self.code.trim();
                (!code.is_empty()).then(|| Way::RecoveryCode(Secret::new(code)))
            }
        }
    }

    /// Whether the field's note is an error, and what it says.
    fn field_note(&self) -> Option<(&'static str, Ink)> {
        match self.wrong {
            Some((way, words)) if way == self.selected => Some((words, Ink::Err)),
            _ if self.selected == Choice::Code => Some((CODE_HINT, Ink::Hint)),
            _ => None,
        }
    }

    /// The notes under the radios when the saved key is chosen.
    fn saved_notes(&self, words: &Words) -> Vec<(String, Ink)> {
        let mut notes = vec![(format!("chonkfs asks for {}.", words.asks_with), Ink::Hint)];
        if self.cancelled {
            notes.push((CANCELLED.to_owned(), Ink::Plain));
        }
        notes
    }

    /// The height the chooser takes `width` wide.
    pub(super) fn height(&self, ui: &mut Ui<'_>, width: f32, words: &Words) -> f32 {
        let many = self.offered.len() > 1;
        let radios = if many {
            self.offered.len() as f32 * ROW_HEIGHT + RADIO_GAP
        } else {
            0.0
        };
        radios
            + match self.selected {
                Choice::Saved => {
                    let notes = self.saved_notes(words);
                    let gaps = form_field::GAP * notes.len().saturating_sub(1) as f32;
                    gaps + notes
                        .iter()
                        .map(|(text, _)| note_height(ui, text, width))
                        .sum::<f32>()
                }
                Choice::KeyFile | Choice::Code => {
                    let label = if many {
                        0.0
                    } else {
                        form_field::LABEL_LINE + form_field::GAP
                    };
                    let note = self.field_note().map_or(0.0, |(text, _)| {
                        form_field::GAP + note_height(ui, text, width)
                    });
                    label + FIELD_HEIGHT + note
                }
            }
    }

    /// Draws the chooser at `at`; returns whether Enter was pressed in its
    /// field.
    pub(super) fn draw(
        &mut self,
        ui: &mut Ui<'_>,
        at: Rect,
        words: &Words,
        asks: &mut Vec<Action>,
    ) -> bool {
        let t = *ui.theme();
        let mut y = at.y;
        let many = self.offered.len() > 1;
        if many {
            let labels: Vec<String> = self.offered.iter().map(|c| c.label(words)).collect();
            let options: Vec<RadioOption<'_>> = self
                .offered
                .iter()
                .zip(&labels)
                .map(|(choice, label)| RadioOption {
                    key: choice.key(),
                    label,
                    enabled: true,
                })
                .collect();
            let mut selected = self.selected.key();
            let rect = Rect::new(at.x - RADIO_INSET, y, at.w + RADIO_INSET, 0.0);
            if ui
                .radio_group("ways", rect, &options, &mut selected, "Way in")
                .changed
                && let Some(way) = self.offered.iter().copied().find(|c| c.key() == selected)
            {
                self.choose(way);
            }
            y += self.offered.len() as f32 * ROW_HEIGHT + RADIO_GAP;
        }
        if self.selected == Choice::Saved {
            for (i, (text, ink)) in self.saved_notes(words).into_iter().enumerate() {
                if i > 0 {
                    y += form_field::GAP;
                }
                y += note(ui, ("saved", i), (at.x, y), at.w, &text, ink);
            }
            return false;
        }
        let code = self.selected == Choice::Code;
        let (label, placeholder) = if code {
            (CODE_LABEL, CODE_PLACEHOLDER)
        } else {
            (KEY_FILE_LABEL, KEY_FILE_PLACEHOLDER)
        };
        if !many {
            ui.painter().text(
                &Spec::plain(
                    label,
                    style(t.font_base, form_field::LABEL_LINE, t.fg_secondary),
                ),
                at.x,
                y,
            );
            y += form_field::LABEL_LINE + form_field::GAP;
        }
        let choose_w = if code {
            0.0
        } else {
            button_width_with(ui.painter(), CHOOSE, &CHOOSE_OPTIONS) + GAP
        };
        let rect = Rect::new(at.x, y, at.w - choose_w, FIELD_HEIGHT);
        let error = matches!(self.field_note(), Some((_, Ink::Err)));
        let text = if code {
            &mut self.code
        } else {
            &mut self.key_file
        };
        let response = ui.text_field_with(
            if code { "code" } else { "key-file" },
            rect,
            text,
            &FieldOptions {
                placeholder,
                error,
                label: Some(label),
                ..FieldOptions::default()
            },
        );
        if std::mem::take(&mut self.focus) {
            ui.request_focus(response.response.id);
        }
        if response.response.changed {
            self.edited();
        }
        if error {
            ui.painter()
                .ring(rect, t.item_radius, form_field::RING, t.err, false);
        }
        if !code
            && ui
                .button_with(
                    "choose-key",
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
            asks.push(Action::ChooseKeyFile);
        }
        y += FIELD_HEIGHT;
        if let Some((text, ink)) = self.field_note() {
            note(
                ui,
                "field-note",
                (at.x, y + form_field::GAP),
                at.w,
                text,
                ink,
            );
        }
        response.submitted
    }
}

// ---- the sheet -------------------------------------------------------------------------------

/// A submitted Unlock: when, and whether the mount was seen running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Submitted {
    since: Duration,
    seen_busy: bool,
}

/// The unlock sheet's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sheet {
    /// The image.
    pub image: PathBuf,
    /// Its volume name.
    pub name: String,
    path_words: String,
    /// The home folder, shown as `~`.
    pub home: PathBuf,
    /// The way being chosen.
    pub picker: WayPicker,
    /// Remember where the key file is (D17).
    pub keep_key_file: bool,
    /// Save a key on this computer too.
    pub save_key: bool,
    can_save: bool,
    /// Why it is locked now.
    why: Lock,
    /// The locked outcome the sheet shows.
    serial: u64,
    /// The location and Mount at start a mount sheet chose.
    remember: Option<Remember>,
    open_after: bool,
    submitted: Option<Submitted>,
    /// Move the focus to Cancel at the next frame (the "not encrypted" page).
    focus_cancel: bool,
}

impl Sheet {
    /// The sheet for `item`, which is `locked`. `remember` and `open_after`
    /// are what a mount sheet chose, when it sent the user here.
    #[must_use]
    pub fn new(
        item: &Item,
        locked: &Locked,
        home: &Path,
        remember: Option<Remember>,
        open_after: bool,
    ) -> Self {
        let info = locked.info.as_ref();
        let mut picker = WayPicker::new(info, item.saved_key, item.key_file.as_deref(), home);
        picker.refused(locked.why, locked.tried);
        Self {
            image: item.image.clone(),
            name: item.name.clone(),
            path_words: tilde(&item.image, home),
            home: home.to_owned(),
            picker,
            keep_key_file: item.key_file.is_some(),
            save_key: false,
            can_save: info.is_some_and(|i| i.cannot_save.is_none() && !i.saved_key),
            why: locked.why,
            serial: locked.serial,
            remember,
            open_after: open_after || locked.open_after,
            submitted: None,
            focus_cancel: true,
        }
    }

    /// The sheet shows the "not encrypted any more" page.
    #[must_use]
    pub fn is_downgraded(&self) -> bool {
        self.why == Lock::Downgraded
    }

    /// A submitted Unlock is waiting for the controller's answer.
    #[must_use]
    pub fn is_submitted(&self) -> bool {
        self.submitted.is_some()
    }

    /// The tick to remember the key file is offered.
    #[must_use]
    pub fn offers_keep(&self) -> bool {
        self.picker.selected() == Choice::KeyFile
    }

    /// The tick to save a key on this computer is offered.
    #[must_use]
    pub fn offers_save(&self) -> bool {
        self.can_save && self.picker.selected() != Choice::Saved
    }

    /// The title.
    #[must_use]
    pub fn title(&self) -> String {
        if self.is_downgraded() {
            format!("\u{201c}{}\u{201d} isn't encrypted any more", self.name)
        } else {
            format!("Unlock \u{201c}{}\u{201d}", self.name)
        }
    }

    /// The message under the title.
    #[must_use]
    pub fn message(&self, words: &Words) -> String {
        match self.why {
            Lock::Downgraded => "It was encrypted when chonkfs last saw it. If you didn't decrypt it yourself, someone may have replaced the file. Mount it only if you expected this.".to_owned(),
            Lock::SavedKey => format!(
                "The key saved on {} can't be used now. {}",
                words.computer,
                self.other_ways()
            ),
            _ => format!(
                "{} is encrypted. Choose what opens it.",
                self.path_words
            ),
        }
    }

    /// What to use instead of a saved key: only the ways this volume has.
    fn other_ways(&self) -> &'static str {
        let has = |way| self.picker.offered().contains(&way);
        match (has(Choice::KeyFile), has(Choice::Code)) {
            (true, false) => "Use the key file.",
            (false, true) => "Use the recovery code.",
            _ => "Use the key file or the recovery code.",
        }
    }

    /// Unlock can be pressed.
    #[must_use]
    pub fn can_confirm(&self) -> bool {
        !self.is_submitted() && self.picker.way(&self.home).is_some()
    }

    /// The confirm: what to send, and whether the sheet closes now.
    pub fn confirm(&mut self, now: Duration) -> Outcome {
        if self.is_downgraded() {
            return Outcome {
                actions: vec![Action::Send(Command::MountUnencrypted {
                    image: self.image.clone(),
                    open_after: self.open_after,
                })],
                close: true,
            };
        }
        if self.is_submitted() {
            return Outcome::default();
        }
        let Some(way) = self.picker.way(&self.home) else {
            return Outcome::default();
        };
        self.submitted = Some(Submitted {
            since: now,
            seen_busy: false,
        });
        let keep_key_file = self.offers_keep() && self.keep_key_file;
        let save_key = self.offers_save() && self.save_key;
        Outcome {
            actions: vec![Action::Send(Command::Unlock {
                image: self.image.clone(),
                open_after: self.open_after,
                remember: self.remember.clone(),
                way,
                keep_key_file,
                save_key,
            })],
            close: false,
        }
    }

    /// Follows the row: a new locked outcome comes onto the sheet, a mount or
    /// anything else closes it. Returns whether it closes.
    pub fn follow(&mut self, now: Duration, row: &RowState) -> bool {
        match row {
            RowState::Locked(locked) if locked.serial != self.serial => {
                self.why = locked.why;
                self.serial = locked.serial;
                self.picker.refused(locked.why, locked.tried);
                self.submitted = None;
                self.focus_cancel = true;
                false
            }
            RowState::Locked(_) => {
                self.let_go_after_grace(now);
                false
            }
            RowState::Waiting | RowState::Mounting => match &mut self.submitted {
                Some(submitted) => {
                    submitted.seen_busy = true;
                    false
                }
                None => true,
            },
            RowState::NotMounted { .. } | RowState::ConvertStopped { .. } => match self.submitted {
                Some(submitted) if !submitted.seen_busy => {
                    self.let_go_after_grace(now);
                    false
                }
                _ => true,
            },
            _ => true,
        }
    }

    fn let_go_after_grace(&mut self, now: Duration) {
        if self
            .submitted
            .is_some_and(|s| !s.seen_busy && now.saturating_sub(s.since) >= SUBMIT_GRACE)
        {
            self.submitted = None;
        }
    }
}

// ---- drawing ---------------------------------------------------------------------------------

/// The ticks under the chooser: their height `width` wide.
fn ticks_height(ui: &mut Ui<'_>, sheet: &Sheet, width: f32, words: &Words) -> f32 {
    let mut heights = Vec::new();
    if sheet.offers_keep() {
        heights.push(tick_height(ui, Some(KEEP_NOTE), width));
    }
    if sheet.offers_save() {
        let (_, text) = save_words(words);
        heights.push(tick_height(ui, Some(&text), width));
    }
    match heights.len() {
        0 => 0.0,
        n => START_GAP + heights.iter().sum::<f32>() + TICK_GAP * (n - 1) as f32,
    }
}

fn ticks(ui: &mut Ui<'_>, sheet: &mut Sheet, at: Rect, words: &Words) {
    let mut y = at.y + START_GAP;
    if sheet.offers_keep() {
        let h = tick_height(ui, Some(KEEP_NOTE), at.w);
        let r = Rect::new(at.x, y, at.w, h);
        tick(
            ui,
            "keep",
            r,
            &mut sheet.keep_key_file,
            (KEEP, true),
            Some((KEEP_NOTE, Ink::Hint)),
        );
        y += h + TICK_GAP;
    }
    if sheet.offers_save() {
        let (label, text) = save_words(words);
        let h = tick_height(ui, Some(&text), at.w);
        let r = Rect::new(at.x, y, at.w, h);
        tick(
            ui,
            "save",
            r,
            &mut sheet.save_key,
            (&label, true),
            Some((&text, Ink::Hint)),
        );
    }
}

/// Draws `sheet` over the window and reports what it asked for. `row` is what
/// the image is doing now.
pub fn draw(ui: &mut Ui<'_>, sheet: &mut Sheet, row: &RowState, words: &Words) -> Outcome {
    let now = ui.time();
    if sheet.follow(now, row) {
        return Outcome {
            actions: Vec::new(),
            close: true,
        };
    }
    if sheet.is_downgraded() {
        downgraded(ui, sheet, words)
    } else {
        unlock(ui, sheet, words)
    }
}

fn unlock(ui: &mut Ui<'_>, sheet: &mut Sheet, words: &Words) -> Outcome {
    let now = ui.time();
    let t = *ui.theme();
    let width = DialogWidth::Form;
    let body_w = width.px() - 48.0;
    let extra_h = MESSAGE_GAP
        + sheet.picker.height(ui, body_w, words)
        + ticks_height(ui, sheet, body_w, words);
    let (title, message) = (sheet.title(), sheet.message(words));
    let confirm = if sheet.is_submitted() {
        "Unlocking\u{2026}"
    } else {
        "Unlock"
    };
    let enabled = sheet.can_confirm();
    let mut enter = false;
    let mut asks = Vec::new();
    let response = ui.dialog_with(
        "unlock-sheet",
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
        &DialogGlass::of(&t),
        |ui, x, y, w| {
            let off = sheet.is_submitted();
            ui.with_enabled(!off, |ui| {
                let y = y + MESSAGE_GAP;
                let h = sheet.picker.height(ui, w, words);
                enter = sheet
                    .picker
                    .draw(ui, Rect::new(x, y, w, h), words, &mut asks);
                ticks(ui, sheet, Rect::new(x, y + h, w, 0.0), words);
            });
        },
    );
    let mut out = Outcome::default();
    if response.cancelled {
        out.close = true;
    } else if response.confirmed || (enter && sheet.can_confirm()) {
        let confirmed = sheet.confirm(now);
        asks.extend(confirmed.actions);
        out.close = confirmed.close;
    }
    out.actions = asks;
    out
}

/// The word the App wants before it mounts a volume that was encrypted and
/// isn't: the focus starts on Cancel, so Enter doesn't mount.
fn downgraded(ui: &mut Ui<'_>, sheet: &mut Sheet, words: &Words) -> Outcome {
    let t = *ui.theme();
    let now = ui.time();
    let (title, message) = (sheet.title(), sheet.message(words));
    let dialog = ui.id("not-encrypted");
    if std::mem::take(&mut sheet.focus_cancel) {
        let cancel = ui.id((dialog, "cancel"));
        ui.request_focus(cancel);
    }
    let response = ui.dialog_with(
        "not-encrypted",
        &Dialog {
            title: &title,
            message: &message,
            extra_h: 0.0,
            confirm: "Mount anyway",
            cancel: Cancel::Default,
        },
        &DialogOptions {
            width: DialogWidth::Confirm,
            scrim_blur: true,
            confirm_enabled: true,
        },
        &DialogGlass::of(&t),
        |_, _, _, _| {},
    );
    if response.cancelled {
        Outcome {
            actions: Vec::new(),
            close: true,
        }
    } else if response.confirmed {
        sheet.confirm(now)
    } else {
        Outcome::default()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use lune_ui::access::{Node, State as NodeState, Value};
    use lune_ui::input::{Key, NamedKey};
    use lune_ui::testing::UiHarness;

    use super::*;
    use crate::platform::profile::{MACOS, OsProfile, WINDOWS};
    use crate::ui::fixtures::{MADE_UP_CODE, SealFixture, on_this_os};
    use crate::ui::theme::THEME;
    use crate::ui::window::{self, Modal};

    /// A fixture's window, drawn frame by frame.
    pub struct Rig {
        pub h: UiHarness,
        pub view: window::View,
        pub state: window::State,
        ms: u64,
    }

    impl Rig {
        pub fn new(fixture: SealFixture, profile: &'static OsProfile) -> Self {
            let (view, state) = fixture.scene(profile);
            let mut h = UiHarness::new((900.0, 580.0));
            h.theme = THEME;
            Self {
                h,
                view,
                state,
                ms: 0,
            }
        }

        pub fn frame(&mut self) -> (Vec<Action>, Vec<Node>) {
            self.ms += 100;
            self.h.at_ms(self.ms);
            let (view, state) = (&self.view, &mut self.state);
            let mut actions = Vec::new();
            let (_, f) = self.h.frame(|ui| {
                let area = ui.painter().window;
                actions = window::draw(ui, area, view, state).actions;
            });
            (actions, f.tree.nodes.clone())
        }

        pub fn settle(&mut self) -> Vec<Node> {
            let mut nodes = Vec::new();
            for _ in 0..6 {
                nodes = self.frame().1;
            }
            nodes
        }

        pub fn key(&mut self, key: NamedKey) -> Vec<Action> {
            self.h.input.key_down(Key::Named(key), None);
            let (mut actions, _) = self.frame();
            self.h.input.key_up(Key::Named(key));
            actions.extend(self.frame().0);
            actions
        }

        pub fn click(&mut self, name: &str) -> Vec<Action> {
            let nodes = self.settle();
            let b = node(&nodes, name).bounds;
            self.h.input.pointer_to(b.x + b.w / 2.0, b.y + b.h / 2.0);
            self.frame();
            self.h.input.click(lune_ui::input::PointerButton::Primary);
            let (mut actions, _) = self.frame();
            actions.extend(self.frame().0);
            actions
        }

        /// The names focused while Tab goes `times` around from where it is.
        pub fn tab_order(&mut self, times: usize) -> Vec<String> {
            let mut names = Vec::new();
            let mut nodes = self.settle();
            for _ in 0..times {
                names.extend(
                    nodes
                        .iter()
                        .find(|n| n.states.contains(NodeState::Focused))
                        .map(|n| n.name.clone()),
                );
                self.key(NamedKey::Tab);
                nodes = self.frame().1;
            }
            names
        }

        pub fn unlock(&self) -> &Sheet {
            match &self.state.modal {
                Some(Modal::Unlock(sheet)) => sheet,
                other => panic!("no unlock sheet: {other:?}"),
            }
        }
    }

    pub fn node<'a>(nodes: &'a [Node], name: &str) -> &'a Node {
        nodes
            .iter()
            .rev()
            .find(|n| n.name == name && n.role != Role::Group)
            .unwrap_or_else(|| panic!("no node {name:?}"))
    }

    /// Everything a frame says, names, descriptions and values.
    fn said(nodes: &[Node]) -> Vec<String> {
        nodes
            .iter()
            .flat_map(|n| {
                let value = match &n.value {
                    Some(Value::Text(text)) => Some(text.clone()),
                    _ => None,
                };
                [Some(n.name.clone()), n.description.clone(), value]
            })
            .flatten()
            .collect()
    }

    #[test]
    fn every_card_fits_the_least_window_and_has_no_command_line_words() {
        for profile in [&MACOS, &WINDOWS] {
            for fixture in SealFixture::ALL {
                let nodes = Rig::new(fixture, profile).settle();
                let card = nodes
                    .iter()
                    .find(|n| n.role == Role::Dialog)
                    .unwrap_or_else(|| panic!("{fixture:?}: no dialog"));
                assert!(card.bounds.h <= 428.0, "{fixture:?}: {}", card.bounds.h);
                for text in said(&nodes) {
                    for word in [
                        "--",
                        "slot",
                        "master key",
                        "header",
                        "cipher",
                        "unlock-info",
                    ] {
                        assert!(!text.contains(word), "{fixture:?}: {word} in {text:?}");
                    }
                    let other: &[&str] = if *profile == MACOS {
                        &["this PC", "Windows Hello", "File Explorer"]
                    } else {
                        &["this Mac", "Touch ID", "Finder"]
                    };
                    for word in other {
                        assert!(!text.contains(word), "{fixture:?}: {word} in {text:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn tab_goes_radios_field_choose_ticks_cancel_unlock() {
        let mut r = Rig::new(SealFixture::UnlockKeyFile, &MACOS);
        // The field has the focus when the sheet opens.
        assert_eq!(
            r.tab_order(7),
            [
                "Key file",
                CHOOSE,
                KEEP,
                "Save a key on this Mac",
                "Cancel",
                "Unlock",
                "Key file",
            ]
        );
    }

    #[test]
    fn enter_in_the_field_unlocks_with_what_the_ticks_say() {
        let mut r = Rig::new(SealFixture::UnlockKeyFile, &MACOS);
        r.settle();
        let actions = r.key(NamedKey::Enter);
        let [
            Action::Send(Command::Unlock {
                way: Way::KeyFile(path),
                keep_key_file: true,
                save_key: false,
                ..
            }),
        ] = actions.as_slice()
        else {
            panic!("{actions:?}");
        };
        assert_eq!(*path, on_this_os("/Users/me/Keys/Photos 2024.chonk-key"));
        assert!(r.unlock().is_submitted());
        assert!(r.key(NamedKey::Enter).is_empty(), "sent once");
    }

    #[test]
    fn the_code_is_dropped_with_another_way_and_is_in_no_debug_text() {
        let mut r = Rig::new(SealFixture::UnlockCode, &MACOS);
        r.settle();
        assert!(!format!("{:?}", r.state).contains(&MADE_UP_CODE[..9]));
        let Some(Modal::Unlock(sheet)) = &mut r.state.modal else {
            panic!("no unlock sheet");
        };
        sheet.picker.choose(Choice::KeyFile);
        assert_eq!(sheet.picker.code, "");
        r.key(NamedKey::Escape);
        assert!(r.state.modal.is_none(), "Escape closes it");
    }

    #[test]
    fn enter_on_the_not_encrypted_page_does_not_mount() {
        let mut r = Rig::new(SealFixture::Downgraded, &MACOS);
        r.settle();
        assert!(r.key(NamedKey::Enter).is_empty());
        assert!(r.state.modal.is_none(), "Cancel had the focus");

        let mut r = Rig::new(SealFixture::Downgraded, &MACOS);
        let actions = r.click("Mount anyway");
        assert!(
            matches!(
                actions.as_slice(),
                [Action::Send(Command::MountUnencrypted { .. })]
            ),
            "{actions:?}"
        );
    }

    #[test]
    fn a_saved_key_that_cannot_be_used_names_only_the_ways_the_volume_has() {
        for (ways, want) in [
            (
                vec![WayKind::KeyFile, WayKind::RecoveryCode],
                "Use the key file or the recovery code.",
            ),
            (vec![WayKind::KeyFile], "Use the key file."),
            (vec![WayKind::RecoveryCode], "Use the recovery code."),
        ] {
            let r = Rig::new(SealFixture::UnlockSavedFailed, &MACOS);
            let item = r.view.images.items[0].clone();
            let RowState::Locked(mut locked) = item.row.clone() else {
                panic!("not locked");
            };
            locked.info = Some(UnlockInfo {
                encrypted: true,
                ways,
                saved_key: true,
                cannot_save: None,
            });
            let sheet = Sheet::new(&item, &locked, &r.view.images.home, None, false);
            let message = sheet.message(&MACOS.words);
            assert!(message.ends_with(want), "{message}");
        }
    }

    #[test]
    fn a_wrong_answer_stays_on_the_sheet_until_the_field_changes() {
        let mut r = Rig::new(SealFixture::UnlockWrongKey, &MACOS);
        let nodes = r.settle();
        node(&nodes, "This key file doesn't open this volume.");
        r.h.input
            .key_down(Key::Character("x".to_owned()), Some("x"));
        r.frame();
        let nodes = r.frame().1;
        assert!(
            !nodes
                .iter()
                .any(|n| n.name == "This key file doesn't open this volume.")
        );
    }

    #[test]
    fn the_saved_key_is_offered_and_chosen_and_cancelling_its_prompt_says_so() {
        let mut r = Rig::new(SealFixture::UnlockCancelled, &MACOS);
        let nodes = r.settle();
        node(&nodes, CANCELLED);
        assert_eq!(r.unlock().picker.selected(), Choice::Saved);
        assert!(!r.unlock().offers_save() && !r.unlock().offers_keep());
        let mut r = Rig::new(SealFixture::UnlockCannotSave, &MACOS);
        r.settle();
        assert!(!r.unlock().offers_save());
    }
}
