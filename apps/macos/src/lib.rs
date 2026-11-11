//! chonkfs.app: mounts `.chonk` images by driving the bundled `chonkfs` CLI.
//!
//! The crate is split so that what can be tested without a window is: `config`,
//! `glyph` and `state` are plain Rust and build on every platform; `logging` and
//! `ui` need macOS (the GUI toolkit and AppKit) and are compiled there only.
//! The single place allowed to hold `unsafe` is the AppKit glue module (step 5).

#![deny(unsafe_code)]

pub mod config;
pub mod glyph;
pub mod state;

#[cfg(target_os = "macos")]
pub mod logging;
#[cfg(target_os = "macos")]
pub mod ui;
