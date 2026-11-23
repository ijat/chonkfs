//! What differs between the operating systems in the command layer, behind
//! one set of names, so the commands themselves stay OS-neutral
//! (`tests/platform_seams.rs` keeps it that way): which mount backends exist,
//! the text that describes OS behaviour, how errors and flags are spelt, and
//! whether the system makes a missing mount point.
//!
//! One file per OS: `macos.rs` (macFUSE's FSKit backend, `/Volumes`; also the
//! fallback for other Unix targets) and `linux.rs` (kernel FUSE through
//! libfuse3, no default mount point).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(not(target_os = "linux"))]
mod macos;
#[cfg(not(target_os = "linux"))]
pub(crate) use macos::*;
