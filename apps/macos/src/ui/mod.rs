//! The App's windows and status item: everything that links the toolkit and
//! AppKit. macOS only; the pure modules around it build everywhere.

pub mod fixtures;
pub mod fonts;
pub mod host;
pub mod images;
pub mod menubar;
pub mod render;
pub mod settings;
pub mod sheet;
pub mod theme;
pub mod window;
pub mod words;

use std::path::PathBuf;
use std::sync::Arc;

use lune_ui::tray::TrayEvent;

use crate::appkit::Choice;
use crate::model::Snapshot;

/// What the event loop is woken with from outside its own handler: the status
/// item, the AppKit glue and the controller post these through the loop's
/// proxy, so none of them ever re-enters the handler.
#[derive(Debug, Clone, PartialEq)]
pub enum AppEvent {
    /// The status item was clicked.
    Tray(TrayEvent),
    /// Finder asked the App to open these files, in order.
    Open(Vec<PathBuf>),
    /// The running App was opened again (the Dock icon, Finder).
    Reopen,
    /// An open panel closed: what it was for and the path picked, `None` when cancelled.
    Picked(Choice, Option<PathBuf>),
    /// A surface asked for the main window (the attention line, "Open chonkfs…").
    OpenWindow,
    /// The controller's newest snapshot: what the surfaces draw.
    Snapshot(Arc<Snapshot>),
}
