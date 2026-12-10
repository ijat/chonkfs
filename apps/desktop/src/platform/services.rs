//! The OS services the App uses through luneui-rs: documents opened and the
//! reopen request, the one-running-copy lock with its hand-off, and the image
//! open panel. This is the one place the App calls `lune_ui::services` (plan
//! M2 C2), so the rest of the crate names no OS.
//!
//! The order of a start is binding (luneui's `services` docs): build the event
//! loop, [`install`] the handler, then [`single_instance`], then run. The
//! handler runs on the main thread (open requests) or on luneui's hand-off
//! thread (paths from a second launch), so it only posts an [`AppEvent`]
//! through the loop's proxy; nothing here re-enters the event loop.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use lune_ui::services::{AppId, OpenFiles, ServiceEvent, open_files, set_event_handler};
pub use lune_ui::services::{Instance, ServiceError};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;

use crate::ui::AppEvent;

/// The id of the one running copy: the bundle id (plan D2), which names the
/// lock and the hand-off socket. On macOS the socket path is the home plus 66
/// bytes of this id and luneui's folder names, and must fit 103 bytes: a home
/// over 37 bytes can't start the App (plan D4).
pub const INSTANCE_ID: &str = "dev.izzat.chonkfs.app";

/// The filename extension of a chonkfs image: the image panel's filter.
const IMAGE_EXTENSION: &str = "chonk";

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
/// the running one. No launch paths: on macOS documents arrive as open
/// requests, and the arguments aren't acted on.
///
/// # Errors
/// [`ServiceError::HandOff`] when a copy holds the lock but can't be reached;
/// [`ServiceError::Os`] when the OS refused (a home too long for the socket).
pub fn single_instance() -> Result<Instance, ServiceError> {
    let id = AppId::new(INSTANCE_ID)?;
    lune_ui::services::single_instance(&id, &[])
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
    fn the_socket_path_of_a_typical_home_fits() {
        // `<home>/Library/Application Support/<id>.instance/socket` in 103 bytes.
        let home = "/Users/abcdefgh";
        let path = format!("{home}/Library/Application Support/{INSTANCE_ID}.instance/socket");
        assert_eq!(path.len(), home.len() + 66);
        assert!(path.len() <= 103, "{}", path.len());
    }
}
