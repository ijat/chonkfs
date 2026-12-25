//! The main window: a glass window with two sections, Images and Settings,
//! switched by the toolkit's sidebar and nav list (D20), a page card each.
//!
//! [`draw`] paints the window's content into the rect it is given and reports
//! what was asked ([`Frame`]); the host owns the winit window, the policy
//! switch (Regular while it is open) and the close. [`route`] is the pure
//! decision of what a launch, a reopen or an opened document does (D20, D21).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lune_ui::input::{Event, PointerButton};
use lune_ui::paint::{LayerId, Rect};
use lune_ui::text::{Spec, Style};
use lune_ui::ui::Ui;
use lune_ui::widgets::button::{ButtonKind, button_width};
use lune_ui::widgets::nav_item::NavEntry;
use lune_ui::widgets::page::{PageOptions, PageSlot};
use lune_ui::widgets::sidebar::{self, Sidebar, SidebarBody};

use super::convert;
use super::images::{self, TOGGLE_HOLD};
use super::settings;
use super::sheet::{self, Sheet};
use super::unlock;
use crate::controller::{Command, Remember, Url};
use crate::model::{ConvertKind, RowState, Snapshot};
use crate::mountpoint::{self, TargetKind};
use crate::platform::profile::OsProfile;
use crate::state::images::ImageRecord;

/// The window's size when it opens, and the least it can be made (logical px).
pub const SIZE: (f64, f64) = (900.0, 580.0);
/// See [`SIZE`].
pub const MIN_SIZE: (f64, f64) = (760.0, 460.0);
/// The title strip's height: the OS keeps the traffic lights in it, and a press
/// on it moves the window.
const STRIP: f32 = 32.0;
/// The wordmark's left edge: past the traffic lights.
const WORDMARK_X: f32 = 80.0;
/// The header button's label.
const MOUNT_FILE: &str = "Mount a file\u{2026}";

/// A section of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Section {
    /// The images, with Mount at start.
    #[default]
    Images,
    /// Start at login, the default folder and the setup.
    Settings,
}

impl Section {
    const ALL: [Section; 2] = [Section::Images, Section::Settings];

    fn key(self) -> u64 {
        match self {
            Section::Images => 0,
            Section::Settings => 1,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Section::Images => "Images",
            Section::Settings => "Settings",
        }
    }
}

/// What the window says for one snapshot: each section's rows and words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The Images section.
    pub images: images::View,
    /// The Settings section.
    pub settings: settings::View,
    /// The OS's words and controls.
    pub profile: &'static OsProfile,
}

/// The window's view of `snapshot`; `home` is shown as `~` and `profile` gives
/// the OS's nouns.
#[must_use]
pub fn view(snapshot: &Snapshot, home: &Path, profile: &'static OsProfile) -> View {
    View {
        images: images::view(snapshot, home, profile),
        settings: settings::view(snapshot, home, profile),
        profile,
    }
}

/// A sheet about encryption, over the window: one at a time.
#[derive(Debug)]
pub enum Modal {
    /// What opens a locked volume.
    Unlock(unlock::Sheet),
    /// Encrypting or decrypting.
    Convert(convert::Sheet),
}

impl Modal {
    fn image(&self) -> &Path {
        match self {
            Modal::Unlock(sheet) => &sheet.image,
            Modal::Convert(sheet) => &sheet.image,
        }
    }
}

/// The volumes of `snapshot` that have just been found locked: each locked
/// outcome is reported once (`seen` keeps their serials), and a Mount at start
/// reports none, it asks for nothing.
pub fn new_locks(snapshot: &Snapshot, seen: &mut HashMap<PathBuf, u64>) -> Vec<PathBuf> {
    snapshot
        .rows
        .iter()
        .filter_map(|row| match &row.state {
            RowState::Locked(locked)
                if !locked.at_start && seen.get(&row.image) != Some(&locked.serial) =>
            {
                seen.insert(row.image.clone(), locked.serial);
                Some(row.image.clone())
            }
            _ => None,
        })
        .collect()
}

/// What the window remembers between frames.
#[derive(Debug, Default)]
pub struct State {
    /// The section shown.
    pub section: Section,
    /// The image whose "More" menu is open.
    pub menu: Option<PathBuf>,
    /// The mount sheet, while it is open.
    pub sheet: Option<Sheet>,
    /// The unlock or conversion sheet, while it is open.
    pub modal: Option<Modal>,
    /// The volumes whose unlock sheet waits for its turn.
    asks: VecDeque<PathBuf>,
    /// The unlock sheets the user closed while their mount was still running:
    /// its refusal doesn't bring them back.
    dismissed: HashSet<PathBuf>,
    /// The sheets of the conversions that are hidden while their job runs.
    jobs: HashMap<PathBuf, convert::Sheet>,
    /// Images that wait for the sheet, in the order they were asked for, with
    /// whether the volume opens once mounted: the ones the App doesn't know,
    /// and known ones whose saved drive letter is taken.
    queued: VecDeque<(PathBuf, bool)>,
    /// The Start at login value the user just set, with the time it was set.
    login_toggle: Option<(bool, Duration)>,
    /// Mount at start values the user just set, with the time they were set:
    /// shown until the snapshot agrees.
    toggles: HashMap<PathBuf, (bool, Duration)>,
}

impl State {
    /// The value to show for `image`'s toggle: the user's own change until the
    /// snapshot (`snapshot`) agrees with it or [`TOGGLE_HOLD`] has passed.
    pub fn shown_mount_at_start(&mut self, image: &Path, snapshot: bool, now: Duration) -> bool {
        match self.toggles.get(image) {
            Some(&(value, since))
                if value != snapshot && now.saturating_sub(since) < TOGGLE_HOLD =>
            {
                value
            }
            Some(_) => {
                self.toggles.remove(image);
                snapshot
            }
            None => snapshot,
        }
    }

    /// Notes that the user set `image`'s toggle to `on` at `now`.
    pub fn set_mount_at_start(&mut self, image: &Path, on: bool, now: Duration) {
        self.toggles.insert(image.to_owned(), (on, now));
    }

    /// The value to show for the Start at login toggle: the user's own change
    /// until the snapshot (`snapshot`) agrees or [`TOGGLE_HOLD`] has passed.
    pub fn shown_start_at_login(&mut self, snapshot: bool, now: Duration) -> bool {
        match self.login_toggle {
            Some((value, since))
                if value != snapshot && now.saturating_sub(since) < TOGGLE_HOLD =>
            {
                value
            }
            Some(_) => {
                self.login_toggle = None;
                snapshot
            }
            None => snapshot,
        }
    }

    /// Notes that the user set Start at login to `on` at `now`.
    pub fn set_start_at_login(&mut self, on: bool, now: Duration) {
        self.login_toggle = Some((on, now));
    }

    /// Asks for the mount sheet for an image the App doesn't know; it opens
    /// when the one before it is done.
    pub fn queue_sheet(&mut self, image: PathBuf) {
        self.queue_sheet_opening(image, true);
    }

    /// As [`Self::queue_sheet`], saying whether the volume opens once mounted.
    fn queue_sheet_opening(&mut self, image: PathBuf, open_after: bool) {
        let open = self.sheet.as_ref().is_some_and(|s| s.image == image);
        if !open && !self.queued.iter().any(|(queued, _)| *queued == image) {
            self.queued.push_back((image, open_after));
        }
    }

    /// The folder panel picked `folder` for the open sheet.
    pub fn sheet_location(&mut self, folder: &Path) {
        if let Some(sheet) = &mut self.sheet {
            sheet.choose_location(folder);
        }
    }

    /// The folder panel picked `folder` for the new key file.
    pub fn picked_key_folder(&mut self, folder: &Path) {
        if let Some(Modal::Convert(sheet)) = &mut self.modal {
            sheet.picked_folder(folder);
        }
    }

    /// The file panel picked the key file `path`.
    pub fn picked_key_file(&mut self, path: &Path) {
        match &mut self.modal {
            Some(Modal::Unlock(sheet)) => {
                sheet.picker.picked(path, &sheet.home);
            }
            Some(Modal::Convert(sheet)) => sheet.picked_key_file(path),
            None => {}
        }
    }

    /// Asks for the unlock sheet of `image` (the row's button, the menu bar).
    pub fn ask_unlock(&mut self, image: PathBuf) {
        self.dismissed.remove(&image);
        self.queue_unlock(image);
    }

    /// `image` was just found locked: the unlock sheet opens by itself, unless
    /// the user closed it on the mount this answers.
    pub fn found_locked(&mut self, image: PathBuf) {
        if !self.dismissed.remove(&image) {
            self.queue_unlock(image);
        }
    }

    fn queue_unlock(&mut self, image: PathBuf) {
        let shown = self.modal.as_ref().is_some_and(|m| m.image() == image)
            // The mount sheet that asked takes the outcome over itself.
            || self
                .sheet
                .as_ref()
                .is_some_and(|s| s.image == image && s.is_submitted());
        if !shown && !self.asks.contains(&image) {
            self.asks.push_back(image);
        }
    }
}

/// What a click in the window asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Mount this image.
    Mount(PathBuf),
    /// Eject the volume at this mount point.
    Eject(PathBuf),
    /// Open the volume at this mount point in Finder.
    Open(PathBuf),
    /// Open the sheet to change this image's location. [`draw`] handles it
    /// itself.
    ChangeLocation(PathBuf),
    /// Drop this image's record.
    Forget(PathBuf),
    /// Turn Mount at start on or off for this image.
    SetMountAtStart(PathBuf, bool),
    /// Choose an image file to mount.
    MountFile,
    /// Show Settings, where the setup is checked. [`draw`] handles it itself.
    ShowSetup,
    /// The sheet's Mount: mount the image and store what the sheet chose.
    MountRemembering {
        /// The image.
        image: PathBuf,
        /// Open it in Finder once mounted.
        open_after: bool,
        /// The location and Mount at start the sheet chose.
        remember: Remember,
    },
    /// Set or clear an image's location (the sheet's Save).
    SetLocation(PathBuf, Option<PathBuf>),
    /// Pick a folder for the open sheet's location field.
    ChooseLocation,
    /// Pick the default folder.
    ChooseDefaultFolder,
    /// Set or clear the default folder.
    SetDefaultFolder(Option<PathBuf>),
    /// Turn Start at login on or off.
    SetStartAtLogin(bool),
    /// Run the setup check again.
    CheckSetup,
    /// Open one of the OS's settings pages or the mount driver's site.
    OpenUrl(Url),
    /// Open the unlock sheet of this image. [`draw`] handles it itself.
    OpenUnlock(PathBuf),
    /// Open the sheet that encrypts this image. [`draw`] handles it itself.
    Encrypt(PathBuf),
    /// Open the sheet that decrypts this image. [`draw`] handles it itself.
    Decrypt(PathBuf),
    /// Show the hidden sheet of this image's conversion again. [`draw`]
    /// handles it itself.
    ShowProgress(PathBuf),
    /// Pick the key file to open a volume with.
    ChooseKeyFile,
    /// Pick the folder of a new key file.
    ChooseKeyFolder,
    /// What a sheet decided.
    Send(Command),
}

impl Action {
    /// The controller command this action is, for the ones that are one.
    #[must_use]
    pub fn command(&self) -> Option<Command> {
        match self {
            Action::Mount(image) => Some(Command::Mount {
                image: image.clone(),
                open_after: false,
                remember: None,
            }),
            Action::Eject(mountpoint) => Some(Command::Eject {
                mountpoint: mountpoint.clone(),
            }),
            Action::Open(mountpoint) => Some(Command::Open {
                mountpoint: mountpoint.clone(),
            }),
            Action::Forget(image) => Some(Command::Forget {
                image: image.clone(),
            }),
            Action::SetMountAtStart(image, on) => Some(Command::SetMountAtStart {
                image: image.clone(),
                on: *on,
            }),
            Action::MountRemembering {
                image,
                open_after,
                remember,
            } => Some(Command::Mount {
                image: image.clone(),
                open_after: *open_after,
                remember: Some(remember.clone()),
            }),
            Action::SetLocation(image, location) => Some(Command::SetLocation {
                image: image.clone(),
                location: location.clone(),
            }),
            Action::SetDefaultFolder(folder) => Some(Command::SetDefaultFolder(folder.clone())),
            Action::SetStartAtLogin(on) => Some(Command::SetStartAtLogin(*on)),
            Action::CheckSetup => Some(Command::CheckSetup),
            Action::OpenUrl(url) => Some(Command::OpenUrl(*url)),
            Action::Send(command) => Some(command.clone()),
            Action::OpenUnlock(_)
            | Action::Encrypt(_)
            | Action::Decrypt(_)
            | Action::ShowProgress(_)
            | Action::ChooseKeyFile
            | Action::ChooseKeyFolder
            | Action::ChangeLocation(_)
            | Action::MountFile
            | Action::ShowSetup
            | Action::ChooseLocation
            | Action::ChooseDefaultFolder => None,
        }
    }
}

/// What one frame of the window reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame {
    /// What was clicked.
    pub actions: Vec<Action>,
    /// A press landed on the title strip: the window should start moving.
    pub drag: bool,
}

/// Draws the window filling `area`, the window's own rect.
pub fn draw(ui: &mut Ui<'_>, area: Rect, view: &View, state: &mut State) -> Frame {
    let t = *ui.theme();
    let mut frame = Frame::default();
    {
        let p = ui.painter();
        p.on(LayerId::Base);
        p.acrylic(area, 0.0, t.glass.window.premultiplied(), [0.0; 4], true);
    }

    // The title strip: room for the traffic lights, then the wordmark.
    let wordmark = Spec::plain(
        "chonkfs",
        Style {
            line: 20.0,
            ..Style::ui(t.font_m, t.fg_primary).medium()
        },
    );
    ui.painter().text(
        &wordmark,
        area.x + WORDMARK_X,
        area.y + (STRIP - 20.0) / 2.0,
    );
    frame.drag = ui.input().events.iter().any(|e| {
        matches!(
            e,
            Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, .. }
                if pos.1 >= area.y && pos.1 < area.y + STRIP
        )
    });

    let body = Rect::new(area.x, area.y + STRIP, area.w, (area.h - STRIP).max(0.0));
    nav(ui, body, state);
    page(ui, body, view, state, &mut frame.actions);

    // Showing Settings and opening the sheet are the window's own business.
    let actions = std::mem::take(&mut frame.actions);
    for action in actions {
        match action {
            Action::ShowSetup => {
                state.section = Section::Settings;
                state.menu = None;
            }
            Action::ChangeLocation(image) => {
                state.menu = None;
                open_change_sheet(state, &view.images, &image);
            }
            // A saved drive letter that is taken asks first (D5).
            Action::Mount(image) if taken_letter(&view.images, &image).is_some() => {
                state.menu = None;
                state.queue_sheet_opening(image, false);
            }
            Action::OpenUnlock(image) => {
                state.menu = None;
                state.ask_unlock(image);
            }
            Action::Encrypt(image) => {
                state.menu = None;
                open_convert_sheet(state, &view.images, &image, ConvertKind::Encrypt);
                // Whether its form offers to save a key.
                frame
                    .actions
                    .push(Action::Send(Command::AskCanSave { image }));
            }
            Action::Decrypt(image) => {
                state.menu = None;
                open_convert_sheet(state, &view.images, &image, ConvertKind::Decrypt);
            }
            Action::ShowProgress(image) => {
                let now = ui.time();
                show_progress(state, &view.images, &image, now);
            }
            other => frame.actions.push(other),
        }
    }
    sheet_frame(ui, view, state, &mut frame);
    frame
}

/// The sheet's context from what the Images view knows.
fn sheet_context(view: &images::View) -> sheet::Context<'_> {
    sheet::Context {
        home: &view.home,
        default_folder: view.default_folder.as_deref(),
        target: view.target,
        letters_in_use: view.letters_in_use,
    }
}

/// The saved drive letter of `image` when the image is idle and something else
/// holds that letter now (D5). Never on folders, and never for a mounted
/// image: its own mount holds the letter.
fn taken_letter(view: &images::View, image: &Path) -> Option<char> {
    if view.target != TargetKind::DriveLetters {
        return None;
    }
    let item = view.items.iter().find(|i| i.image == image)?;
    let letter = item
        .stored_location
        .as_deref()
        .and_then(mountpoint::letter_of)?;
    (item.mounted_at.is_none() && mountpoint::letter_in_use(view.letters_in_use, letter))
        .then_some(letter)
}

/// Opens the Change location sheet for `image`, if the view has it.
fn open_change_sheet(state: &mut State, view: &images::View, image: &Path) {
    let Some(item) = view.items.iter().find(|i| i.image == image) else {
        return;
    };
    state.sheet = Some(Sheet::change(
        item.image.clone(),
        item.stored_location.as_deref(),
        item.mount_at_start,
        item.mounted_at.is_some(),
        &sheet_context(view),
    ));
}

/// Draws the open sheet, opening the next queued one first, and folds what it
/// asked for into `frame`.
fn sheet_frame(ui: &mut Ui<'_>, view: &View, state: &mut State, frame: &mut Frame) {
    if !view.images.loaded {
        return;
    }
    modal_frame(ui, view, state, frame);
    if state.modal.is_some() {
        return;
    }
    if state.sheet.is_none()
        && let Some((image, open_after)) = state.queued.pop_front()
    {
        let ctx = sheet_context(&view.images);
        let known = view.images.items.iter().find(|i| i.image == image);
        state.sheet = match (known, taken_letter(&view.images, &image)) {
            (Some(item), Some(taken)) => Some(Sheet::letter_taken(
                image,
                taken,
                item.mount_at_start,
                open_after,
                &ctx,
            )),
            // The letter came free while it waited: mount as it was asked,
            // storing what the image has.
            (Some(item), None) => {
                frame.actions.push(Action::MountRemembering {
                    image,
                    open_after,
                    remember: Remember {
                        location: item.stored_location.clone(),
                        mount_at_start: item.mount_at_start,
                    },
                });
                None
            }
            (None, _) => Some(Sheet::mount(image, &ctx)),
        };
    }
    let Some(open) = &mut state.sheet else { return };
    open.set_letters_in_use(view.images.letters_in_use);
    let progress = view
        .images
        .items
        .iter()
        .find(|i| i.image == open.image)
        .map(|i| i.progress.clone())
        .unwrap_or_default();
    // A submitted Mount that found the volume locked: the unlock sheet takes
    // this one's place.
    if let Some((remember, open_after)) = open.locked(&progress)
        && let Some(item) = view.images.items.iter().find(|i| i.image == open.image)
        && let RowState::Locked(locked) = &item.row
    {
        let next = unlock::Sheet::new(item, locked, &view.images.home, Some(remember), open_after);
        state.asks.retain(|image| *image != item.image);
        state.modal = Some(Modal::Unlock(next));
        state.sheet = None;
        modal_frame(ui, view, state, frame);
        return;
    }
    let out = sheet::draw(ui, open, &progress);
    frame.actions.extend(out.actions);
    if out.close {
        state.sheet = None;
    }
}

/// Opens the sheet that converts `image`.
fn open_convert_sheet(state: &mut State, view: &images::View, image: &Path, kind: ConvertKind) {
    let Some(item) = view.items.iter().find(|i| i.image == image) else {
        return;
    };
    state.jobs.remove(image);
    state.sheet = None;
    state.modal = Some(Modal::Convert(convert::Sheet::new(item, kind, &view.home)));
}

/// Brings the sheet of `image`'s conversion back.
fn show_progress(state: &mut State, view: &images::View, image: &Path, now: Duration) {
    let Some(item) = view.items.iter().find(|i| i.image == image) else {
        return;
    };
    let sheet = match (state.jobs.remove(image), &item.row) {
        (Some(sheet), _) => sheet,
        (None, RowState::Converting(c)) => convert::Sheet::running(item, c.kind, &view.home, now),
        (None, _) => return,
    };
    state.modal = Some(Modal::Convert(sheet));
}

/// Draws the open unlock or conversion sheet, opening the next one that waits
/// first: a hidden conversion that has ended, then the volumes found locked.
/// The mount sheet, when open, keeps the window.
fn modal_frame(ui: &mut Ui<'_>, view: &View, state: &mut State, frame: &mut Frame) {
    let now = ui.time();
    let items = &view.images.items;
    let item_of = |image: &Path| items.iter().find(|i| i.image == image);
    // The hidden sheets follow their rows too.
    state
        .jobs
        .retain(|image, sheet| item_of(image).is_some_and(|item| !sheet.observe(now, &item.row)));
    if state.modal.is_none() && state.sheet.is_none() {
        let ended = state
            .jobs
            .iter()
            .filter(|(_, sheet)| sheet.has_result())
            .map(|(image, _)| image.clone())
            .min();
        state.modal = ended
            .and_then(|image| state.jobs.remove(&image))
            .map(Modal::Convert);
    }
    while state.modal.is_none() && state.sheet.is_none() {
        let Some(image) = state.asks.pop_front() else {
            break;
        };
        state.modal = item_of(&image).and_then(|item| match &item.row {
            RowState::Locked(locked) => Some(Modal::Unlock(unlock::Sheet::new(
                item,
                locked,
                &view.images.home,
                None,
                false,
            ))),
            _ => None,
        });
    }
    let Some(modal) = &mut state.modal else {
        return;
    };
    let Some(item) = item_of(modal.image()) else {
        state.modal = None;
        return;
    };
    match modal {
        Modal::Unlock(sheet) => {
            let out = unlock::draw(ui, sheet, &item.row, &view.profile.words);
            frame.actions.extend(out.actions);
            if out.close {
                if sheet.is_submitted() {
                    state.dismissed.insert(sheet.image.clone());
                }
                state.modal = None;
            }
        }
        Modal::Convert(sheet) => {
            sheet.set_can_save(view.images.can_save);
            let out = convert::draw(ui, sheet, &item.row, view.profile);
            frame.actions.extend(out.actions);
            if out.close {
                state.modal = None;
            } else if out.hide
                && let Some(Modal::Convert(sheet)) = state.modal.take()
            {
                state.jobs.insert(sheet.image.clone(), sheet);
            }
        }
    }
}

/// The sidebar: the two sections, selected = the one shown. No footer: the
/// toolkit's is a dot with a label (D25).
fn nav(ui: &mut Ui<'_>, body: Rect, state: &mut State) {
    let rect = Rect::new(body.x, body.y, sidebar::WIDTH, body.h);
    let entries: Vec<NavEntry<'_>> = Section::ALL
        .iter()
        .map(|s| NavEntry {
            key: s.key(),
            label: s.label(),
            icon: None,
            enabled: true,
        })
        .collect();
    let mut selected = state.section.key();
    let activated = ui.sidebar(
        "sidebar",
        rect,
        Sidebar {
            body: SidebarBody::Nav {
                entries: &entries,
                selected: &mut selected,
            },
            footer: None,
            name: "Sections",
        },
    );
    if let Some(section) = activated.and_then(|k| Section::ALL.into_iter().find(|s| s.key() == k))
        && section != state.section
    {
        state.section = section;
        state.menu = None;
    }
}

/// The page card of the section shown.
fn page(ui: &mut Ui<'_>, body: Rect, view: &View, state: &mut State, actions: &mut Vec<Action>) {
    let t = *ui.theme();
    let rect = Rect::new(
        body.x + sidebar::WIDTH,
        body.y,
        (body.w - sidebar::WIDTH).max(0.0),
        body.h,
    );
    let section = state.section;
    let images_shown = section == Section::Images;
    // The header button is for a list with something in it; the empty state
    // carries the same action.
    let header_button = images_shown && view.images.loaded && !view.images.items.is_empty();
    let opts = PageOptions {
        title: section.label(),
        subtitle: (images_shown && view.images.loaded).then_some(view.images.subtitle.as_str()),
        glass: t.glass.panel,
        under: t.glass.window.premultiplied(),
        actions_w: if header_button {
            button_width(ui.painter(), MOUNT_FILE)
        } else {
            0.0
        },
        footer: false,
        swap_key: section.key(),
        name: "",
    };
    ui.page("page", rect, &opts, |ui, slot| match slot {
        PageSlot::Actions(at) => {
            let r = Rect::new(at.x, at.y, at.w, 32.0);
            if ui
                .button("mount-file", r, MOUNT_FILE, ButtonKind::Primary)
                .clicked
            {
                actions.push(Action::MountFile);
            }
            0.0
        }
        PageSlot::Body(_, inner) => match section {
            Section::Images => images::draw(ui, inner, &view.images, state, actions),
            Section::Settings => settings::draw(ui, inner, &view.settings, state, actions),
        },
        PageSlot::Footer(_) => 0.0,
    });
}

// ---- what opens the window, and what a document does ------------------------------------------

/// Something that may open the window or mount an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger<'a> {
    /// The App started: by the login item, and whether Finder asked it to open
    /// a document as it started (that open arrives right after).
    Launch {
        /// Started with `--login`.
        login: bool,
        /// An open-documents event came before the first window.
        documents_seen: bool,
    },
    /// The running App was opened again (Dock icon, Finder).
    Reopen,
    /// "Open chonkfs…", the attention line, or an unknown image's Open.
    OpenWindow,
    /// Finder asked the App to open these files.
    Documents(&'a [PathBuf]),
    /// "Mount a file…" picked this one.
    PickedImage(&'a Path),
}

/// One mount the routing asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountRequest {
    /// The image, as given.
    pub image: PathBuf,
    /// Open it in Finder once mounted.
    pub open_after: bool,
}

/// What a [`Trigger`] does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routing {
    /// Show the main window.
    pub show_window: bool,
    /// Images to mount now.
    pub mount: Vec<MountRequest>,
    /// Images the App doesn't know: they get the mount sheet.
    pub sheet: Vec<PathBuf>,
}

/// Decides what `trigger` does given what the App knows (D20, D21): the window
/// opens on a manual launch, a reopen and "Open chonkfs…", never at login and
/// never for a known image. A known image mounts at its stored target, and
/// opens in Finder; an unknown one asks for the window and the sheet. A path
/// the App can't remember (a line break, D28) goes straight to the mount,
/// which fails with a reason shown on a row.
#[must_use]
pub fn route(trigger: Trigger<'_>, snapshot: &Snapshot, target: TargetKind) -> Routing {
    let mut routing = Routing::default();
    match trigger {
        Trigger::Launch {
            login,
            documents_seen,
        } => routing.show_window = !login && !documents_seen,
        Trigger::Reopen | Trigger::OpenWindow => routing.show_window = true,
        Trigger::Documents(paths) => {
            for path in paths {
                route_image(&mut routing, snapshot, target, path);
            }
        }
        Trigger::PickedImage(path) => route_image(&mut routing, snapshot, target, path),
    }
    routing
}

fn route_image(routing: &mut Routing, snapshot: &Snapshot, target: TargetKind, image: &Path) {
    if routing.mount.iter().any(|m| m.image == image) || routing.sheet.iter().any(|s| s == image) {
        return;
    }
    let row = snapshot.rows.iter().find(|r| r.image == image);
    let known = row.is_some() || !ImageRecord::new(image.to_owned(), 0).can_be_remembered();
    // On drive letters an idle image whose saved letter is taken asks first
    // (D5); a mounted or busy one is left to the controller, as always.
    let letter_taken = target == TargetKind::DriveLetters
        && row.is_some_and(|r| {
            matches!(
                r.state,
                RowState::NotMounted { .. }
                    | RowState::ConvertStopped { .. }
                    | RowState::Failed { .. }
                    | RowState::Unconfirmed { .. }
            ) && r
                .location
                .as_deref()
                .and_then(mountpoint::letter_of)
                .is_some_and(|l| mountpoint::letter_in_use(snapshot.letters_in_use, l))
        });
    if known && !letter_taken {
        routing.mount.push(MountRequest {
            image: image.to_owned(),
            open_after: true,
        });
    } else {
        routing.sheet.push(image.to_owned());
        routing.show_window = true;
    }
}

#[cfg(test)]
mod tests {
    use crate::platform::profile::{MACOS, WINDOWS};
    use lune_ui::access::Role;
    use lune_ui::testing::UiHarness;

    use super::*;
    use crate::ui::fixtures::WindowFixture;
    use crate::ui::theme::THEME;

    const HOME: &str = "/Users/me";

    fn snapshot() -> Snapshot {
        WindowFixture::Three.snapshot()
    }

    #[test]
    fn a_manual_launch_opens_the_window_and_a_login_or_document_launch_does_not() {
        let s = snapshot();
        let launch = |login, documents_seen| {
            route(
                Trigger::Launch {
                    login,
                    documents_seen,
                },
                &s,
                TargetKind::Folders,
            )
        };
        assert!(launch(false, false).show_window);
        assert!(!launch(true, false).show_window);
        assert!(!launch(false, true).show_window);
        assert!(!launch(true, true).show_window);
        assert_eq!(launch(false, false).mount, []);
    }

    #[test]
    fn reopen_and_open_chonkfs_open_the_window() {
        let s = snapshot();
        for trigger in [Trigger::Reopen, Trigger::OpenWindow] {
            let r = route(trigger, &s, TargetKind::Folders);
            assert!(r.show_window && r.mount.is_empty() && r.sheet.is_empty());
        }
    }

    #[test]
    fn a_known_image_mounts_and_opens_without_the_window() {
        let s = snapshot();
        let known = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        let r = route(
            Trigger::Documents(std::slice::from_ref(&known)),
            &s,
            TargetKind::Folders,
        );
        assert_eq!(
            r,
            Routing {
                show_window: false,
                mount: vec![MountRequest {
                    image: known,
                    open_after: true
                }],
                sheet: vec![],
            }
        );
        // Mounted already: the controller only opens it, still no window.
        let mounted = PathBuf::from("/Users/me/images/Photos 2024.chonk");
        let r = route(
            Trigger::Documents(&[mounted.clone(), mounted]),
            &s,
            TargetKind::Folders,
        );
        assert_eq!(r.mount.len(), 1);
        assert!(!r.show_window);
    }

    #[test]
    fn an_unknown_image_asks_for_the_window_and_the_sheet() {
        let s = snapshot();
        let new = PathBuf::from("/Users/me/Downloads/New.chonk");
        let r = route(
            Trigger::Documents(std::slice::from_ref(&new)),
            &s,
            TargetKind::Folders,
        );
        assert!(r.show_window && r.mount.is_empty());
        assert_eq!(r.sheet.as_slice(), std::slice::from_ref(&new));
        // A picked file takes the same road, and a mix splits.
        assert_eq!(
            route(Trigger::PickedImage(&new), &s, TargetKind::Folders),
            r
        );
        let known = PathBuf::from("/Users/me/images/Datasets.chonk");
        let r = route(Trigger::Documents(&[known, new]), &s, TargetKind::Folders);
        assert_eq!((r.mount.len(), r.sheet.len(), r.show_window), (1, 1, true));
    }

    /// The `Letters` fixture with `in_use` as the letters taken now. Its rows:
    /// "Photos 2024" mounted at Z:, "Old laptop backup" saved at Y:, and
    /// "Datasets" with no letter.
    fn letters(in_use: &str) -> Snapshot {
        let mut s = WindowFixture::Letters.snapshot();
        s.letters_in_use = in_use
            .bytes()
            .fold(0, |set, l| set | 1 << (l.to_ascii_uppercase() - b'A'));
        s
    }

    fn backup() -> PathBuf {
        PathBuf::from("/Users/me/images/Old laptop backup.chonk")
    }

    #[test]
    fn on_drive_letters_a_known_idle_image_whose_letter_is_taken_gets_the_sheet() {
        let route_of = |s: &Snapshot, target, image: &PathBuf| {
            route(Trigger::Documents(std::slice::from_ref(image)), s, target)
        };
        let taken = letters("CYZ");
        let r = route_of(&taken, TargetKind::DriveLetters, &backup());
        assert_eq!(
            r,
            Routing {
                show_window: true,
                mount: vec![],
                sheet: vec![backup()],
            }
        );
        assert_eq!(
            route(
                Trigger::PickedImage(&backup()),
                &taken,
                TargetKind::DriveLetters
            ),
            r
        );
        // Its letter is free: it mounts directly, as before.
        let free = letters("CZ");
        let r = route_of(&free, TargetKind::DriveLetters, &backup());
        assert_eq!((r.mount.len(), r.sheet.len(), r.show_window), (1, 0, false));
        // No saved letter: the controller picks one; a live image: Open as
        // today (its own mount holds Z:).
        let photos = PathBuf::from("/Users/me/images/Photos 2024.chonk");
        let datasets = PathBuf::from("/Users/me/images/Datasets.chonk");
        for image in [photos, datasets] {
            let r = route_of(&taken, TargetKind::DriveLetters, &image);
            assert_eq!((r.mount.len(), r.sheet.len()), (1, 0), "{image:?}");
        }
        // On folders a letter means nothing.
        let r = route_of(&taken, TargetKind::Folders, &backup());
        assert_eq!((r.mount.len(), r.sheet.len()), (1, 0));
    }

    #[test]
    fn a_failed_image_whose_letter_is_taken_gets_the_sheet_too() {
        let mut s = letters("CYZ");
        s.rows[1].state = RowState::Failed {
            line: "x".into(),
            at_start: false,
        };
        let r = route(
            Trigger::Documents(&[backup()]),
            &s,
            TargetKind::DriveLetters,
        );
        assert_eq!(r.sheet, [backup()]);
        s.rows[1].state = RowState::Mounting;
        let r = route(
            Trigger::Documents(&[backup()]),
            &s,
            TargetKind::DriveLetters,
        );
        assert_eq!(
            (r.mount.len(), r.sheet.len()),
            (1, 0),
            "a busy row is the controller's"
        );
    }

    #[test]
    fn the_row_button_of_an_image_whose_letter_is_taken_opens_the_sheet_and_mounts_nothing() {
        let mut w = Win::showing(WindowFixture::Letters, &letters("CYZ"), &WINDOWS);
        let f = w.click(Role::Button, "Mount");
        assert!(f.actions.is_empty(), "{:?}", f.actions);
        let sheet = w.state.sheet.as_mut().expect("the sheet opened");
        assert_eq!(sheet.image, backup());
        assert_eq!(sheet.chosen_letter(), Some('X'));
        assert_eq!(
            sheet.note(),
            ("Y: is in use now; chonkfs picked X:.".to_owned(), false)
        );
        // Mount mounts at the letter chosen, keeps Mount at start, and the
        // volume doesn't open (the click didn't ask for it).
        let o = sheet.confirm(Duration::ZERO, &sheet::Progress::Idle);
        assert_eq!(
            o.actions,
            [Action::MountRemembering {
                image: backup(),
                open_after: false,
                remember: Remember {
                    location: Some(PathBuf::from("X:\\")),
                    mount_at_start: false,
                },
            }]
        );
    }

    #[test]
    fn the_row_button_of_an_image_whose_letter_is_free_mounts_as_before() {
        let mut w = Win::showing(WindowFixture::Letters, &letters("CZ"), &WINDOWS);
        let f = w.click(Role::Button, "Mount");
        assert_eq!(f.actions, [Action::Mount(backup())]);
        assert!(w.state.sheet.is_none());
    }

    #[test]
    fn a_queued_image_whose_letter_came_free_while_it_waited_mounts_without_the_sheet() {
        let mut w = Win::showing(WindowFixture::Letters, &letters("CZ"), &WINDOWS);
        w.state.queue_sheet(backup());
        let f = w.frame(0).0;
        assert!(w.state.sheet.is_none());
        assert_eq!(
            f.actions,
            [Action::MountRemembering {
                image: backup(),
                open_after: true,
                remember: Remember {
                    location: Some(PathBuf::from("Y:\\")),
                    mount_at_start: false,
                },
            }],
            "what the image has is stored again, and the volume opens"
        );
    }

    #[test]
    fn a_path_with_a_line_break_goes_to_the_mount_not_the_sheet() {
        let s = snapshot();
        let odd = PathBuf::from("/Users/me/bad\nname.chonk");
        let r = route(
            Trigger::Documents(std::slice::from_ref(&odd)),
            &s,
            TargetKind::Folders,
        );
        assert!(!r.show_window && r.sheet.is_empty());
        assert_eq!(r.mount.len(), 1);
    }

    #[test]
    fn the_actions_are_the_controllers_commands() {
        let p = PathBuf::from("/p");
        assert_eq!(
            Action::Mount(p.clone()).command(),
            Some(Command::Mount {
                image: p.clone(),
                open_after: false,
                remember: None
            })
        );
        assert_eq!(
            Action::Eject(p.clone()).command(),
            Some(Command::Eject {
                mountpoint: p.clone()
            })
        );
        assert_eq!(
            Action::Open(p.clone()).command(),
            Some(Command::Open {
                mountpoint: p.clone()
            })
        );
        assert_eq!(
            Action::Forget(p.clone()).command(),
            Some(Command::Forget { image: p.clone() })
        );
        assert_eq!(
            Action::SetMountAtStart(p.clone(), true).command(),
            Some(Command::SetMountAtStart {
                image: p.clone(),
                on: true
            })
        );
        for none in [
            Action::ChangeLocation(p),
            Action::MountFile,
            Action::ShowSetup,
        ] {
            assert_eq!(none.command(), None);
        }
    }

    #[test]
    fn a_toggle_keeps_the_users_value_until_the_snapshot_agrees_or_time_passes() {
        let image = Path::new("/i");
        let mut s = State::default();
        let t0 = Duration::from_secs(10);
        assert!(!s.shown_mount_at_start(image, false, t0));
        s.set_mount_at_start(image, true, t0);
        assert!(s.shown_mount_at_start(image, false, t0 + Duration::from_secs(1)));
        // The snapshot caught up: the hold is over, and stays over.
        assert!(s.shown_mount_at_start(image, true, t0 + Duration::from_secs(2)));
        assert!(!s.shown_mount_at_start(image, false, t0 + Duration::from_secs(2)));
        // A snapshot that never agrees gives up after the hold.
        s.set_mount_at_start(image, true, t0);
        assert!(!s.shown_mount_at_start(image, false, t0 + TOGGLE_HOLD));
    }

    #[test]
    fn a_locked_outcome_is_asked_about_once_and_never_for_mount_at_start() {
        let mut seen = HashMap::new();
        let asked = new_locks(&WindowFixture::Encrypted.snapshot(), &mut seen);
        let names: Vec<_> = asked.iter().filter_map(|p| p.file_stem()).collect();
        // "Taxes" was left locked by Mount at start.
        assert_eq!(names, ["Work files", "Old laptop backup"]);
        assert!(new_locks(&WindowFixture::Encrypted.snapshot(), &mut seen).is_empty());
    }

    // ---- clicks on the drawn window (headless frame loop) ----

    struct Win {
        h: UiHarness,
        size: (f32, f32),
        view: View,
        state: State,
    }

    impl Win {
        fn new(fixture: WindowFixture) -> Self {
            Self::showing(fixture, &fixture.snapshot(), &MACOS)
        }

        /// The window of `fixture`'s size showing `snapshot` as `profile` draws it.
        fn showing(
            fixture: WindowFixture,
            snapshot: &Snapshot,
            profile: &'static OsProfile,
        ) -> Self {
            let (w, h) = fixture.size();
            let size = (w, h);
            let mut h = UiHarness::new(size);
            h.theme = THEME;
            let view = view(snapshot, Path::new(HOME), profile);
            Self {
                h,
                size,
                view,
                state: State::default(),
            }
        }

        fn area(&self) -> Rect {
            Rect::new(0.0, 0.0, self.size.0, self.size.1)
        }

        /// One frame at `ms`; the window's frame report and the nodes it drew.
        fn frame(&mut self, ms: u64) -> (Frame, Vec<(Role, String, Rect)>) {
            self.h.at_ms(ms);
            let area = self.area();
            let (view, state) = (&self.view, &mut self.state);
            let mut frame = Frame::default();
            let (_, out) = self.h.frame(|ui| frame = draw(ui, area, view, state));
            let nodes = out
                .tree
                .nodes
                .iter()
                .map(|n| (n.role, n.name.clone(), n.bounds))
                .collect();
            (frame, nodes)
        }

        fn settle(&mut self) -> Vec<(Role, String, Rect)> {
            let mut nodes = Vec::new();
            for ms in [0, 100, 200, 400, 800] {
                nodes = self.frame(ms).1;
            }
            nodes
        }

        /// Clicks the node `name` of `role`; the frames after, merged.
        fn click(&mut self, role: Role, name: &str) -> Frame {
            let nodes = self.settle();
            let (_, _, b) = nodes
                .iter()
                .find(|(r, n, _)| *r == role && n == name)
                .unwrap_or_else(|| panic!("no {role:?} named {name:?}"));
            self.h.input.pointer_to(b.x + b.w / 2.0, b.y + b.h / 2.0);
            self.frame(900);
            self.h.input.click(PointerButton::Primary);
            self.frame(1000).0
        }
    }

    #[test]
    fn the_row_buttons_report_their_actions() {
        let mut w = Win::new(WindowFixture::Three);
        let backup = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        assert_eq!(
            w.click(Role::Button, "Mount").actions,
            [Action::Mount(backup)]
        );
        let mut w = Win::new(WindowFixture::Three);
        let at = PathBuf::from("/Users/me/chonk/Photos 2024");
        assert_eq!(
            w.click(Role::Button, "Eject").actions,
            [Action::Eject(at.clone())]
        );
        let mut w = Win::new(WindowFixture::Three);
        assert_eq!(w.click(Role::Button, "Open").actions, [Action::Open(at)]);
    }

    #[test]
    fn a_mount_that_finds_the_volume_locked_turns_into_the_unlock_sheet() {
        let mut w = Win::new(WindowFixture::Encrypted);
        let image = PathBuf::from("/Users/me/images/New.chonk");
        w.state.queue_sheet(image.clone());
        w.settle();
        let open = w.state.sheet.as_mut().expect("the mount sheet");
        let sent = open.confirm(Duration::ZERO, &sheet::Progress::Idle);
        assert_eq!(sent.actions.len(), 1);
        // The snapshot that follows: the mount ended in Locked.
        let mut item = w
            .view
            .images
            .items
            .iter()
            .find(|i| i.name == "Work files")
            .expect("a locked row")
            .clone();
        item.image = image.clone();
        item.progress = sheet::Progress::Locked(7);
        w.view.images.items.push(item);
        w.settle();
        let Some(Modal::Unlock(sheet)) = &w.state.modal else {
            panic!("{:?}", w.state.modal);
        };
        assert_eq!(sheet.image, image);
        assert!(w.state.sheet.is_none());
    }

    #[test]
    fn a_closed_unlock_sheet_stays_closed_for_the_mount_it_answered() {
        let mut state = State::default();
        let image = PathBuf::from("/a.chonk");
        state.dismissed.insert(image.clone());
        state.found_locked(image.clone());
        assert!(state.asks.is_empty());
        state.found_locked(image.clone());
        assert_eq!(state.asks, [image]);
    }

    #[test]
    fn the_toggle_reports_the_new_value_and_shows_it_at_once() {
        let mut w = Win::new(WindowFixture::Three);
        let datasets = PathBuf::from("/Users/me/images/Datasets.chonk");
        let f = w.click(Role::Switch, "Mount at start for Datasets");
        assert_eq!(f.actions, [Action::SetMountAtStart(datasets.clone(), true)]);
        assert!(
            w.state
                .shown_mount_at_start(&datasets, false, Duration::from_secs(1))
        );
    }

    #[test]
    fn the_header_button_and_the_empty_state_both_ask_for_a_file() {
        let mut w = Win::new(WindowFixture::Three);
        assert_eq!(
            w.click(Role::Button, MOUNT_FILE).actions,
            [Action::MountFile]
        );
        let mut w = Win::new(WindowFixture::Empty);
        assert_eq!(
            w.click(Role::Button, MOUNT_FILE).actions,
            [Action::MountFile]
        );
        // In the empty state the header carries no second button.
        let nodes = w.settle();
        let n = nodes
            .iter()
            .filter(|(r, name, _)| *r == Role::Button && name == MOUNT_FILE)
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn set_up_and_the_sidebar_show_settings() {
        let mut w = Win::new(WindowFixture::FirstRun);
        let f = w.click(Role::Button, "Set up\u{2026}");
        assert!(f.actions.is_empty(), "handled by the window");
        assert_eq!(w.state.section, Section::Settings);
        let mut w = Win::new(WindowFixture::Three);
        w.click(Role::ListItem, "Settings");
        assert_eq!(w.state.section, Section::Settings);
        w.click(Role::ListItem, "Images");
        assert_eq!(w.state.section, Section::Images);
    }

    #[test]
    fn check_setup_selects_settings_with_the_setup_in_view() {
        let mut w = Win::new(WindowFixture::StartFailed);
        let f = w.click(Role::Button, "Check setup\u{2026}");
        assert!(f.actions.is_empty(), "handled by the window");
        assert_eq!(w.state.section, Section::Settings);
        let nodes = w.settle();
        let setup = nodes
            .iter()
            .find(|(r, n, _)| *r == Role::Group && n == "Setup")
            .expect("the Setup panel");
        assert!(setup.2.y < 140.0, "at the top of the page: {:?}", setup.2);
    }

    #[test]
    fn settings_opens_scrolled_to_the_top_after_a_scrolled_list() {
        let mut w = Win::new(WindowFixture::TwentyFive);
        let row_y = |nodes: &[(Role, String, Rect)]| {
            nodes
                .iter()
                .find(|(r, n, _)| *r == Role::Group && n == "Photos 2024")
                .map(|(_, _, b)| b.y)
        };
        let before = row_y(&w.settle());
        w.h.input.pointer_to(500.0, 300.0);
        w.h.input.scroll_pixels(0.0, -400.0);
        w.frame(900);
        let after = row_y(&w.frame(1000).1);
        assert_ne!(before, after, "the list scrolled");
        w.click(Role::ListItem, "Settings");
        let nodes = w.settle();
        let setup = nodes
            .iter()
            .find(|(r, n, _)| *r == Role::Group && n == "Setup")
            .expect("the Setup panel");
        assert!(setup.2.y < 140.0, "{:?}", setup.2);
    }

    #[test]
    fn the_more_menu_offers_change_location_and_forget() {
        let backup = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        let mut w = Win::new(WindowFixture::Three);
        w.click(Role::Button, "More for Old laptop backup");
        assert_eq!(w.state.menu.as_deref(), Some(backup.as_path()));
        assert_eq!(
            w.click(Role::MenuItem, "Forget (keeps the file)").actions,
            [Action::Forget(backup.clone())]
        );
        assert_eq!(w.state.menu, None);
        // A mounted row has no "…".
        let mut w = Win::new(WindowFixture::Three);
        let nodes = w.settle();
        assert!(!nodes.iter().any(|(_, n, _)| n == "More for Photos 2024"));
    }

    #[test]
    fn change_location_opens_the_sheet_with_what_the_image_has() {
        let backup = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        let mut w = Win::new(WindowFixture::Three);
        w.click(Role::Button, "More for Old laptop backup");
        let f = w.click(Role::MenuItem, "Change location\u{2026}");
        assert!(f.actions.is_empty(), "the window handles it itself");
        assert_eq!(w.state.menu, None);
        let sheet = w.state.sheet.as_ref().expect("a sheet");
        assert_eq!(
            (sheet.image.as_path(), sheet.kind),
            (backup.as_path(), sheet::Kind::Change)
        );
        assert_eq!(sheet.location, "~/Mounts/backup");
    }

    #[test]
    fn a_press_on_the_title_strip_moves_the_window() {
        let mut w = Win::new(WindowFixture::Three);
        w.settle();
        w.h.input.pointer_to(400.0, 14.0);
        w.frame(900);
        w.h.input.click(PointerButton::Primary);
        assert!(w.frame(1000).0.drag);
        let mut w = Win::new(WindowFixture::Three);
        w.settle();
        w.h.input.pointer_to(400.0, 100.0);
        w.h.input.click(PointerButton::Primary);
        assert!(!w.frame(1000).0.drag);
    }
}
