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

use super::menubar::{style, text};
use super::window::{Action, State};
use super::words::{self, Line};
use crate::model::{RowState, Snapshot};

/// Padding inside a row, left and right (the text inset) and top and bottom.
const PAD: f32 = 12.0;
/// The room between the three columns.
const COL_GAP: f32 = 16.0;
/// The Mount at start column's width.
const TOGGLE_COL: f32 = 112.0;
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
}

impl Btn {
    fn label(self) -> &'static str {
        match self {
            Btn::Mount => "Mount",
            Btn::Open => "Open",
            Btn::Eject => "Eject",
            Btn::CheckSetup => "Check setup\u{2026}",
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
    /// Drop the App's record of the image; the file is untouched.
    Forget,
}

impl MenuAction {
    fn label(self) -> &'static str {
        match self {
            MenuAction::ChangeLocation => "Change location\u{2026}",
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
    pub location: String,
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
fn notice(setup: &crate::model::Setup) -> Option<String> {
    use crate::model::Setup;
    match setup {
        Setup::CantStart(line) => Some(format!(
            "chonkfs can't mount images yet: its mount tool doesn't start, most often because macFUSE isn't installed. It said: {line}"
        )),
        Setup::CliMissing => Some(
            "chonkfs can't mount images: its command-line tool is missing from the app. Reinstall chonkfs."
                .to_owned(),
        ),
        _ => None,
    }
}

/// The buttons and menu a row in `state` has (D49: an image that didn't
/// respond gets no new try this session). Forget needs a record (`known`).
#[must_use]
pub fn actions(state: &RowState, known: bool) -> (Vec<Button>, Vec<MenuAction>) {
    let b = |which, enabled| Button { which, enabled };
    let more = |known| {
        let mut menu = vec![MenuAction::ChangeLocation];
        if known {
            menu.push(MenuAction::Forget);
        }
        menu
    };
    match state {
        RowState::Mounted { .. } => (vec![b(Btn::Open, true), b(Btn::Eject, true)], Vec::new()),
        RowState::NotMounted { .. } => (vec![b(Btn::Mount, true)], more(known)),
        RowState::Waiting | RowState::Mounting => (vec![b(Btn::Mount, false)], Vec::new()),
        RowState::Ejecting => (vec![b(Btn::Open, false), b(Btn::Eject, false)], Vec::new()),
        RowState::Failed { .. } | RowState::Unconfirmed { .. } => (
            vec![b(Btn::Mount, true), b(Btn::CheckSetup, true)],
            more(known),
        ),
        RowState::NoAnswer { .. } => (vec![b(Btn::Mount, false)], Vec::new()),
    }
}

fn location_words(row: &crate::model::Row, show: &dyn Fn(&Path) -> String) -> String {
    if let RowState::Mounted { at, .. } = &row.state {
        return format!("Mounted at {}", show(at));
    }
    match (&row.location, &row.default_target) {
        (Some(location), _) => format!("Mounts at {}", show(location)),
        (None, Some(target)) => format!("Mounts at {} (default)", show(target)),
        (None, None) => "Mounts under /Volumes (default)".to_owned(),
    }
}

/// The section's rows and words for `snapshot`; `home` is shown as `~`.
#[must_use]
pub fn view(snapshot: &Snapshot, home: &Path) -> View {
    let items = snapshot
        .rows
        .iter()
        .map(|row| {
            let (buttons, menu) = actions(&row.state, row.remembered);
            Item {
                image: row.image.clone(),
                name: row.name.clone(),
                path: row.image.display().to_string(),
                state: words::row_state(&row.state),
                location: location_words(row, &|p| tilde(p, home)),
                location_full: location_words(row, &|p| p.display().to_string()),
                mount_at_start: row.mount_at_start,
                buttons,
                menu,
                mounted_at: match &row.state {
                    RowState::Mounted { at, .. } => Some(at.clone()),
                    _ => None,
                },
            }
        })
        .collect();
    View {
        loaded: true,
        subtitle: words::header_status(&snapshot.menu),
        notice: notice(&snapshot.setup),
        items,
    }
}

// ---- layout ------------------------------------------------------------------------------------

/// The button sets of the table in [`actions`], as (labels, has More): the
/// actions column is as wide as the widest.
const SETS: [(&[Btn], bool); 4] = [
    (&[Btn::Open, Btn::Eject], false),
    (&[Btn::Mount], true),
    (&[Btn::Mount, Btn::CheckSetup], true),
    (&[Btn::Mount], false),
];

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

/// The width of a set of buttons and the "More" button, 8 apart.
fn set_width<H: Copy + PartialEq>(p: &mut Painter<'_, H>, buttons: &[Btn], more: bool) -> f32 {
    let mut w: f32 = buttons
        .iter()
        .enumerate()
        .map(|(i, b)| button_width_with(p, b.label(), &button_options(i == 0)))
        .sum();
    let n = buttons.len() + usize::from(more);
    w += BUTTON_GAP * n.saturating_sub(1) as f32;
    if more {
        w += MORE;
    }
    w
}

/// The actions column's width: the widest set any state can have.
pub fn actions_width<H: Copy + PartialEq>(p: &mut Painter<'_, H>) -> f32 {
    SETS.iter()
        .map(|(buttons, more)| set_width(p, buttons, *more))
        .fold(0.0, f32::max)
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
    /// The actions column's left edge.
    pub actions_x: f32,
    /// The actions column's width.
    pub actions_w: f32,
}

/// The columns of a row `row_w` wide whose actions column is `actions_w`.
#[must_use]
pub fn cols(row_w: f32, actions_w: f32) -> Cols {
    let text_x = PAD;
    let actions_x = row_w - PAD - actions_w;
    let toggle_x = actions_x - COL_GAP - TOGGLE_COL;
    Cols {
        text_x,
        text_w: (toggle_x - COL_GAP - text_x).max(0.0),
        toggle_x,
        actions_x,
        actions_w,
    }
}

/// A row's height: padding, the name, `state_lines` of state, the location.
#[must_use]
pub fn row_height(state_lines: usize) -> f32 {
    2.0 * PAD + NAME_LINE + LINE_GAP + state_lines as f32 * LINE + LINE_GAP + LINE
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
    let st = style(t.font_s, LINE, color);
    let text = item.state.text.as_str();
    let spans = p.text_lines(&Spec::plain(text, st).wrapped(width));
    let piece = |s: usize, e: usize| text.get(s..e).unwrap_or_default().trim_end();
    if spans.len() <= MAX_STATE_LINES {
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
    let mut lines: Vec<Spec> = spans[..MAX_STATE_LINES - 1]
        .iter()
        .map(|l| Spec::plain(piece(l.start, l.end), st))
        .collect();
    let rest = text
        .get(spans[MAX_STATE_LINES - 1].start..)
        .unwrap_or_default();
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
                subtitle: "Double-click a .chonk file in Finder to mount it, or choose one here.",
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
    let c = cols(inner.w, actions_w);

    // The column header, with its hairline.
    let head = style(t.font_s, LINE, t.fg_tertiary).medium();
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
        TOGGLE_COL,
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
        let h = row_height(lines.lines.len());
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
    node.description = Some(item.state.text.clone());
    ui.node_container(node, |ui| {
        let tx = at.x + c.text_x;
        let name_y = at.y + PAD;
        text(
            ui,
            "name",
            (tx, name_y),
            c.text_w,
            &item.name,
            style(t.font_base, NAME_LINE, t.fg_primary),
        );
        tip(
            ui,
            "name-tip",
            Rect::new(tx, name_y, c.text_w, NAME_LINE),
            &item.path,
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

        let loc_y = state_y + state_h + LINE_GAP;
        text(
            ui,
            "location",
            (tx, loc_y),
            c.text_w,
            &item.location,
            style(t.font_s, LINE, t.fg_tertiary),
        );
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
fn tip(ui: &mut Ui<'_>, key: &str, rect: Rect, words: &str) {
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

/// The buttons and the "More" button, flush right in the actions column.
fn buttons(
    ui: &mut Ui<'_>,
    at: Rect,
    c: &Cols,
    item: &Item,
    state: &mut State,
    out: &mut Vec<Action>,
) {
    let kinds: Vec<Btn> = item.buttons.iter().map(|b| b.which).collect();
    let more = !item.menu.is_empty();
    let total = set_width(ui.painter(), &kinds, more);
    let mut x = at.x + c.actions_x + c.actions_w - total;
    let by = at.y + (at.h - SMALL_HEIGHT) / 2.0;
    for (i, b) in item.buttons.iter().enumerate() {
        let w = button_width_with(ui.painter(), b.which.label(), &button_options(i == 0));
        let opts = button_options(i == 0);
        let resp = ui.with_enabled(b.enabled, |ui| {
            ui.button_with(
                b.which.label(),
                Rect::new(x, by, w, SMALL_HEIGHT),
                b.which.label(),
                &opts,
            )
        });
        if resp.clicked {
            let mount_point = item.mounted_at.clone();
            match b.which {
                Btn::Mount => out.push(Action::Mount(item.image.clone())),
                Btn::Open => out.extend(mount_point.map(Action::Open)),
                Btn::Eject => out.extend(mount_point.map(Action::Eject)),
                Btn::CheckSetup => out.push(Action::ShowSetup),
            }
        }
        x += w + BUTTON_GAP;
    }
    if more {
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
    use crate::model::{EjectNote, Setup};
    use crate::ui::fixtures::WindowFixture;
    use crate::ui::theme::THEME;

    const HOME: &str = "/Users/me";

    fn view_of(f: WindowFixture) -> View {
        view(&f.snapshot(), Path::new(HOME))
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
    fn the_action_table_per_state() {
        let t = |s: &RowState, known| {
            let (b, m) = actions(s, known);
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
                vec![MenuAction::ChangeLocation, MenuAction::Forget]
            )
        );
        // Forget needs a record.
        assert_eq!(
            t(&idle, false),
            (vec![("Mount", true)], vec![MenuAction::ChangeLocation])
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
                    vec![MenuAction::ChangeLocation, MenuAction::Forget]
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
        assert_eq!(photos.location, "Mounted at ~/chonk/Photos 2024");
        assert_eq!(
            photos.location_full,
            "Mounted at /Users/me/chonk/Photos 2024"
        );
        assert!(photos.mount_at_start);
        assert_eq!(
            backup.state.text,
            "Not mounted \u{b7} 3.1\u{d7} smaller when last mounted"
        );
        assert_eq!(backup.location, "Mounts at ~/Mounts/backup");
        assert_eq!(datasets.state.text, "Not mounted");
        assert_eq!(datasets.location, "Mounts at ~/chonk/Datasets (default)");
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
        );
        assert_eq!(none.items[2].location, "Mounts under /Volumes (default)");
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
            view(&s, Path::new(HOME)).notice.as_deref(),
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
            assert_eq!(view(&s, Path::new(HOME)).notice, None);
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
        assert_eq!(row_height(1), 80.0);
        assert_eq!(row_height(2), 96.0);
        assert_eq!(row_height(MAX_STATE_LINES), 112.0);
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

    #[test]
    fn no_other_state_line_is_cut_and_the_actions_column_is_one_width() {
        let mut text = crate::ui::fonts::text_cache();
        let mut p = painter(&mut text);
        let actions_w = actions_width(&mut p);
        for f in WindowFixture::ALL {
            let (w, _) = f.size();
            // The page body's inner width: the window less sidebar, page margins and padding.
            let row_w = w - 208.0 - 16.0 - 32.0;
            let c = cols(row_w, actions_w);
            let snapshot = f.snapshot();
            for (row, item) in snapshot.rows.iter().zip(view_of(f).items) {
                // Every row's own set fits the one column.
                let kinds: Vec<Btn> = item.buttons.iter().map(|b| b.which).collect();
                assert!(
                    set_width(&mut p, &kinds, !item.menu.is_empty()) <= actions_w + 0.01,
                    "{}",
                    item.name
                );
                // Only the lines that quote the CLI may run past three lines.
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
                assert!(
                    !lines.cut,
                    "{}: {:?} is cut in {} px at {}",
                    f.name(),
                    item.state.text,
                    c.text_w,
                    w
                );
            }
        }
        // The instrument sees a line that is too long.
        let mut item = view_of(WindowFixture::Three).items.remove(0);
        item.state.text = "x".repeat(300);
        assert!(state_lines(&mut p, &item, 200.0).cut);
    }

    #[test]
    fn the_columns_line_up_across_rows() {
        let c = cols(600.0, 200.0);
        assert_eq!(c.text_x, 12.0);
        assert_eq!(c.actions_x, 600.0 - 12.0 - 200.0);
        assert_eq!(c.toggle_x, c.actions_x - 16.0 - 112.0);
        assert_eq!(c.text_w, c.toggle_x - 16.0 - 12.0);
        assert_eq!(cols(10.0, 200.0).text_w, 0.0);
    }
}
