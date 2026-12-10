//! chonkfs.app: mounts `.chonk` images by driving the bundled `chonkfs` CLI.
//!
//! The crate is split so that what can be tested without a window is: `config`,
//! `controller`, `glyph`, `login`, `model`, `mountpoint` and `state` are plain Rust and build
//! on every OS the chonkfs CLI runs on; `logging` and `ui` need the GUI toolkit and are
//! compiled on macOS and Windows only, as is `lifecycle` (the lunepack install's
//! start-up and health calls). `platform` is the one place that knows the
//! operating system: the other
//! modules reach the OS through it (luneui's services are called from
//! `platform::services` only), and
//! `crates/chonkfs-cli/tests/platform_seams.rs` fails on an OS name, an OS-only API or
//! the toolkit's or Objective-C's OS layers anywhere else. The crate roots (this file and
//! `main.rs`) only choose which modules build and which `main` runs.

#![deny(unsafe_code)]

#[cfg(any(unix, windows))]
pub mod config;
#[cfg(any(unix, windows))]
pub mod controller;
#[cfg(any(unix, windows))]
pub mod glyph;
#[cfg(any(unix, windows))]
pub mod login;
#[cfg(any(unix, windows))]
pub mod model;
#[cfg(any(unix, windows))]
pub mod mountpoint;
pub mod platform;
#[cfg(any(unix, windows))]
pub mod state;

// only-on: linux: the install lifecycle belongs to the installers, which exist for macOS and Windows only
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod lifecycle;
// only-on: linux: the GUI toolkit builds on macOS and Windows only
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod logging;
// only-on: linux: the GUI toolkit builds on macOS and Windows only
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub mod ui;
