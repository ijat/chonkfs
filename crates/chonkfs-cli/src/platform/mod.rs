//! What differs between the operating systems in the command layer, behind
//! one set of names, so the commands themselves stay OS-neutral
//! (`tests/platform_seams.rs` keeps it that way): which mount backends exist,
//! how a mount point is checked and a mount seen to appear, how a mount is
//! ended and a process detached or stopped, the text that describes OS
//! behaviour, how errors and flags are spelt, and whether the system makes a
//! missing mount point.
//!
//! One file per OS: `macos.rs` (macFUSE's FSKit backend, `/Volumes`; also the
//! fallback for other Unix targets), `linux.rs` (kernel FUSE through
//! libfuse3, no default mount point) and `windows.rs` (Dokany, a drive letter
//! as the mount point). `unix.rs` holds what macOS and Linux share: signals,
//! `rustix`, the FUSE adapter, the device rule of a mount point. No target
//! falls into another OS's file.
//!
//! Each OS file also answers what `import` asks of the host: names, file
//! identity, owner, mode, times, symlink targets, special files and extended
//! attributes (see `import.rs`, which holds the one flow).

use std::time::SystemTime;

use chonkfs_vfs::Timestamp;

/// What identifies a file on its volume: `(device or volume serial, inode or
/// file index)`.
pub(crate) type FileId = (u64, u64);

/// A host file's identity and how many names it has: two items with the same
/// `id` are one file, and `links > 1` means the other names may be in the
/// tree being imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Identity {
    pub(crate) id: FileId,
    pub(crate) links: u64,
}

/// Why a file of another user isn't replaced; follows its name in a message.
const ANOTHER_USERS: &str =
    "belongs to another user, who would lose it to you: run this as its owner";

/// A system time as a volume timestamp, nanoseconds always in `0..1e9`
/// (before the epoch, seconds round down).
pub(crate) fn system_ts(t: SystemTime) -> Option<Timestamp> {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => Some(Timestamp {
            secs: i64::try_from(d.as_secs()).ok()?,
            nanos: d.subsec_nanos(),
        }),
        Err(before) => {
            let d = before.duration();
            let secs = -i64::try_from(d.as_secs()).ok()?;
            Some(match d.subsec_nanos() {
                0 => Timestamp { secs, nanos: 0 },
                n => Timestamp {
                    secs: secs - 1,
                    nanos: 1_000_000_000 - n,
                },
            })
        }
    }
}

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

// Only the pure verdict on a `Zone.Identifier` stream: tested on every OS,
// read and used by `windows.rs`.
#[cfg(any(windows, test))]
mod motw;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn timestamps_before_the_epoch_keep_nanoseconds_positive() {
        let t = SystemTime::UNIX_EPOCH - Duration::new(1, 250_000_000);
        assert_eq!(
            system_ts(t),
            Some(Timestamp {
                secs: -2,
                nanos: 750_000_000
            })
        );
    }
}
