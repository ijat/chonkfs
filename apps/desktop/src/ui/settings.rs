//! The Settings section of the main window: the setup, Start at login and the
//! default folder (D9, D21, D24).
//!
//! [`view`] turns a snapshot into the rows and words (pure, tested without a
//! window); [`draw`] paints it inside the page body as two outlined panels,
//! Setup then General, so "Set up…" and "Check setup…" land on the setup
//! without any scrolling.

use std::path::Path;

use lune_ui::access::{Node, Role};
use lune_ui::color::Rgba;
use lune_ui::paint::Rect;
use lune_ui::text::Spec;
use lune_ui::ui::Ui;
use lune_ui::widgets::button::{ButtonKind, ButtonOptions, SMALL_HEIGHT, button_width_with};
use lune_ui::widgets::panel::{PanelKind, PanelOptions, PanelSlot};
use lune_ui::widgets::row;
use lune_ui::widgets::tone::Tone;

use super::images::{tilde, tip, wrap_lines};
use super::menubar::style;
use super::window::{Action, State};
use super::words::Line;
use crate::controller::Url;
use crate::login;
use crate::model::{Setup, Snapshot};
use crate::mountpoint::TargetKind;
use crate::platform::profile::OsProfile;

/// The most lines a detail or an error takes before it is cut with an ellipsis.
pub const MAX_LINES: usize = 3;
/// The toggle's size.
const TOGGLE: (f32, f32) = (40.0, 20.0);
/// Between two buttons of a control, and between the paragraph and its buttons.
const BUTTON_GAP: f32 = 8.0;
/// Between the two panels.
const PANEL_GAP: f32 = 16.0;
/// Above the instructions and below their buttons.
const BLOCK_PAD: f32 = 12.0;
/// A small button's side padding: its label sits this far inside its rect.
const BUTTON_PAD: f32 = 12.0;
/// The instructions' line.
const PARAGRAPH_LINE: f32 = 20.0;

/// The setup as the section shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupView {
    /// The state in a few words; its tone is the title's.
    pub title: Line,
    /// What it means, with the CLI's line where there is one.
    pub detail: String,
    /// Check again can be pressed: not while a check runs, not when there is
    /// nothing to run.
    pub can_check: bool,
    /// The instructions under the state row: every state but Ready.
    pub instructions: bool,
}

/// Start at login as the section shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginView {
    /// The login plist is there.
    pub on: bool,
    /// The toggle can be used; false when this build can't own the login item.
    pub enabled: bool,
    /// The line under the title: what it does, or why it is unavailable.
    pub description: String,
    /// Why the last change failed (Q6).
    pub error: Option<String>,
}

/// The default folder as the section shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderView {
    /// The folder in words.
    pub description: String,
    /// A folder is set, so Clear applies.
    pub set: bool,
}

/// Everything the Settings section says for one snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The setup.
    pub setup: SetupView,
    /// Start at login.
    pub login: LoginView,
    /// The default folder; `None` where mount points are drive letters (the
    /// App picks the letter, so there is no folder to set: M3 D3).
    pub folder: Option<FolderView>,
    /// The OS's nouns, for the words the drawing adds (the instructions, the
    /// buttons, the login settings row).
    pub profile: &'static OsProfile,
}

fn setup_view(setup: &Setup, profile: &OsProfile) -> SetupView {
    let (title, detail, can_check) = match setup {
        Setup::Ready => (
            Line::plain("Ready"),
            "A test mount worked.".to_owned(),
            true,
        ),
        Setup::NotChecked => (
            Line::plain("Not checked yet"),
            "The mount tool starts; a test mount hasn't run yet.".to_owned(),
            true,
        ),
        Setup::Checking => (
            Line::plain("Checking\u{2026}"),
            "Mounting a scratch image to test the setup.".to_owned(),
            false,
        ),
        Setup::CantStart(line) => (
            Line::toned("The mount tool doesn't start", Tone::Warn),
            format!(
                "Most often {} isn't installed. It said: {line}",
                profile.words.driver
            ),
            true,
        ),
        Setup::CliMissing => (
            Line::toned("The command-line tool is missing", Tone::Warn),
            "chonkfs can't mount anything without it. Reinstall chonkfs.".to_owned(),
            false,
        ),
        Setup::TrialFailed(line) => (
            Line::toned("The test mount failed", Tone::Err),
            format!("It said: {line}"),
            true,
        ),
        Setup::NoAnswer => (
            Line::toned("The test mount didn't respond", Tone::Warn),
            "chonkfs stopped waiting for it.".to_owned(),
            true,
        ),
    };
    SetupView {
        title,
        detail,
        can_check,
        instructions: *setup != Setup::Ready,
    }
}

fn login_view(snapshot: &Snapshot, profile: &OsProfile) -> LoginView {
    let words = &profile.words;
    // What Start at login does.
    let note = format!(
        "Opens chonkfs in {} when you {}, so images set to mount at start mount.",
        words.item_place, words.sign_in
    );
    let (on, enabled, description) = match &snapshot.login {
        login::State::On => (true, true, note),
        login::State::Off => (false, true, note),
        login::State::Unavailable(why) => (
            false,
            false,
            format!(
                "Not available here: {}.",
                words.login_unavailable.unwrap_or(why)
            ),
        ),
    };
    LoginView {
        on,
        enabled,
        description,
        error: snapshot
            .login_error
            .as_ref()
            .map(|why| format!("Couldn't change Start at login: {why}")),
    }
}

fn folder_view(snapshot: &Snapshot, home: &Path, profile: &OsProfile) -> Option<FolderView> {
    if profile.target == TargetKind::DriveLetters {
        return None;
    }
    Some(match &snapshot.default_folder {
        Some(folder) => FolderView {
            description: format!(
                "Images without a location of their own mount in {}, in a folder named after the image.",
                tilde(folder, home)
            ),
            set: true,
        },
        None => FolderView {
            description: format!(
                "Not set. Images without a location of their own mount {}.",
                profile.words.default_place
            ),
            set: false,
        },
    })
}

/// The section's rows and words for `snapshot`; `home` is shown as `~` and
/// `profile` gives the OS's nouns.
#[must_use]
pub fn view(snapshot: &Snapshot, home: &Path, profile: &'static OsProfile) -> View {
    View {
        setup: setup_view(&snapshot.setup, profile),
        login: login_view(snapshot, profile),
        folder: folder_view(snapshot, home, profile),
        profile,
    }
}

// ---- drawing ---------------------------------------------------------------------------------

const SMALL: ButtonOptions<'static> = ButtonOptions {
    kind: ButtonKind::Secondary,
    small: true,
    icon: None,
};
const SMALL_PRIMARY: ButtonOptions<'static> = ButtonOptions {
    kind: ButtonKind::Primary,
    small: true,
    icon: None,
};

/// What a row says and how it is drawn.
struct RowSpec<'a> {
    title: &'a str,
    title_color: Rgba,
    description: &'a str,
    /// A second line in the error colour under the description.
    error: Option<&'a str>,
    /// The width of the control's slot at the right; 0 when there is none.
    control_w: f32,
    /// The row reacts to the pointer; false for a row whose control is off.
    enabled: bool,
}

/// One setting row: the title over its description (and an error line), the
/// control in a slot at the right. Like the toolkit's setting row, but the
/// title can have a tone, long text is cut to [`MAX_LINES`] and the
/// description can be followed by an error. Returns its height.
fn setting_row(
    ui: &mut Ui<'_>,
    key: &str,
    at: Rect,
    spec: &RowSpec<'_>,
    control: impl FnOnce(&mut Ui<'_>, Rect),
) -> f32 {
    let t = *ui.theme();
    let side = if spec.control_w > 0.0 {
        spec.control_w + row::CONTROL_GAP
    } else {
        0.0
    };
    let text_w = (at.w - 2.0 * row::PAD - side).max(0.0);
    let title = ui.painter().elide(
        &Spec::plain(
            spec.title,
            style(t.font_base, row::TITLE_LINE, spec.title_color),
        ),
        text_w,
    );
    let desc_style = style(t.font_s, row::DESC_LINE, t.fg_tertiary);
    let desc = wrap_lines(
        ui.painter(),
        spec.description,
        desc_style,
        text_w,
        MAX_LINES,
    );
    let err = spec.error.map(|e| {
        wrap_lines(
            ui.painter(),
            e,
            style(t.font_s, row::DESC_LINE, t.err),
            text_w,
            MAX_LINES,
        )
    });
    let desc_h = desc.lines.len() as f32 * row::DESC_LINE;
    let err_h = err.as_ref().map_or(0.0, |e| {
        row::DESC_GAP + e.lines.len() as f32 * row::DESC_LINE
    });
    let block_h = row::TITLE_LINE + row::DESC_GAP + desc_h + err_h;
    let height = (block_h + 2.0 * row::PAD).max(row::MIN_HEIGHT);
    let bounds = Rect::new(at.x, at.y, at.w, height);

    ui.scope(key, |ui| {
        // The hover fill, as every list row has it.
        let hover_id = ui.id("hover");
        let [r, g, b, _] = t.surface_hover;
        let target = if spec.enabled && ui.pointer_in(bounds) {
            t.surface_hover
        } else {
            [r, g, b, 0]
        };
        let fill = ui.animate_color(hover_id, target, &row::HOVER);
        if fill[3] > 0 {
            ui.painter().fill(bounds, row::RADIUS, fill);
        }
        let x = at.x + row::PAD;
        let top = at.y + (height - block_h) / 2.0;
        ui.painter().text(&title, x, top);
        let mut y = top + row::TITLE_LINE + row::DESC_GAP;
        for line in &desc.lines {
            ui.painter().text(line, x, y);
            y += row::DESC_LINE;
        }
        if let Some(e) = &err {
            y += row::DESC_GAP;
            for line in &e.lines {
                ui.painter().text(line, x, y);
                y += row::DESC_LINE;
            }
        }
        let whole = match spec.error {
            Some(e) => format!("{} {e}", spec.description),
            None => spec.description.to_owned(),
        };
        if desc.cut || err.as_ref().is_some_and(|e| e.cut) {
            tip(ui, "tip", Rect::new(x, top, text_w, block_h), &whole);
        }
        let mut node = Node::new(ui.id("row"), Role::Group, spec.title, bounds);
        node.description = Some(whole);
        ui.node_container(node, |ui| {
            let slot = Rect::new(
                bounds.right() - row::PAD - spec.control_w,
                bounds.y,
                spec.control_w,
                height,
            );
            control(ui, slot);
        });
    });
    height
}

/// A hairline between two rows of a panel, from the text start to the control end.
fn hairline(ui: &mut Ui<'_>, body: Rect, y: f32) {
    let c = ui.theme().border_subtle;
    ui.painter().fill(
        Rect::new(body.x + row::PAD, y, body.w - 2.0 * row::PAD, 1.0),
        0.0,
        c,
    );
}

/// An outlined panel titled `title` whose body `rows` draws, returning its
/// height. Returns the panel's height.
fn panel(
    ui: &mut Ui<'_>,
    key: &str,
    at: Rect,
    title: &str,
    mut rows: impl FnMut(&mut Ui<'_>, Rect) -> f32,
) -> f32 {
    ui.panel(
        key,
        at,
        &PanelOptions {
            title: Some(title),
            kind: PanelKind::Rows,
            fit: true,
            ..PanelOptions::default()
        },
        |ui, slot| match slot {
            PanelSlot::Body(body) => rows(ui, body),
            PanelSlot::Footer(_) => 0.0,
        },
    )
}

/// The width of a small button with `label`.
fn small_width(ui: &mut Ui<'_>, label: &str, options: &ButtonOptions<'_>) -> f32 {
    button_width_with(ui.painter(), label, options)
}

/// A small button whose right edge is at `right`, in the vertical middle of
/// `slot`. Returns its left edge and whether it was clicked.
fn button_right(
    ui: &mut Ui<'_>,
    slot: Rect,
    right: f32,
    label: &str,
    options: &ButtonOptions<'_>,
    enabled: bool,
) -> (f32, bool) {
    let w = small_width(ui, label, options);
    let r = Rect::new(
        right - w,
        slot.y + (slot.h - SMALL_HEIGHT) / 2.0,
        w,
        SMALL_HEIGHT,
    );
    let clicked = ui.with_enabled(enabled, |ui| {
        ui.button_with(label, r, label, options).clicked
    });
    (r.x, clicked)
}

/// Draws the section in `inner`, the page body's box, and returns the
/// content's height. What was clicked goes to `out`.
pub fn draw(
    ui: &mut Ui<'_>,
    inner: Rect,
    view: &View,
    state: &mut State,
    out: &mut Vec<Action>,
) -> f32 {
    let mut y = inner.y;
    y += setup(
        ui,
        Rect::new(inner.x, y, inner.w, 0.0),
        &view.setup,
        view.profile,
        out,
    );
    y += PANEL_GAP;
    y += general(ui, Rect::new(inner.x, y, inner.w, 0.0), view, state, out);
    y - inner.y
}

fn setup(
    ui: &mut Ui<'_>,
    at: Rect,
    setup: &SetupView,
    profile: &OsProfile,
    out: &mut Vec<Action>,
) -> f32 {
    panel(ui, "setup", at, "Setup", |ui, body| {
        let t = *ui.theme();
        let mut y = body.y;
        let again = "Check again";
        let spec = RowSpec {
            title: &setup.title.text,
            title_color: setup.title.tone.map_or(t.fg_primary, |tone| tone.color(&t)),
            description: &setup.detail,
            error: None,
            control_w: small_width(ui, again, &SMALL_PRIMARY),
            enabled: true,
        };
        y += setting_row(
            ui,
            "state",
            Rect::new(body.x, y, body.w, 0.0),
            &spec,
            |ui, slot| {
                let (_, clicked) = button_right(
                    ui,
                    slot,
                    slot.right(),
                    again,
                    &SMALL_PRIMARY,
                    setup.can_check,
                );
                if clicked {
                    out.push(Action::CheckSetup);
                }
            },
        );
        if setup.instructions {
            let words = &profile.words;
            hairline(ui, body, y);
            y += 1.0 + BLOCK_PAD;
            let w = body.w - 2.0 * row::PAD;
            let x = body.x + row::PAD;
            let spec = Spec::plain(
                words.instructions,
                style(t.font_base, PARAGRAPH_LINE, t.fg_secondary),
            )
            .wrapped(w);
            let (_, h) = ui.painter().text(&spec, x, y);
            let id = ui.id("instructions");
            ui.node(Node::new(
                id,
                Role::StaticText,
                words.instructions,
                Rect::new(x, y, w, h),
            ));
            y += h + BUTTON_GAP;
            // The buttons have no fill at rest, so their labels line up with
            // the paragraph: each rect starts one button padding to the left.
            let slot = Rect::new(x - BUTTON_PAD, y, w, SMALL_HEIGHT);
            // The driver's settings button, where the OS has such a page.
            let mut right = slot.x;
            if profile.urls.driver_settings.is_some() {
                let open_w = small_width(ui, words.open_settings, &SMALL);
                right = slot.x + open_w;
                let (_, opened) = button_right(ui, slot, right, words.open_settings, &SMALL, true);
                if opened {
                    out.push(Action::OpenUrl(Url::DriverSettings));
                }
                right += BUTTON_GAP;
            }
            let get = words.get_driver;
            let get_w = small_width(ui, get, &SMALL);
            let (_, got) = button_right(ui, slot, right + get_w, get, &SMALL, true);
            if got {
                out.push(Action::OpenUrl(Url::DriverSite));
            }
            y += SMALL_HEIGHT + BLOCK_PAD;
        }
        y - body.y
    })
}

fn general(
    ui: &mut Ui<'_>,
    at: Rect,
    view: &View,
    state: &mut State,
    out: &mut Vec<Action>,
) -> f32 {
    panel(ui, "general", at, "General", |ui, body| {
        let t = *ui.theme();
        let mut y = body.y;
        let now = ui.time();
        let login = &view.login;

        // Start at login.
        let mut on = state.shown_start_at_login(login.on, now);
        let spec = RowSpec {
            title: "Start at login",
            title_color: if login.enabled {
                t.fg_primary
            } else {
                t.fg_secondary
            },
            description: &login.description,
            error: login.error.as_deref(),
            control_w: TOGGLE.0,
            enabled: login.enabled,
        };
        y += ui.with_enabled(login.enabled, |ui| {
            setting_row(
                ui,
                "login",
                Rect::new(body.x, y, body.w, 0.0),
                &spec,
                |ui, slot| {
                    let r = Rect::new(
                        slot.x,
                        slot.y + (slot.h - TOGGLE.1) / 2.0,
                        TOGGLE.0,
                        TOGGLE.1,
                    );
                    if ui.toggle("toggle", r, &mut on, "Start at login").changed {
                        state.set_start_at_login(on, now);
                        out.push(Action::SetStartAtLogin(on));
                    }
                },
            )
        });

        // Where the OS can switch it off; nothing to say when it isn't ours.
        if login.enabled {
            let words = &view.profile.words;
            hairline(ui, body, y);
            y += 1.0;
            let spec = RowSpec {
                title: words.login_settings_title,
                title_color: t.fg_primary,
                description: words.login_settings_note,
                error: None,
                control_w: small_width(ui, words.open_settings, &SMALL),
                enabled: true,
            };
            y += setting_row(
                ui,
                "login-items",
                Rect::new(body.x, y, body.w, 0.0),
                &spec,
                |ui, slot| {
                    let (_, clicked) =
                        button_right(ui, slot, slot.right(), words.open_settings, &SMALL, true);
                    if clicked {
                        out.push(Action::OpenUrl(Url::LoginSettings));
                    }
                },
            );
        }

        // The default folder. The control is sized for both buttons whether
        // or not Clear is there, so the description doesn't change width.
        if let Some(folder) = &view.folder {
            hairline(ui, body, y);
            y += 1.0;
            let (choose, clear) = ("Choose\u{2026}", "Clear");
            let spec = RowSpec {
                title: "Default folder",
                title_color: t.fg_primary,
                description: &folder.description,
                error: None,
                control_w: small_width(ui, choose, &SMALL)
                    + BUTTON_GAP
                    + small_width(ui, clear, &SMALL),
                enabled: true,
            };
            y += setting_row(
                ui,
                "folder",
                Rect::new(body.x, y, body.w, 0.0),
                &spec,
                |ui, slot| {
                    let (left, picked) = button_right(ui, slot, slot.right(), choose, &SMALL, true);
                    if picked {
                        out.push(Action::ChooseDefaultFolder);
                    }
                    if folder.set {
                        let (_, cleared) =
                            button_right(ui, slot, left - BUTTON_GAP, clear, &SMALL, true);
                        if cleared {
                            out.push(Action::SetDefaultFolder(None));
                        }
                    }
                },
            );
        }
        y - body.y
    })
}

#[cfg(test)]
mod tests {
    use crate::platform::profile::{MACOS, OsProfile, WINDOWS};
    use std::time::Duration;

    use lune_ui::access::{Node as Access, State as Flag};
    use lune_ui::input::PointerButton;
    use lune_ui::paint::Painter;
    use lune_ui::testing::UiHarness;

    use super::*;
    use crate::controller::Command;
    use crate::ui::fixtures::SettingsFixture;
    use crate::ui::theme::THEME;
    use crate::ui::window::{self, Frame, Section};

    const HOME: &str = "/Users/me";

    fn view_of(f: SettingsFixture) -> View {
        view(&f.snapshot(), Path::new(HOME), &MACOS)
    }

    #[test]
    fn every_setup_state_has_its_title_tone_and_description() {
        use SettingsFixture as F;
        let libfuse = "Most often macFUSE isn't installed. It said: dyld[812]: Library not loaded: /usr/local/lib/libfuse3.4.dylib";
        let want: [(F, &str, Option<Tone>, &str); 7] = [
            (F::Ready, "Ready", None, "A test mount worked."),
            (
                F::NotChecked,
                "Not checked yet",
                None,
                "The mount tool starts; a test mount hasn't run yet.",
            ),
            (
                F::Unavailable,
                "Checking\u{2026}",
                None,
                "Mounting a scratch image to test the setup.",
            ),
            (
                F::CantStart,
                "The mount tool doesn't start",
                Some(Tone::Warn),
                libfuse,
            ),
            (
                F::TrialFailed,
                "The test mount failed",
                Some(Tone::Err),
                "It said: mount_macfuse: the file system extension is not enabled in System Settings",
            ),
            (
                F::LoginError,
                "The test mount didn't respond",
                Some(Tone::Warn),
                "chonkfs stopped waiting for it.",
            ),
            (
                F::CliMissing,
                "The command-line tool is missing",
                Some(Tone::Warn),
                "chonkfs can't mount anything without it. Reinstall chonkfs.",
            ),
        ];
        for (f, title, tone, detail) in want {
            let s = view_of(f).setup;
            assert_eq!(
                s.title,
                Line {
                    text: title.to_owned(),
                    tone
                },
                "{f:?}"
            );
            assert_eq!(s.detail, detail, "{f:?}");
            assert_eq!(s.instructions, f != F::Ready, "{f:?}");
        }
        // Check again: not while checking, not when there is nothing to run.
        for f in SettingsFixture::ALL {
            let s = view_of(f).setup;
            let blocked = matches!(f, F::Unavailable | F::CliMissing);
            assert_eq!(s.can_check, !blocked, "{f:?}");
        }
    }

    #[test]
    fn start_at_login_the_default_folder_and_the_login_error_follow_the_snapshot() {
        let off = view_of(SettingsFixture::Ready);
        assert!(!off.login.on && off.login.enabled && off.login.error.is_none());
        let folder = off.folder.as_ref().expect("the Mac has the row");
        assert!(
            folder.set
                && folder
                    .description
                    .contains("~/chonk, in a folder named after the image")
        );
        let on = view_of(SettingsFixture::NotChecked);
        let folder = on.folder.as_ref().expect("the Mac has the row");
        assert!(on.login.on && !folder.set);
        assert_eq!(
            folder.description,
            "Not set. Images without a location of their own mount under /Volumes."
        );
        let off = view_of(SettingsFixture::Unavailable).login;
        assert!(!off.on && !off.enabled);
        assert!(
            off.description
                .starts_with("Not available here: start at login needs chonkfs in /Applications")
        );
        assert!(off.description.ends_with('.'));
        let e = view_of(SettingsFixture::LoginError)
            .login
            .error
            .expect("the Q6 line");
        assert!(e.starts_with(
            "Couldn't change Start at login: can't write /Users/me/Library/LaunchAgents/"
        ));
        for f in SettingsFixture::ALL {
            let has = view_of(f).login.error.is_some();
            assert_eq!(has, f == SettingsFixture::LoginError, "{f:?}");
        }
    }

    // ---- the drawn section (headless frame loop) ----

    struct Rig {
        h: UiHarness,
        size: (f32, f32),
        view: window::View,
        state: window::State,
    }

    impl Rig {
        fn new(f: SettingsFixture) -> Self {
            Self::with_profile(f, &MACOS)
        }

        fn with_profile(f: SettingsFixture, profile: &'static OsProfile) -> Self {
            let size = f.size();
            let mut h = UiHarness::new(size);
            h.theme = THEME;
            let mut state = window::State::default();
            state.section = Section::Settings;
            Self {
                h,
                size,
                view: window::view(&f.snapshot(), Path::new(HOME), profile),
                state,
            }
        }

        fn frame(&mut self, ms: u64) -> (Frame, Vec<Access>) {
            self.h.at_ms(ms);
            let area = Rect::new(0.0, 0.0, self.size.0, self.size.1);
            let (view, state) = (&self.view, &mut self.state);
            let mut frame = Frame::default();
            let (_, out) = self
                .h
                .frame(|ui| frame = window::draw(ui, area, view, state));
            (frame, out.tree.nodes.clone())
        }

        fn settle(&mut self) -> Vec<Access> {
            let mut nodes = Vec::new();
            for ms in [0, 100, 200, 400, 800] {
                nodes = self.frame(ms).1;
            }
            nodes
        }

        fn click(&mut self, role: Role, name: &str) -> Frame {
            let nodes = self.settle();
            let b = find(&nodes, role, name).bounds;
            self.h.input.pointer_to(b.x + b.w / 2.0, b.y + b.h / 2.0);
            self.frame(900);
            self.h.input.click(PointerButton::Primary);
            self.frame(1000).0
        }
    }

    fn find<'a>(nodes: &'a [Access], role: Role, name: &str) -> &'a Access {
        nodes
            .iter()
            .find(|n| n.role == role && n.name == name)
            .unwrap_or_else(|| panic!("no {role:?} named {name:?}"))
    }

    fn has(nodes: &[Access], role: Role, name: &str) -> bool {
        nodes.iter().any(|n| n.role == role && n.name == name)
    }

    fn is_off(nodes: &[Access], role: Role, name: &str) -> bool {
        find(nodes, role, name).states.contains(Flag::Disabled)
    }

    #[test]
    fn check_again_is_enabled_exactly_outside_checking_and_a_missing_tool() {
        for f in SettingsFixture::ALL {
            let mut r = Rig::new(f);
            let nodes = r.settle();
            let blocked = matches!(
                f,
                SettingsFixture::Unavailable | SettingsFixture::CliMissing
            );
            assert_eq!(
                is_off(&nodes, Role::Button, "Check again"),
                blocked,
                "{f:?}"
            );
        }
    }

    #[test]
    fn the_instructions_show_exactly_when_setup_is_not_ready() {
        for f in SettingsFixture::ALL {
            let nodes = Rig::new(f).settle();
            let shown = has(&nodes, Role::StaticText, MACOS.words.instructions);
            assert_eq!(shown, f != SettingsFixture::Ready, "{f:?}");
            assert_eq!(has(&nodes, Role::Button, "Get macFUSE"), shown, "{f:?}");
        }
    }

    #[test]
    fn an_unavailable_login_item_is_off_and_drops_the_login_items_row() {
        let nodes = Rig::new(SettingsFixture::Unavailable).settle();
        assert!(is_off(&nodes, Role::Switch, "Start at login"));
        assert!(!has(&nodes, Role::Group, "Login Items & Extensions"));
        let nodes = Rig::new(SettingsFixture::Ready).settle();
        assert!(!is_off(&nodes, Role::Switch, "Start at login"));
        assert!(has(&nodes, Role::Group, "Login Items & Extensions"));
    }

    #[test]
    fn clear_is_there_exactly_when_a_default_folder_is_set() {
        for f in SettingsFixture::ALL {
            let nodes = Rig::new(f).settle();
            let set = view_of(f).folder.is_some_and(|folder| folder.set);
            assert_eq!(has(&nodes, Role::Button, "Clear"), set, "{f:?}");
            assert!(has(&nodes, Role::Button, "Choose\u{2026}"), "{f:?}");
        }
    }

    #[test]
    fn the_login_error_is_on_screen_only_when_the_snapshot_carries_one() {
        for f in SettingsFixture::ALL {
            let nodes = Rig::new(f).settle();
            let row = find(&nodes, Role::Group, "Start at login");
            let said = row
                .description
                .as_deref()
                .is_some_and(|d| d.contains("Couldn't change Start at login"));
            assert_eq!(said, f == SettingsFixture::LoginError, "{f:?}");
        }
    }

    #[test]
    fn the_windows_setup_names_dokany_and_has_no_settings_button() {
        let nodes = Rig::with_profile(SettingsFixture::CantStart, &WINDOWS).settle();
        assert!(has(&nodes, Role::StaticText, WINDOWS.words.instructions));
        assert!(has(&nodes, Role::Button, "Get Dokany"));
        assert!(has(&nodes, Role::Button, "Check again"));
        // The setup has no settings page of its own; the one button left is the
        // login row's.
        let settings = |n: &&Access| n.role == Role::Button && n.name == "Open Settings";
        assert_eq!(
            nodes.iter().filter(settings).count(),
            1,
            "only the login row has one"
        );
        let v = view(
            &SettingsFixture::CantStart.snapshot(),
            Path::new(HOME),
            &WINDOWS,
        );
        assert!(
            v.setup
                .detail
                .starts_with("Most often Dokany 2 isn't installed. It said: ")
        );
    }

    #[test]
    fn the_windows_controls_send_their_commands() {
        let go = |f, role, name: &str| Rig::with_profile(f, &WINDOWS).click(role, name).actions;
        assert_eq!(
            go(SettingsFixture::CantStart, Role::Button, "Get Dokany"),
            [Action::OpenUrl(Url::DriverSite)]
        );
        assert_eq!(
            go(SettingsFixture::Ready, Role::Button, "Open Settings"),
            [Action::OpenUrl(Url::LoginSettings)]
        );
    }

    #[test]
    fn the_windows_login_row_and_words_are_the_profiles() {
        let nodes = Rig::with_profile(SettingsFixture::Ready, &WINDOWS).settle();
        assert!(has(&nodes, Role::Group, "Startup apps"));
        assert!(!has(&nodes, Role::Group, "Login Items & Extensions"));
        let note = nodes
            .iter()
            .find(|n| n.role == Role::Group && n.name == "Startup apps")
            .and_then(|n| n.description.clone())
            .expect("note");
        assert_eq!(
            note,
            "Windows may switch Start at login off under Settings \u{2192} Apps \u{2192} Startup."
        );
        let v = view(
            &SettingsFixture::Ready.snapshot(),
            Path::new(HOME),
            &WINDOWS,
        );
        assert_eq!(
            v.login.description,
            "Opens chonkfs in the notification area when you sign in, so images set to mount at start mount."
        );
        assert_eq!(v.folder, None, "no default folder on drive letters");
        let off = view(
            &SettingsFixture::Unavailable.snapshot(),
            Path::new(HOME),
            &WINDOWS,
        );
        assert_eq!(
            off.login.description,
            "Not available here: start at login needs chonkfs installed with its installer."
        );
        assert!(!off.login.enabled);
    }

    #[test]
    fn windows_has_no_default_folder_row_even_with_a_folder_in_the_settings_file() {
        for f in SettingsFixture::ALL {
            let snapshot = f.snapshot();
            assert_eq!(
                view(&snapshot, Path::new(HOME), &WINDOWS).folder,
                None,
                "{f:?}"
            );
            let nodes = Rig::with_profile(f, &WINDOWS).settle();
            assert!(!has(&nodes, Role::Group, "Default folder"), "{f:?}");
            assert!(!has(&nodes, Role::Button, "Choose\u{2026}"), "{f:?}");
            assert!(!has(&nodes, Role::Button, "Clear"), "{f:?}");
        }
        // The Mac still has it, with the same words.
        let nodes = Rig::new(SettingsFixture::Ready).settle();
        assert!(has(&nodes, Role::Group, "Default folder"));
    }

    #[test]
    fn each_control_sends_its_command() {
        let go = |f, role, name: &str| Rig::new(f).click(role, name).actions;
        assert_eq!(
            go(SettingsFixture::CantStart, Role::Button, "Check again"),
            [Action::CheckSetup]
        );
        assert_eq!(
            go(SettingsFixture::CantStart, Role::Button, "Get macFUSE"),
            [Action::OpenUrl(Url::DriverSite)]
        );
        assert_eq!(
            go(SettingsFixture::Ready, Role::Button, "Open System Settings"),
            [Action::OpenUrl(Url::LoginSettings)]
        );
        assert_eq!(
            go(SettingsFixture::Ready, Role::Button, "Choose\u{2026}"),
            [Action::ChooseDefaultFolder]
        );
        assert_eq!(
            go(SettingsFixture::Ready, Role::Button, "Clear"),
            [Action::SetDefaultFolder(None)]
        );
        assert_eq!(
            go(SettingsFixture::Ready, Role::Switch, "Start at login"),
            [Action::SetStartAtLogin(true)]
        );
        assert_eq!(
            go(SettingsFixture::NotChecked, Role::Switch, "Start at login"),
            [Action::SetStartAtLogin(false)]
        );
        // And the commands they are.
        assert_eq!(Action::CheckSetup.command(), Some(Command::CheckSetup));
        assert_eq!(
            Action::OpenUrl(Url::DriverSite).command(),
            Some(Command::OpenUrl(Url::DriverSite))
        );
        assert_eq!(
            Action::SetStartAtLogin(true).command(),
            Some(Command::SetStartAtLogin(true))
        );
        assert_eq!(
            Action::SetDefaultFolder(None).command(),
            Some(Command::SetDefaultFolder(None))
        );
        assert_eq!(Action::ChooseDefaultFolder.command(), None);
    }

    #[test]
    fn the_login_toggle_shows_the_users_value_until_the_snapshot_agrees() {
        let mut r = Rig::new(SettingsFixture::Ready);
        r.click(Role::Switch, "Start at login");
        let on = r.state.shown_start_at_login(false, Duration::from_secs(1));
        assert!(on, "shown on at once");
        assert!(r.state.shown_start_at_login(true, Duration::from_secs(2)));
        assert!(!r.state.shown_start_at_login(false, Duration::from_secs(2)));
    }

    #[test]
    fn the_instruction_buttons_label_lines_up_with_the_paragraph() {
        for f in SettingsFixture::ALL {
            if f == SettingsFixture::Ready {
                continue;
            }
            let nodes = Rig::new(f).settle();
            let paragraph = find(&nodes, Role::StaticText, MACOS.words.instructions).bounds;
            let first = find(&nodes, Role::Button, MACOS.words.open_settings);
            // The Open System Settings of the Setup panel is the first one.
            let first = nodes
                .iter()
                .filter(|n| n.role == Role::Button && n.name == MACOS.words.open_settings)
                .map(|n| n.bounds)
                .min_by(|a, b| a.y.total_cmp(&b.y))
                .unwrap_or(first.bounds);
            assert!(
                (first.x + BUTTON_PAD - paragraph.x).abs() < 0.5,
                "{f:?}: label at {}, paragraph at {}",
                first.x + BUTTON_PAD,
                paragraph.x
            );
            let get = find(&nodes, Role::Button, "Get macFUSE").bounds;
            assert!((get.x - first.right() - BUTTON_GAP).abs() < 0.5, "{f:?}");
        }
    }

    // ---- fit ----

    fn painter(text: &mut lune_ui::text::TextCache) -> Painter<'_, ()> {
        let win = Rect::new(0.0, 0.0, 4096.0, 4096.0);
        Painter::new(2.0, win, text, None, THEME)
    }

    /// The right edge of the control column of every row of `f`, and for every
    /// row whose text isn't a failure the check that its description fits in
    /// its lines with no cut (measured with the App's text cache).
    fn check_fit(f: SettingsFixture) -> Vec<f32> {
        let mut r = Rig::new(f);
        let nodes = r.settle();
        let mut text = crate::ui::fonts::text_cache();
        let mut p = painter(&mut text);
        let t = THEME;
        let mut rights = Vec::new();
        let rows = [
            "Start at login",
            "Login Items & Extensions",
            "Default folder",
        ];
        let setup = view_of(f).setup;
        let titles: Vec<&str> = rows
            .iter()
            .copied()
            .chain([setup.title.text.as_str()])
            .collect();
        for title in titles {
            let Some(row) = nodes
                .iter()
                .find(|n| n.role == Role::Group && n.name == title)
            else {
                continue;
            };
            let b = row.bounds;
            // The controls at the row's right half.
            let controls: Vec<Rect> = nodes
                .iter()
                .filter(|n| matches!(n.role, Role::Button | Role::Switch))
                .map(|n| n.bounds)
                .filter(|c| c.x > b.x + b.w / 2.0 && c.y >= b.y && c.bottom() <= b.bottom())
                .collect();
            let right = controls.iter().map(|c| c.right()).fold(0.0, f32::max);
            rights.push(right);
            // The widths of the controls are measured with the App's fonts,
            // not the harness's stand-in.
            let mut w = |label: &str, o: &ButtonOptions<'_>| button_width_with(&mut p, label, o);
            let control_w = if title == "Start at login" {
                TOGGLE.0
            } else if title == "Login Items & Extensions" {
                w(MACOS.words.open_settings, &SMALL)
            } else if title == "Default folder" {
                w("Choose\u{2026}", &SMALL) + BUTTON_GAP + w("Clear", &SMALL)
            } else {
                w("Check again", &SMALL_PRIMARY)
            };
            let text_w = b.w - 2.0 * row::PAD - row::CONTROL_GAP - control_w;
            let desc = row.description.clone().unwrap_or_default();
            let failure = row.name == setup.title.text && setup.title.tone.is_some()
                || desc.contains("Couldn't change");
            let lines = wrap_lines(
                &mut p,
                &desc,
                style(t.font_s, 16.0, t.fg_tertiary),
                text_w,
                MAX_LINES,
            );
            if !failure {
                assert!(!lines.cut, "{f:?}: {title:?} is cut at {text_w}");
            }
            assert!(lines.lines.len() <= MAX_LINES);
        }
        rights
    }

    #[test]
    fn nothing_is_cut_and_the_controls_end_in_one_place_at_900_and_760() {
        for f in SettingsFixture::ALL {
            let rights = check_fit(f);
            assert!(!rights.is_empty(), "{f:?}");
            let first = rights[0];
            assert!(
                rights.iter().all(|r| (r - first).abs() < 0.5),
                "{f:?}: control right edges {rights:?}"
            );
        }
    }
}
