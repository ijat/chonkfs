//! The Win32 calls chonkfs needs outside a mount adapter, behind a safe API.
//!
//! Why it exists: the workspace allows `unsafe` only in FFI and adapter
//! crates, `chonkfs-registry` must stay a dependency-free leaf and
//! `chonkfs-cli` is not an FFI crate (DECISIONS.md D3 of the Windows port).
//! Apart from the mount adapters, this is the only crate with `unsafe`.
//!
//! Today it holds the named stop event ([`stop`]): the way `chonkfs eject`
//! asks a serving process on Windows to end, without killing it (T1).
//!
//! The crate is empty on every other OS.

#![cfg(windows)]

pub mod stop;

pub use stop::{StopEvent, StopRequest, request_stop};
