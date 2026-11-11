//! The main window: a glass window with two sections, Images and Settings,
//! switched by the toolkit's sidebar and nav list (D20), a page card each.
//!
//! [`draw`] paints the window's content into the rect it is given and reports
//! what was asked ([`Frame`]); the host owns the winit window, the policy
//! switch (Regular while it is open) and the close. [`route`] is the pure
//! decision of what a launch, a reopen or an opened document does (D20, D21).

use std::collections::HashMap;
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

use super::images::{self, TOGGLE_HOLD};
use crate::controller::Command;
use crate::model::Snapshot;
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

/// What the window remembers between frames.
#[derive(Debug, Default)]
pub struct State {
    /// The section shown.
    pub section: Section,
    /// The image whose "More" menu is open.
    pub menu: Option<PathBuf>,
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
    /// Pick a new location for this image.
    ChangeLocation(PathBuf),
    /// Drop this image's record.
    Forget(PathBuf),
    /// Turn Mount at start on or off for this image.
    SetMountAtStart(PathBuf, bool),
    /// Choose an image file to mount.
    MountFile,
    /// Show Settings, where the setup is checked. [`draw`] handles it itself.
    ShowSetup,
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
            Action::ChangeLocation(_) | Action::MountFile | Action::ShowSetup => None,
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
pub fn draw(ui: &mut Ui<'_>, area: Rect, view: &images::View, state: &mut State) -> Frame {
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

    // Showing Settings is the window's own business.
    if frame.actions.contains(&Action::ShowSetup) {
        state.section = Section::Settings;
        state.menu = None;
        frame.actions.retain(|a| *a != Action::ShowSetup);
    }
    frame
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
fn page(
    ui: &mut Ui<'_>,
    body: Rect,
    view: &images::View,
    state: &mut State,
    actions: &mut Vec<Action>,
) {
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
    let header_button = images_shown && view.loaded && !view.items.is_empty();
    let opts = PageOptions {
        title: section.label(),
        subtitle: (images_shown && view.loaded).then_some(view.subtitle.as_str()),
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
            Section::Images => images::draw(ui, inner, view, state, actions),
            // Settings arrive in the next step.
            Section::Settings => 0.0,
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
pub fn route(trigger: Trigger<'_>, snapshot: &Snapshot) -> Routing {
    let mut routing = Routing::default();
    match trigger {
        Trigger::Launch {
            login,
            documents_seen,
        } => routing.show_window = !login && !documents_seen,
        Trigger::Reopen | Trigger::OpenWindow => routing.show_window = true,
        Trigger::Documents(paths) => {
            for path in paths {
                route_image(&mut routing, snapshot, path);
            }
        }
        Trigger::PickedImage(path) => route_image(&mut routing, snapshot, path),
    }
    routing
}

fn route_image(routing: &mut Routing, snapshot: &Snapshot, image: &Path) {
    if routing.mount.iter().any(|m| m.image == image) || routing.sheet.iter().any(|s| s == image) {
        return;
    }
    let known = snapshot.rows.iter().any(|r| r.image == image)
        || !ImageRecord::new(image.to_owned(), 0).can_be_remembered();
    if known {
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
            let r = route(trigger, &s);
            assert!(r.show_window && r.mount.is_empty() && r.sheet.is_empty());
        }
    }

    #[test]
    fn a_known_image_mounts_and_opens_without_the_window() {
        let s = snapshot();
        let known = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        let r = route(Trigger::Documents(std::slice::from_ref(&known)), &s);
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
        let r = route(Trigger::Documents(&[mounted.clone(), mounted]), &s);
        assert_eq!(r.mount.len(), 1);
        assert!(!r.show_window);
    }

    #[test]
    fn an_unknown_image_asks_for_the_window_and_the_sheet() {
        let s = snapshot();
        let new = PathBuf::from("/Users/me/Downloads/New.chonk");
        let r = route(Trigger::Documents(std::slice::from_ref(&new)), &s);
        assert!(r.show_window && r.mount.is_empty());
        assert_eq!(r.sheet.as_slice(), std::slice::from_ref(&new));
        // A picked file takes the same road, and a mix splits.
        assert_eq!(route(Trigger::PickedImage(&new), &s), r);
        let known = PathBuf::from("/Users/me/images/Datasets.chonk");
        let r = route(Trigger::Documents(&[known, new]), &s);
        assert_eq!((r.mount.len(), r.sheet.len(), r.show_window), (1, 1, true));
    }

    #[test]
    fn a_path_with_a_line_break_goes_to_the_mount_not_the_sheet() {
        let s = snapshot();
        let odd = PathBuf::from("/Users/me/bad\nname.chonk");
        let r = route(Trigger::Documents(std::slice::from_ref(&odd)), &s);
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

    // ---- clicks on the drawn window (headless frame loop) ----

    struct Win {
        h: UiHarness,
        size: (f32, f32),
        view: images::View,
        state: State,
    }

    impl Win {
        fn new(fixture: WindowFixture) -> Self {
            let (w, h) = fixture.size();
            let size = (w, h);
            let mut h = UiHarness::new(size);
            h.theme = THEME;
            let view = images::view(&fixture.snapshot(), Path::new(HOME));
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
    fn the_more_menu_offers_change_location_and_forget() {
        let backup = PathBuf::from("/Users/me/images/Old laptop backup.chonk");
        for (item, want) in [
            (
                "Change location\u{2026}",
                Action::ChangeLocation(backup.clone()),
            ),
            ("Forget (keeps the file)", Action::Forget(backup.clone())),
        ] {
            let mut w = Win::new(WindowFixture::Three);
            w.click(Role::Button, "More for Old laptop backup");
            assert_eq!(w.state.menu.as_deref(), Some(backup.as_path()));
            assert_eq!(w.click(Role::MenuItem, item).actions, [want]);
            assert_eq!(w.state.menu, None);
        }
        // A mounted row has no "…".
        let mut w = Win::new(WindowFixture::Three);
        let nodes = w.settle();
        assert!(!nodes.iter().any(|(_, n, _)| n == "More for Photos 2024"));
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
