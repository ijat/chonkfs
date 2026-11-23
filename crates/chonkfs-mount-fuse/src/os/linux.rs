//! Linux: the kernel's FUSE through libfuse3, mounted and unmounted by the
//! setuid `fusermount3`.
//!
//! Nothing derived from the image or the user's arguments reaches
//! `fusermount3`'s options (plan D2): it runs as root, and its `\` escape
//! applies to two options only. The mount point travels as libfuse's
//! positional argument after `--`.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_vfs::MountOptions;

use super::{UNMOUNT_TIMEOUT, UnmountOutcome, outcome, run_bounded};

/// Where `fusermount3` may live; the first that exists is used. Never a
/// `PATH` lookup.
const FUSERMOUNT: [&str; 2] = ["/usr/bin/fusermount3", "/bin/fusermount3"];
/// The `-o` value every Linux mount gets (plan D2): fixed names in the mount
/// table, and `auto_unmount` so `fusermount3` clears the mount if the daemon
/// dies. Never `allow_other`, `allow_root`, `default_permissions` (D8),
/// `suid` or `dev`.
const OPTIONS: &str = "fsname=chonkfs,subtype=chonkfs,auto_unmount";
/// How long eject keeps retrying a busy unmount (F7). A desktop's GIO
/// services (gvfsd-trash) walk every mount whenever the mount table changes;
/// a walk in flight holds the mount, so the kernel refuses the unmount with
/// EBUSY for a moment although no file is open. A file that really is open
/// stays open past this and is reported busy.
const BUSY_GRACE: Duration = Duration::from_secs(2);
/// Pause between the busy retries.
const BUSY_RETRY: Duration = Duration::from_millis(100);
/// The file-system type `subtype=chonkfs` gives in the mount table.
const FSTYPE: &[u8] = b"fuse.chonkfs";
const MOUNTINFO: &str = "/proc/self/mountinfo";

/// How the log names the mount mechanism.
pub(crate) const MOUNTED_THROUGH: &str = "libfuse (kernel FUSE)";

/// Who failed to mount, and what to check, when `fuse_session_mount` fails
/// (`<who> couldn't mount at <mnt> (<hint>)`).
pub(crate) const MOUNT_FAILED: (&str, &str) = (
    "libfuse",
    "is fuse3 (fusermount3) installed and /dev/fuse usable? details on stderr",
);

/// `-o` values for `fuse_session_new` besides `ro`: always the same, whatever
/// the volume is called (plan D2).
pub(crate) fn mount_options(_opts: &MountOptions) -> Vec<String> {
    vec![OPTIONS.to_owned()]
}

/// How long the kernel may cache a name lookup (plan D9): never. The kernel
/// keeps one cached name per spelling, so deleting or replacing `FOO` would
/// leave `foo` visible until the entry timed out. Every chonkfs volume has
/// several spellings per name: a default volume folds case and Unicode
/// normalization, and a `--case-sensitive` one still folds normalization
/// (`café` as NFC and NFD is one file), so no volume may keep the requested
/// timeout. Attributes keep theirs. A volume that compared names byte for
/// byte could keep `requested`; none exists.
pub(crate) fn entry_timeout(_requested: Duration) -> Duration {
    Duration::ZERO
}

/// Linux has a real `REMOVEXATTR`: an empty value is a value.
pub(crate) const EMPTY_PLAIN_SETXATTR_REMOVES: bool = false;

/// The mount point as the mount table will spell it: `fusermount3` records
/// the resolved path. Resolved once, before mounting, so the end-of-serve
/// check never touches the mount point itself.
pub(crate) fn mount_table_path(mnt: &Path) -> PathBuf {
    std::fs::canonicalize(mnt).unwrap_or_else(|_| mnt.to_path_buf())
}

/// `fusermount3 -u [-z] -- <mnt>`, bounded by [`UNMOUNT_TIMEOUT`]. `force`
/// is a lazy detach (plan D6): the mount point is released at once, open
/// files keep being served, and the daemon's loop ends when the last one
/// closes. The daemon's signal watcher uses this raw reading: a "not found"
/// while the daemon is still mounting is a `Failed` it retries (F5).
pub(crate) fn unmount(mnt: &Path, force: bool) -> UnmountOutcome {
    unmount_within(mnt, force, UNMOUNT_TIMEOUT)
}

/// [`unmount`] with the tool bounded by `bound` instead.
fn unmount_within(mnt: &Path, force: bool, bound: Duration) -> UnmountOutcome {
    match FUSERMOUNT.iter().find(|p| Path::new(p).exists()) {
        Some(tool) => unmount_with(Path::new(tool), mnt, force, bound),
        None => {
            UnmountOutcome::Failed(format!("fusermount3 not found (looked for {FUSERMOUNT:?})"))
        }
    }
}

/// `chonkfs eject`'s unmount: [`unmount`], retried while busy for
/// [`BUSY_GRACE`] (F7), plus [`already_detached`]'s reading of a "not found"
/// from a mount an earlier lazy detach released. All attempts together stay
/// within [`UNMOUNT_TIMEOUT`] (T3). Eject's only: the signal watcher must keep
/// retrying a mount that isn't attached yet (F5), and forces a busy one.
///
/// The mount table check compares the mount point as given (the registry's
/// spelling, parent resolved) and never `stat`s it: its daemon may be gone.
pub(crate) fn eject_unmount(mnt: &Path, force: bool) -> UnmountOutcome {
    let started = Instant::now();
    let result = retry_while_busy(
        |bound| unmount_within(mnt, force, bound),
        started + UNMOUNT_TIMEOUT,
        started + BUSY_GRACE,
        BUSY_RETRY,
    );
    already_detached(result, || {
        std::fs::read(MOUNTINFO)
            .map(|table| !mountinfo_lists(&table, mnt))
            .unwrap_or(false)
    })
}

/// Runs `attempt(bound)` and runs it again after `every` while it is `Busy`
/// and a retry can start before `grace_end`. `bound` is what is left until
/// `deadline`, so all attempts together end by `deadline`; with nothing
/// left, the last `Busy` stands. Any other outcome, `Stuck` included, is
/// returned at once.
fn retry_while_busy(
    mut attempt: impl FnMut(Duration) -> UnmountOutcome,
    deadline: Instant,
    grace_end: Instant,
    every: Duration,
) -> UnmountOutcome {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return UnmountOutcome::Busy;
        }
        let result = attempt(left);
        if result != UnmountOutcome::Busy || Instant::now() + every >= grace_end {
            return result;
        }
        thread::sleep(every);
    }
}

fn unmount_with(tool: &Path, mnt: &Path, force: bool, bound: Duration) -> UnmountOutcome {
    let mut cmd = Command::new(tool);
    cmd.arg("-u");
    if force {
        cmd.arg("-z");
    }
    cmd.arg("--").arg(mnt).env("LC_ALL", "C");
    outcome(run_bounded(&mut cmd, bound), busy, str::to_owned)
}

/// A second unmount after a lazy detach (`eject --force` that timed out while
/// files stayed open, D6): `fusermount3` finds no mount table entry and fails
/// with "entry for <mnt> not found in /etc/mtab", but the mount point is
/// already released, which is what `Done` means. Only that text counts, and
/// only when `released()` confirms from the mount table that nothing is
/// mounted there; the daemon still has to close the image, which the caller
/// then waits for. Eject's path only ([`eject_unmount`]).
fn already_detached(result: UnmountOutcome, released: impl FnOnce() -> bool) -> UnmountOutcome {
    match result {
        UnmountOutcome::Failed(why) if why.contains("not found in") && released() => {
            UnmountOutcome::Done
        }
        other => other,
    }
}

/// `fusermount3`'s busy error under `LC_ALL=C` (`failed to unmount <mnt>:
/// Device or resource busy`, F11).
fn busy(why: &str) -> bool {
    why.contains("Device or resource busy")
}

/// Whether the kernel let go of the volume when libfuse's loop returned.
/// Linux sends no DESTROY on unmount (F3): the loop ends when the kernel
/// drops the connection, so the mount table decides. `mount_path` is
/// [`mount_table_path`]'s answer. `Err` when the table can't be read.
pub(crate) fn kernel_released(_got_destroy: bool, mount_path: &Path) -> Result<bool, String> {
    let table = std::fs::read(MOUNTINFO).map_err(|e| format!("can't read {MOUNTINFO}: {e}"))?;
    Ok(!mountinfo_lists(&table, mount_path))
}

/// Whether libfuse's loop result `rc` is one an unmount produces: 0, or
/// `-ECONNABORTED` (F8). When the kernel tears the connection down
/// (`fuse_abort_conn`, as the superblock goes), a worker that already took a
/// request off the queue gets `ECONNABORTED` from its read instead of
/// `ENODEV` (kernel `fs/fuse/dev.c`, `fuse_dev_do_read`), and libfuse 3.17
/// treats only `ENODEV` as "unmounted". After a lazy detach the last close
/// queues a RELEASE and drops the last mount reference in one go, so a
/// worker woken by that RELEASE races the teardown. The mount table keeps
/// the last word ([`kernel_released`]): a connection aborted by hand
/// (`/sys/fs/fuse/connections/<n>/abort`) gives the same code but leaves the
/// mount listed, which is still an error.
pub(crate) fn loop_ended_by_unmount(rc: i32) -> bool {
    rc == 0 || rc == -rustix::io::Errno::CONNABORTED.raw_os_error()
}

/// Whether `mountinfo` (the text of `/proc/<pid>/mountinfo`) has a chonkfs
/// mount at `mount_path`.
fn mountinfo_lists(mountinfo: &[u8], mount_path: &Path) -> bool {
    let wanted = escape(mount_path.as_os_str().as_bytes());
    mountinfo.split(|b| *b == b'\n').any(|line| {
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        // id parent major:minor root mountpoint options [optional…] - fstype …
        let fstype = fields
            .iter()
            .position(|f| *f == b"-")
            .and_then(|sep| fields.get(sep + 1));
        fields.get(4) == Some(&wanted.as_slice()) && fstype == Some(&FSTYPE)
    })
}

/// A path as the kernel writes it in `mountinfo`: space, tab, newline and
/// backslash as `\ooo` octal escapes.
fn escape(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len());
    for &b in path {
        if matches!(b, b' ' | b'\t' | b'\n' | b'\\') {
            out.extend_from_slice(format!("\\{b:03o}").as_bytes());
        } else {
            out.push(b);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::super::{Run, run_bounded};
    use super::*;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    fn run(script: &str, bound: Duration) -> UnmountOutcome {
        outcome(run_bounded(&mut sh(script), bound), busy, str::to_owned)
    }

    #[test]
    fn busy_text_is_busy() {
        assert_eq!(
            run(
                "echo 'fusermount3: failed to unmount /m: Device or resource busy' >&2; exit 1",
                UNMOUNT_TIMEOUT
            ),
            UnmountOutcome::Busy
        );
    }

    #[test]
    fn other_failure_text_is_failed_with_the_text() {
        let text = "fusermount3: entry for /m not found in /etc/mtab";
        assert_eq!(
            run(&format!("echo '{text}' >&2; exit 1"), UNMOUNT_TIMEOUT),
            UnmountOutcome::Failed(text.into())
        );
    }

    #[test]
    fn a_tool_that_outlives_the_bound_is_stuck() {
        let started = Instant::now();
        let got = run("exec /bin/sleep 3", Duration::from_millis(200));
        assert!(
            matches!(got, UnmountOutcome::Stuck { pid } if pid > 0),
            "{got:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_silent_failure_reports_the_status() {
        let got = outcome(
            Run::Exited {
                success: false,
                stderr: String::new(),
                status: "exit status: 1".into(),
            },
            busy,
            str::to_owned,
        );
        assert_eq!(got, UnmountOutcome::Failed("exit status: 1".into()));
    }

    #[test]
    fn a_mount_the_table_no_longer_lists_counts_as_unmounted() {
        let not_found = || {
            UnmountOutcome::Failed("fusermount3: entry for /mnt/x not found in /etc/mtab".into())
        };
        assert_eq!(already_detached(not_found(), || true), UnmountOutcome::Done);
        // Still listed (or the table is unreadable): the failure stands.
        assert_eq!(already_detached(not_found(), || false), not_found());
        // Other failures and other outcomes are never rewritten, and the
        // table isn't even read for them.
        let other = UnmountOutcome::Failed("fusermount3: failed to unmount /mnt/x: x".into());
        assert_eq!(
            already_detached(other.clone(), || panic!("read")),
            other.clone()
        );
        assert_eq!(
            already_detached(UnmountOutcome::Busy, || panic!("read")),
            UnmountOutcome::Busy
        );
    }

    /// F5: the watcher's helper never reads a "not found" as `Done`, even
    /// for a path no mount table lists (a mount still being set up); eject's
    /// does.
    #[test]
    fn only_eject_reads_not_found_as_unmounted() -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let tool = dir.path().join("fusermount3");
        std::fs::write(
            &tool,
            "#!/bin/sh\necho \"fusermount3: entry for $3 not found in /etc/mtab\" >&2\nexit 1\n",
        )?;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))?;
        let mnt = dir.path().join("mnt");
        let got = unmount_with(&tool, &mnt, false, UNMOUNT_TIMEOUT);
        assert!(
            matches!(&got, UnmountOutcome::Failed(why) if why.contains("not found in")),
            "{got:?}"
        );
        // The same failure on eject's path, with the table not listing it.
        assert_eq!(already_detached(got, || true), UnmountOutcome::Done);
        // The watcher's real entry point, on a directory nothing is mounted
        // on (with fusermount3 installed: its "not found"; without: the
        // missing tool): never `Done`.
        let got = unmount(dir.path(), false);
        assert!(matches!(got, UnmountOutcome::Failed(_)), "{got:?}");
        Ok(())
    }

    /// F7: a busy that clears within the grace is waited out; one that
    /// lasts is reported once the grace is over, without overrunning it by
    /// more than one retry.
    #[test]
    fn a_busy_unmount_is_retried_through_the_grace_only() {
        let every = Duration::from_millis(10);
        let mut calls = 0;
        let got = retry_while_busy(
            |_| {
                calls += 1;
                if calls < 3 {
                    UnmountOutcome::Busy
                } else {
                    UnmountOutcome::Done
                }
            },
            Instant::now() + UNMOUNT_TIMEOUT,
            Instant::now() + Duration::from_secs(5),
            every,
        );
        assert_eq!((got, calls), (UnmountOutcome::Done, 3));

        let started = Instant::now();
        let grace = Duration::from_millis(200);
        let mut calls = 0;
        let got = retry_while_busy(
            |_| {
                calls += 1;
                UnmountOutcome::Busy
            },
            started + UNMOUNT_TIMEOUT,
            started + grace,
            every,
        );
        assert_eq!(got, UnmountOutcome::Busy);
        assert!(calls > 1, "retried: {calls}");
        assert!(started.elapsed() < grace + Duration::from_secs(1));
    }

    #[test]
    fn only_busy_is_retried() {
        for outcome in [
            UnmountOutcome::Done,
            UnmountOutcome::Failed("x".into()),
            UnmountOutcome::Stuck { pid: 7 },
        ] {
            let mut calls = 0;
            let got = retry_while_busy(
                |_| {
                    calls += 1;
                    outcome.clone()
                },
                Instant::now() + UNMOUNT_TIMEOUT,
                Instant::now() + Duration::from_secs(5),
                Duration::from_millis(10),
            );
            assert_eq!((got, calls), (outcome, 1));
        }
    }

    /// T3: every attempt is bounded by what is left of the one deadline, and
    /// nothing runs once it has passed.
    #[test]
    fn the_retries_share_one_unmount_bound() {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(300);
        let mut bounds = Vec::new();
        let got = retry_while_busy(
            |bound| {
                bounds.push(bound);
                // An attempt that uses up its whole bound, as a slow tool would.
                thread::sleep(bound.min(Duration::from_millis(120)));
                UnmountOutcome::Busy
            },
            deadline,
            started + Duration::from_secs(5),
            Duration::from_millis(10),
        );
        assert_eq!(got, UnmountOutcome::Busy);
        assert!(bounds.windows(2).all(|w| w[1] < w[0]), "{bounds:?}");
        assert!(bounds.iter().all(|b| *b <= Duration::from_millis(300)));
        assert!(started.elapsed() < Duration::from_millis(300) + Duration::from_millis(200));
        assert_eq!(
            retry_while_busy(
                |_| panic!("ran past the deadline"),
                Instant::now(),
                Instant::now() + Duration::from_secs(5),
                Duration::from_millis(10),
            ),
            UnmountOutcome::Busy
        );
    }

    #[test]
    fn a_read_racing_the_teardown_ends_the_loop_by_unmount() {
        assert!(loop_ended_by_unmount(0));
        assert!(loop_ended_by_unmount(-103));
        for rc in [-5, -12, -19, 103] {
            assert!(!loop_ended_by_unmount(rc), "{rc}");
        }
    }

    #[test]
    fn names_are_never_cached() {
        assert_eq!(entry_timeout(Duration::from_secs(1)), Duration::ZERO);
    }

    const TABLE: &[u8] = b"\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
98 22 0:52 / /tmp/chonk\\040dir\\134x rw,nosuid,nodev,relatime shared:60 - fuse.chonkfs chonkfs rw,user_id=1000,group_id=1000
99 22 0:53 / /tmp/other rw,nosuid,nodev,relatime - fuse.sshfs host: rw,user_id=1000
";

    #[test]
    fn mountinfo_matches_escaped_chonkfs_mount_points_only() {
        assert!(mountinfo_lists(TABLE, Path::new("/tmp/chonk dir\\x")));
        assert!(!mountinfo_lists(TABLE, Path::new("/tmp/chonk dir")));
        assert!(
            !mountinfo_lists(TABLE, Path::new("/tmp/other")),
            "not chonkfs"
        );
        assert!(!mountinfo_lists(TABLE, Path::new("/")), "not chonkfs");
        assert!(!mountinfo_lists(b"", Path::new("/tmp/chonk dir\\x")));
    }

    #[test]
    fn escapes_follow_the_kernel() {
        assert_eq!(
            escape(b"/a b\tc\nd\\e"),
            b"/a\\040b\\011c\\012d\\134e".to_vec()
        );
        assert_eq!(escape("/ü".as_bytes()), "/ü".as_bytes().to_vec());
    }

    #[test]
    fn the_live_mount_table_is_readable() {
        assert_eq!(
            kernel_released(false, Path::new("/nonexistent/chonkfs")),
            Ok(true)
        );
    }
}
