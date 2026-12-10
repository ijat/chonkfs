//! What differs between the operating systems in the App, behind one set of
//! names, so the rest of the crate stays OS-neutral
//! (`crates/chonkfs-cli/tests/platform_seams.rs` keeps it that way): file and
//! directory modes, how a child's exit signal is read, the event loop's
//! options, the activation policy, the folder panel and where the running
//! bundle is. `services.rs` is the one place the App calls luneui's OS
//! services (documents, single instance, the image panel).
//!
//! One file per OS family, and no target falls into another OS's file:
//! `unix.rs` holds what macOS and Linux share (the modes and the exit signal;
//! the pure modules need them on both), `macos.rs` holds the AppKit leftovers
//! luneui doesn't cover, and `windows.rs` answers every name for Windows.

// only-on: macos, linux: the helpers wrap std::os::unix; Windows answers the same names in windows.rs
#[cfg(unix)]
mod unix;
// only-on: macos, linux: the helpers wrap std::os::unix; Windows answers the same names in windows.rs
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

// only-on: linux, windows: the AppKit leftovers; Windows has windows.rs, and the App's GUI doesn't build on Linux
#[cfg(target_os = "macos")]
mod macos;
// only-on: linux, windows: the AppKit leftovers; Windows has windows.rs, and the App's GUI doesn't build on Linux
#[cfg(target_os = "macos")]
pub use macos::*;
// only-on: linux: luneui's services are used by the GUI, which builds on macOS and Windows only
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod services;
// only-on: linux: the profile names the toolkit's tray rules; the GUI builds on macOS and Windows only
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod profile;
