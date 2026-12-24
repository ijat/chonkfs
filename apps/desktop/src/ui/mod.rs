//! The App's windows and status item: everything that links the toolkit and
//! AppKit (through `platform`). macOS only; the pure modules around it build everywhere.

pub mod convert;
pub mod fixtures;
pub mod fonts;
pub mod host;
pub mod images;
pub mod menubar;
pub mod render;
pub mod settings;
pub mod sheet;
pub mod theme;
pub mod unlock;
pub mod window;
pub mod words;

use std::path::PathBuf;
use std::sync::Arc;

use lune_ui::tray::TrayEvent;

use crate::model::Snapshot;

/// What a panel picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// One `.chonk` file, to mount.
    Image,
    /// One folder, for the purpose given.
    Folder(FolderPurpose),
    /// The key file that opens an encrypted volume.
    KeyFile,
}

/// What a picked folder is for, so the answer goes back to the field that asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderPurpose {
    /// An image's own mount location (the mount sheet).
    Location,
    /// The folder images without a location mount in (Settings).
    DefaultFolder,
    /// The folder a new key file is made in (the encrypt sheet).
    KeyFolder,
}

/// What the event loop is woken with from outside its own handler: the status
/// item, the OS services (`platform::services`) and the controller post these through the loop's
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
    /// The menu bar surface asked for the unlock sheet of this image.
    Unlock(PathBuf),
    /// The controller's newest snapshot: what the surfaces draw.
    Snapshot(Arc<Snapshot>),
}
