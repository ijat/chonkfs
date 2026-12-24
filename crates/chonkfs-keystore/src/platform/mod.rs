//! One file per system: `macos.rs` (the login keychain and
//! `LocalAuthentication`, plus the access-list copy a conversion needs),
//! `windows.rs` (Credential Manager and Windows Hello, through
//! `chonkfs-win32`) and `linux.rs` (none: it says so). No system falls back to
//! another's arm; a system that is neither of the first two has no store.

#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::system;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::system;

#[cfg(not(any(target_os = "macos", windows)))]
mod linux;
#[cfg(not(any(target_os = "macos", windows)))]
pub(crate) use linux::system;
