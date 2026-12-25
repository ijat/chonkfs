//! The menu bar surface: what a click on the status item opens.
//!
//! [`view`] turns a snapshot into the rows and words of the surface (pure,
//! tested without a window); [`draw`] paints that view in the popover window
//! from toolkit parts (D6 rev 1): a header, one row per mounted image with Open
//! and Eject, the attention line when there is one, "Open chonkfs…" and "Quit
//! chonkfs". [`height`] is the window's height for a view, so the host can size
//! the window before the first frame.
//!
//! The geometry is the toolkit's tray card: 340 wide, 6 px inset (5 and the
//! ring), rows on a 28 px menu pitch, text 8 px in.

use std::path::PathBuf;

use lune_ui::access::{Node, Role};
use lune_ui::icon;
use lune_ui::input::NamedKey;
use lune_ui::paint::{Painter, Rect};
use lune_ui::text::{Spec, Style};
use lune_ui::ui::{Sense, Ui};
use lune_ui::widgets::button::{ButtonKind, ButtonOptions, button_width_with};
use lune_ui::widgets::popover::{PopoverOptions, Surface};
use lune_ui::widgets::scroll_area::{Bars, Extent, ScrollOptions};
use lune_ui::widgets::{menu, row};

use super::words::{self, Line};
use crate::controller::Command;
use crate::glyph::GlyphForm;
use crate::model::{RowState, Snapshot};
use crate::platform::profile::OsProfile;

/// The card's width.
pub const WIDTH: f32 = 340.0;
/// The space between the window's edge and the content: 5 and the 1 px ring.
const INSET: f32 = 6.0;
/// The text's inset from the content's edge, in the header, rows and lines.
const TEXT_INSET: f32 = 8.0;
/// The header's height: 6 + a 20 px line + 6.
const HEADER: f32 = 32.0;
/// A separator's height: the menu's.
const SEPARATOR: f32 = 11.0;
/// An image row's height.
const IMAGE_ROW: f32 = 48.0;
/// A menu-look line's height.
const LINE: f32 = 28.0;
/// The most the image-row region shows before it scrolls: six rows and half of
/// the next, so a cut row says there are more.
pub const MAX_REGION: f32 = 312.0;
/// The room kept between a row's text and its buttons.
const TEXT_GAP: f32 = 12.0;
/// Between the two buttons.
const BUTTON_GAP: f32 = 8.0;
/// The first and second line of text of an image row, and the line heights.
const NAME_LINE: f32 = 20.0;
const DETAIL_LINE: f32 = 16.0;
const LINE_GAP: f32 = 2.0;

/// What "Quit chonkfs" says beside it while something is mounted.
const QUIT_NOTE: &str = "Mounted images stay mounted";

/// One image row of the surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRow {
    /// The image's path (the row's identity).
    pub image: PathBuf,
    /// Its volume name.
    pub name: String,
    /// The mount point; `None` while it is being mounted.
    pub at: Option<PathBuf>,
    /// The line under the name.
    pub line: Line,
    /// Mounting or ejecting: the buttons are drawn disabled.
    pub busy: bool,
    /// The volume is encrypted: the lock mark.
    pub encrypted: bool,
}

/// Everything the surface says for one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The header's status words.
    pub status: String,
    /// The image rows, in the model's order.
    pub rows: Vec<ImageRow>,
    /// The attention line, when something needs a look.
    pub attention: Option<String>,
    /// The line for the volumes a Mount at start left locked, and which they
    /// are.
    pub locked: Option<(String, Vec<PathBuf>)>,
    /// Something is mounted, so Quit says the mounts stay.
    pub quit_note: bool,
    /// The line that stands where the image rows would be when there are none.
    pub hint: String,
}

/// What a click on the surface asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Open this mount point in Finder.
    Open(PathBuf),
    /// Eject the volume mounted here.
    Eject(PathBuf),
    /// Show the main window (the attention line and "Open chonkfs…").
    OpenWindow,
    /// Show the main window, with the unlock sheet of this volume (the line
    /// of the one locked volume).
    Unlock(PathBuf),
    /// Quit the App; mounted images stay mounted (C5).
    Quit,
}

impl Action {
    /// The controller command this action is, for the two that are one.
    #[must_use]
    pub fn command(&self) -> Option<Command> {
        match self {
            Action::Open(mountpoint) => Some(Command::Open {
                mountpoint: mountpoint.clone(),
            }),
            Action::Eject(mountpoint) => Some(Command::Eject {
                mountpoint: mountpoint.clone(),
            }),
            Action::OpenWindow | Action::Unlock(_) | Action::Quit => None,
        }
    }
}

/// The surface's rows and words for `snapshot`: the mounted images and the
/// ones being mounted or ejected (so a double-click shows progress), in the
/// model's order. Every other row state belongs to the window. `profile`
/// names the OS's file manager.
#[must_use]
pub fn view(snapshot: &Snapshot, profile: &OsProfile) -> View {
    let rows = snapshot
        .rows
        .iter()
        .filter_map(|row| {
            let (at, line, busy) = match &row.state {
                RowState::Mounted { at, .. } => {
                    (Some(at.clone()), words::mounted_detail(&row.state)?, false)
                }
                RowState::Mounting => (None, Line::plain("Mounting\u{2026}"), true),
                RowState::Ejecting => (None, Line::plain("Ejecting\u{2026}"), true),
                _ => return None,
            };
            Some(ImageRow {
                image: row.image.clone(),
                name: row.name.clone(),
                at,
                line,
                busy,
                encrypted: row.encrypted,
            })
        })
        .collect();
    View {
        status: words::header_status(&snapshot.menu),
        rows,
        attention: words::attention_line(snapshot),
        locked: words::locked_at_start(snapshot),
        quit_note: snapshot.menu.mounted > 0,
        hint: format!(
            "Double-click a .chonk file in {} to mount it.",
            profile.words.file_manager
        ),
    }
}

/// The status item's picture for `snapshot`: needs attention first, then
/// something mounted, else idle.
#[must_use]
pub fn glyph_form(snapshot: &Snapshot) -> GlyphForm {
    if !snapshot.attention.is_empty() {
        GlyphForm::Attention
    } else if snapshot.menu.mounted > 0 {
        GlyphForm::Mounted
    } else {
        GlyphForm::Idle
    }
}

/// The status item's tooltip, its accessible name.
#[must_use]
pub fn tooltip(snapshot: &Snapshot) -> String {
    match glyph_form(snapshot) {
        GlyphForm::Idle => "chonkfs \u{2014} nothing mounted".to_owned(),
        GlyphForm::Mounted => format!("chonkfs \u{2014} {}", words::header_status(&snapshot.menu)),
        GlyphForm::Attention => format!(
            "chonkfs \u{2014} {}",
            words::attention_line(snapshot).unwrap_or_default()
        ),
    }
}

/// How tall the image-row region is for `rows` rows: the rows, up to
/// [`MAX_REGION`], or one line for the hint when there are none.
fn region(rows: usize) -> f32 {
    if rows == 0 {
        LINE
    } else {
        (rows as f32 * IMAGE_ROW).min(MAX_REGION)
    }
}

/// The window's height for `rows` image rows and `notes` of the lines above
/// "Open chonkfs…" (the attention line, the locked line).
#[must_use]
pub fn height(rows: usize, notes: usize) -> f32 {
    let notes = if notes > 0 {
        notes as f32 * LINE + SEPARATOR
    } else {
        0.0
    };
    INSET + HEADER + SEPARATOR + region(rows) + SEPARATOR + notes + 2.0 * LINE + INSET
}

/// The window's size for a view.
#[must_use]
pub fn size(view: &View) -> (f32, f32) {
    let notes = usize::from(view.attention.is_some()) + usize::from(view.locked.is_some());
    (WIDTH, height(view.rows.len(), notes))
}

/// What one frame of the surface reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Frame {
    /// Escape, a press outside or a focus loss asked it to close.
    pub dismissed: bool,
    /// What was clicked.
    pub action: Option<Action>,
}

/// Draws the surface filling `area`, the popover window's own rect: the
/// popover is anchored at the window's corner with no gap, margin or shift, so
/// its card is the whole window.
pub fn draw(ui: &mut Ui<'_>, area: Rect, view: &View) -> Frame {
    let options = PopoverOptions {
        gap: 0.0,
        margin: 0.0,
        shift: false,
        surface: Surface::Glass,
        ..PopoverOptions::new(Rect::new(area.x, area.y, 0.0, 0.0), size(view))
    };
    let (frame, _, action) =
        ui.popover("status-menu", &options, |ui, rect| content(ui, rect, view));
    Frame {
        dismissed: frame.dismissed.is_some(),
        action,
    }
}

/// Text at `x`, `y` in `style`, cut with an ellipsis to `max_w`, with its
/// accessible node. Returns the width drawn.
pub(super) fn text(
    ui: &mut Ui<'_>,
    key: &str,
    at: (f32, f32),
    max_w: f32,
    words: &str,
    style: Style,
) -> f32 {
    let id = ui.id(key);
    let spec = ui
        .painter()
        .elide(&Spec::plain(words, style), max_w.max(0.0));
    let (w, h) = ui.painter().text(&spec, at.0, at.1);
    ui.node(Node::new(
        id,
        Role::StaticText,
        words,
        Rect::new(at.0, at.1, w, h),
    ));
    w
}

/// The lock mark's glyph (Codicons `lock`), size and distance from the name.
const LOCK: &str = "\u{ea75}";
const LOCK_SIZE: f32 = 14.0;
const LOCK_GAP: f32 = 6.0;

/// A volume's name, followed by the lock mark when it is `encrypted`: the name
/// is cut before the mark, the mark never.
pub(super) fn name_with_mark(
    ui: &mut Ui<'_>,
    at: (f32, f32),
    max_w: f32,
    name: &str,
    st: Style,
    encrypted: bool,
) {
    if !encrypted {
        text(ui, "name", at, max_w, name, st);
        return;
    }
    let t = *ui.theme();
    let glyph = icon::glyph(LOCK, LOCK_SIZE, t.fg_tertiary);
    let mark_w = ui.painter().measure(&glyph).0;
    let name_w = text(ui, "name", at, max_w - LOCK_GAP - mark_w, name, st);
    let r = Rect::new(at.0 + name_w + LOCK_GAP, at.1, mark_w, st.line);
    ui.painter().text_centered(&glyph, r);
    let id = ui.id("lock");
    ui.node(Node::new(id, Role::Image, "Encrypted", r));
    let resp = ui.interact(id, r, Sense::HOVER);
    ui.tooltip(&resp, "Encrypted");
}

/// The style of a line of text: `size` on a `line` px line.
pub(super) fn style(size: f32, line: f32, color: [u8; 4]) -> Style {
    Style {
        line,
        ..Style::ui(size, color)
    }
}

fn content(ui: &mut Ui<'_>, rect: Rect, view: &View) -> Option<Action> {
    let t = *ui.theme();
    let x = rect.x + INSET;
    let w = rect.w - 2.0 * INSET;
    let mut y = rect.y + INSET;
    let mut action = None;

    // Header: the wordmark at the left, the status at the right.
    let title = Style {
        line: NAME_LINE,
        ..Style::ui(t.font_m, t.fg_primary).medium()
    };
    let title_w = text(ui, "title", (x + TEXT_INSET, y + 6.0), w, "chonkfs", title);
    let status_room = w - 2.0 * TEXT_INSET - title_w - TEXT_GAP;
    let status_style = style(t.font_base, NAME_LINE, t.fg_secondary);
    let status_w = ui
        .painter()
        .measure(&Spec::plain(&view.status, status_style))
        .0
        .min(status_room.max(0.0));
    text(
        ui,
        "status",
        (x + w - TEXT_INSET - status_w, y + 6.0),
        status_room,
        &view.status,
        status_style,
    );
    y += HEADER;
    separator(ui, x, y, w);
    y += SEPARATOR;

    // The image rows, or the hint where they would be.
    if view.rows.is_empty() {
        let hint = Spec::plain(&view.hint, style(t.font_s, DETAIL_LINE, t.fg_tertiary));
        let id = ui.id("hint");
        let (hw, hh) = ui.painter().text_in(
            &hint,
            Rect::new(x + TEXT_INSET, y, w - 2.0 * TEXT_INSET, LINE),
            0.0,
        );
        ui.node(Node::new(
            id,
            Role::StaticText,
            &view.hint,
            Rect::new(x + TEXT_INSET, y, hw, hh),
        ));
    } else {
        let viewport = Rect::new(x, y, w, region(view.rows.len()));
        let opts = ScrollOptions {
            bars: (Bars::Disabled, Bars::Auto),
            extent: Some((f64::from(w), f64::from(view.rows.len() as f32 * IMAGE_ROW))),
            ..ScrollOptions::default()
        };
        let scrolled = ui.scroll_area("rows", viewport, &opts, |ui, sv| {
            let mut picked = None;
            for (i, r) in view.rows.iter().enumerate() {
                let at = Rect::new(
                    sv.viewport.x,
                    sv.viewport.y + i as f32 * IMAGE_ROW,
                    w,
                    IMAGE_ROW,
                );
                let a = ui.scope(i, |ui| image_row(ui, at, r));
                picked = picked.or(a);
            }
            (
                picked,
                Extent::new(f64::from(w), f64::from(view.rows.len() as f32 * IMAGE_ROW)),
            )
        });
        action = action.or(scrolled.value);
    }
    y += region(view.rows.len());
    separator(ui, x, y, w);
    y += SEPARATOR;

    // The attention line opens the window.
    if let Some(line) = &view.attention {
        if menu_row(
            ui,
            "attention",
            Rect::new(x, y, w, LINE),
            line,
            t.warn,
            None,
        ) {
            action = action.or(Some(Action::OpenWindow));
        }
        y += LINE;
    }
    // Nothing is wrong with a locked volume: the plain text colour.
    if let Some((line, images)) = &view.locked {
        if menu_row(
            ui,
            "locked",
            Rect::new(x, y, w, LINE),
            line,
            t.fg_primary,
            None,
        ) {
            let one = match images.as_slice() {
                [one] => Action::Unlock(one.clone()),
                _ => Action::OpenWindow,
            };
            action = action.or(Some(one));
        }
        y += LINE;
    }
    if view.attention.is_some() || view.locked.is_some() {
        separator(ui, x, y, w);
        y += SEPARATOR;
    }

    if menu_row(
        ui,
        "open-window",
        Rect::new(x, y, w, LINE),
        "Open chonkfs\u{2026}",
        t.fg_primary,
        None,
    ) {
        action = action.or(Some(Action::OpenWindow));
    }
    y += LINE;
    let note = view.quit_note.then_some(QUIT_NOTE);
    if menu_row(
        ui,
        "quit",
        Rect::new(x, y, w, LINE),
        "Quit chonkfs",
        t.fg_primary,
        note,
    ) {
        action = action.or(Some(Action::Quit));
    }
    action
}

/// A 1 px rule in a separator row at `y`, the menu's: 2 px in from the content.
fn separator(ui: &mut Ui<'_>, x: f32, y: f32, w: f32) {
    let color = ui.theme().menu_separator;
    ui.painter()
        .fill(Rect::new(x + 2.0, y + 5.0, w - 4.0, 1.0), 0.0, color);
}

/// The width the two text lines of an image row `row_w` wide have: the row
/// minus the text inset on both sides, the two buttons, the gap between them and
/// the room kept before them.
fn text_room<H: Copy + PartialEq>(p: &mut Painter<'_, H>, row_w: f32) -> f32 {
    let (open_w, eject_w) = button_widths(p);
    row_w - 2.0 * TEXT_INSET - open_w - BUTTON_GAP - eject_w - TEXT_GAP
}

/// The options of the row's buttons.
const BUTTON: ButtonOptions<'static> = ButtonOptions {
    kind: ButtonKind::Primary,
    small: true,
    icon: None,
};

/// The widths of the "Open" and "Eject" buttons.
fn button_widths<H: Copy + PartialEq>(p: &mut Painter<'_, H>) -> (f32, f32) {
    (
        button_width_with(p, "Open", &BUTTON),
        button_width_with(p, "Eject", &BUTTON),
    )
}

/// One image row in `at`: the name over its line, Open and Eject at the right.
fn image_row(ui: &mut Ui<'_>, at: Rect, r: &ImageRow) -> Option<Action> {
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

    let opts = BUTTON;
    let (open_w, eject_w) = button_widths(ui.painter());
    let by = at.y + (IMAGE_ROW - lune_ui::widgets::button::SMALL_HEIGHT) / 2.0;
    let eject_x = at.right() - TEXT_INSET - eject_w;
    let open_x = eject_x - BUTTON_GAP - open_w;

    let tx = at.x + TEXT_INSET;
    let ty = at.y + (IMAGE_ROW - (NAME_LINE + LINE_GAP + DETAIL_LINE)) / 2.0;
    let room = text_room(ui.painter(), at.w);
    let name_style = style(t.font_base, NAME_LINE, t.fg_primary);
    name_with_mark(ui, (tx, ty), room, &r.name, name_style, r.encrypted);
    if let Some(path) = &r.at {
        let hit = ui.id("name-hit");
        let resp = ui.interact(
            hit,
            Rect::new(tx, ty, room.max(0.0), NAME_LINE),
            Sense::HOVER,
        );
        ui.tooltip(&resp, &path.display().to_string());
    }
    let color = r.line.tone.map_or(t.fg_secondary, |tone| tone.color(&t));
    let detail_style = style(t.font_s, DETAIL_LINE, color);
    text(
        ui,
        "detail",
        (tx, ty + NAME_LINE + LINE_GAP),
        room,
        &r.line.text,
        detail_style,
    );

    let mut action = None;
    ui.with_enabled(!r.busy, |ui| {
        let open = ui.button_with("open", Rect::new(open_x, by, open_w, 24.0), "Open", &opts);
        let eject = ui.button_with(
            "eject",
            Rect::new(eject_x, by, eject_w, 24.0),
            "Eject",
            &opts,
        );
        if let Some(path) = &r.at {
            if open.clicked {
                action = Some(Action::Open(path.clone()));
            } else if eject.clicked {
                action = Some(Action::Eject(path.clone()));
            }
        }
    });
    action
}

/// A clickable line in the menu's look: hover fill, text 13 in `color` 8 px
/// in, and an optional note right-aligned in 11 tertiary. True when clicked.
fn menu_row(
    ui: &mut Ui<'_>,
    key: &str,
    at: Rect,
    words: &str,
    color: [u8; 4],
    note: Option<&str>,
) -> bool {
    let t = *ui.theme();
    let id = ui.id(key);
    let resp = ui.interact(id, at, Sense::CLICK_FOCUS);
    let [r, g, b, _] = t.menu_item_hover;
    let target = if resp.pressed {
        t.menu_item_pressed
    } else if resp.hovered || resp.focus_visible {
        t.menu_item_hover
    } else {
        [r, g, b, 0]
    };
    let fill = ui.animate_color(id.with("fill"), target, &menu::HOVER);
    if fill[3] > 0 {
        ui.painter().fill(at, row::RADIUS, fill);
    }
    let note_w = note.map_or(0.0, |n| {
        let spec = Spec::plain(n, style(t.font_s, DETAIL_LINE, t.fg_tertiary));
        ui.painter().measure(&spec).0
    });
    let room = at.w
        - 2.0 * TEXT_INSET
        - if note.is_some() {
            note_w + TEXT_GAP
        } else {
            0.0
        };
    let label = Spec::plain(words, style(t.font_base, NAME_LINE, color));
    let label = ui.painter().elide(&label, room.max(0.0));
    ui.painter()
        .text_in(&label, Rect::new(at.x + TEXT_INSET, at.y, room, LINE), 0.0);
    if let Some(n) = note {
        let spec = Spec::plain(n, style(t.font_s, DETAIL_LINE, t.fg_tertiary));
        let nx = at.right() - TEXT_INSET - note_w;
        ui.painter()
            .text_in(&spec, Rect::new(nx, at.y, note_w, LINE), 0.0);
    }
    let mut node = Node::new(id, Role::Button, words, at);
    node.actions.insert(lune_ui::access::Action::Default);
    node.states.insert(lune_ui::access::State::Focusable);
    if let Some(n) = note {
        node.description = Some(n.to_owned());
    }
    ui.node(node);
    let key = ui.consume_key(id, NamedKey::Enter) || ui.consume_key(id, NamedKey::Space);
    resp.clicked || key
}

#[cfg(test)]
mod tests {
    use crate::platform::profile::{MACOS, WINDOWS};
    use lune_ui::input::PointerButton;
    use lune_ui::testing::UiHarness;
    use lune_ui::widgets::tone::Tone;

    use super::*;
    use crate::ui::fixtures::Fixture;
    use crate::ui::theme::THEME;

    fn view_of(fixture: Fixture) -> View {
        view(&fixture.snapshot(), &MACOS)
    }

    fn names(view: &View) -> Vec<&str> {
        view.rows.iter().map(|r| r.name.as_str()).collect()
    }

    #[test]
    fn nothing_mounted_has_no_rows_and_the_hint_stands_in() {
        let v = view_of(Fixture::Nothing);
        assert_eq!(v.status, "Nothing mounted");
        assert!(v.rows.is_empty());
        assert_eq!(v.attention, None);
        assert!(!v.quit_note);
        assert_eq!(size(&v), (340.0, 150.0));
    }

    #[test]
    fn one_mounted_says_its_ratio_and_offers_open_and_eject_on_its_mount_point() {
        let v = view_of(Fixture::One);
        assert_eq!(v.status, "1 mounted \u{b7} 8.5 GB saved");
        assert_eq!(names(&v), ["Photos 2024"]);
        assert_eq!(v.rows[0].line.text, "3.2\u{d7} smaller");
        assert_eq!(v.rows[0].line.tone, None);
        let at = PathBuf::from("/Users/me/chonk/Photos 2024");
        assert_eq!(v.rows[0].at.as_deref(), Some(at.as_path()));
        assert!(!v.rows[0].busy);
        assert!(v.quit_note);
    }

    #[test]
    fn five_long_names_keep_the_models_order_and_every_kind_of_figure_line() {
        let v = view_of(Fixture::FiveLongNames);
        assert_eq!(v.rows.len(), 5);
        let lines: Vec<&str> = v.rows.iter().map(|r| r.line.text.as_str()).collect();
        assert_eq!(
            lines,
            [
                "3.2\u{d7} smaller",
                "1.4\u{d7} smaller \u{b7} squeeze in 18s",
                "no saving",
                "counting\u{2026}",
                "7.9\u{d7} smaller",
            ]
        );
        assert!(v.rows[0].name.chars().count() > 50, "a long name");
    }

    #[test]
    fn the_attention_line_is_the_sentence_and_opens_the_window() {
        let v = view_of(Fixture::Attention);
        assert_eq!(
            v.attention.as_deref(),
            Some("2 images didn't mount at start")
        );
        assert_eq!(size(&v).1, height(1, 1));
        assert_eq!(Action::OpenWindow.command(), None);
    }

    #[test]
    fn a_running_squeeze_says_its_percent() {
        let v = view_of(Fixture::Squeezing);
        assert_eq!(
            v.rows[0].line.text,
            "3.2\u{d7} smaller \u{b7} squeezing 42 %"
        );
    }

    #[test]
    fn a_stale_status_is_the_whole_line_in_a_warning_and_in_the_attention_line() {
        let v = view_of(Fixture::Stale);
        assert_eq!(
            v.rows[0].line,
            Line::toned("status not updating", Tone::Warn)
        );
        assert_eq!(
            v.attention.as_deref(),
            Some("Photos 2024 stopped reporting status")
        );
    }

    #[test]
    fn eight_mounted_are_all_listed_and_the_window_stops_growing_at_six() {
        let v = view_of(Fixture::Eight);
        assert_eq!(v.rows.len(), 8);
        assert_eq!(size(&v).1, height(7, 0));
        assert_eq!(height(8, 0), 434.0);
    }

    #[test]
    fn a_refused_eject_says_the_volume_is_in_use() {
        let v = view_of(Fixture::EjectBusy);
        assert_eq!(names(&v), ["Photos 2024", "Music"]);
        assert_eq!(
            v.rows[1].line,
            Line::toned("still in use, not ejected", Tone::Warn)
        );
        assert_eq!(v.rows[0].line.tone, None);
    }

    #[test]
    fn rows_being_mounted_or_ejected_show_progress_with_the_buttons_off() {
        let mut s = Fixture::One.snapshot();
        let mut mounting = s.rows[0].clone();
        mounting.image = "/Users/me/images/New.chonk".into();
        mounting.name = "New".into();
        mounting.state = RowState::Mounting;
        let mut ejecting = mounting.clone();
        ejecting.name = "Old".into();
        ejecting.state = RowState::Ejecting;
        let mut failed = mounting.clone();
        failed.name = "Failed".into();
        failed.state = RowState::Failed {
            line: "no".into(),
            at_start: false,
        };
        s.rows.extend([mounting, ejecting, failed]);
        let v = view(&s, &MACOS);
        assert_eq!(
            names(&v),
            ["Photos 2024", "New", "Old"],
            "no failed row here"
        );
        assert_eq!(v.rows[1].line, Line::plain("Mounting\u{2026}"));
        assert_eq!(v.rows[2].line, Line::plain("Ejecting\u{2026}"));
        assert!(v.rows[1].busy && v.rows[2].busy && !v.rows[0].busy);
        assert!(v.rows[1].at.is_none() && v.rows[2].at.is_none());
    }

    #[test]
    fn the_height_follows_the_rows_up_to_six() {
        // 6 inset + 32 header + 11 + region + 11 + 2 x 28 lines + 6 inset.
        let fixed = 6.0 + 32.0 + 11.0 + 11.0 + 56.0 + 6.0;
        assert_eq!(height(0, 0), fixed + 28.0);
        for rows in 1..=6 {
            assert_eq!(height(rows, 0), fixed + rows as f32 * 48.0, "{rows}");
        }
        // From seven rows the region holds six and a half.
        for rows in 7..=8 {
            assert_eq!(height(rows, 0), fixed + 312.0, "{rows}");
        }
        assert_eq!(height(2, 1), height(2, 0) + 28.0 + 11.0);
    }

    #[test]
    fn the_glyph_form_rule_and_the_tooltips() {
        let form = |f: Fixture| glyph_form(&f.snapshot());
        assert_eq!(form(Fixture::Nothing), GlyphForm::Idle);
        assert_eq!(form(Fixture::One), GlyphForm::Mounted);
        assert_eq!(form(Fixture::Attention), GlyphForm::Attention);
        assert_eq!(form(Fixture::Stale), GlyphForm::Attention);
        assert_eq!(
            tooltip(&Fixture::Nothing.snapshot()),
            "chonkfs \u{2014} nothing mounted"
        );
        assert_eq!(
            tooltip(&Fixture::One.snapshot()),
            "chonkfs \u{2014} 1 mounted \u{b7} 8.5 GB saved"
        );
        assert_eq!(
            tooltip(&Fixture::Attention.snapshot()),
            "chonkfs \u{2014} 2 images didn't mount at start"
        );
    }

    #[test]
    fn no_detail_line_of_any_fixture_is_cut() {
        // Names may be elided; the line under them may not (it carries the state).
        // Measured with the App's own fonts at the size the row draws it.
        let mut text = crate::ui::fonts::text_cache();
        let win = Rect::new(0.0, 0.0, 4096.0, 4096.0);
        let mut p: Painter<'_, ()> = Painter::new(2.0, win, &mut text, None, THEME);
        let room = text_room(&mut p, WIDTH - 2.0 * INSET);
        let mut widest = 0.0f32;
        for fixture in Fixture::ALL {
            for r in view_of(fixture).rows {
                let spec = Spec::plain(
                    &r.line.text,
                    style(THEME.font_s, DETAIL_LINE, THEME.fg_secondary),
                );
                let w = p.measure(&spec).0;
                widest = widest.max(w);
                assert!(
                    w <= room,
                    "{}: {:?} is {w} px in {room} px",
                    fixture.name(),
                    r.line.text
                );
            }
        }
        // The instrument: it sees a line that is too long, and the widest real one is close.
        let long = Spec::plain(
            "1.4\u{d7} smaller \u{b7} squeeze stopped after an error \u{b7} damage repaired on read",
            style(THEME.font_s, DETAIL_LINE, THEME.fg_secondary),
        );
        assert!(p.measure(&long).0 > room);
        assert!(widest > room / 3.0, "widest {widest} of {room}");
    }

    #[test]
    fn the_squeeze_timing_fixture_shows_each_phrase() {
        let v = view_of(Fixture::SqueezeTimes);
        let lines: Vec<&str> = v.rows.iter().map(|r| r.line.text.as_str()).collect();
        assert_eq!(
            lines,
            [
                "3.2\u{d7} smaller \u{b7} squeezed 3m ago",
                "1.4\u{d7} smaller \u{b7} squeeze in 18s",
                "7.9\u{d7} smaller \u{b7} squeeze on hold",
            ]
        );
    }

    #[test]
    fn the_squeeze_phrases_at_their_widest_digits_are_not_cut() {
        use chonkfs_registry::status::Squeeze;

        use crate::model::SqueezeView;
        use crate::state::images::Totals;

        let mut text = crate::ui::fonts::text_cache();
        let win = Rect::new(0.0, 0.0, 4096.0, 4096.0);
        let mut p: Painter<'_, ()> = Painter::new(2.0, win, &mut text, None, THEME);
        let room = text_room(&mut p, WIDTH - 2.0 * INSET);
        let measure = |p: &mut Painter<'_, ()>, s: &str| {
            p.measure(&Spec::plain(
                s,
                style(THEME.font_s, DETAIL_LINE, THEME.fg_secondary),
            ))
            .0
        };
        // The widest ratio text any fixture row opens with.
        let mut ratio = String::new();
        let mut widest = 0.0f32;
        for fixture in Fixture::ALL {
            for r in view_of(fixture).rows {
                let head = r.line.text.split(" \u{b7} ").next().unwrap_or_default();
                if !head.ends_with("smaller") {
                    continue;
                }
                let w = measure(&mut p, head);
                if w > widest {
                    widest = w;
                    ratio = head.to_owned();
                }
            }
        }
        assert!(ratio.ends_with("smaller"), "{ratio:?}");
        let waiting = |last, next, idle| SqueezeView {
            state: Squeeze::Waiting,
            phase: None,
            done: None,
            total: None,
            detail: None,
            caught_up: false,
            last_pass_ago_ms: last,
            next_in_ms: next,
            idle_ms: idle,
            cfg_idle_ms: Some(30_000),
        };
        let minute = 60_000;
        let hour = 60 * minute;
        let day = 24 * hour;
        let phrases = [
            // caught up: "squeezed <n><unit> ago"
            SqueezeView {
                caught_up: true,
                ..waiting(Some(59 * minute), None, None)
            },
            SqueezeView {
                caught_up: true,
                ..waiting(Some(23 * hour), None, None)
            },
            SqueezeView {
                caught_up: true,
                ..waiting(Some(59_000), None, None)
            },
            SqueezeView {
                caught_up: true,
                ..waiting(Some(88 * day), None, None)
            },
            SqueezeView {
                caught_up: true,
                ..waiting(Some(1_000), None, None)
            },
            // pending
            waiting(None, Some(59_000), Some(10_000)),
            waiting(None, Some(59 * minute), Some(10_000)),
            waiting(None, Some(0), Some(10_000)),
            // busy
            waiting(None, Some(29_000), Some(10)),
        ];
        for squeeze in phrases {
            let state = RowState::Mounted {
                at: "/m".into(),
                figures: None::<Totals>,
                squeeze: Some(Box::new(squeeze)),
                stale: false,
                healed: 0,
                degraded: 0,
                eject: None,
            };
            let line = words::mounted_detail(&state).expect("mounted").text;
            let phrase = line.split(" \u{b7} ").nth(1).expect("a squeeze phrase");
            let whole = format!("{ratio} \u{b7} {phrase}");
            let w = measure(&mut p, &whole);
            assert!(w <= room, "{whole:?} is {w} px in {room} px");
        }
    }

    #[test]
    fn open_and_eject_are_the_controllers_commands() {
        let at = PathBuf::from("/Volumes/x");
        assert_eq!(
            Action::Open(at.clone()).command(),
            Some(Command::Open {
                mountpoint: at.clone()
            })
        );
        assert_eq!(
            Action::Eject(at.clone()).command(),
            Some(Command::Eject { mountpoint: at })
        );
        assert_eq!(Action::Quit.command(), None);
    }

    /// Runs `draw` for `view` on a headless frame loop, moves the pointer to the
    /// centre of the `n`th node named `name` and clicks it; the click's frame.
    fn click(view: &View, role: Role, name: &str, n: usize) -> Frame {
        let size = size(view);
        let mut h = UiHarness::new(size);
        h.theme = THEME;
        let area = Rect::new(0.0, 0.0, size.0, size.1);
        let mut at = None;
        // The open motion plays and the hit regions are registered.
        for ms in [0, 100, 200, 400] {
            h.at_ms(ms);
            let (_, out) = h.frame(|ui| {
                draw(ui, area, view);
            });
            at = out
                .tree
                .nodes
                .iter()
                .filter(|node| node.role == role && node.name == name)
                .nth(n)
                .map(|node| node.bounds);
        }
        let b = at.expect("the node is in the tree");
        h.input.pointer_to(b.x + b.w / 2.0, b.y + b.h / 2.0);
        h.at_ms(500);
        h.frame(|ui| {
            draw(ui, area, view);
        });
        h.input.click(PointerButton::Primary);
        h.at_ms(600);
        let mut frame = Frame::default();
        h.frame(|ui| frame = draw(ui, area, view));
        frame
    }

    #[test]
    fn a_volume_left_locked_has_its_own_line_that_opens_its_sheet() {
        let v = view_of(Fixture::OneLocked);
        let (line, images) = v.locked.clone().expect("a locked line");
        assert_eq!(line, "\u{201c}Work files\u{201d} is locked");
        assert_eq!(v.attention, None, "nothing is wrong");
        assert_eq!(
            click(&v, Role::Button, &line, 0).action,
            Some(Action::Unlock(images[0].clone()))
        );
        assert!(v.rows[0].encrypted);

        let v = view_of(Fixture::TwoLocked);
        let (line, _) = v.locked.clone().expect("a locked line");
        assert_eq!(line, "2 volumes are locked");
        assert!(v.attention.is_some(), "both lines show");
        assert_eq!(
            click(&v, Role::Button, &line, 0).action,
            Some(Action::OpenWindow)
        );
        assert_eq!(size(&v).1, height(v.rows.len(), 2));
    }

    #[test]
    fn clicking_each_control_reports_its_action() {
        let v = view_of(Fixture::Attention);
        let at = PathBuf::from("/Users/me/chonk/Photos 2024");
        let cases = [
            (Role::Button, "Open", Some(Action::Open(at.clone()))),
            (Role::Button, "Eject", Some(Action::Eject(at))),
            (
                Role::Button,
                "2 images didn't mount at start",
                Some(Action::OpenWindow),
            ),
            (
                Role::Button,
                "Open chonkfs\u{2026}",
                Some(Action::OpenWindow),
            ),
            (Role::Button, "Quit chonkfs", Some(Action::Quit)),
        ];
        for (role, name, want) in cases {
            assert_eq!(click(&v, role, name, 0).action, want, "{name}");
        }
    }

    #[test]
    fn the_buttons_of_a_row_being_ejected_do_nothing() {
        let mut s = Fixture::One.snapshot();
        s.rows[0].state = RowState::Ejecting;
        let v = view(&s, &MACOS);
        assert_eq!(click(&v, Role::Button, "Eject", 0).action, None);
    }

    #[test]
    fn the_hint_names_the_file_manager_of_the_os() {
        let s = Fixture::Nothing.snapshot();
        assert_eq!(
            view(&s, &MACOS).hint,
            "Double-click a .chonk file in Finder to mount it."
        );
        assert_eq!(
            view(&s, &WINDOWS).hint,
            "Double-click a .chonk file in File Explorer to mount it."
        );
    }
}
