//! The macOS arm of `platform`: what the toolkit and `platform::services` don't
//! cover.
//!
//! It holds the event loop's macOS options, the switch between accessory and
//! regular activation policy, the folder panel (luneui's open panel picks
//! files only) and the path of the running bundle. Documents, reopens and the
//! image panel come from luneui's services (`platform::services`); this
//! module installs no Apple Event handler of its own, because two would
//! conflict.
//!
//! Everything here runs on the main thread, inside AppKit's own dispatch, and
//! often while winit is already handling an event. winit panics when its
//! handler is entered again from inside itself, so nothing here calls back
//! into the event loop or blocks it: the folder panel's completion only calls
//! the closure it was given (which posts an event through the loop's proxy),
//! and a panel is only ever shown with `beginWithCompletionHandler`, which
//! returns at once, never with a modal run loop.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSModalResponse, NSModalResponseOK, NSOpenPanel,
};
use objc2_foundation::NSBundle;
use winit::error::EventLoopError;
use winit::event_loop::EventLoop;
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};

use super::profile::{self, OsProfile};

/// What this OS differs in: the one place the host reads (plan M3 D9).
pub const PROFILE: &OsProfile = &profile::MACOS;

/// Nothing to do at the start of the process on macOS: the bundle id is the
/// App's identity.
pub fn startup() {}

/// Nothing to do before a launch is handed to a running copy: Apple Events
/// bring the running App forward.
pub fn allow_hand_off() {}

/// The event loop with the App's macOS options: an accessory app until a
/// window is shown, a first window that doesn't take the front from the
/// user's app, and the default menu.
///
/// # Errors
/// The loop could not be built: there is no window server session to run in.
pub fn event_loop<T: 'static>() -> Result<EventLoop<T>, EventLoopError> {
    let mut builder = EventLoop::<T>::with_user_event();
    builder
        .with_activation_policy(ActivationPolicy::Accessory)
        // The first window must not take the front from the user's app.
        .with_activate_ignoring_other_apps(false)
        .with_default_menu(true);
    builder.build()
}

/// Regular (Dock icon, Cmd-Tab, menu bar) while a window is open, Accessory
/// otherwise. Going Regular also activates the App: the policy alone doesn't
/// bring its window forward.
pub fn set_regular(on: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("activation policy asked for off the main thread");
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let policy = if on {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    if !app.setActivationPolicy(policy) {
        tracing::warn!(regular = on, "the activation policy was refused");
    }
    if on {
        app.activate();
    }
}

/// Shows a folder panel and returns at once; `done` gets the folder, or `None`
/// when the panel was cancelled. The host lets one panel be open at a time
/// (its `panel_open`), across this and the image panel. The panel stands alone:
/// `_owner` is Windows' window handle.
pub fn choose_folder(_owner: Option<u64>, done: impl FnOnce(Option<PathBuf>) + Send + 'static) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("open panel asked for off the main thread");
        done(None);
        return;
    };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setAllowsMultipleSelection(false);
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    // The block holds the panel until AppKit releases the block after calling
    // it once; that cycle is what keeps the panel alive while it is shown. The
    // block is an `Fn`, so `done` waits in a cell and the first call takes it.
    let keep = panel.clone();
    let done = Cell::new(Some(done));
    let completion = RcBlock::new(move |response: NSModalResponse| {
        let Some(done) = done.take() else {
            return;
        };
        let path = if response == NSModalResponseOK {
            keep.URLs()
                .firstObject()
                .and_then(|url| url.path())
                .map(|p| PathBuf::from(p.to_string()))
        } else {
            None
        };
        done(path);
    });
    panel.beginWithCompletionHandler(&completion);
}

/// The path of the running bundle, when the App runs from one (`….app`); a
/// bare binary from a cargo build has none.
pub fn bundle_path() -> Option<PathBuf> {
    let path = PathBuf::from(NSBundle::mainBundle().bundlePath().to_string());
    app_bundle(&path).then_some(path)
}

/// Whether `path` names an application bundle: its last component ends in `.app`.
fn app_bundle(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "app")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dot_app_paths_are_bundles() {
        for yes in [
            "/Applications/chonkfs.app",
            "/Users/me/Applications/chonkfs.app",
            "/tmp/x/chonkfs.app/",
        ] {
            assert!(app_bundle(Path::new(yes)), "{yes}");
        }
        for no in [
            "/Users/me/chonkfs/target/debug",
            "/Users/me/chonkfs/target/debug/chonkfs-app",
            "/tmp/chonkfs.apps",
            "/tmp/app",
            "/tmp/.app",
            "",
        ] {
            assert!(!app_bundle(Path::new(no)), "{no}");
        }
    }
}
