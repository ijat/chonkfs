//! What differs between the operating systems in the App, behind one set of
//! names, so the rest of the crate stays OS-neutral
//! (`crates/chonkfs-cli/tests/platform_seams.rs` keeps it that way): file and
//! directory modes, how a child's exit signal is read, the event loop's
//! options, the activation policy, the folder panel and where the running
//! bundle is. `services.rs` is the one place the App calls luneui's OS
//! services (documents, single instance, the image panel).
//!
//! One file per OS family: `unix.rs` holds what macOS and Linux share (the
//! modes and the exit signal; the pure modules need them on both) and
//! `macos.rs` holds the AppKit leftovers luneui doesn't cover. A Windows arm
//! comes with the Windows port (plan M3); no target falls into another OS's
//! file.

// only-on: macos, linux: the helpers wrap std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
mod unix;
// only-on: macos, linux: the helpers wrap std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub use unix::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(target_os = "macos")]
pub mod services;
