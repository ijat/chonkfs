//! The Images section of the main window: one row per image, no cards (D25).
//!
//! [`view`] turns a snapshot into rows, words and the actions each state
//! allows (pure, tested without a window); [`draw`] paints that view inside the
//! page body. A row is a text column (name, state, location), the Mount at
//! start toggle (D36) and an actions column whose width is the widest any
//! state needs, so the toggle column lines up on every row.

use std::path::{Path, PathBuf};
use std::time::Duration;

use lune_ui::access::{Node, Role};
use lune_ui::icon;
use lune_ui::paint::{Painter, Rect};
use lune_ui::text::Spec;
use lune_ui::ui::{Sense, Ui};
use lune_ui::widgets::banner::EmptyState;
use lune_ui::widgets::button::{
    ButtonKind, ButtonOptions, IconButton, SMALL_HEIGHT, button_width_with,
};
use lune_ui::widgets::callout::CalloutOptions;
use lune_ui::widgets::menu::{MenuItem, MenuOptions, MenuPlace, MenuRow};
use lune_ui::widgets::popover::{PlaceAlign, Side};
use lune_ui::widgets::row;
use lune_ui::widgets::tone::Tone;

use super::menubar::{name_with_mark, style, text};
use super::sheet::Progress;
use super::window::{Action, State};
use super::words::{self, Line};
use crate::model::{ConvertKind, Lock, RowState, Snapshot};
use crate::mountpoint::{self, LettersInUse, TargetKind};
use crate::platform::profile::OsProfile;

/// Padding inside a row, left and right (the text inset) and top and bottom.
const PAD: f32 = 12.0;
/// The room between the three columns.
const COL_GAP: f32 = 16.0;
/// The toggle's width: the toggle column is at least this wide.
const TOGGLE: f32 = 40.0;
/// The gap above the "Check setup…" button, which sits under the state line.
const CHECK_GAP: f32 = 4.0;
/// The column header's height.
const HEAD: f32 = 28.0;
/// The name's line and the lines of state and location.
const NAME_LINE: f32 = 20.0;
const LINE: f32 = 16.0;
const LINE_GAP: f32 = 2.0;
/// The most lines a wrapped state line takes before it is cut with an ellipsis.
pub const MAX_STATE_LINES: usize = 3;
/// Between two buttons, and the side of the "More" button.
const BUTTON_GAP: f32 = 8.0;
const MORE: f32 = 24.0;
/// Space below the notice before the list.
const NOTICE_GAP: f32 = 16.0;
/// How long a toggle keeps the value the user set while the snapshot catches up.
pub(super) const TOGGLE_HOLD: Duration = Duration::from_secs(3);

/// The buttons a row can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Btn {
    /// Mount the image.
    Mount,
    /// Open the mounted volume in Finder.
    Open,
    /// Eject the mounted volume.
    Eject,
    /// Go to Settings, where the setup is checked.
    CheckSetup,
    /// Open the sheet that asks what opens a locked volume.
    Unlock,
    /// Open the sheet that asks whether a volume that isn't encrypted any
    /// more is to be mounted.
    MountAsk,
    /// Show the sheet of a running conversion again.
    Show,
}

impl Btn {
    fn label(self) -> &'static str {
        match self {
            Btn::Mount => "Mount",
            Btn::Open => "Open",
            Btn::Eject => "Eject",
            Btn::CheckSetup => "Check setup\u{2026}",
            Btn::Unlock => "Unlock\u{2026}",
            Btn::MountAsk => "Mount\u{2026}",
            Btn::Show => "Show\u{2026}",
        }
    }
}

/// A button of a row and whether it can be pressed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Button {
    /// Which.
    pub which: Btn,
    /// Drawn disabled when false.
    pub enabled: bool,
}

/// What the "More" menu of a row offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    /// Pick another folder to mount in.
    ChangeLocation,
    /// Encrypt a volume that isn't.
    Encrypt,
    /// Decrypt an encrypted volume.
    Decrypt,
    /// Drop the App's record of the image; the file is untouched.
    Forget,
}

impl MenuAction {
    fn label(self) -> &'static str {
        match self {
            MenuAction::ChangeLocation => "Change location\u{2026}",
            MenuAction::Encrypt => "Encrypt\u{2026}",
            MenuAction::Decrypt => "Decrypt\u{2026}",
            MenuAction::Forget => "Forget (keeps the file)",
        }
    }
}

/// One image of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The image's path (the row's identity).
    pub image: PathBuf,
    /// The volume name.
    pub name: String,
    /// The image's full path, for the name's tooltip.
    pub path: String,
    /// The state in words, in its tone if it has one.
    pub state: Line,
    /// Where it is or will be mounted, in words (home shown as `~`).
    pub location: Place,
    /// The same with the full path, for the tooltip.
    pub location_full: String,
    /// Mount at start is on.
    pub mount_at_start: bool,
    /// The buttons, first one primary.
    pub buttons: Vec<Button>,
    /// The "More" menu; empty draws no "…".
    pub menu: Vec<MenuAction>,
    /// The mount point of a live mount, for Open and Eject.
    pub mounted_at: Option<PathBuf>,
    /// The image's own location, if it has one (the sheet's field starts
    /// with it).
    pub stored_location: Option<PathBuf>,
    /// What the image is doing, for a sheet that follows its mount.
    pub progress: Progress,
    /// The lock mark: the volume is encrypted.
    pub encrypted: bool,
    /// What the image is doing, for the sheets that follow an unlock or a
    /// conversion.
    pub row: RowState,
    /// The key file the App remembers.
    pub key_file: Option<PathBuf>,
    /// The App knows a key for it is saved on this computer.
    pub saved_key: bool,
}

/// The location line: words around a path, so the path can be cut in the
/// middle while the words stay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The words before the path ("Mounts at ").
    pub prefix: String,
    /// The path as shown (home as `~`); empty when the line has none.
    pub path: String,
    /// The words after it (" (default)").
    pub suffix: String,
}

impl Place {
    /// The whole line.
    #[must_use]
    pub fn words(&self) -> String {
        format!("{}{}{}", self.prefix, self.path, self.suffix)
    }
}

/// Everything the Images section says for one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The first snapshot has arrived; before it the section draws nothing.
    pub loaded: bool,
    /// The page's subtitle.
    pub subtitle: String,
    /// The first-run notice, while the setup stops mounting (D9 rev 1).
    pub notice: Option<String>,
    /// The images, in the model's order.
    pub items: Vec<Item>,
    /// The user's home folder: `~` in paths, and what `~/` in a typed location
    /// means.
    pub home: PathBuf,
    /// The default folder from Settings.
    pub default_folder: Option<PathBuf>,
    /// What a mount point is on this OS.
    pub target: TargetKind,
    /// The drive letters in use now (the snapshot's); 0 where mount points
    /// are folders.
    pub letters_in_use: LettersInUse,
    /// Whether this computer can save a key, once known.
    pub can_save: Option<bool>,
    /// What the empty list says under its title (the OS's file manager is in
    /// it).
    pub empty_subtitle: String,
}

impl View {
    /// What the section shows before the controller's first snapshot.
    #[must_use]
    pub fn loading() -> Self {
        Self {
            loaded: false,
            subtitle: String::new(),
            notice: None,
            items: Vec::new(),
            home: PathBuf::new(),
            default_folder: None,
            target: TargetKind::Folders,
            letters_in_use: 0,
            can_save: None,
            empty_subtitle: String::new(),
        }
    }
}

/// `path` as the user writes it: under `home` it shows as `~/…`.
#[must_use]
pub fn tilde(path: &Path, home: &Path) -> String {
    if home.as_os_str().is_empty() || home == Path::new("/") {
        return path.display().to_string();
    }
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The notice the setup state asks for.
fn notice(setup: &crate::model::Setup, profile: &OsProfile) -> Option<String> {
    use crate::model::Setup;
    match setup {
        Setup::CantStart(line) => Some(format!(
            "chonkfs can't mount images yet: its mount tool doesn't start, most often because {} isn't installed. It said: {line}",
            profile.words.driver
        )),
        Setup::CliMissing => Some(
            "chonkfs can't mount images: its command-line tool is missing from the app. Reinstall chonkfs."
                .to_owned(),
        ),
        _ => None,
    }
}

/// Whether a row's volume is encrypted: the App's record says so, unless the
/// file was just found not to be, or is being converted (it is what it was
/// until the conversion replaces it).
#[must_use]
pub fn is_encrypted(state: &RowState, encrypted: bool) -> bool {
    match state {
        RowState::Locked(locked) => encrypted && locked.why != Lock::Downgraded,
        RowState::Converting(converting) => converting.kind == ConvertKind::Decrypt,
        _ => encrypted,
    }
}

/// The buttons and menu a row in `state` has (D49: an image that didn't
/// respond gets no new try this session). Forget needs a record (`known`);
/// `encrypted` says which way a conversion goes.
#[must_use]
pub fn actions(state: &RowState, known: bool, encrypted: bool) -> (Vec<Button>, Vec<MenuAction>) {
    let b = |which, enabled| Button { which, enabled };
    let more = || {
        let convert = if is_encrypted(state, encrypted) {
            MenuAction::Decrypt
        } else {
            MenuAction::Encrypt
        };
        let mut menu = vec![MenuAction::ChangeLocation, convert];
        if known {
            menu.push(MenuAction::Forget);
        }
        menu
    };
    match state {
        RowState::Mounted { .. } => (vec![b(Btn::Open, true), b(Btn::Eject, true)], Vec::new()),
        RowState::NotMounted { .. }
        | RowState::Converted { .. }
        | RowState::ConvertStopped { .. }
        | RowState::ConvertFailed { .. } => (vec![b(Btn::Mount, true)], more()),
        RowState::Locked(locked) if locked.why == Lock::Downgraded => {
            (vec![b(Btn::MountAsk, true)], more())
        }
        RowState::Locked(_) => (vec![b(Btn::Unlock, true)], more()),
        RowState::Converting(_) => (vec![b(Btn::Show, true)], Vec::new()),
        RowState::Waiting | RowState::Mounting => (vec![b(Btn::Mount, false)], Vec::new()),
        RowState::Ejecting => (vec![b(Btn::Open, false), b(Btn::Eject, false)], Vec::new()),
        RowState::Failed { .. } | RowState::Unconfirmed { .. } => {
            (vec![b(Btn::Mount, true), b(Btn::CheckSetup, true)], more())
        }
        RowState::NoAnswer { .. } => (vec![b(Btn::Mount, false)], Vec::new()),
    }
}

fn location_words(
    row: &crate::model::Row,
    show: &dyn Fn(&Path) -> String,
    profile: &OsProfile,
) -> Place {
    let place = |prefix: &str, path: String, suffix: &str| Place {
        prefix: prefix.to_owned(),
        path,
        suffix: suffix.to_owned(),
    };
    // A drive root reads `X:`: the backslash is the spelling of the registry.
    let show = |path: &Path| match mountpoint::letter_of(path) {
        Some(letter) if profile.target == TargetKind::DriveLetters => format!("{letter}:"),
        _ => show(path),
    };
    if let RowState::Mounted { at, .. } = &row.state {
        return place("Mounted at ", show(at), "");
    }
    match (&row.location, &row.default_target) {
        (Some(location), _) => place("Mounts at ", show(location), ""),
        (None, Some(target)) => place("Mounts at ", show(target), " (default)"),
        (None, None) => place(
            &format!("Mounts {} (default)", profile.words.default_place),
            String::new(),
            "",
        ),
    }
}

fn progress_of(state: &RowState) -> Progress {
    match state {
        RowState::Mounted { .. } => Progress::Mounted,
        RowState::NotMounted { .. }
        | RowState::Converted { .. }
        | RowState::ConvertStopped { .. } => Progress::Idle,
        RowState::Waiting | RowState::Mounting | RowState::Ejecting | RowState::Converting(_) => {
            Progress::Busy
        }
        RowState::Failed { line, .. } | RowState::ConvertFailed { line, .. } => {
            Progress::Failed(line.clone())
        }
        RowState::Locked(locked) => Progress::Locked(locked.serial),
        RowState::Unconfirmed { .. } | RowState::NoAnswer { .. } => Progress::Ended,
    }
}

/// The section's rows and words for `snapshot`; `home` is shown as `~` and
/// `profile` gives the OS's nouns.
#[must_use]
pub fn view(snapshot: &Snapshot, home: &Path, profile: &OsProfile) -> View {
    let items = snapshot
        .rows
        .iter()
        .map(|row| {
            let (buttons, menu) = actions(&row.state, row.remembered, row.encrypted);
            Item {
                image: row.image.clone(),
                name: row.name.clone(),
                path: row.image.display().to_string(),
                state: words::row_state(&row.state, &profile.words),
                location: location_words(row, &|p| tilde(p, home), profile),
                location_full: location_words(row, &|p| p.display().to_string(), profile).words(),
                mount_at_start: row.mount_at_start,
                buttons,
                menu,
                mounted_at: match &row.state {
                    RowState::Mounted { at, .. } => Some(at.clone()),
                    _ => None,
                },
                stored_location: row.location.clone(),
                progress: progress_of(&row.state),
                encrypted: is_encrypted(&row.state, row.encrypted),
                row: row.state.clone(),
                key_file: row.key_file.clone(),
                saved_key: row.saved_key,
            }
        })
        .collect();
    View {
        loaded: true,
        subtitle: words::header_status(&snapshot.menu),
        notice: notice(&snapshot.setup, profile),
        items,
        home: home.to_owned(),
        default_folder: snapshot.default_folder.clone(),
        target: profile.target,
        letters_in_use: snapshot.letters_in_use,
        can_save: snapshot.can_save,
        empty_subtitle: format!(
            "Double-click a .chonk file in {} to mount it, or choose one here.",
            profile.words.file_manager
        ),
    }
}

// ---- layout ------------------------------------------------------------------------------------

const BUTTON: ButtonOptions<'static> = ButtonOptions {
    kind: ButtonKind::Secondary,
    small: true,
    icon: None,
};

fn button_options(first: bool) -> ButtonOptions<'static> {
    ButtonOptions {
        kind: if first {
            ButtonKind::Primary
        } else {
            ButtonKind::Secondary
        },
        ..BUTTON
    }
}

/// The small ghost button under the state line of a row that failed to mount.
const CHECK_SETUP: ButtonOptions<'static> = ButtonOptions {
    kind: ButtonKind::Ghost,
    small: true,
    icon: None,
};

/// The width of a set of buttons, 8 apart.
fn set_width<H: Copy + PartialEq>(p: &mut Painter<'_, H>, buttons: &[Btn]) -> f32 {
    let sum: f32 = buttons
        .iter()
        .enumerate()
        .map(|(i, b)| button_width_with(p, b.label(), &button_options(i == 0)))
        .sum();
    sum + BUTTON_GAP * buttons.len().saturating_sub(1) as f32
}

/// The buttons of a row that stand in the actions column: all but "Check setup…".
fn column_buttons(item: &Item) -> Vec<Btn> {
    item.buttons
        .iter()
        .map(|b| b.which)
        .filter(|b| *b != Btn::CheckSetup)
        .collect()
}

/// The room for the buttons: the widest of Open and Eject, or a single one.
fn buttons_zone<H: Copy + PartialEq>(p: &mut Painter<'_, H>) -> f32 {
    let mut widest = set_width(p, &[Btn::Open, Btn::Eject]);
    for b in [Btn::Mount, Btn::Unlock, Btn::MountAsk, Btn::Show] {
        widest = widest.max(set_width(p, &[b]));
    }
    widest
}

/// The actions column's width: the buttons' room, a gap, and the slot of the
/// "More" button, which every row keeps so that the last button ends at the
/// same place on every row.
pub fn actions_width<H: Copy + PartialEq>(p: &mut Painter<'_, H>) -> f32 {
    buttons_zone(p) + BUTTON_GAP + MORE
}

/// The style of the column header's labels.
fn head_style(t: &lune_ui::theme::Theme) -> lune_ui::text::Style {
    style(t.font_s, LINE, t.fg_tertiary).medium()
}

/// The toggle column's width: its header label, and at least the toggle.
pub fn toggle_width<H: Copy + PartialEq>(p: &mut Painter<'_, H>) -> f32 {
    let t = p.theme;
    p.measure(&Spec::plain("Mount at start", head_style(&t)))
        .0
        .max(TOGGLE)
}

/// Where the three columns of a row `row_w` wide start, relative to the row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cols {
    /// The text column's left edge.
    pub text_x: f32,
    /// The text column's width.
    pub text_w: f32,
    /// The toggle column's left edge.
    pub toggle_x: f32,
    /// The toggle column's width.
    pub toggle_w: f32,
    /// The actions column's left edge.
    pub actions_x: f32,
    /// The actions column's width.
    pub actions_w: f32,
    /// Where the last button ends, the same on every row.
    pub buttons_right: f32,
}

/// The columns of a row `row_w` wide whose toggle column is `toggle_w` and
/// actions column `actions_w`.
#[must_use]
pub fn cols(row_w: f32, toggle_w: f32, actions_w: f32) -> Cols {
    let text_x = PAD;
    let actions_x = row_w - PAD - actions_w;
    let toggle_x = actions_x - COL_GAP - toggle_w;
    Cols {
        text_x,
        text_w: (toggle_x - COL_GAP - text_x).max(0.0),
        toggle_x,
        toggle_w,
        actions_x,
        actions_w,
        buttons_right: actions_x + actions_w - MORE - BUTTON_GAP,
    }
}

/// The x of each column button of `item` (relative to the row) and its width,
/// flush right against [`Cols::buttons_right`].
fn button_xs<H: Copy + PartialEq>(
    p: &mut Painter<'_, H>,
    item: &Item,
    c: &Cols,
) -> Vec<(Btn, f32, f32)> {
    let kinds = column_buttons(item);
    let mut x = c.buttons_right - set_width(p, &kinds);
    kinds
        .into_iter()
        .enumerate()
        .map(|(i, b)| {
            let w = button_width_with(p, b.label(), &button_options(i == 0));
            let at = x;
            x += w + BUTTON_GAP;
            (b, at, w)
        })
        .collect()
}

/// A row's height: padding, the name, `state_lines` of state, the "Check
/// setup…" button when the row has one, the location.
#[must_use]
pub fn row_height(state_lines: usize, check_setup: bool) -> f32 {
    let check = if check_setup {
        CHECK_GAP + SMALL_HEIGHT
    } else {
        0.0
    };
    2.0 * PAD + NAME_LINE + LINE_GAP + state_lines as f32 * LINE + check + LINE_GAP + LINE
}

/// Whether the row has the "Check setup…" button.
fn has_check_setup(item: &Item) -> bool {
    item.buttons.iter().any(|b| b.which == Btn::CheckSetup)
}

/// The separator `path` is written with: its first one, `/` when it has none
/// (a Windows path keeps `\`; on Unix the only separator is `/`).
pub(crate) fn separator_of(path: &str) -> char {
    path.chars()
        .find(|c| std::path::is_separator(*c))
        .unwrap_or('/')
}

/// The location line cut to `width`: the path loses its middle, never its last
/// component ("~/Documents/…/Old laptop backup"). When even the last component
/// doesn't fit, the whole line is returned for the caller to cut at its end.
pub fn fit_place<H: Copy + PartialEq>(
    p: &mut Painter<'_, H>,
    st: lune_ui::text::Style,
    place: &Place,
    width: f32,
) -> String {
    let wide = |p: &mut Painter<'_, H>, text: &str| p.measure(&Spec::plain(text, st)).0;
    if wide(p, &place.words()) <= width || place.path.is_empty() {
        return place.words();
    }
    let sep = separator_of(&place.path);
    let parts: Vec<&str> = place.path.split(std::path::is_separator).collect();
    let Some((last, head)) = parts.split_last() else {
        return place.words();
    };
    // The most leading components that still fit with "…/" and the last one.
    for keep in (0..head.len()).rev() {
        let lead = head[..keep].join(&sep.to_string());
        let path = if keep == 0 && place.path.starts_with(std::path::is_separator) {
            format!("{sep}\u{2026}{sep}{last}")
        } else if keep == 0 {
            format!("\u{2026}{sep}{last}")
        } else {
            format!("{lead}{sep}\u{2026}{sep}{last}")
        };
        let line = format!("{}{path}{}", place.prefix, place.suffix);
        if wide(p, &line) <= width {
            return line;
        }
    }
    place.words()
}

/// The state line cut to its lines: what is drawn, and whether text was left out.
pub struct StateLines {
    /// One spec per line drawn.
    pub lines: Vec<Spec>,
    /// The line was cut with an ellipsis (it is in the tooltip whole).
    pub cut: bool,
}

/// Lays the state line out in `width`: it wraps to up to [`MAX_STATE_LINES`]
/// lines, the last ending in an ellipsis when text is left over. Only a line
/// that quotes the CLI is ever that long.
pub fn state_lines<H: Copy + PartialEq>(
    p: &mut Painter<'_, H>,
    item: &Item,
    width: f32,
) -> StateLines {
    let t = p.theme;
    let color = item
        .state
        .tone
        .map_or(t.fg_secondary, |tone| tone.color(&t));
    wrap_lines(
        p,
        &item.state.text,
        style(t.font_s, LINE, color),
        width,
        MAX_STATE_LINES,
    )
}

/// `text` in `st` wrapped to `width` and cut to `max` lines: the last line
/// ends in an ellipsis when text is left over.
pub fn wrap_lines<H: Copy + PartialEq>(
    p: &mut Painter<'_, H>,
    text: &str,
    st: lune_ui::text::Style,
    width: f32,
    max: usize,
) -> StateLines {
    let spans = p.text_lines(&Spec::plain(text, st).wrapped(width));
    let piece = |s: usize, e: usize| text.get(s..e).unwrap_or_default().trim_end();
    if spans.len() <= max {
        // An empty text has no span: it still takes its line.
        let mut lines: Vec<Spec> = spans
            .iter()
            .map(|l| Spec::plain(piece(l.start, l.end), st))
            .collect();
        if lines.is_empty() {
            lines.push(Spec::plain("", st));
        }
        return StateLines { lines, cut: false };
    }
    let mut lines: Vec<Spec> = spans[..max - 1]
        .iter()
        .map(|l| Spec::plain(piece(l.start, l.end), st))
        .collect();
    let rest = text.get(spans[max - 1].start..).unwrap_or_default();
    lines.push(p.elide(&Spec::plain(rest, st), width));
    StateLines { lines, cut: true }
}

// ---- drawing -----------------------------------------------------------------------------------

/// Draws the section in `inner`, the page body's box, and returns the content's height.
/// What was clicked goes to `out`.
pub fn draw(
    ui: &mut Ui<'_>,
    inner: Rect,
    view: &View,
    state: &mut State,
    out: &mut Vec<Action>,
) -> f32 {
    if !view.loaded {
        return 0.0;
    }
    let mut y = inner.y;
    if let Some(words) = &view.notice {
        let r = ui.callout(
            "setup-notice",
            Rect::new(inner.x, y, inner.w, 0.0),
            &CalloutOptions {
                tone: Tone::Warn,
                icon: icon::WARNING,
                text: words,
                figure: None,
                action: Some("Set up\u{2026}"),
                announce: false,
            },
        );
        if r.action.is_some_and(|a| a.clicked) {
            out.push(Action::ShowSetup);
        }
        y += r.height + NOTICE_GAP;
    }
    if view.items.is_empty() {
        let room = Rect::new(inner.x, y, inner.w, (inner.bottom() - y).max(160.0));
        let picked = ui.empty_state(
            "empty",
            room,
            &EmptyState {
                image: None,
                title: "No images yet",
                subtitle: &view.empty_subtitle,
                actions: &["Mount a file\u{2026}"],
            },
        );
        if picked.is_some() {
            out.push(Action::MountFile);
        }
        return room.bottom() - inner.y;
    }
    let t = *ui.theme();
    let actions_w = actions_width(ui.painter());
    let toggle_w = toggle_width(ui.painter());
    let c = cols(inner.w, toggle_w, actions_w);

    // The column header, with its hairline.
    let head = head_style(&t);
    text(
        ui,
        "head-image",
        (inner.x + c.text_x, y + (HEAD - LINE) / 2.0),
        c.text_w,
        "Image",
        head,
    );
    text(
        ui,
        "head-start",
        (inner.x + c.toggle_x, y + (HEAD - LINE) / 2.0),
        c.toggle_w,
        "Mount at start",
        head,
    );
    ui.painter().fill(
        Rect::new(inner.x, y + HEAD - 1.0, inner.w, 1.0),
        0.0,
        t.border_subtle,
    );
    y += HEAD;

    let last = view.items.len() - 1;
    for (i, item) in view.items.iter().enumerate() {
        let lines = state_lines(ui.painter(), item, c.text_w);
        let h = row_height(lines.lines.len(), has_check_setup(item));
        let at = Rect::new(inner.x, y, inner.w, h);
        ui.scope(&item.image, |ui| {
            item_row(ui, at, item, &lines, &c, state, out)
        });
        y += h;
        if i != last {
            ui.painter().fill(
                Rect::new(inner.x + PAD, y, inner.w - 2.0 * PAD, 1.0),
                0.0,
                t.border_subtle,
            );
            y += 1.0;
        }
    }
    if let Some(open) = &state.menu
        && !view.items.iter().any(|item| item.image == *open)
    {
        state.menu = None;
    }
    y - inner.y
}

/// One row in `at`.
fn item_row(
    ui: &mut Ui<'_>,
    at: Rect,
    item: &Item,
    lines: &StateLines,
    c: &Cols,
    state: &mut State,
    out: &mut Vec<Action>,
) {
    let t = *ui.theme();
    // The row's look: no fill at rest, the hover fill under the pointer.
    let hover_id = ui.id("hover");
    let [cr, cg, cb, _] = t.surface_hover;
    let target = if ui.pointer_in(at) {
        t.surface_hover
    } else {
        [cr, cg, cb, 0]
    };
    let fill = ui.animate_color(hover_id, target, &row::HOVER);
    if fill[3] > 0 {
        ui.painter().fill(at, row::RADIUS, fill);
    }
    let mut node = Node::new(ui.id("row"), Role::Group, &item.name, at);
    node.description = Some(if item.encrypted {
        format!("Encrypted. {}", item.state.text)
    } else {
        item.state.text.clone()
    });
    ui.node_container(node, |ui| {
        let tx = at.x + c.text_x;
        let name_y = at.y + PAD;
        // Before the name, so that the lock mark's own tooltip is on top.
        tip(
            ui,
            "name-tip",
            Rect::new(tx, name_y, c.text_w, NAME_LINE),
            &item.path,
        );
        name_with_mark(
            ui,
            (tx, name_y),
            c.text_w,
            &item.name,
            style(t.font_base, NAME_LINE, t.fg_primary),
            item.encrypted,
        );

        let state_y = name_y + NAME_LINE + LINE_GAP;
        for (i, spec) in lines.lines.iter().enumerate() {
            ui.painter().text(spec, tx, state_y + i as f32 * LINE);
        }
        let state_h = lines.lines.len() as f32 * LINE;
        let sid = ui.id("state");
        ui.node(Node::new(
            sid,
            Role::StaticText,
            &item.state.text,
            Rect::new(tx, state_y, c.text_w, state_h),
        ));
        if lines.cut {
            tip(
                ui,
                "state-tip",
                Rect::new(tx, state_y, c.text_w, state_h),
                &item.state.text,
            );
        }

        let mut below = state_y + state_h;
        if has_check_setup(item) {
            let label = Btn::CheckSetup.label();
            let w = button_width_with(ui.painter(), label, &CHECK_SETUP);
            let r = Rect::new(tx - 12.0, below + CHECK_GAP, w, SMALL_HEIGHT);
            if ui
                .button_with("check-setup", r, label, &CHECK_SETUP)
                .clicked
            {
                out.push(Action::ShowSetup);
            }
            below += CHECK_GAP + SMALL_HEIGHT;
        }
        let loc_y = below + LINE_GAP;
        let loc_style = style(t.font_s, LINE, t.fg_tertiary);
        let words = fit_place(ui.painter(), loc_style, &item.location, c.text_w);
        text(ui, "location", (tx, loc_y), c.text_w, &words, loc_style);
        tip(
            ui,
            "location-tip",
            Rect::new(tx, loc_y, c.text_w, LINE),
            &item.location_full,
        );

        toggle(ui, at, c, item, state, out);
        buttons(ui, at, c, item, state, out);
    });
}

/// A tooltip over `rect` (a hover-only hit region).
pub(super) fn tip(ui: &mut Ui<'_>, key: &str, rect: Rect, words: &str) {
    let id = ui.id(key);
    let resp = ui.interact(id, rect, Sense::HOVER);
    ui.tooltip(&resp, words);
}

/// The Mount at start toggle, centred in its column's row; it keeps the value
/// the user set until the snapshot says the same (or [`TOGGLE_HOLD`] passes).
fn toggle(
    ui: &mut Ui<'_>,
    at: Rect,
    c: &Cols,
    item: &Item,
    state: &mut State,
    out: &mut Vec<Action>,
) {
    let now = ui.time();
    let mut on = state.shown_mount_at_start(&item.image, item.mount_at_start, now);
    let r = Rect::new(at.x + c.toggle_x, at.y + (at.h - 20.0) / 2.0, 40.0, 20.0);
    let resp = ui.toggle(
        "start",
        r,
        &mut on,
        &format!("Mount at start for {}", item.name),
    );
    if resp.changed {
        state.set_mount_at_start(&item.image, on, now);
        out.push(Action::SetMountAtStart(item.image.clone(), on));
    }
}

/// The buttons, flush right against [`Cols::buttons_right`], and the "More"
/// button in the slot at the column's far right.
fn buttons(
    ui: &mut Ui<'_>,
    at: Rect,
    c: &Cols,
    item: &Item,
    state: &mut State,
    out: &mut Vec<Action>,
) {
    let by = at.y + (at.h - SMALL_HEIGHT) / 2.0;
    let placed = button_xs(ui.painter(), item, c);
    for (i, (which, x, w)) in placed.into_iter().enumerate() {
        let enabled = item
            .buttons
            .iter()
            .find(|b| b.which == which)
            .is_some_and(|b| b.enabled);
        let opts = button_options(i == 0);
        let resp = ui.with_enabled(enabled, |ui| {
            ui.button_with(
                which.label(),
                Rect::new(at.x + x, by, w, SMALL_HEIGHT),
                which.label(),
                &opts,
            )
        });
        if resp.clicked {
            let mount_point = item.mounted_at.clone();
            match which {
                Btn::Mount => out.push(Action::Mount(item.image.clone())),
                Btn::Open => out.extend(mount_point.map(Action::Open)),
                Btn::Eject => out.extend(mount_point.map(Action::Eject)),
                Btn::CheckSetup => out.push(Action::ShowSetup),
                Btn::Unlock | Btn::MountAsk => out.push(Action::OpenUnlock(item.image.clone())),
                Btn::Show => out.push(Action::ShowProgress(item.image.clone())),
            }
        }
    }
    if !item.menu.is_empty() {
        let x = at.x + c.actions_x + c.actions_w - MORE;
        let resp = ui.icon_button(
            "more",
            Rect::new(x, by, MORE, MORE),
            &IconButton {
                glyph: icon::ELLIPSIS,
                glyph_size: 16.0,
                color: None,
                radius: 4.0,
                name: &format!("More for {}", item.name),
            },
        );
        ui.tooltip(&resp, "More");
        if resp.clicked {
            state.menu = Some(item.image.clone());
        }
        if state.menu.as_deref() == Some(item.image.as_path()) {
            menu(ui, &resp, item, state, out);
        }
    }
}

/// The open "More" menu of a row, under its button.
fn menu(
    ui: &mut Ui<'_>,
    anchor: &lune_ui::ui::Response,
    item: &Item,
    state: &mut State,
    out: &mut Vec<Action>,
) {
    let rows: Vec<MenuRow<'_>> = item
        .menu
        .iter()
        .map(|m| {
            MenuRow::Entry(MenuItem {
                text: m.label(),
                ..MenuItem::default()
            })
        })
        .collect();
    let answer = ui.menu_with(
        "menu",
        &rows,
        &MenuOptions {
            place: MenuPlace::Anchor {
                rect: anchor.rect,
                side: Side::Bottom,
                align: PlaceAlign::End,
                gap: 4.0,
            },
            anchor_id: Some(anchor.id),
            name: "More",
        },
    );
    if let Some(i) = answer.picked {
        out.push(match item.menu[i] {
            MenuAction::ChangeLocation => Action::ChangeLocation(item.image.clone()),
            MenuAction::Encrypt => Action::Encrypt(item.image.clone()),
            MenuAction::Decrypt => Action::Decrypt(item.image.clone()),
            MenuAction::Forget => Action::Forget(item.image.clone()),
        });
        state.menu = None;
    } else if answer.dismissed {
        state.menu = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::profile::{MACOS, WINDOWS};
    use chonkfs_registry::status::Squeeze;

    use crate::model::{ConvertStep, Converting, EjectNote, Locked, Setup};
    use crate::ui::fixtures::WindowFixture;
    use crate::ui::theme::THEME;

    const HOME: &str = "/Users/me";

    fn view_of(f: WindowFixture) -> View {
        view(&f.snapshot(), Path::new(HOME), &MACOS)
    }

    fn state_of(f: WindowFixture, name: &str) -> RowState {
        f.snapshot()
            .rows
            .into_iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("{name} is in the fixture"))
            .state
    }

    fn labels(b: &[Button]) -> Vec<(&'static str, bool)> {
        b.iter().map(|b| (b.which.label(), b.enabled)).collect()
    }

    #[test]
    fn a_locked_or_converting_row_has_its_own_button() {
        let locked = |why| {
            RowState::Locked(Locked {
                why,
                line: None,
                info: None,
                open_after: false,
                at_start: false,
                serial: 1,
                tried: None,
            })
        };
        let table = |s: &RowState, encrypted| {
            let (b, m) = actions(s, true, encrypted);
            (labels(&b), m)
        };
        let menu = |convert| vec![MenuAction::ChangeLocation, convert, MenuAction::Forget];
        assert_eq!(
            table(&locked(Lock::NeedsKey), true),
            (vec![("Unlock\u{2026}", true)], menu(MenuAction::Decrypt))
        );
        // The file was found not to be encrypted: the record's word is old.
        assert_eq!(
            table(&locked(Lock::Downgraded), true),
            (vec![("Mount\u{2026}", true)], menu(MenuAction::Encrypt))
        );
        let converting = RowState::Converting(Converting {
            kind: ConvertKind::Encrypt,
            step: ConvertStep::Preparing,
            cancelling: false,
        });
        assert_eq!(
            table(&converting, false),
            (vec![("Show\u{2026}", true)], vec![])
        );
        let idle = RowState::NotMounted { last_figures: None };
        assert_eq!(
            table(&idle, true),
            (vec![("Mount", true)], menu(MenuAction::Decrypt))
        );
    }

    #[test]
    fn the_action_table_per_state() {
        let t = |s: &RowState, known| {
            let (b, m) = actions(s, known, false);
            (labels(&b), m)
        };
        let mounted = state_of(WindowFixture::Three, "Photos 2024");
        assert_eq!(
            t(&mounted, true),
            (vec![("Open", true), ("Eject", true)], vec![])
        );
        let idle = RowState::NotMounted { last_figures: None };
        assert_eq!(
            t(&idle, true),
            (
                vec![("Mount", true)],
                vec![
                    MenuAction::ChangeLocation,
                    MenuAction::Encrypt,
                    MenuAction::Forget,
                ]
            )
        );
        // Forget needs a record.
        assert_eq!(
            t(&idle, false),
            (
                vec![("Mount", true)],
                vec![MenuAction::ChangeLocation, MenuAction::Encrypt]
            )
        );
        for s in [RowState::Waiting, RowState::Mounting] {
            assert_eq!(t(&s, true), (vec![("Mount", false)], vec![]));
        }
        assert_eq!(
            t(&RowState::Ejecting, true),
            (vec![("Open", false), ("Eject", false)], vec![])
        );
        for s in [
            RowState::Failed {
                line: "x".into(),
                at_start: false,
            },
            RowState::Unconfirmed {
                line: "x".into(),
                at_start: true,
            },
        ] {
            assert_eq!(
                t(&s, true),
                (
                    vec![("Mount", true), ("Check setup\u{2026}", true)],
                    vec![
                        MenuAction::ChangeLocation,
                        MenuAction::Encrypt,
                        MenuAction::Forget,
                    ]
                )
            );
        }
        assert_eq!(
            t(&RowState::NoAnswer { at_start: true }, true),
            (vec![("Mount", false)], vec![])
        );
        // Whatever a mounted row's note says, it keeps Open and Eject.
        let busy = state_of(WindowFixture::States, "Busy");
        assert!(matches!(
            busy,
            RowState::Mounted {
                eject: Some(EjectNote::Busy(_)),
                ..
            }
        ));
        assert_eq!(t(&busy, true).0, [("Open", true), ("Eject", true)]);
    }

    #[test]
    fn three_images_say_state_ratio_and_place() {
        let v = view_of(WindowFixture::Three);
        assert_eq!(v.subtitle, "1 mounted \u{b7} 8.5 GB saved");
        let [photos, backup, datasets] = &v.items[..] else {
            panic!("three items");
        };
        assert_eq!(
            photos.state.text,
            "Mounted \u{b7} 3.2\u{d7} smaller \u{b7} squeezing 42 %"
        );
        assert_eq!(photos.location.words(), "Mounted at ~/chonk/Photos 2024");
        assert_eq!(
            photos.location_full,
            "Mounted at /Users/me/chonk/Photos 2024"
        );
        assert!(photos.mount_at_start);
        assert_eq!(
            backup.state.text,
            "Not mounted \u{b7} 3.1\u{d7} smaller when last mounted"
        );
        assert_eq!(backup.location.words(), "Mounts at ~/Mounts/backup");
        assert_eq!(datasets.state.text, "Not mounted");
        assert_eq!(
            datasets.location.words(),
            "Mounts at ~/chonk/Datasets (default)"
        );
        assert_eq!(datasets.path, "/Users/me/images/Datasets.chonk");
    }

    #[test]
    fn a_failed_mount_at_start_says_why_and_wraps() {
        let v = view_of(WindowFixture::StartFailed);
        let music = &v.items[1];
        assert_eq!(
            music.state,
            Line::toned(
                "Didn't mount at start: mount point /Users/me/chonk/Music is not empty",
                Tone::Err
            )
        );
        assert!(music.mount_at_start);
        let none = view(
            &{
                let mut s = WindowFixture::Three.snapshot();
                s.rows[2].default_target = None;
                s
            },
            Path::new(HOME),
            &MACOS,
        );
        assert_eq!(
            none.items[2].location.words(),
            "Mounts under /Volumes (default)"
        );
    }

    #[test]
    fn first_run_and_the_empty_state() {
        let empty = view_of(WindowFixture::Empty);
        assert!(empty.loaded && empty.items.is_empty() && empty.notice.is_none());
        assert_eq!(empty.subtitle, "Nothing mounted");
        let first = view_of(WindowFixture::FirstRun);
        assert!(first.items.is_empty());
        let notice = first.notice.expect("a notice");
        assert!(notice.starts_with("chonkfs can't mount images yet: its mount tool doesn't start"));
        assert!(notice.ends_with("libfuse3.4.dylib"));
        let mut s = WindowFixture::Empty.snapshot();
        s.setup = Setup::CliMissing;
        assert_eq!(
            view(&s, Path::new(HOME), &MACOS).notice.as_deref(),
            Some(
                "chonkfs can't mount images: its command-line tool is missing from the app. Reinstall chonkfs."
            )
        );
        for ok in [
            Setup::NotChecked,
            Setup::Checking,
            Setup::Ready,
            Setup::TrialFailed("x".into()),
            Setup::NoAnswer,
        ] {
            s.setup = ok;
            assert_eq!(view(&s, Path::new(HOME), &MACOS).notice, None);
        }
        assert!(!View::loading().loaded);
    }

    #[test]
    fn home_shows_as_a_tilde_only_as_a_whole_path_component() {
        let home = Path::new(HOME);
        assert_eq!(tilde(Path::new("/Users/me"), home), "~");
        assert_eq!(tilde(Path::new("/Users/me/a b"), home), "~/a b");
        assert_eq!(tilde(Path::new("/Users/meow/x"), home), "/Users/meow/x");
        assert_eq!(tilde(Path::new("/x"), Path::new("")), "/x");
        assert_eq!(tilde(Path::new("/x"), Path::new("/")), "/x");
    }

    #[test]
    fn heights_grow_by_a_line_per_wrapped_line() {
        assert_eq!(row_height(1, false), 80.0);
        assert_eq!(row_height(2, false), 96.0);
        assert_eq!(row_height(MAX_STATE_LINES, false), 112.0);
        // "Check setup…" adds its 24 px and the 4 above it.
        assert_eq!(row_height(1, true), 108.0);
    }

    fn painter(text: &mut lune_ui::text::TextCache) -> Painter<'_, ()> {
        let win = Rect::new(0.0, 0.0, 4096.0, 4096.0);
        Painter::new(2.0, win, text, None, THEME)
    }

    #[test]
    fn a_long_failure_wraps_to_three_lines_and_is_cut_after_that() {
        let mut text = crate::ui::fonts::text_cache();
        let mut p = painter(&mut text);
        let mut item = view_of(WindowFixture::StartFailed).items.remove(1);
        let short = state_lines(&mut p, &item, 4000.0);
        assert_eq!((short.lines.len(), short.cut), (1, false));
        let two = state_lines(&mut p, &item, 330.0);
        assert!(two.lines.len() >= 2 && !two.cut, "{}", two.lines.len());
        item.state.text = format!("Didn't mount: {}", "mount point is not empty ".repeat(20));
        let cut = state_lines(&mut p, &item, 300.0);
        assert_eq!((cut.lines.len(), cut.cut), (MAX_STATE_LINES, true));
    }

    /// The columns of a row in a window of fixture `f`: the page body's inner
    /// width is the window less the sidebar, the page margins and its padding.
    fn columns_of(p: &mut Painter<'_, ()>, f: WindowFixture) -> Cols {
        let row_w = f.size().0 - 208.0 - 16.0 - 32.0;
        cols(row_w, toggle_width(p), actions_width(p))
    }

    #[test]
    fn the_text_column_keeps_its_room_and_no_other_state_line_wraps_or_is_cut() {
        let mut text = crate::ui::fonts::text_cache();
        let mut p = painter(&mut text);
        for f in WindowFixture::ALL {
            let c = columns_of(&mut p, f);
            let (w, _) = f.size();
            // The room the redo asked for: 360 px at 900 wide, 220 at the least size of 760.
            let least = if w >= 900.0 { 360.0 } else { 220.0 };
            assert!(
                c.text_w >= least,
                "{}: text column {} px",
                f.name(),
                c.text_w
            );
            let snapshot = f.snapshot();
            for (row, item) in snapshot.rows.iter().zip(view_of(f).items) {
                // Only the lines that quote the CLI may run past one line.
                if matches!(
                    row.state,
                    RowState::Failed { .. }
                        | RowState::Unconfirmed { .. }
                        | RowState::NoAnswer { .. }
                        | RowState::Mounted {
                            eject: Some(EjectNote::Failed(_)),
                            ..
                        }
                ) {
                    continue;
                }
                let lines = state_lines(&mut p, &item, c.text_w);
                // At the least size a line may take a second line; it is never cut.
                // A waiting squeeze says when it last ran and when it runs next, so
                // it may take one line more.
                let waiting = matches!(
                    &row.state,
                    RowState::Mounted { squeeze: Some(s), .. } if s.state == Squeeze::Waiting
                );
                let most = (if w >= 900.0 { 1 } else { 2 }) + usize::from(waiting);
                assert!(
                    !lines.cut && lines.lines.len() <= most,
                    "{}: {:?} takes {} lines (cut {}) in {} px",
                    f.name(),
                    item.state.text,
                    lines.lines.len(),
                    lines.cut,
                    c.text_w,
                );
            }
        }
        // The instrument sees a line that is too long.
        let mut item = view_of(WindowFixture::Three).items.remove(0);
        item.state.text = "x".repeat(300);
        assert!(state_lines(&mut p, &item, 200.0).cut);
    }

    #[test]
    fn the_last_button_ends_in_the_same_place_on_every_row() {
        let mut text = crate::ui::fonts::text_cache();
        let mut p = painter(&mut text);
        for f in WindowFixture::ALL {
            let c = columns_of(&mut p, f);
            for item in view_of(f).items {
                let placed = button_xs(&mut p, &item, &c);
                let (_, x, w) = *placed.last().expect("every state has a button");
                assert!(
                    (x + w - c.buttons_right).abs() < 0.01,
                    "{}: {} ends at {}",
                    f.name(),
                    item.name,
                    x + w
                );
                // Buttons stay in the room, left of the "More" slot.
                assert!(placed[0].1 >= c.actions_x - 0.01, "{}", item.name);
                assert!(c.buttons_right + BUTTON_GAP + MORE <= c.actions_x + c.actions_w + 0.01);
            }
        }
    }

    #[test]
    fn check_setup_stands_under_the_state_line_not_in_the_actions_column() {
        for f in [WindowFixture::StartFailed, WindowFixture::States] {
            for item in view_of(f).items {
                let column = column_buttons(&item);
                assert!(!column.contains(&Btn::CheckSetup));
            }
        }
        let item = view_of(WindowFixture::StartFailed).items.remove(1);
        assert!(has_check_setup(&item));
        assert_eq!(column_buttons(&item), [Btn::Mount]);
    }

    #[test]
    fn a_long_location_loses_its_middle_and_keeps_its_last_folder() {
        let mut text = crate::ui::fonts::text_cache();
        let mut p = painter(&mut text);
        let t = THEME;
        let st = style(t.font_s, LINE, t.fg_tertiary);
        let c = columns_of(&mut p, WindowFixture::LongPaths);
        let mut cut_seen = false;
        for item in view_of(WindowFixture::LongPaths).items {
            let line = fit_place(&mut p, st, &item.location, c.text_w);
            let last = item.location.path.rsplit('/').next().expect("a component");
            assert!(line.ends_with(last), "{line:?} must end with {last:?}");
            let width = p.measure(&Spec::plain(&line, st)).0;
            if width > c.text_w {
                // Only when even "…/<last folder>" doesn't fit: the whole line, cut at its end.
                assert_eq!(line, item.location.words());
                let alone = format!("\u{2026}/{last}");
                assert!(
                    p.measure(&Spec::plain(&alone, st)).0
                        + p.measure(&Spec::plain(&item.location.prefix, st)).0
                        > c.text_w
                );
            }
            cut_seen |= line.contains('\u{2026}');
        }
        assert!(cut_seen, "the fixture has a path that needs cutting");
        // The shape of a cut, and a path that fits is left alone.
        let place = Place {
            prefix: "Mounts at ".into(),
            path: "~/Documents/Projects/Clients/Old laptop backup".into(),
            suffix: String::new(),
        };
        assert_eq!(fit_place(&mut p, st, &place, 4000.0), place.words());
        let room = p
            .measure(&Spec::plain(
                "Mounts at ~/Documents/\u{2026}/Old laptop backup",
                st,
            ))
            .0;
        assert_eq!(
            fit_place(&mut p, st, &place, room + 1.0),
            "Mounts at ~/Documents/\u{2026}/Old laptop backup"
        );
        // Too narrow even for the last folder: the whole line, for an end cut.
        assert_eq!(fit_place(&mut p, st, &place, 10.0), place.words());
        // A default's suffix stays.
        let default = Place {
            prefix: "Mounts at ".into(),
            path: "/Users/me/Documents/Projects/Datasets".into(),
            suffix: " (default)".into(),
        };
        let line = fit_place(&mut p, st, &default, 190.0);
        assert!(line.ends_with("Datasets (default)"), "{line}");
    }

    #[test]
    fn a_cut_path_keeps_the_separator_the_os_writes_it_with() {
        let sep = std::path::MAIN_SEPARATOR;
        let path = [
            "X:",
            "Documents",
            "Projects",
            "Clients",
            "Old laptop backup",
        ]
        .join("\u{0}");
        let path = path.replace('\u{0}', &sep.to_string());
        assert_eq!(separator_of(&path), sep);
        assert_eq!(separator_of("nothing"), '/');
        let mut text = crate::ui::fonts::text_cache();
        let mut p = painter(&mut text);
        let t = THEME;
        let st = style(t.font_s, LINE, t.fg_tertiary);
        let place = Place {
            prefix: "Mounts at ".into(),
            path: path.clone(),
            suffix: String::new(),
        };
        let expected = format!("Mounts at X:{sep}Documents{sep}\u{2026}{sep}Old laptop backup");
        let room = p.measure(&Spec::plain(&expected, st)).0;
        assert_eq!(fit_place(&mut p, st, &place, room + 1.0), expected);
    }

    #[test]
    fn on_drive_letters_a_saved_letter_reads_x_and_none_reads_the_default_words() {
        let s = WindowFixture::Letters.snapshot();
        let v = view(&s, Path::new(HOME), &WINDOWS);
        assert_eq!(v.target, TargetKind::DriveLetters);
        assert_eq!(v.letters_in_use, s.letters_in_use);
        // Mounted at Z:, saved at Y:, and no letter.
        assert_eq!(v.items[0].location.words(), "Mounted at Z:");
        assert_eq!(v.items[1].location.words(), "Mounts at Y:");
        assert_eq!(
            v.items[2].location.words(),
            "Mounts at a free drive letter, nearest Z: (default)"
        );
        // What the tooltip says is the registry's spelling.
        assert_eq!(v.items[1].location_full, "Mounts at Y:");
        assert_eq!(
            v.items[1].stored_location.as_deref(),
            Some(Path::new("Y:\\")),
            "the stored location is the drive root"
        );
        // A folder is shown as before, on the Mac's profile.
        let v = view(&WindowFixture::Three.snapshot(), Path::new(HOME), &MACOS);
        assert_eq!(v.target, TargetKind::Folders);
        assert_eq!(v.items[1].location.words(), "Mounts at ~/Mounts/backup");
    }

    #[test]
    fn the_columns_line_up_across_rows() {
        let c = cols(600.0, 80.0, 150.0);
        assert_eq!(c.text_x, 12.0);
        assert_eq!(c.actions_x, 600.0 - 12.0 - 150.0);
        assert_eq!(c.toggle_x, c.actions_x - 16.0 - 80.0);
        assert_eq!(c.text_w, c.toggle_x - 16.0 - 12.0);
        // The More slot is the column's last 24 px, 8 after the buttons.
        assert_eq!(c.buttons_right, c.actions_x + 150.0 - 24.0 - 8.0);
        assert_eq!(cols(10.0, 80.0, 200.0).text_w, 0.0);
    }

    #[test]
    fn the_windows_words_name_file_explorer_dokany_and_the_drive_letter() {
        let mut s = WindowFixture::Three.snapshot();
        s.rows[2].default_target = None;
        let v = view(&s, Path::new(HOME), &WINDOWS);
        assert_eq!(
            v.items[2].location.words(),
            "Mounts at a free drive letter, nearest Z: (default)"
        );
        assert_eq!(
            v.empty_subtitle,
            "Double-click a .chonk file in File Explorer to mount it, or choose one here."
        );
        let mut s = WindowFixture::Three.snapshot();
        s.setup = crate::model::Setup::CantStart("x".into());
        let notice = view(&s, Path::new(HOME), &WINDOWS).notice.expect("notice");
        assert!(
            notice.contains("most often because Dokany 2 isn't installed"),
            "{notice}"
        );
        // And the Mac's are what they were.
        assert_eq!(
            view(&WindowFixture::Three.snapshot(), Path::new(HOME), &MACOS).empty_subtitle,
            "Double-click a .chonk file in Finder to mount it, or choose one here."
        );
    }

    #[test]
    fn a_converting_row_is_marked_as_what_the_file_still_is() {
        for (kind, marked) in [(ConvertKind::Encrypt, false), (ConvertKind::Decrypt, true)] {
            let state = RowState::Converting(Converting {
                kind,
                step: ConvertStep::Preparing,
                cancelling: false,
            });
            for record in [false, true] {
                assert_eq!(is_encrypted(&state, record), marked, "{kind:?} {record}");
            }
        }
    }

    #[test]
    fn an_encrypted_row_is_marked_and_says_so() {
        let view = view_of(WindowFixture::Encrypted);
        let marked: Vec<(&str, bool)> = view
            .items
            .iter()
            .map(|i| (i.name.as_str(), i.encrypted))
            .collect();
        assert!(marked.contains(&("Work files", true)));
        // Being encrypted: not encrypted yet.
        assert!(marked.contains(&("Datasets", false)));
        // Found not to be encrypted any more: no mark.
        assert!(marked.contains(&("Old laptop backup", false)));
        let mut h = lune_ui::testing::UiHarness::new((900.0, 700.0));
        h.theme = THEME;
        let mut state = crate::ui::window::State::default();
        let mut actions = Vec::new();
        let mut nodes = Vec::new();
        for ms in [0, 100] {
            h.at_ms(ms);
            let (_, out) = h.frame(|ui| {
                let area = ui.painter().window;
                draw(ui, area, &view, &mut state, &mut actions);
            });
            nodes = out.tree.nodes.clone();
        }
        let marks = nodes.iter().filter(|n| n.name == "Encrypted").count();
        assert_eq!(marks, view.items.iter().filter(|i| i.encrypted).count());
        let row = nodes
            .iter()
            .find(|n| n.role == Role::Group && n.name == "Work files")
            .expect("the row");
        assert_eq!(row.description.as_deref(), Some("Encrypted. Locked"));
    }
}
