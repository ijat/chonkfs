//! What differs between the operating systems in the command layer, behind
//! one set of names, so the commands themselves stay OS-neutral
//! (`tests/platform_seams.rs` keeps it that way): which mount backends exist,
//! how a mount is ended and a process detached or stopped, the text that
//! describes OS behaviour, how errors and flags are spelt, and whether the
//! system makes a missing mount point.
//!
//! One file per OS: `macos.rs` (macFUSE's FSKit backend, `/Volumes`; also the
//! fallback for other Unix targets), `linux.rs` (kernel FUSE through
//! libfuse3, no default mount point) and `windows.rs` (no mount layer yet,
//! the other commands work). `unix.rs` holds what macOS and Linux share:
//! signals, `rustix`, the FUSE adapter. No target falls into another OS's
//! file.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(all(unix, not(target_os = "linux")))]
mod macos;
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;
