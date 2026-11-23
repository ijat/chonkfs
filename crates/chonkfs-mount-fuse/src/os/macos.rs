//! macOS: macFUSE's FSKit backend. Also compiled on other non-Linux Unix
//! targets, which only build the stub (build.rs), so the crate still
//! compiles there.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use chonkfs_vfs::MountOptions;

use super::{UNMOUNT_TIMEOUT, UnmountOutcome, outcome, run_bounded};

/// `umount(8)`; never `diskutil` (CLAUDE.md T2).
const UMOUNT: &str = "/sbin/umount";
/// What macOS's `umount` appends to a busy error; never follow it (T2).
const DISKUTIL_HINT: &str = " -- try 'diskutil unmount'";

/// How the log names the mount mechanism.
pub(crate) const MOUNTED_THROUGH: &str = "macFUSE (FSKit backend)";

/// Who failed to mount, and what to check, when `fuse_session_mount` fails
/// (`<who> couldn't mount at <mnt> (<hint>)`).
pub(crate) const MOUNT_FAILED: (&str, &str) = (
    "macFUSE",
    "is macFUSE installed and its FSKit extension enabled? details on stderr",
);

/// `-o` values for `fuse_session_new` besides `ro` (plan D24): the FSKit
/// backend and the volume name Finder shows. No `fsname=` (ignored, P15)
/// and no `default_permissions` (no effect, P5).
pub(crate) fn mount_options(opts: &MountOptions) -> Vec<String> {
    vec![
        "backend=fskit".to_owned(),
        format!("volname={}", safe_volume_name(&opts.volume_name)),
    ]
}

/// A volume name safe to embed in a libfuse `-o` option: `,` separates
/// options and `\` escapes, so both become `_`, as do NUL bytes.
fn safe_volume_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if matches!(c, ',' | '\\' | '\0') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// How long the kernel may cache a name lookup: as asked. FSKit invalidates
/// by itself after the volume's own mutations (I-COHERENT), whatever the
/// volume's name rules.
pub(crate) fn entry_timeout(requested: Duration) -> Duration {
    requested
}

/// macFUSE 5.4 delivers `removexattr(2)` as a `SETXATTR` with an empty value
/// and no create/replace flag (F-R4), so that shape means "remove".
pub(crate) const EMPTY_PLAIN_SETXATTR_REMOVES: bool = true;

/// The mount point as the end-of-serve check needs it: unused on macOS,
/// where DESTROY decides.
pub(crate) fn mount_table_path(mnt: &Path) -> PathBuf {
    mnt.to_path_buf()
}

/// `/sbin/umount [-f] <mnt>`, bounded by [`UNMOUNT_TIMEOUT`]. `force` makes
/// FSKit end the volume at once, open files or not (P11).
pub(crate) fn unmount(mnt: &Path, force: bool) -> UnmountOutcome {
    let mut cmd = Command::new(UMOUNT);
    if force {
        cmd.arg("-f");
    }
    cmd.arg(mnt);
    outcome(run_bounded(&mut cmd, UNMOUNT_TIMEOUT), busy, clean)
}

/// `chonkfs eject`'s unmount: the same as the signal watcher's on macOS.
pub(crate) fn eject_unmount(mnt: &Path, force: bool) -> UnmountOutcome {
    unmount(mnt, force)
}

/// `umount`'s busy error (`umount(<mnt>): Resource busy`).
fn busy(why: &str) -> bool {
    why.contains("Resource busy")
}

fn clean(stderr: &str) -> String {
    stderr.replace(DISKUTIL_HINT, "")
}

/// Whether the kernel let go of the volume when libfuse's loop returned:
/// FSKit sends DESTROY when it unmounts (plan D20), so a loop that ended
/// without one ended on its own.
pub(crate) fn kernel_released(got_destroy: bool, _mount_path: &Path) -> Result<bool, String> {
    Ok(got_destroy)
}

/// Whether libfuse's loop result `rc` is one an unmount produces: only 0
/// on macOS, where the loop ends on DESTROY.
pub(crate) fn loop_ended_by_unmount(rc: i32) -> bool {
    rc == 0
}

#[cfg(test)]
mod tests {
    use super::super::Run;
    use super::*;

    fn failed(stderr: &str) -> UnmountOutcome {
        let run = Run::Exited {
            success: false,
            stderr: stderr.into(),
            status: "exit status: 1".into(),
        };
        outcome(run, busy, clean)
    }

    #[test]
    fn entry_timeouts_are_as_asked() {
        let one = Duration::from_secs(1);
        assert_eq!(entry_timeout(one), one);
    }

    #[test]
    fn only_a_zero_loop_result_is_an_unmount() {
        assert!(loop_ended_by_unmount(0));
        for rc in [-103, -19, -5, 1] {
            assert!(!loop_ended_by_unmount(rc), "{rc}");
        }
    }

    #[test]
    fn busy_is_recognised_and_the_diskutil_hint_dropped() {
        assert_eq!(
            failed(&format!("umount(/x): Resource busy{DISKUTIL_HINT}")),
            UnmountOutcome::Busy
        );
        assert_eq!(
            failed(&format!("umount(/x): Invalid argument{DISKUTIL_HINT}")),
            UnmountOutcome::Failed("umount(/x): Invalid argument".into())
        );
    }
}
