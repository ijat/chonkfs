//! The macOS arm of `platform`: the AppKit glue, the one module of the crate
//! allowed to hold `unsafe`.
//!
//! It covers what winit and the toolkit don't: the event loop's macOS
//! options, the Apple Events a document open and a Dock reopen arrive as, the
//! switch between accessory and regular activation policy, the open panels,
//! and the path of the running bundle.
//!
//! Everything here runs on the main thread, inside AppKit's own dispatch, and
//! often while winit is already handling an event. winit panics when its
//! handler is entered again from inside itself, so nothing here calls back
//! into the event loop or blocks it: the Apple Event handlers and the panel's
//! completion only post an [`AppEvent`] through the loop's proxy (no I/O, no
//! UI), and a panel is only ever shown with `beginWithCompletionHandler`,
//! which returns at once, never with a modal run loop.

use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationWillFinishLaunchingNotification,
    NSModalResponse, NSModalResponseOK, NSOpenPanel,
};
use objc2_foundation::{
    NSAppleEventDescriptor, NSAppleEventManager, NSArray, NSBundle, NSNotification,
    NSNotificationCenter, NSString,
};
use objc2_uniform_type_identifiers::UTType;
use winit::error::EventLoopError;
use winit::event_loop::{EventLoop, EventLoopProxy};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};

use crate::ui::{AppEvent, Choice};

/// A four-character code as the Apple Event Manager stores it: the four ASCII
/// bytes read as one big-endian `u32`.
const fn four_cc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

/// The event class of the required Apple Events (`kCoreEventClass`).
const CORE_EVENT_CLASS: u32 = four_cc(b"aevt");
/// Open documents (`kAEOpenDocuments`): Finder's double-click, Open With, a drop on the icon.
const OPEN_DOCUMENTS: u32 = four_cc(b"odoc");
/// Reopen (`kAEReopenApplication`): the Dock icon or Finder opening a running App again.
const REOPEN_APPLICATION: u32 = four_cc(b"rapp");
/// The direct object parameter (`keyDirectObject`): an open's list of files.
const DIRECT_OBJECT: u32 = four_cc(b"----");

/// The filename extension of a chonkfs image: the image panel's filter.
const IMAGE_EXTENSION: &str = "chonk";

/// The loop's proxy: the only way out of an AppKit callback.
static PROXY: OnceLock<EventLoopProxy<AppEvent>> = OnceLock::new();
/// Until [`launch_finished`]: an open that arrives now is part of the launch.
static LAUNCHING: AtomicBool = AtomicBool::new(true);
/// An open arrived while launching: the App was started to open a document.
static LAUNCH_DOCUMENTS: AtomicBool = AtomicBool::new(false);
/// An open panel is on screen; a second one is refused until it closes.
static PANEL_OPEN: AtomicBool = AtomicBool::new(false);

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

/// Hands the glue the loop's proxy and arranges for the Apple Event handlers
/// to be installed.
///
/// Call it after `EventLoop::build` and before `run_app`. The handlers are set
/// in the `NSApplicationWillFinishLaunchingNotification` observer, not here:
/// set any earlier, AppKit's own handler replaces them and the launch's open
/// never reaches the App (P-ODOC). A second call does nothing.
pub fn install(proxy: EventLoopProxy<AppEvent>) {
    if PROXY.set(proxy).is_err() {
        tracing::warn!("appkit glue installed twice; the second call is ignored");
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("appkit glue installed off the main thread; documents won't open");
        return;
    };
    // The Apple Event Manager doesn't retain its handlers, so this one lives
    // for the rest of the process.
    let handler: &'static Retained<EventHandler> = Box::leak(Box::new(EventHandler::new(mtm)));
    let block = RcBlock::new(move |_note: NonNull<NSNotification>| {
        set_event_handlers(handler);
    });
    let center = NSNotificationCenter::defaultCenter();
    // SAFETY: the name is AppKit's own static notification name; no object
    // filter is passed; with no queue the block runs synchronously on the
    // thread that posts the notification, and AppKit posts
    // WillFinishLaunching on the main thread during `finishLaunching`, so the
    // block (which holds a main-thread-only object) is never sent to another
    // thread.
    let token = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSApplicationWillFinishLaunchingNotification),
            None,
            None,
            &block,
        )
    };
    // The observer stays for the process: the notification comes once, and
    // dropping the token would not unregister it anyway.
    std::mem::forget(token);
}

/// Points the open-documents and reopen Apple Events at `handler`.
fn set_event_handlers(handler: &EventHandler) {
    let manager = NSAppleEventManager::sharedAppleEventManager();
    // SAFETY: `handler` is an `EventHandler`, which implements both selectors
    // with the signature the Apple Event Manager calls (two
    // `NSAppleEventDescriptor` objects, no return value); it is leaked in
    // `install`, so it outlives the registration. Event class and id are
    // `AEEventClass`/`AEEventID`, both `FourCharCode` (`u32`).
    unsafe {
        let _: () = msg_send![
            &*manager,
            setEventHandler: handler,
            andSelector: sel!(handleOpen:withReply:),
            forEventClass: CORE_EVENT_CLASS,
            andEventID: OPEN_DOCUMENTS
        ];
        let _: () = msg_send![
            &*manager,
            setEventHandler: handler,
            andSelector: sel!(handleReopen:withReply:),
            forEventClass: CORE_EVENT_CLASS,
            andEventID: REOPEN_APPLICATION
        ];
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements; the class adds no
    // ivars and overrides nothing, and `Drop` isn't implemented.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ChonkfsAppleEventHandler"]
    struct EventHandler;

    impl EventHandler {
        /// Open documents: every file in the direct object, in order.
        #[unsafe(method(handleOpen:withReply:))]
        fn handle_open(&self, event: &NSAppleEventDescriptor, _reply: &NSAppleEventDescriptor) {
            on_open(event);
        }

        /// Reopen: the Dock icon or Finder opened the running App again.
        #[unsafe(method(handleReopen:withReply:))]
        fn handle_reopen(&self, _event: &NSAppleEventDescriptor, _reply: &NSAppleEventDescriptor) {
            send(AppEvent::Reopen);
        }
    }
);

impl EventHandler {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        // SAFETY: `init` is `NSObject`'s initializer, which the class doesn't
        // override; it returns the initialized object, retained.
        unsafe { msg_send![Self::alloc(mtm), init] }
    }
}

/// Collects the files of an open-documents event and posts them.
fn on_open(event: &NSAppleEventDescriptor) {
    if LAUNCHING.load(Ordering::Relaxed) {
        LAUNCH_DOCUMENTS.store(true, Ordering::Relaxed);
    }
    // SAFETY: `paramDescriptorForKeyword:` takes an `AEKeyword` (`u32`) and
    // returns a descriptor or nil, which `Option<Retained<_>>` models.
    let direct: Option<Retained<NSAppleEventDescriptor>> =
        unsafe { msg_send![event, paramDescriptorForKeyword: DIRECT_OBJECT] };
    let Some(direct) = direct else {
        tracing::warn!("open-documents event without a direct object");
        return;
    };
    let (paths, skipped) = file_paths(&direct);
    if skipped > 0 {
        tracing::warn!(
            skipped,
            "open-documents event: items that aren't files were skipped"
        );
    }
    if paths.is_empty() {
        tracing::warn!("open-documents event named no file");
        return;
    }
    send(AppEvent::Open(paths));
}

/// The file paths of a direct object, in order, and how many items weren't
/// files. A list is 1-based; a direct object that isn't a list counts as its
/// own single item.
fn file_paths(direct: &NSAppleEventDescriptor) -> (Vec<PathBuf>, usize) {
    let count = direct.numberOfItems();
    let items: Vec<Option<Retained<NSAppleEventDescriptor>>> = if count < 1 {
        vec![Some(direct.retain())]
    } else {
        (1..=count).map(|i| direct.descriptorAtIndex(i)).collect()
    };
    let mut paths = Vec::with_capacity(items.len());
    let mut skipped = 0;
    for item in items {
        match item
            .and_then(|d| d.fileURLValue())
            .and_then(|url| url.path())
        {
            Some(path) => paths.push(PathBuf::from(path.to_string())),
            None => skipped += 1,
        }
    }
    (paths, skipped)
}

/// Posts `event` to the loop; it arrives as a user event once the loop is free.
fn send(event: AppEvent) {
    match PROXY.get() {
        Some(proxy) => {
            if proxy.send_event(event).is_err() {
                tracing::debug!("the event loop has ended; an AppKit event was dropped");
            }
        }
        None => tracing::warn!("an AppKit event came before the glue was installed"),
    }
}

/// Marks the end of the launch. The host calls it at the end of its first
/// `resumed`; an open that comes later is not part of the launch.
pub fn launch_finished() {
    LAUNCHING.store(false, Ordering::Relaxed);
}

/// Whether an open-documents event came before [`launch_finished`]: the App
/// was started to open a document, not by hand. The open itself arrives later
/// as a user event, after `resumed`, so the host must ask this instead.
pub fn launch_documents_seen() -> bool {
    LAUNCH_DOCUMENTS.load(Ordering::Relaxed)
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

/// Shows an open panel for `kind` and returns at once; the answer comes as
/// [`AppEvent::Picked`], with `None` when the panel was cancelled. While a
/// panel is open, another `choose` is ignored.
pub fn choose(kind: Choice) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("open panel asked for off the main thread");
        return;
    };
    if PANEL_OPEN.swap(true, Ordering::Relaxed) {
        tracing::info!(?kind, "an open panel is already shown; this one is ignored");
        return;
    }
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setAllowsMultipleSelection(false);
    match kind {
        Choice::Image => {
            panel.setCanChooseFiles(true);
            panel.setCanChooseDirectories(false);
            match UTType::typeWithFilenameExtension(&NSString::from_str(IMAGE_EXTENSION)) {
                Some(chonk) => {
                    panel.setAllowedContentTypes(&NSArray::from_retained_slice(&[chonk]))
                }
                None => tracing::warn!("no file type for .chonk; the panel shows every file"),
            }
        }
        Choice::Folder(_) => {
            panel.setCanChooseFiles(false);
            panel.setCanChooseDirectories(true);
            panel.setCanCreateDirectories(true);
        }
    }
    // The block holds the panel until AppKit releases the block after calling
    // it once; that cycle is what keeps the panel alive while it is shown.
    let keep = panel.clone();
    let done = RcBlock::new(move |response: NSModalResponse| {
        PANEL_OPEN.store(false, Ordering::Relaxed);
        let path = if response == NSModalResponseOK {
            keep.URLs()
                .firstObject()
                .and_then(|url| url.path())
                .map(|p| PathBuf::from(p.to_string()))
        } else {
            None
        };
        send(AppEvent::Picked(kind, path));
    });
    panel.beginWithCompletionHandler(&done);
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
    fn four_char_codes_are_big_endian() {
        assert_eq!(CORE_EVENT_CLASS, 0x6165_7674);
        assert_eq!(OPEN_DOCUMENTS, 0x6F64_6F63);
        assert_eq!(REOPEN_APPLICATION, 0x7261_7070);
        assert_eq!(DIRECT_OBJECT, 0x2D2D_2D2D);
    }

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
