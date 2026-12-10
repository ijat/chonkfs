//! chonkfs.app: mounts `.chonk` images by driving the bundled `chonkfs` CLI.
//!
//! The crate is split so that what can be tested without a window is: `config`,
//! `controller`, `glyph`, `login`, `model`, `mountpoint` and `state` are plain Rust and build
//! on every Unix; `logging` and `ui` need macOS (the GUI toolkit and AppKit) and are compiled
//! there only. `platform` is the one place that knows the operating system and the
//! only one allowed to hold FFI code (its macOS arm; the crate root forbids it everywhere
//! else): the other modules reach the OS through it, and
//! `crates/chonkfs-cli/tests/platform_seams.rs` fails on an OS name, an OS-only API or
//! the toolkit's or Objective-C's OS layers anywhere else. The crate roots (this file and
//! `main.rs`) only choose which modules build and which `main` runs.

#![deny(unsafe_code)]

// only-on: macos, linux: the pure modules build on Unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod config;
// only-on: macos, linux: the pure modules build on Unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod controller;
// only-on: macos, linux: the pure modules build on Unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod glyph;
// only-on: macos, linux: the pure modules build on Unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod login;
// only-on: macos, linux: the pure modules build on Unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod model;
// only-on: macos, linux: the pure modules build on Unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod mountpoint;
pub mod platform;
// only-on: macos, linux: the pure modules build on Unix; the App runs on macOS only and builds nowhere else
#[cfg(unix)]
pub mod state;

#[cfg(target_os = "macos")]
pub mod logging;
#[cfg(target_os = "macos")]
pub mod ui;
