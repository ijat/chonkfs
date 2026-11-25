//! chonkfs.app: mounts `.chonk` images by driving the bundled `chonkfs` CLI.
//!
//! The crate is split so that what can be tested without a window is: `config`,
//! `controller`, `glyph`, `login`, `model`, `mountpoint` and `state` are plain Rust and build
//! on every Unix (they use `std::os::unix`; on Windows the crate is empty); `logging` and `ui` need macOS (the GUI toolkit and AppKit) and are compiled there only.
//! `appkit`, the AppKit glue (macOS only), is the one module allowed to hold
//! FFI code; the crate root forbids it everywhere else.

#![deny(unsafe_code)]

// only-on: macos, linux: uses std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod config;
// only-on: macos, linux: uses std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod controller;
// only-on: macos, linux: uses std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod glyph;
// only-on: macos, linux: uses std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod login;
// only-on: macos, linux: uses std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod model;
// only-on: macos, linux: uses std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod mountpoint;
// only-on: macos, linux: uses std::os::unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod state;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub mod appkit;
#[cfg(target_os = "macos")]
pub mod logging;
#[cfg(target_os = "macos")]
pub mod ui;
