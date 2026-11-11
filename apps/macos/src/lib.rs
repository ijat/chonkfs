//! chonkfs.app: mounts `.chonk` images by driving the bundled `chonkfs` CLI.
//!
//! The crate is split so that what can be tested without a window is: `config`,
//! `controller`, `glyph`, `login`, `model`, `mountpoint` and `state` are plain Rust and build
//! on every platform; `logging` and `ui` need macOS (the GUI toolkit and AppKit) and are compiled there only.
//! `appkit`, the AppKit glue (macOS only), is the one module allowed to hold
//! FFI code; the crate root forbids it everywhere else.

#![deny(unsafe_code)]

pub mod config;
pub mod controller;
pub mod glyph;
pub mod login;
pub mod model;
pub mod mountpoint;
pub mod state;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub mod appkit;
#[cfg(target_os = "macos")]
pub mod logging;
#[cfg(target_os = "macos")]
pub mod ui;
