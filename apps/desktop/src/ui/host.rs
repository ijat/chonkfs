//! The event loop, the status item, the window its surface fills and the main
//! window.
//!
//! The App starts as an accessory: no Dock icon, no menu bar of its own, and
//! it never takes the front from the user's app. Its first window is the
//! popover a click on the status item opens. The main window (D20) opens on a
//! manual launch, a reopen or "Open chonkfs…"; while it is open the App is a
//! regular app (Dock, Cmd-Tab), and closing it makes the App an accessory
//! again without quitting. The main thread only draws and
//! routes events: it never reads a file, stats a path or waits on a child (a
//! volume that has gone away would hang it); the [controller] does that work
//! on its own threads and posts snapshots back as [`AppEvent::Snapshot`].
//!
//! The shape follows the toolkit gallery's tray host (luneui-rs v0.5.0
//! `apps/gallery/src/popover.rs`): the item and its click rules, one hidden
//! popover window made on the app's one `Gpu` and `TextCache`, placement from
//! the item's rect, and the surface hidden on focus loss.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lune_ui::clipboard::Clipboard;
use lune_ui::frame::{FrameParams, FrameRenderer};
use lune_ui::gpu::Gpu;
use lune_ui::input::{OutputState, Repaint, Translator, control_flow, keymap};
use lune_ui::material;
use lune_ui::motion::{Cadence, MotionTier};
use lune_ui::paint::Rect;
use lune_ui::popover::PopoverWindow;
use lune_ui::shortcuts::Shortcuts;
use lune_ui::strings::{DisplayFormat, StringTable};
use lune_ui::surface::{Acquired, WindowSurface};
use lune_ui::text::TextCache;
use lune_ui::tray::{
    Tray, TrayAction, TrayButton, TrayEvent, TrayImage, TrayRect, TraySurface, TrayToggle,
    bar_from_tray, place_surface, set_event_handler, tray_surface,
};
use lune_ui::ui::{FrameConfig, Ui, UiStore};
use lune_ui::window::{glass_attributes, popover_attributes};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState};
use winit::window::{Window, WindowId};

use super::menubar::{self, Action};
use super::render::{BLUR_SATURATION, BLUR_SIGMA};
use super::theme::{MATERIAL, THEME};
use super::window::{self, Routing, Trigger};
use super::{AppEvent, Choice, FolderPurpose, fonts, images, settings};
use crate::config::{Launch, Paths};
use crate::controller::{self, Command, Config, Controller, LettersSource, Limits, PromptWindow};
use crate::glyph::{self, GlyphForm, Ink};
use crate::lifecycle;
use crate::login;
use crate::model::{Menu, Setup, Snapshot};
use crate::mountpoint::TargetKind;
use crate::platform::{
    self,
    profile::{OsProfile, ShortcutModifier},
};

/// Why the host stopped with an error.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// The event loop couldn't be built or ended with an error: there is no
    /// window server session to run in, or the OS refused something.
    #[error("event loop: {0}")]
    EventLoop(String),
    /// Something the App needs at start-up could not be made.
    #[error("{0}")]
    Setup(String),
}

/// How many times a frame polls for the status item to be placed before the
/// bar's look is left as guessed (300 polls of 50 ms: 15 s).
const TONE_POLLS: u32 = 300;
/// The pause between two of those polls.
const TONE_POLL_EVERY: Duration = Duration::from_millis(50);
/// How long the item's rect must hold still before it is taken as where the
/// item is: a new status item slides into the bar for a moment.
const SETTLE: Duration = Duration::from_millis(300);
/// The corner radius of the OS glass behind the surface.
const GLASS_RADIUS: f64 = 9.0;
/// The popover window's size before the surface sizes it.
const INITIAL_SIZE: (f64, f64) = (340.0, 120.0);

/// The event loop with every handler that must exist before the loop runs:
/// the start-up order's first two steps. [`run`] takes it once the process has
/// become the one running copy.
pub struct Prepared {
    event_loop: EventLoop<AppEvent>,
}

/// Builds the event loop and sets the services' and the status item's handlers.
///
/// This comes before `platform::services::single_instance` (luneui refuses it
/// without the services handler) and before `run`: the launch's open request
/// comes during the run.
///
/// # Errors
/// [`HostError`] when there is no session to run in or the services handler
/// can't be set.
pub fn prepare() -> Result<Prepared, HostError> {
    let event_loop =
        platform::event_loop::<AppEvent>().map_err(|e| HostError::EventLoop(e.to_string()))?;
    platform::services::install(event_loop.create_proxy())
        .map_err(|e| HostError::Setup(format!("the services handler: {e}")))?;
    // Only the first call takes effect, and it must come before the first `Tray::new`.
    let proxy = event_loop.create_proxy();
    set_event_handler(move |event| {
        let _ = proxy.send_event(AppEvent::Tray(event));
    });
    Ok(Prepared { event_loop })
}

/// Runs the App until it quits.
///
/// # Errors
/// [`HostError`] when there is no session to run in or the status item or its
/// window can't be made.
pub fn run(prepared: Prepared, launch: &Launch) -> Result<(), HostError> {
    let Prepared { event_loop } = prepared;
    let proxy = event_loop.create_proxy();
    let prompt_window = PromptWindow::default();
    let controller = Controller::start(
        controller_config(launch, prompt_window.clone())?,
        Box::new(move |snapshot| {
            let _ = proxy.send_event(AppEvent::Snapshot(snapshot));
        }),
    );
    let snapshot = Arc::new(empty_snapshot());
    let profile = platform::PROFILE;
    // `~` is the user's home. Where mount points are drive letters the root
    // variable names `%LOCALAPPDATA%`, which is not the home: show full paths.
    let home = match profile.target {
        TargetKind::Folders => std::env::var_os(platform::ROOT_VAR)
            .map(PathBuf::from)
            .unwrap_or_default(),
        TargetKind::DriveLetters => PathBuf::new(),
    };
    let mut app = App {
        prompt_window,
        profile,
        running: None,
        login: launch.login,
        asked_mount_at_start: false,
        waiting_open: Vec::new(),
        locks_seen: HashMap::new(),
        panel_open: false,
        home: home.clone(),
        start: Instant::now(),
        failure: None,
        controller,
        proxy: event_loop.create_proxy(),
        view: menubar::view(&snapshot, profile),
        window_view: window::View {
            images: images::View::loading(),
            settings: settings::view(&snapshot, &home, profile),
            profile,
        },
        snapshot,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|e| HostError::EventLoop(e.to_string()))?;
    app.failure.map_or(Ok(()), |e| Err(HostError::Setup(e)))
}

/// What the surfaces draw until the controller's first snapshot arrives.
fn empty_snapshot() -> Snapshot {
    Snapshot {
        rows: Vec::new(),
        menu: Menu {
            mounted: 0,
            saved: 0,
        },
        setup: Setup::NotChecked,
        login: login::State::Off,
        login_error: None,
        attention: Vec::new(),
        default_folder: None,
        letters_in_use: 0,
        can_save: None,
    }
}

/// The controller's configuration for this process: the CLI beside the App's
/// own executable (D35), the user's home, the running bundle and the system's
/// temp folder for the setup trial.
fn controller_config(launch: &Launch, prompt_window: PromptWindow) -> Result<Config, HostError> {
    let home = std::env::var_os(platform::ROOT_VAR);
    // Checked the same way as the App's own paths (main already did).
    Paths::from_home(home.clone()).map_err(|e| HostError::Setup(e.to_string()))?;
    let cli = match std::env::current_exe() {
        Ok(exe) => controller::cli_beside(&exe),
        Err(e) => {
            // An empty path can't be run: the setup shows the CLI missing.
            tracing::error!(error = %e, "can't tell where the App runs from");
            PathBuf::new()
        }
    };
    Ok(Config {
        cli,
        home: home.map(PathBuf::from).unwrap_or_default(),
        login: launch.login,
        bundle: platform::bundle_path(),
        login_rule: platform::PROFILE.login_rule,
        login_items: Arc::new(platform::services::LoginService),
        trial_root: std::env::temp_dir(),
        limits: Limits::default(),
        urls: platform::PROFILE.urls,
        target: platform::PROFILE.target,
        letters: LettersSource::new(platform::drive_letters_in_use),
        prompt_needs_window: platform::PROFILE.prompt_needs_window,
        prompt_window,
    })
}

/// The GPU and the text cache every window of the App draws with.
struct Renderer {
    gpu: Gpu,
    text: TextCache,
}

/// Everything that exists once the event loop is running.
struct Running {
    // Fields drop in this order: the windows and their surfaces first, then the
    // status item, then the GPU they draw on.
    main: Option<MainWindow>,
    popover: Popover,
    status: StatusItem,
    renderer: Renderer,
}

struct App {
    /// What differs between the operating systems: read once, handed to the
    /// views and to the pieces that follow its rules (plan M3 D9).
    profile: &'static OsProfile,
    /// The main window while it has the focus, for a prompt of the CLI's.
    prompt_window: PromptWindow,
    running: Option<Running>,
    /// Started by the login item: the controller's Mount at start retries
    /// once (its [`Config::login`]); the main window never opens by itself
    /// (D20).
    login: bool,
    /// Mount at start has been asked for (once, after the first snapshot):
    /// the snapshot has arrived and the App knows its images.
    asked_mount_at_start: bool,
    /// Files Finder asked to open before the first snapshot: whether they are
    /// known images isn't decidable until it arrives.
    waiting_open: Vec<PathBuf>,
    /// The locked outcomes already asked about, by image.
    locks_seen: HashMap<PathBuf, u64>,
    /// An open panel is on screen: a second request is ignored, and its answer
    /// is the one the pending request asked for.
    panel_open: bool,
    /// The user's home folder, shown as `~` in paths.
    home: PathBuf,
    /// The app's time origin: frames get the time since it.
    start: Instant,
    /// Why the loop was stopped from inside, when it was.
    failure: Option<String>,
    /// Does everything but drawing; stopped (bounded) when the loop exits.
    controller: Controller,
    /// Posts events to the loop from inside its own handler, so an action never
    /// re-enters it.
    proxy: EventLoopProxy<AppEvent>,
    /// The controller's newest snapshot.
    snapshot: Arc<Snapshot>,
    /// What the menu bar surface says for it.
    view: menubar::View,
    /// What the main window says for it.
    window_view: window::View,
}

impl App {
    fn tooltip(&self) -> String {
        menubar::tooltip(&self.snapshot)
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, why: String) {
        tracing::error!("{why}");
        self.failure.get_or_insert(why);
        event_loop.exit();
    }

    /// The earlier of what the popover and the main window ask for.
    fn surfaces_flow(&self) -> ControlFlow {
        match &self.running {
            Some(r) => merge_flow(
                r.popover.flow,
                r.main.as_ref().map_or(ControlFlow::Wait, |m| m.flow),
            ),
            None => ControlFlow::Wait,
        }
    }

    /// Hands the loop the earlier of what the surfaces ask for and the poll for
    /// the bar's look.
    fn set_flow(&self, event_loop: &ActiveEventLoop, surface: ControlFlow) {
        let poll = match &self.running {
            Some(r) if r.status.wants_poll() => {
                ControlFlow::WaitUntil(Instant::now() + TONE_POLL_EVERY)
            }
            _ => ControlFlow::Wait,
        };
        event_loop.set_control_flow(merge_flow(surface, poll));
    }

    fn setup(&mut self, event_loop: &ActiveEventLoop) -> Result<Running, String> {
        let mut renderer = {
            let instance =
                lune_ui::gpu::instance(Some(Box::new(event_loop.owned_display_handle())));
            let gpu = pollster::block_on(Gpu::new(instance, None))?;
            Renderer {
                gpu,
                text: fonts::text_cache(),
            }
        };
        let mut popover = Popover::new(event_loop, &mut renderer.gpu, self.profile)?;
        popover.view = self.view.clone();
        let scale = popover.window().scale_factor();
        let status = StatusItem::new(
            self.profile,
            menubar::glyph_form(&self.snapshot),
            scale,
            &self.tooltip(),
        )
        .map_err(|e| format!("status item: {e}"))?;
        tracing::info!("tray placed");
        // The App is up: tells lunepack this version works (once; a dev run has
        // nothing to tell).
        lifecycle::confirm_healthy_once();
        Ok(Running {
            main: None,
            popover,
            status,
            renderer,
        })
    }

    /// Does what `trigger` decides (D20, D21): mounts the known images, shows
    /// the window, and notes the images that need the mount sheet.
    fn route(&mut self, event_loop: &ActiveEventLoop, trigger: Trigger<'_>) {
        let routing = window::route(trigger, &self.snapshot, self.profile.target);
        self.apply(event_loop, routing);
    }

    fn apply(&mut self, event_loop: &ActiveEventLoop, routing: Routing) {
        let Routing {
            show_window,
            mount,
            sheet,
        } = routing;
        for request in mount {
            self.controller.send(Command::Mount {
                image: request.image,
                open_after: request.open_after,
                remember: None,
            });
        }
        if show_window {
            self.show_window(event_loop);
        }
        // Images the App doesn't know get the mount sheet, in the window.
        if let Some(main) = self.running.as_mut().and_then(|r| r.main.as_mut()) {
            for image in sheet {
                tracing::info!(image = %image.display(), "sheet shown");
                main.state.queue_sheet(image);
            }
            main.redraw();
        }
    }

    /// Opens the main window, or brings it forward, and makes the App a regular
    /// app while it is open.
    fn show_window(&mut self, event_loop: &ActiveEventLoop) {
        let Some(r) = &mut self.running else { return };
        if r.main.is_none() {
            match MainWindow::new(event_loop, &mut r.renderer.gpu) {
                Ok(main) => r.main = Some(main),
                Err(why) => {
                    tracing::error!("main window: {why}");
                    return;
                }
            }
        }
        platform::set_regular(true);
        if let Some(main) = &mut r.main {
            main.show();
            tracing::info!("window shown");
        }
        let flow = self.surfaces_flow();
        self.set_flow(event_loop, flow);
    }

    /// Closes the main window: the App goes back to being an accessory and
    /// keeps running; mounts stay (A3).
    fn close_window(&mut self) {
        if let Some(main) = self.running.as_mut().and_then(|r| r.main.as_mut()) {
            main.hide();
        }
        self.prompt_window.set(None);
        platform::set_regular(false);
    }

    /// Asks for an open panel unless one is on screen. Returns whether it was shown.
    fn choose(&mut self, kind: Choice) -> bool {
        if self.panel_open {
            tracing::info!(?kind, "an open panel is already shown");
            return false;
        }
        self.panel_open = true;
        // A panel opened from an accessory app can appear behind others.
        platform::set_regular(true);
        let proxy = self.proxy.clone();
        match kind {
            Choice::Image => {
                let shown = platform::services::choose_image(None, move |path| {
                    let _ = proxy.send_event(AppEvent::Picked(kind, path));
                });
                if let Err(why) = shown {
                    self.panel_open = false;
                    tracing::warn!(?kind, %why, "the image panel could not be shown");
                    return false;
                }
            }
            Choice::Folder(_) => {
                let owner = self
                    .running
                    .as_ref()
                    .and_then(|r| r.main.as_ref())
                    .and_then(|main| platform::services::prompt_window_of(&main.window));
                platform::choose_folder(owner, move |path| {
                    let _ = proxy.send_event(AppEvent::Picked(kind, path));
                });
            }
            Choice::KeyFile => {
                let shown = platform::services::choose_key_file(None, move |path| {
                    let _ = proxy.send_event(AppEvent::Picked(kind, path));
                });
                if let Err(why) = shown {
                    self.panel_open = false;
                    tracing::warn!(?kind, %why, "the file panel could not be shown");
                    return false;
                }
            }
        }
        true
    }

    /// What a click in the main window asked for.
    fn window_action(&mut self, action: window::Action) {
        match action {
            window::Action::MountFile => {
                self.choose(Choice::Image);
            }
            window::Action::ChooseLocation => {
                self.choose(Choice::Folder(FolderPurpose::Location));
            }
            window::Action::ChooseDefaultFolder => {
                self.choose(Choice::Folder(FolderPurpose::DefaultFolder));
            }
            window::Action::ChooseKeyFile => {
                self.choose(Choice::KeyFile);
            }
            window::Action::ChooseKeyFolder => {
                self.choose(Choice::Folder(FolderPurpose::KeyFolder));
            }
            other => {
                if let Some(command) = other.command() {
                    self.controller.send(command);
                }
            }
        }
    }

    /// A panel closed with `path` picked, or cancelled.
    fn picked(&mut self, event_loop: &ActiveEventLoop, kind: Choice, path: Option<PathBuf>) {
        self.panel_open = false;
        match (kind, path) {
            (Choice::Image, Some(image)) => self.route(event_loop, Trigger::PickedImage(&image)),
            (Choice::Folder(FolderPurpose::Location), Some(folder)) => {
                if let Some(main) = self.running.as_mut().and_then(|r| r.main.as_mut()) {
                    main.state.sheet_location(&folder);
                    main.redraw();
                }
            }
            (Choice::Folder(FolderPurpose::DefaultFolder), Some(folder)) => {
                self.controller
                    .send(Command::SetDefaultFolder(Some(folder)));
            }
            (Choice::Folder(FolderPurpose::KeyFolder), Some(folder)) => {
                if let Some(main) = self.running.as_mut().and_then(|r| r.main.as_mut()) {
                    main.state.picked_key_folder(&folder);
                    main.redraw();
                }
            }
            (Choice::KeyFile, Some(file)) => {
                if let Some(main) = self.running.as_mut().and_then(|r| r.main.as_mut()) {
                    main.state.picked_key_file(&file);
                    main.redraw();
                }
            }
            (_, None) => {}
        }
    }

    /// The window's own keys: Cmd-W (Ctrl-W on Windows) closes it, Cmd-Q
    /// (Ctrl-Q) quits (mounts stay).
    fn shortcut(&mut self, event_loop: &ActiveEventLoop, shortcut: Shortcut) {
        match shortcut {
            Shortcut::CloseWindow => self.close_window(),
            Shortcut::Quit => event_loop.exit(),
        }
    }

    /// A window event of the main window.
    fn main_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        let now = self.start.elapsed();
        let Some(r) = &mut self.running else { return };
        let Some(main) = &mut r.main else { return };
        match &event {
            WindowEvent::CloseRequested => {
                // Closing never quits.
                self.close_window();
                return;
            }
            WindowEvent::Focused(focused) => {
                let window = focused
                    .then(|| platform::services::prompt_window_of(&main.window))
                    .flatten();
                self.prompt_window.set(window);
            }
            WindowEvent::ModifiersChanged(m) => main.mods = m.state(),
            WindowEvent::KeyboardInput { event: key, .. } if key.state == ElementState::Pressed => {
                if let Some(shortcut) = shortcut(&key.logical_key, main.mods, self.profile.shortcut)
                {
                    self.shortcut(event_loop, shortcut);
                    return;
                }
            }
            WindowEvent::RedrawRequested => {
                let drawn = main.render(&mut r.renderer, &self.window_view, now, self.start);
                match drawn {
                    Ok(Some(frame)) => {
                        for action in frame.actions {
                            self.window_action(action);
                        }
                    }
                    Ok(None) => {}
                    Err(why) => {
                        self.fail(event_loop, format!("main window: {why}"));
                        return;
                    }
                }
                let flow = self.surfaces_flow();
                self.set_flow(event_loop, flow);
                return;
            }
            _ => {}
        }
        main.window_event(&event);
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.running.is_some() {
            return;
        }
        match self.setup(event_loop) {
            Ok(running) => {
                // The launch's open-documents event, if any, came before this
                // first `resumed`; its user event comes after.
                let documents = platform::services::opened_at_launch();
                platform::services::launch_finished();
                tracing::info!(login = self.login, documents, "running");
                self.running = Some(running);
                self.route(
                    event_loop,
                    Trigger::Launch {
                        login: self.login,
                        documents_seen: documents,
                    },
                );
                let flow = self.surfaces_flow();
                self.set_flow(event_loop, flow);
            }
            Err(why) => self.fail(event_loop, why),
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        let click = match event {
            AppEvent::Tray(click) => click,
            AppEvent::Open(paths) => {
                tracing::info!(files = paths.len(), ?paths, "open documents");
                if self.asked_mount_at_start {
                    self.route(event_loop, Trigger::Documents(&paths));
                } else {
                    // Which of them are known isn't decidable before the first snapshot.
                    self.waiting_open.extend(paths);
                }
                return;
            }
            AppEvent::Reopen => {
                tracing::info!("reopen");
                self.route(event_loop, Trigger::Reopen);
                return;
            }
            AppEvent::Picked(kind, path) => {
                tracing::info!(?kind, picked = path.is_some(), "panel closed");
                self.picked(event_loop, kind, path);
                return;
            }
            AppEvent::OpenWindow => {
                self.route(event_loop, Trigger::OpenWindow);
                return;
            }
            AppEvent::Unlock(image) => {
                self.route(event_loop, Trigger::OpenWindow);
                if let Some(main) = self.running.as_mut().and_then(|r| r.main.as_mut()) {
                    main.state.ask_unlock(image);
                    main.redraw();
                }
                return;
            }
            AppEvent::Snapshot(snapshot) => {
                tracing::debug!(
                    rows = snapshot.rows.len(),
                    mounted = snapshot.menu.mounted,
                    setup = ?snapshot.setup,
                    "snapshot"
                );
                self.view = menubar::view(&snapshot, self.profile);
                self.window_view = window::view(&snapshot, &self.home, self.profile);
                self.snapshot = snapshot;
                // A volume the user asked to mount turned out locked: the
                // window asks what opens it.
                let locked = window::new_locks(&self.snapshot, &mut self.locks_seen);
                if !locked.is_empty() {
                    self.show_window(event_loop);
                    if let Some(main) = self.running.as_mut().and_then(|r| r.main.as_mut()) {
                        for image in locked {
                            main.state.found_locked(image);
                        }
                    }
                }
                // The controller has read the App's files: Mount at start can
                // run (it waits for the registry's first reading itself).
                if !self.asked_mount_at_start {
                    self.asked_mount_at_start = true;
                    self.controller.send(Command::MountAtStart);
                    let waiting = std::mem::take(&mut self.waiting_open);
                    if !waiting.is_empty() {
                        self.route(event_loop, Trigger::Documents(&waiting));
                    }
                }
                let tooltip = self.tooltip();
                if let Some(r) = &mut self.running {
                    r.status.set_tooltip(&tooltip);
                    r.popover.set_view(self.view.clone());
                    if let Some(main) = &r.main {
                        main.redraw();
                    }
                }
                return;
            }
        };
        let now = self.start.elapsed();
        let Some(r) = &mut self.running else { return };
        // A click that opens the surface only asks for a redraw; the frame comes with it.
        r.status.click(&mut r.popover, click, now);
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        // A `Repaint::At` request of a surface: its time has come.
        if matches!(cause, StartCause::ResumeTimeReached { .. })
            && let Some(r) = &self.running
        {
            if r.popover.is_visible() {
                r.popover.window().request_redraw();
            }
            if let Some(main) = &r.main {
                main.redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(r) = &mut self.running else { return };
        r.status
            .sync(event_loop, menubar::glyph_form(&self.snapshot));
        let surface = self.surfaces_flow();
        self.set_flow(event_loop, surface);
    }

    /// The loop is done: the controller saves the last figures (bounded), the
    /// windows go through their guards, then the item.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if !self.controller.shutdown() {
            tracing::warn!("the controller didn't stop in time");
        }
        self.running = None;
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        // After `exit()` winit still delivers queued events; no frame may be acquired then.
        if event_loop.exiting() {
            return;
        }
        let now = self.start.elapsed();
        let Some(r) = &mut self.running else { return };
        if r.main.as_ref().is_some_and(|m| m.id() == id) {
            self.main_window_event(event_loop, event);
            return;
        }
        if r.popover.id() != id {
            return;
        }
        if !matches!(event, WindowEvent::RedrawRequested) {
            if r.popover.window_event(&event) == Signal::FocusLost {
                // The click that took the focus must not reopen the surface.
                r.status.focus_lost(now);
                r.popover.close();
            }
            return;
        }
        match r.popover.render(&mut r.renderer, now) {
            Ok(Some(drawn)) => {
                if drawn.closed {
                    r.status.closed();
                }
                match drawn.frame.action {
                    Some(Action::Quit) => {
                        tracing::info!("quit from the status menu");
                        event_loop.exit();
                        return;
                    }
                    Some(Action::OpenWindow) => {
                        let _ = self.proxy.send_event(AppEvent::OpenWindow);
                    }
                    Some(Action::Unlock(image)) => {
                        let _ = self.proxy.send_event(AppEvent::Unlock(image));
                    }
                    Some(action) => {
                        if let Some(command) = action.command() {
                            self.controller.send(command);
                        }
                    }
                    None => {}
                }
                let (flow, redraw) = control_flow(drawn.repaint, self.start);
                r.popover.flow = if drawn.hidden {
                    ControlFlow::Wait
                } else {
                    flow
                };
                if redraw {
                    r.popover.window().request_redraw();
                }
            }
            Ok(None) => r.popover.flow = ControlFlow::Wait,
            Err(why) => {
                self.fail(event_loop, format!("surface: {why}"));
                return;
            }
        }
        let surface = self.surfaces_flow();
        self.set_flow(event_loop, surface);
    }
}

/// The earlier of two control flows: polling beats a deadline, a deadline beats waiting.
fn merge_flow(a: ControlFlow, b: ControlFlow) -> ControlFlow {
    match (a, b) {
        (ControlFlow::Poll, _) | (_, ControlFlow::Poll) => ControlFlow::Poll,
        (ControlFlow::WaitUntil(x), ControlFlow::WaitUntil(y)) => ControlFlow::WaitUntil(x.min(y)),
        (ControlFlow::WaitUntil(t), ControlFlow::Wait)
        | (ControlFlow::Wait, ControlFlow::WaitUntil(t)) => ControlFlow::WaitUntil(t),
        (ControlFlow::Wait, ControlFlow::Wait) => ControlFlow::Wait,
    }
}

// ---- the main window ---------------------------------------------------------------------------

/// A key chord the main window handles itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shortcut {
    /// Cmd-W (Ctrl-W).
    CloseWindow,
    /// Cmd-Q (Ctrl-Q).
    Quit,
}

/// What a key means in the main window: W and Q with the OS's modifier
/// (`modifier`: Cmd, or Ctrl on Windows) alone, and no other chord. The
/// default app menu (A3) may take Cmd-Q first; this is the same answer.
fn shortcut(key: &Key, mods: ModifiersState, modifier: ShortcutModifier) -> Option<Shortcut> {
    let (wanted, others) = match modifier {
        ShortcutModifier::Super => (mods.super_key(), mods.control_key()),
        ShortcutModifier::Control => (mods.control_key(), mods.super_key()),
    };
    let only_modifier = wanted && !others && !mods.shift_key() && !mods.alt_key();
    let Key::Character(c) = key else { return None };
    match (only_modifier, c.to_ascii_lowercase().as_str()) {
        (true, "w") => Some(Shortcut::CloseWindow),
        (true, "q") => Some(Shortcut::Quit),
        _ => None,
    }
}

/// The glass window with the Images and Settings sections. Made on the first
/// request for it and kept, hidden, when it is closed.
struct MainWindow {
    // Fields drop in this order: the surface (it holds a handle to the window)
    // first, then the window.
    surface: WindowSurface,
    window: Arc<Window>,
    frame: FrameRenderer,
    store: UiStore,
    translator: Translator,
    output: OutputState,
    /// Copy (the recovery code) and paste in the sheets' fields.
    clipboard: Clipboard,
    strings: StringTable,
    shortcuts: Shortcuts,
    mods: ModifiersState,
    state: window::State,
    visible: bool,
    /// The control flow the last frame asked for.
    flow: ControlFlow,
}

impl MainWindow {
    /// A hidden window with a surface on `gpu`.
    fn new(event_loop: &ActiveEventLoop, gpu: &mut Gpu) -> Result<Self, String> {
        let attributes = glass_attributes("chonkfs", window::SIZE, window::MIN_SIZE, false);
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .map_err(|e| format!("window: {e}"))?,
        );
        if let Err(e) = material::apply(&window, MATERIAL) {
            tracing::warn!("window glass: {e}");
        }
        let target = gpu
            .instance
            .create_surface(window.clone())
            .map_err(|e| format!("window surface: {e}"))?;
        let size = window.inner_size();
        let surface = WindowSurface::new(gpu, target, (size.width, size.height))?;
        let frame = FrameRenderer::new(gpu, surface.format());
        let translator = Translator::new(size, window.scale_factor());
        Ok(Self {
            surface,
            window,
            frame,
            store: UiStore::default(),
            translator,
            output: OutputState::new(),
            clipboard: Clipboard::new(),
            strings: StringTable::default(),
            shortcuts: Shortcuts::default(),
            mods: ModifiersState::empty(),
            state: window::State::default(),
            visible: false,
            flow: ControlFlow::Wait,
        })
    }

    fn id(&self) -> WindowId {
        self.window.id()
    }

    fn redraw(&self) {
        if self.visible {
            self.window.request_redraw();
        }
    }

    /// Shows the window and takes the focus.
    fn show(&mut self) {
        if !self.visible {
            self.window.set_visible(true);
            self.visible = true;
        }
        self.window.focus_window();
        self.window.request_redraw();
    }

    /// Hides the window; its state stays for the next time.
    fn hide(&mut self) {
        self.window.set_visible(false);
        self.visible = false;
        self.flow = ControlFlow::Wait;
    }

    /// Feeds a window event of the window to the toolkit.
    fn window_event(&mut self, event: &WindowEvent) {
        self.translator.window_event(event);
        if self.visible {
            self.window.request_redraw();
        }
    }

    /// Draws one frame if the window is shown; what the frame asked for.
    fn render(
        &mut self,
        r: &mut Renderer,
        view: &window::View,
        now: Duration,
        start: Instant,
    ) -> Result<Option<window::Frame>, String> {
        if !self.visible {
            return Ok(None);
        }
        // A size asked for a moment ago has not always arrived as an event yet.
        let inner = self.window.inner_size();
        if (inner.width, inner.height) != self.surface.size() {
            self.surface.resize(&r.gpu, inner.width, inner.height);
            self.translator.resized(inner);
        }
        let frame = match self.surface.acquire(&r.gpu)? {
            Acquired::Frame(frame) => frame,
            Acquired::Skip => return Ok(None),
            Acquired::Redraw => {
                self.window.request_redraw();
                return Ok(None);
            }
        };
        let target = frame.texture.create_view(&Default::default());
        let size = self.surface.size();
        let scale = self.window.scale_factor() as f32;
        let input = self.translator.take(now);
        let config = FrameConfig {
            theme: THEME,
            tier: MotionTier::Full,
            busy_cadence: Cadence::BUSY,
            strings: &self.strings,
            arg_format: &DisplayFormat,
            keymap: keymap(),
            shortcuts: &self.shortcuts,
        };
        let mut ui = Ui::begin(&mut self.store, &input, config, &mut r.text);
        let mut drawn = window::Frame::default();
        let state = &mut self.state;
        ui.scope("main", |ui| {
            let area = ui.painter().window;
            drawn = window::draw(ui, area, view, state);
        });
        let (display, out) = ui.finish();
        self.output.apply(&self.window, &out, scale);
        self.clipboard.service(&out, &mut self.translator);
        if !out.clipboard.is_empty() {
            self.window.request_redraw();
        }
        let params = FrameParams {
            size,
            scale,
            blur_sigma: BLUR_SIGMA,
            saturation: BLUR_SATURATION,
            ..FrameParams::default()
        };
        self.frame
            .draw_with(&mut r.gpu, &mut r.text, &display, &target, params, &mut [])?;
        self.window.pre_present_notify();
        self.surface.present(&r.gpu, frame);
        r.gpu.end_frame(&mut r.text);
        if drawn.drag
            && let Err(e) = self.window.drag_window()
        {
            tracing::warn!("window drag: {e}");
        }
        let (flow, redraw) = control_flow(out.repaint, start);
        self.flow = flow;
        if redraw {
            self.window.request_redraw();
        }
        Ok(Some(drawn))
    }
}

// ---- the popover window ------------------------------------------------------------------------

/// What a window event meant for the status item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    None,
    /// The window lost focus while the surface was open.
    FocusLost,
}

/// What one popover frame did.
#[derive(Debug)]
struct Drawn {
    frame: menubar::Frame,
    /// The surface closed on this frame (dismissed, or an action that ends it).
    closed: bool,
    repaint: Repaint,
    /// The window was hidden after this frame: the surface had closed and gone still.
    hidden: bool,
}

/// The window the status item's surface fills: hidden until opened, one
/// surface, reused.
struct Popover {
    // Fields drop in this order: the surface (it holds a handle to the window)
    // first, then the guard, which restores the window, then the rest.
    surface: WindowSurface,
    guard: PopoverWindow,
    frame: FrameRenderer,
    store: UiStore,
    translator: Translator,
    output: OutputState,
    strings: StringTable,
    shortcuts: Shortcuts,
    /// The widget is called while this is set; once cleared its exit plays and
    /// the window hides when the frame is idle.
    open: bool,
    visible: bool,
    /// The window gained focus since the surface opened: only then can a loss
    /// of it be real (a late loss from a hide before the open is not).
    had_focus: bool,
    /// The control flow the last frame asked for.
    flow: ControlFlow,
    /// What the surface says now.
    view: menubar::View,
    /// The status item's rect the surface was opened from, to place it again
    /// when its size changes while it is open.
    anchor: Option<TrayRect>,
    /// Where the surface sits in relation to the bar: the click's surface (a
    /// left click opens the Windows flyout, a right click the menu).
    placement: TraySurface,
}

impl Popover {
    /// A hidden popover window with a surface on `gpu`.
    fn new(
        event_loop: &ActiveEventLoop,
        gpu: &mut Gpu,
        profile: &OsProfile,
    ) -> Result<Self, String> {
        let window = Arc::new(
            event_loop
                .create_window(popover_attributes(INITIAL_SIZE))
                .map_err(|e| format!("popover window: {e}"))?,
        );
        let guard = PopoverWindow::wrap(window.clone())?;
        if let Err(e) = material::apply_rounded(&window, MATERIAL, GLASS_RADIUS) {
            tracing::warn!("popover glass: {e}");
        }
        let target = gpu
            .instance
            .create_surface(window.clone())
            .map_err(|e| format!("popover surface: {e}"))?;
        let size = window.inner_size();
        let surface = WindowSurface::new(gpu, target, (size.width, size.height))?;
        let frame = FrameRenderer::new(gpu, surface.format());
        let translator = Translator::new(size, window.scale_factor());
        Ok(Self {
            surface,
            guard,
            frame,
            store: UiStore::default(),
            translator,
            output: OutputState::new(),
            strings: StringTable::default(),
            shortcuts: Shortcuts::default(),
            open: false,
            visible: false,
            had_focus: false,
            flow: ControlFlow::Wait,
            view: menubar::view(&empty_snapshot(), profile),
            anchor: None,
            placement: TraySurface::MenuUnderBar,
        })
    }

    fn window(&self) -> &Arc<Window> {
        self.guard.window()
    }

    fn id(&self) -> WindowId {
        self.window().id()
    }

    fn is_visible(&self) -> bool {
        self.visible
    }

    /// The monitor the item's rect is on: the one whose area holds its centre,
    /// else the primary.
    fn screen_of(&self, tray: TrayRect) -> (Rect, f64) {
        let window = self.window();
        let centre = (tray.x + tray.w / 2.0, tray.y + tray.h / 2.0);
        let rect_of = |m: &winit::monitor::MonitorHandle| {
            let (p, s) = (m.position(), m.size());
            (
                Rect::new(p.x as f32, p.y as f32, s.width as f32, s.height as f32),
                m.scale_factor(),
            )
        };
        window
            .available_monitors()
            .map(|m| rect_of(&m))
            .find(|(r, _)| r.contains((centre.0 as f32, centre.1 as f32)))
            .or_else(|| window.primary_monitor().map(|m| rect_of(&m)))
            .unwrap_or((Rect::new(0.0, 0.0, 1920.0, 1080.0), window.scale_factor()))
    }

    /// Opens the surface `placement` from the item at `tray`: sizes the window
    /// to it, places it and shows it. Reopening what is shown moves and resizes
    /// it.
    fn open(&mut self, tray: TrayRect, placement: TraySurface) {
        self.anchor = Some(tray);
        self.placement = placement;
        let window = self.window().clone();
        self.place(tray);
        self.open = true;
        self.had_focus = had_focus_at_open(self.visible, window.has_focus());
        if !self.visible {
            self.guard.show();
            self.visible = true;
        }
        window.request_redraw();
    }

    /// Sizes the window to the view and puts it under the item at `tray`.
    fn place(&self, tray: TrayRect) {
        let (screen, scale) = self.screen_of(tray);
        let logical = menubar::size(&self.view);
        let at = placed_position(self.placement, screen, scale, tray, logical);
        let window = self.window();
        // Size first, then move: macOS keeps a resized window's bottom edge where
        // it was, so a move made before the resize lands a different top edge.
        let _ =
            window.request_inner_size(LogicalSize::new(f64::from(logical.0), f64::from(logical.1)));
        window.set_outer_position(PhysicalPosition::new(at.0.round(), at.1.round()));
    }

    /// Takes a new view; a shown surface is sized to it and redrawn.
    fn set_view(&mut self, view: menubar::View) {
        if self.view == view {
            return;
        }
        let resized = menubar::size(&view) != menubar::size(&self.view);
        self.view = view;
        if self.visible {
            if resized && let Some(tray) = self.anchor {
                self.place(tray);
            }
            self.window().request_redraw();
        }
    }

    /// Asks the surface to close: its exit plays, then the window hides.
    fn close(&mut self) {
        self.open = false;
        self.window().request_redraw();
    }

    /// Feeds a window event of the popover. A focus loss while the surface is
    /// open is reported so the click rules can note it.
    fn window_event(&mut self, event: &WindowEvent) -> Signal {
        if matches!(event, WindowEvent::Focused(true)) && self.open {
            self.had_focus = true;
        }
        let lost = is_focus_loss(event, self.open, self.visible, self.had_focus);
        // The window has no close button, so a close request is ignored. A
        // resize reaches the surface in `render`, which compares sizes.
        if !matches!(event, WindowEvent::CloseRequested) {
            self.translator.window_event(event);
            self.window().request_redraw();
        }
        if lost {
            Signal::FocusLost
        } else {
            Signal::None
        }
    }

    /// Draws one frame, if the window is shown. `now` is the app's time.
    fn render(&mut self, r: &mut Renderer, now: Duration) -> Result<Option<Drawn>, String> {
        if !self.visible {
            return Ok(None);
        }
        let window = self.window().clone();
        // A size asked for a moment ago has not always arrived as an event yet.
        let inner = window.inner_size();
        if (inner.width, inner.height) != self.surface.size() {
            self.surface.resize(&r.gpu, inner.width, inner.height);
            self.translator.resized(inner);
        }
        let frame = match self.surface.acquire(&r.gpu)? {
            Acquired::Frame(frame) => frame,
            Acquired::Skip => return Ok(None),
            Acquired::Redraw => {
                window.request_redraw();
                return Ok(None);
            }
        };
        let view = frame.texture.create_view(&Default::default());
        let size = self.surface.size();
        let scale = window.scale_factor() as f32;
        let input = self.translator.take(now);
        let config = FrameConfig {
            theme: THEME,
            tier: MotionTier::Full,
            busy_cadence: Cadence::BUSY,
            strings: &self.strings,
            arg_format: &DisplayFormat,
            keymap: keymap(),
            shortcuts: &self.shortcuts,
        };
        let mut ui = Ui::begin(&mut self.store, &input, config, &mut r.text);
        let mut drawn = menubar::Frame::default();
        if self.open {
            let view = &self.view;
            ui.scope("status", |ui| {
                let area = ui.painter().window;
                drawn = menubar::draw(ui, area, view);
            });
        }
        let (display, out) = ui.finish();
        self.output.apply(&window, &out, scale);
        let params = FrameParams {
            size,
            scale,
            blur_sigma: BLUR_SIGMA,
            saturation: BLUR_SATURATION,
            ..FrameParams::default()
        };
        self.frame
            .draw_with(&mut r.gpu, &mut r.text, &display, &view, params, &mut [])?;
        window.pre_present_notify();
        self.surface.present(&r.gpu, frame);
        r.gpu.end_frame(&mut r.text);
        // Eject keeps the surface open: its row shows the progress and the outcome.
        let closed =
            drawn.dismissed || matches!(&drawn.action, Some(a) if !matches!(a, Action::Eject(_)));
        if closed {
            self.open = false;
        }
        // Closed and still: the exit has played out, so the window can go.
        let hidden = !self.open && out.repaint == Repaint::Idle;
        if hidden {
            self.guard.hide();
            self.visible = false;
        }
        Ok(Some(Drawn {
            frame: drawn,
            closed,
            repaint: out.repaint,
            hidden,
        }))
    }
}

/// Where the surface, `logical` px across, goes, in physical desktop pixels:
/// the one place the item's physical rect and the monitor's physical rect
/// become logical ones. `place_surface` and `bar_from_tray` work in logical
/// pixels in one space, so its gaps are logical whatever the monitor's scale.
/// The space is the monitor's: its origin stays physical (and global, so a
/// second monitor's offset is its own) and only the offsets from it are divided
/// by the monitor's own scale, then the result is multiplied back.
fn placed_position(
    placement: TraySurface,
    screen: Rect,
    scale: f64,
    tray: TrayRect,
    logical: (f32, f32),
) -> (f64, f64) {
    let (ox, oy) = (f64::from(screen.x), f64::from(screen.y));
    let screen_l = Rect::new(
        0.0,
        0.0,
        (f64::from(screen.w) / scale) as f32,
        (f64::from(screen.h) / scale) as f32,
    );
    let tray_l = Rect::new(
        ((tray.x - ox) / scale) as f32,
        ((tray.y - oy) / scale) as f32,
        (tray.w / scale) as f32,
        (tray.h / scale) as f32,
    );
    let placed = place_surface(
        placement,
        screen_l,
        bar_from_tray(screen_l, tray_l),
        logical,
    );
    (
        ox + f64::from(placed.x) * scale,
        oy + f64::from(placed.y) * scale,
    )
}

/// Whether the popover's window counts as focused when the surface opens: a
/// window that is not shown starts without focus (a late `Focused(false)` from
/// its last hide must not count, and it gets `Focused(true)` when shown); one
/// that is still shown (a reopen during the exit) has the focus the window
/// reports and gets no new `Focused(true)`.
fn had_focus_at_open(visible: bool, window_has_focus: bool) -> bool {
    visible && window_has_focus
}

/// A real focus loss of the surface: the window lost focus while the surface
/// was open and shown, and it had had it.
fn is_focus_loss(event: &WindowEvent, open: bool, visible: bool, had_focus: bool) -> bool {
    matches!(event, WindowEvent::Focused(false)) && open && visible && had_focus
}

// ---- the status item ------------------------------------------------------------------------

/// The item in the menu bar (the notification area on Windows), its click
/// rules and the look of its picture.
struct StatusItem {
    /// The OS's tray rules: which surface a click opens, whether the bar's
    /// look waits for the item's rect.
    profile: &'static OsProfile,
    tray: Tray,
    toggle: TrayToggle,
    /// The form and ink of the picture on the item now.
    shown: (GlyphForm, Ink),
    /// The bar's look is known (the ink is no longer a guess).
    tone_known: bool,
    polls: u32,
    /// The rect last seen and since when.
    watch: Option<(TrayRect, Instant)>,
    /// The rect that held still for [`SETTLE`].
    settled: Option<TrayRect>,
    /// The glyph's side in pixels (the profile's, by the display's scale).
    px: u32,
}

impl StatusItem {
    /// Puts the item in the menu bar. Call [`set_event_handler`] first.
    fn new(
        profile: &'static OsProfile,
        form: GlyphForm,
        display_scale: f64,
        tooltip: &str,
    ) -> Result<Self, lune_ui::tray::TrayError> {
        let px = profile.tray_icon.at(display_scale);
        // Black until the bar can say what it is.
        let ink = Ink::for_bar(None);
        let tray = Tray::new(image(form, px, ink), tooltip)?;
        Ok(Self {
            profile,
            tray,
            toggle: TrayToggle::new(),
            shown: (form, ink),
            tone_known: false,
            polls: 0,
            watch: None,
            settled: None,
            px,
        })
    }

    /// The item's rect, once it is where the OS will keep it: right after the
    /// item is made macOS can report a rect that lies off every screen, so one
    /// whose centre is on no monitor is not taken.
    fn placed_rect(&self, event_loop: &ActiveEventLoop) -> Option<TrayRect> {
        let rect = self.tray.rect()?;
        let (cx, cy) = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
        event_loop
            .available_monitors()
            .any(|m| {
                let (p, s) = (m.position(), m.size());
                cx >= f64::from(p.x)
                    && cx < f64::from(p.x) + f64::from(s.width)
                    && cy >= f64::from(p.y)
                    && cy < f64::from(p.y) + f64::from(s.height)
            })
            .then_some(rect)
    }

    /// Watches the rect: it counts as settled once it has held still on a
    /// monitor for [`SETTLE`].
    fn observe(&mut self, event_loop: &ActiveEventLoop) {
        match (self.placed_rect(event_loop), self.watch) {
            (Some(now), Some((seen, since))) if now == seen => {
                if since.elapsed() >= SETTLE {
                    self.settled = Some(now);
                }
            }
            (Some(now), _) => {
                self.watch = Some((now, Instant::now()));
                self.settled = None;
            }
            (None, _) => {
                self.watch = None;
                self.settled = None;
            }
        }
    }

    /// Says the state in words, for the tooltip and VoiceOver.
    fn set_tooltip(&self, tooltip: &str) {
        if let Err(e) = self.tray.set_tooltip(tooltip) {
            tracing::warn!("status item tooltip: {e}");
        }
    }

    /// Whether the item still waits to learn what bar it is on, so the loop
    /// should wake again soon.
    fn wants_poll(&self) -> bool {
        !self.tone_known && self.polls < TONE_POLLS
    }

    /// Puts the picture right: the form asked for, in the ink of the bar once
    /// the item can say what it is, and, where the profile says the look
    /// follows a live switch, in the bar's ink of now.
    fn sync(&mut self, event_loop: &ActiveEventLoop, form: GlyphForm) {
        let mut ink = self.shown.1;
        let polling = self.wants_poll();
        if polling {
            self.polls += 1;
            self.observe(event_loop);
        }
        if polling || self.profile.tone_follows_switch {
            // Where the bar's look doesn't need the item's rect it is read at once.
            let dark = if self.profile.tone_waits_for_rect {
                self.settled.and_then(|_| self.tray.bar_is_dark())
            } else {
                self.tray.bar_is_dark()
            };
            if dark.is_some() {
                self.tone_known = true;
                ink = Ink::for_bar(dark);
            }
        }
        if (form, ink) != self.shown {
            if let Err(e) = self.tray.set_image(image(form, self.px, ink)) {
                tracing::warn!("status item image: {e}");
            }
            self.shown = (form, ink);
        }
    }

    /// A click on the item, at `now`: the click rules say whether to open,
    /// close or ignore it.
    fn click(&mut self, popover: &mut Popover, event: TrayEvent, now: Duration) {
        let TrayEvent::Click { button, rect } = event;
        let left = match button {
            TrayButton::Left => true,
            TrayButton::Right => false,
            TrayButton::Other => return,
        };
        match self
            .toggle
            .click(tray_surface(self.profile.tray, left), now)
        {
            TrayAction::Open(surface) => popover.open(rect, surface),
            TrayAction::Close => popover.close(),
            TrayAction::None => {}
        }
    }

    /// The surface closed itself on a focus loss: the next click on the item
    /// must not reopen it.
    fn focus_lost(&mut self, now: Duration) {
        self.toggle.focus_lost(now);
    }

    /// The surface has gone away (dismissed or picked from).
    fn closed(&mut self) {
        self.toggle.closed();
    }
}

fn image(form: GlyphForm, px: u32, ink: Ink) -> TrayImage {
    let bitmap = glyph::render(form, px, ink);
    TrayImage {
        width: bitmap.width,
        height: bitmap.height,
        rgba: bitmap.rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOST: WindowEvent = WindowEvent::Focused(false);

    #[test]
    fn cmd_w_closes_and_cmd_q_quits_and_no_other_chord_does() {
        let key = |c: &str| Key::Character(c.into());
        const SUPER: ShortcutModifier = ShortcutModifier::Super;
        let cmd = ModifiersState::SUPER;
        assert_eq!(shortcut(&key("w"), cmd, SUPER), Some(Shortcut::CloseWindow));
        assert_eq!(shortcut(&key("W"), cmd, SUPER), Some(Shortcut::CloseWindow));
        assert_eq!(shortcut(&key("q"), cmd, SUPER), Some(Shortcut::Quit));
        assert_eq!(shortcut(&key("w"), ModifiersState::empty(), SUPER), None);
        assert_eq!(
            shortcut(&key("w"), cmd | ModifiersState::SHIFT, SUPER),
            None
        );
        assert_eq!(shortcut(&key("w"), cmd | ModifiersState::ALT, SUPER), None);
        assert_eq!(shortcut(&key("w"), ModifiersState::CONTROL, SUPER), None);
        assert_eq!(shortcut(&key("e"), cmd, SUPER), None);
        assert_eq!(
            shortcut(&Key::Named(winit::keyboard::NamedKey::Enter), cmd, SUPER),
            None
        );
    }

    #[test]
    fn ctrl_w_closes_and_ctrl_q_quits_on_windows_and_cmd_does_nothing_there() {
        let key = |c: &str| Key::Character(c.into());
        let ctrl = ModifiersState::CONTROL;
        const CTRL: ShortcutModifier = ShortcutModifier::Control;
        assert_eq!(shortcut(&key("w"), ctrl, CTRL), Some(Shortcut::CloseWindow));
        assert_eq!(shortcut(&key("W"), ctrl, CTRL), Some(Shortcut::CloseWindow));
        assert_eq!(shortcut(&key("q"), ctrl, CTRL), Some(Shortcut::Quit));
        assert_eq!(shortcut(&key("w"), ModifiersState::empty(), CTRL), None);
        assert_eq!(
            shortcut(&key("w"), ctrl | ModifiersState::SHIFT, CTRL),
            None
        );
        assert_eq!(shortcut(&key("w"), ctrl | ModifiersState::ALT, CTRL), None);
        assert_eq!(
            shortcut(&key("w"), ctrl | ModifiersState::SUPER, CTRL),
            None
        );
        assert_eq!(shortcut(&key("w"), ModifiersState::SUPER, CTRL), None);
        assert_eq!(shortcut(&key("e"), ctrl, CTRL), None);
        // And Ctrl does nothing where the modifier is Cmd.
        assert_eq!(shortcut(&key("w"), ctrl, ShortcutModifier::Super), None);
    }

    #[test]
    fn a_window_shown_for_the_first_time_has_no_focus_until_it_gets_it() {
        // Hidden: the open starts without focus, and a late loss from the last hide is no loss.
        let had = had_focus_at_open(false, false);
        assert!(!is_focus_loss(&LOST, true, true, had));
        // `Focused(true)` sets it, the next loss counts.
        assert!(is_focus_loss(&LOST, true, true, true));
    }

    #[test]
    fn a_reopen_of_a_shown_window_keeps_its_focus_so_the_next_loss_counts() {
        let had = had_focus_at_open(true, true);
        assert!(had);
        assert!(is_focus_loss(&LOST, true, true, had));
        // A shown window that is not focused (the exit ran after a loss) has none to lose.
        let had = had_focus_at_open(true, false);
        assert!(!is_focus_loss(&LOST, true, true, had));
    }

    #[test]
    fn a_loss_counts_only_while_the_surface_is_open_and_shown() {
        assert!(!is_focus_loss(&LOST, false, true, true));
        assert!(!is_focus_loss(&LOST, true, false, true));
        assert!(!is_focus_loss(
            &WindowEvent::Focused(true),
            true,
            true,
            true
        ));
    }

    const MENU: TraySurface = TraySurface::MenuUnderBar;

    fn tray(x: f64, y: f64, w: f64, h: f64) -> TrayRect {
        TrayRect { x, y, w, h }
    }

    #[test]
    fn the_surface_sits_4_logical_px_under_the_bar_flush_right() {
        // Measured on a 4800 x 2700 monitor at scale 2 with the item at
        // (3726, -2, 68, 66) physical: a bar 32 logical px high, so the menu is
        // 4 logical px under it (36), 72 physical, and flush right: 2400 - 220.
        let at = placed_position(
            MENU,
            Rect::new(0.0, 0.0, 4800.0, 2700.0),
            2.0,
            tray(3726.0, -2.0, 68.0, 66.0),
            (220.0, 270.0),
        );
        assert_eq!(at, (4360.0, 72.0));
        // The same at scale 1 on the halved monitor: the same logical placement.
        let at1 = placed_position(
            MENU,
            Rect::new(0.0, 0.0, 2400.0, 1350.0),
            1.0,
            tray(1863.0, -1.0, 34.0, 33.0),
            (220.0, 270.0),
        );
        assert_eq!(at1, (2180.0, 36.0));
    }

    #[test]
    fn a_second_monitor_places_by_its_own_origin_and_scale() {
        let first = placed_position(
            MENU,
            Rect::new(0.0, 0.0, 4800.0, 2700.0),
            2.0,
            tray(3726.0, -2.0, 68.0, 66.0),
            (220.0, 270.0),
        );
        let second = placed_position(
            MENU,
            Rect::new(4800.0, 0.0, 4800.0, 2700.0),
            2.0,
            tray(4800.0 + 3726.0, -2.0, 68.0, 66.0),
            (220.0, 270.0),
        );
        assert_eq!(second, (first.0 + 4800.0, first.1));
    }

    #[test]
    fn polling_beats_a_deadline_and_a_deadline_beats_waiting() {
        let t = Instant::now();
        let later = t + Duration::from_secs(1);
        assert_eq!(
            merge_flow(ControlFlow::Poll, ControlFlow::Wait),
            ControlFlow::Poll
        );
        assert_eq!(
            merge_flow(ControlFlow::WaitUntil(later), ControlFlow::WaitUntil(t)),
            ControlFlow::WaitUntil(t)
        );
        assert_eq!(
            merge_flow(ControlFlow::Wait, ControlFlow::WaitUntil(t)),
            ControlFlow::WaitUntil(t)
        );
        assert_eq!(
            merge_flow(ControlFlow::Wait, ControlFlow::Wait),
            ControlFlow::Wait
        );
    }

    #[test]
    fn the_status_images_are_the_sizes_the_menu_bar_takes() {
        for (px, ink) in [(18, Ink::Black), (36, Ink::White)] {
            let img = image(GlyphForm::Idle, px, ink);
            assert_eq!((img.width, img.height), (px, px));
            assert_eq!(img.rgba.len(), (px * px * 4) as usize);
        }
    }
}
