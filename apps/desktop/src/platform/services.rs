//! The OS services the App uses through luneui-rs: documents opened and the
//! reopen request, the one-running-copy lock with its hand-off, the image open
//! panel and the start-at-login record. This is the one place the App calls `lune_ui::services` (plan
//! M2 C2), so the rest of the crate names no OS.
//!
//! The order of a start is binding (luneui's `services` docs): build the event
//! loop, [`install`] the handler, then [`single_instance`], then run. The
//! handler runs on the main thread (open requests) or on luneui's hand-off
//! thread (paths from a second launch), so it only posts an [`AppEvent`]
//! through the loop's proxy; nothing here re-enters the event loop.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use lune_ui::services::{
    AppId, LoginItem, OpenFiles, ServiceEvent, login_item, open_files, set_event_handler,
    set_login_item,
};
pub use lune_ui::services::{Instance, ServiceError};
use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::config::LOGIN_ARG;
use crate::login::{self, LoginItems};
use crate::ui::AppEvent;

/// The id of the one running copy: the bundle id (plan D2), which names the
/// lock and the hand-off socket. On macOS the socket path is the home plus 66
/// bytes of this id and luneui's folder names, and must fit 103 bytes: a home
/// over 37 bytes can't start the App (plan D4).
pub const INSTANCE_ID: &str = "dev.izzat.chonkfs.app";

/// The filename extension of a chonkfs image: the image panel's filter.
const IMAGE_EXTENSION: &str = "chonk";

/// The native handle of `window` that a prompt for a saved key can belong to:
/// its `HWND` on Windows, nothing where a prompt needs no window.
#[must_use]
pub fn prompt_window_of(window: &Window) -> Option<u64> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get().cast_unsigned() as u64),
        _ => None,
    }
}

/// What a service event is as an App event. A document open that names no file
/// is nothing to open.
fn app_event(event: ServiceEvent) -> Option<AppEvent> {
    match event {
        ServiceEvent::Opened { paths, .. } if !paths.is_empty() => Some(AppEvent::Open(paths)),
        ServiceEvent::Reopened => Some(AppEvent::Reopen),
        _ => None,
    }
}

/// Sets luneui's services handler: open and reopen requests become
/// [`AppEvent::Open`] and [`AppEvent::Reopen`] through `proxy`.
///
/// Call it once, on the main thread, after the event loop is built and before
/// `run_app` and before [`single_instance`]: the launch's open request comes
/// during the run.
///
/// # Errors
/// [`ServiceError`] when the handler is already set or the platform has no
/// services.
pub fn install(proxy: EventLoopProxy<AppEvent>) -> Result<(), ServiceError> {
    set_event_handler(move |event| {
        let Some(event) = app_event(event) else {
            return;
        };
        if proxy.send_event(event).is_err() {
            tracing::debug!("the event loop has ended; a services event was dropped");
        }
    })
}

/// Makes this process the one running copy, or hands a second launch over to
/// the running one, with the launch's `documents`: the first copy gets them as
/// an open at launch, a running copy as an open request.
///
/// On macOS `documents` is empty (documents arrive as open requests and the
/// arguments aren't acted on), and `support_dir` is `<home>/Library/Application
/// Support`: luneui makes its lock folder inside it without making the folder
/// itself, so it is created here when it is missing (a new account has none)
/// and nothing else is. On Windows the lock is a mutex, a pipe and a volatile
/// registry key: nothing is created on disk, and a relative document is made
/// absolute against the current folder first.
///
/// # Errors
/// [`ServiceError::HandOff`] when a copy holds the lock but can't be reached;
/// [`ServiceError::Os`] when the OS refused (a home too long for the socket)
/// or `support_dir` can't be created.
pub fn single_instance(
    support_dir: &Path,
    documents: &[PathBuf],
) -> Result<Instance, ServiceError> {
    #[cfg(target_os = "macos")]
    crate::state::ensure_support_dir(support_dir).map_err(|e| ServiceError::Os(e.to_string()))?;
    #[cfg(not(target_os = "macos"))]
    let _ = support_dir;
    let id = AppId::new(INSTANCE_ID)?;
    lune_ui::services::single_instance(&id, &absolute(documents))
}

/// `documents` made absolute against the current folder, as a launch from a
/// Terminal names them (a relative path means nothing to the running copy).
/// One that can't be made absolute is dropped with a warning.
fn absolute(documents: &[PathBuf]) -> Vec<PathBuf> {
    documents
        .iter()
        .filter_map(|path| match std::path::absolute(path) {
            Ok(path) => Some(path),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "a document dropped");
                None
            }
        })
        .collect()
}

/// Marks the end of the launch. The host calls it at the end of its first
/// `resumed`; an open that comes later is not part of the launch.
pub fn launch_finished() {
    lune_ui::services::launch_finished();
}

/// Whether documents were opened at launch: the App was started to open a
/// document, not by hand. The open itself arrives later as a user event, after
/// `resumed`, so the host must ask this instead.
#[must_use]
pub fn opened_at_launch() -> bool {
    lune_ui::services::opened_at_launch()
}

/// The first of the paths a panel returned: it picks one file, so `None` and an
/// empty list are a cancel.
fn first_path(picked: Option<Vec<PathBuf>>) -> Option<PathBuf> {
    picked.and_then(|paths| paths.into_iter().next())
}

/// Shows the image panel (one `.chonk` file) and returns at once; `done` gets
/// the file, or `None` when the panel was cancelled. When the system knows no
/// type for `.chonk` the panel is shown again without the filter, so an image
/// can still be picked.
///
/// # Errors
/// [`ServiceError`] when no panel could be shown (one is already open, or the
/// call is off the main thread); `done` is then never called.
pub fn choose_image(
    parent: Option<&Window>,
    done: impl FnOnce(Option<PathBuf>) + Send + 'static,
) -> Result<(), ServiceError> {
    // Shared by both attempts: only one of them can show a panel.
    let slot = Arc::new(Mutex::new(Some(done)));
    let show = |request: &OpenFiles| {
        let slot = Arc::clone(&slot);
        open_files(request, parent, move |picked| {
            let done = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(done) = done {
                done(first_path(picked));
            }
        })
    };
    let request = OpenFiles::new().extension(IMAGE_EXTENSION).multiple(false);
    match show(&request) {
        Err(ServiceError::Invalid(why)) => {
            tracing::warn!(why, "no file type for .chonk; the panel shows every file");
            show(&OpenFiles::new().multiple(false))
        }
        other => other,
    }
}

/// Asks for the key file that opens a volume: any file, on the same terms as
/// [`choose_image`].
///
/// # Errors
/// As [`choose_image`].
pub fn choose_key_file(
    parent: Option<&Window>,
    done: impl FnOnce(Option<PathBuf>) + Send + 'static,
) -> Result<(), ServiceError> {
    open_files(&OpenFiles::new().multiple(false), parent, move |picked| {
        done(first_path(picked));
    })
}

/// The words of a services error for the toggle's error line: the OS's own text
/// for a refusal, else the error as luneui words it.
fn error_text(error: &ServiceError) -> String {
    match error {
        ServiceError::Os(text) | ServiceError::Invalid(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Start at login through luneui's login item service, under the `AppId`
/// [`login::LABEL`]: on macOS the LaunchAgent `<LABEL>.plist`, so the file, the
/// label and the bytes are what earlier versions of the App wrote. The item
/// is the bundle opened with [`LOGIN_ARG`].
///
/// Its calls act on the user's real home (`NSHomeDirectory`, which ignores
/// `HOME`): no test may call them in-process.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoginService;

impl LoginService {
    fn id() -> Result<AppId, String> {
        AppId::new(login::LABEL).map_err(|e| error_text(&e))
    }
}

impl LoginItems for LoginService {
    fn registered(&self) -> Result<Option<PathBuf>, String> {
        login_item(&Self::id()?).map_err(|e| error_text(&e))
    }

    fn register(&self, program: &Path) -> Result<(), String> {
        let item = LoginItem::new(program).arg(LOGIN_ARG);
        set_login_item(&Self::id()?, Some(&item)).map_err(|e| error_text(&e))
    }

    fn unregister(&self) -> Result<(), String> {
        set_login_item(&Self::id()?, None).map_err(|e| error_text(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opened_paths_become_an_open_event_in_order() {
        let paths = vec![PathBuf::from("/a.chonk"), PathBuf::from("/b.chonk")];
        for at_launch in [true, false] {
            let event = ServiceEvent::Opened {
                paths: paths.clone(),
                at_launch,
            };
            assert_eq!(app_event(event), Some(AppEvent::Open(paths.clone())));
        }
    }

    #[test]
    fn an_open_that_names_no_file_is_nothing() {
        let event = ServiceEvent::Opened {
            paths: Vec::new(),
            at_launch: false,
        };
        assert_eq!(app_event(event), None);
    }

    #[test]
    fn reopened_becomes_reopen() {
        assert_eq!(app_event(ServiceEvent::Reopened), Some(AppEvent::Reopen));
    }

    #[test]
    fn a_panel_picks_the_first_path_and_a_cancel_picks_none() {
        assert_eq!(first_path(None), None);
        assert_eq!(first_path(Some(Vec::new())), None);
        let (a, b) = (PathBuf::from("/a.chonk"), PathBuf::from("/b.chonk"));
        assert_eq!(first_path(Some(vec![a.clone(), b])), Some(a));
    }

    #[test]
    fn both_ids_are_valid_app_ids() {
        // The pure rule only: nothing here touches the lock or the home.
        for id in [INSTANCE_ID, "dev.izzat.chonkfs.login"] {
            assert!(AppId::new(id).is_ok(), "{id}");
        }
    }

    #[test]
    fn a_services_error_is_worded_by_its_text() {
        assert_eq!(
            error_text(&ServiceError::Os("cannot write /x".into())),
            "cannot write /x"
        );
        assert_eq!(
            error_text(&ServiceError::Invalid("not absolute".into())),
            "not absolute"
        );
        assert_eq!(
            error_text(&ServiceError::Busy),
            ServiceError::Busy.to_string()
        );
    }

    #[test]
    fn the_login_item_id_is_the_label() {
        assert!(LoginService::id().is_ok());
    }

    // only-on: windows: a relative path is made absolute against a Windows current folder; the Mac passes no documents
    #[cfg(windows)]
    #[test]
    fn a_relative_document_is_made_absolute_against_the_current_folder() {
        let cwd = std::env::current_dir().expect("cwd");
        let made = absolute(&[
            PathBuf::from("a.chonk"),
            PathBuf::from(r"C:\x\b.chonk"),
            PathBuf::from(r"sub\c.chonk"),
        ]);
        assert_eq!(
            made,
            [
                cwd.join("a.chonk"),
                PathBuf::from(r"C:\x\b.chonk"),
                cwd.join("sub").join("c.chonk"),
            ]
        );
    }

    #[test]
    fn the_socket_path_of_a_typical_home_fits() {
        // `<home>/Library/Application Support/<id>.instance/socket` in 103 bytes.
        let home = "/Users/abcdefgh";
        let path = format!("{home}/Library/Application Support/{INSTANCE_ID}.instance/socket");
        assert_eq!(path.len(), home.len() + 66);
        assert!(path.len() <= 103, "{}", path.len());
    }
}
