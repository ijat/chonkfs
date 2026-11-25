//! The Win32 calls chonkfs needs outside a mount adapter, behind a safe API.
//!
//! Why it exists: the workspace allows `unsafe` only in FFI and adapter
//! crates, `chonkfs-registry` must stay a dependency-free leaf and
//! `chonkfs-cli` is not an FFI crate (DECISIONS.md D3 of the Windows port).
//! Apart from the mount adapters, this is the only crate with `unsafe`.
//!
//! It holds the named stop event ([`stop`]): the way `chonkfs eject` asks a
//! serving process on Windows to end, without killing it (T1); and which
//! drive letters are in use ([`drives`]), asked without touching any volume.
//!
//! It also holds which handles a child inherits ([`handles`]): a background
//! mount must not carry its starter's captured output pipe along.
//!
//! The crate is empty on every other OS.

#![cfg(windows)]

pub mod drives;
pub mod handles;
pub mod stop;

pub use drives::drive_letter_in_use;
pub use handles::make_std_handles_private;
pub use stop::{StopEvent, StopRequest, request_stop};
