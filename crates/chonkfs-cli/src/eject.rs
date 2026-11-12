//! `chonkfs eject`: unmount a registered mount and wait until its image is
//! closed, so a script that copies the image right afterwards never copies a
//! half-committed file (plan D11).
//!
//! Exit status: 0 ejected and the image confirmed closed cleanly; 1 busy
//! (files open); 2 anything else, including a daemon that died (D22).
//!
//! "Confirmed closed cleanly" is the daemon's own verdict: it removes its
//! registry entry only after closing the image succeeded, and releases the
//! entry's lock only after that ([`registry::Registration::remove`]). So
//! neither liveness nor the close check needs the image at its registered
//! path: a mount whose image was moved or deleted ejects by mount point.
//!
//! The only thing ever done to a mount point is `/sbin/umount` while its
//! daemon is verifiably alive, with a bounded wait (plan C-DEADMOUNT, T3):
//! no mount-table queries, no `stat`, no `diskutil`.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chonkfs_registry::EJECT_EXIT_BUSY;
use chonkfs_registry::entry::{self as registry, Entry, Liveness, Release};

/// Seconds `--timeout` waits for the image to close, unless given. With
/// [`UMOUNT_TIMEOUT`] it makes the longest an eject takes, which
/// `chonkfs_registry::CLI_EJECT_LONGEST` tells the apps (a test pins it).
pub(crate) const DEFAULT_WAIT_SECS: u64 = 60;
/// Longest wait for `umount` to return (T3).
const UMOUNT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
/// What macOS's `umount` appends to a busy error; never follow it (T2).
const DISKUTIL_HINT: &str = " -- try 'diskutil unmount'";

pub(crate) fn run(target: &Path, force: bool, timeout: Duration) -> Result<u8> {
    let wanted = registry::normalize(target)?;
    let mut found: Vec<_> = registry::list()?
        .into_iter()
        .filter(|(entry, _)| entry.mountpoint == wanted || entry.image == wanted)
        .collect();
    // A live daemon wins over stale entries for the same path.
    found.sort_by_key(|(_, l)| *l != Liveness::Alive);
    let Some((entry, liveness)) = found.into_iter().next() else {
        bail!("no chonkfs mount registered for {}", target.display());
    };
    match liveness {
        Liveness::Alive => eject_live(&entry, force, timeout),
        Liveness::Gone => {
            entry.remove()?;
            bail!(
                "the chonkfs daemon for {mp} is gone (pid {pid}); the image is consistent as of \
                 its last commit (`chonkfs check {image}`); macOS may still list {mp} and hang \
                 programs that open it, which chonkfs can't clear (see the docs on stuck mounts)",
                mp = entry.mountpoint.display(),
                pid = entry.pid,
                image = entry.image.display(),
            )
        }
    }
}

fn eject_live(entry: &Entry, force: bool, timeout: Duration) -> Result<u8> {
    let mp = &entry.mountpoint;
    crate::step!(
        "unmounting {}{}",
        mp.display(),
        if force { " (forced)" } else { "" }
    );
    match umount(mp, force)? {
        Umount::Done => {}
        Umount::Busy => {
            eprintln!(
                "chonkfs: {} is busy: files on it are open (close them, or eject with --force)",
                mp.display()
            );
            return Ok(EJECT_EXIT_BUSY);
        }
        Umount::Failed(why) => bail!("umount {} failed: {why}", mp.display()),
        Umount::Stuck(pid) => bail!(
            "umount didn't return within {} s; the mount may be stuck (umount pid {pid})",
            UMOUNT_TIMEOUT.as_secs()
        ),
    }

    // The daemon closes the image after the kernel unmounted it, then
    // removes its entry and exits.
    crate::step!(
        "waiting for chonkfs (pid {}) to commit and close {}",
        entry.pid,
        entry.image.display()
    );
    let started = Instant::now();
    match entry.wait_released(Instant::now() + timeout, POLL) {
        Release::Closed => {
            crate::out!(
                "ejected {} ({} closed cleanly in {})",
                mp.display(),
                entry.image.display(),
                crate::ui::duration(started.elapsed())
            );
            Ok(0)
        }
        Release::TimedOut => bail!(
            "unmounted {}, but couldn't confirm the image was closed within {} s",
            mp.display(),
            timeout.as_secs()
        ),
        Release::NotConfirmed => {
            entry.remove()?;
            bail!(
                "unmounted {}, but couldn't confirm the image was closed cleanly (its last \
                 commit is intact; `chonkfs check {}`; see the mount's log)",
                mp.display(),
                entry.image.display()
            )
        }
    }
}

enum Umount {
    Done,
    Busy,
    Failed(String),
    /// Didn't return in time; the pid of the `umount` left running.
    Stuck(u32),
}

/// `/sbin/umount [-f] <mp>` with a bounded wait.
fn umount(mp: &Path, force: bool) -> Result<Umount> {
    let mut cmd = Command::new("/sbin/umount");
    if force {
        cmd.arg("-f");
    }
    let mut child = cmd
        .arg(mp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("can't run /sbin/umount")?;
    let deadline = Instant::now() + UMOUNT_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Ok(Umount::Stuck(child.id()));
        }
        thread::sleep(POLL);
    };
    if status.success() {
        return Ok(Umount::Done);
    }
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    let why = stderr.trim().replace(DISKUTIL_HINT, "");
    if why.contains("Resource busy") {
        Ok(Umount::Busy)
    } else {
        Ok(Umount::Failed(if why.is_empty() {
            status.to_string()
        } else {
            why
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_registry::CLI_EJECT_LONGEST;

    #[test]
    fn the_longest_eject_fits_the_bound_the_apps_wait_for() {
        let longest = UMOUNT_TIMEOUT + Duration::from_secs(DEFAULT_WAIT_SECS);
        assert!(
            longest <= CLI_EJECT_LONGEST,
            "an eject can take {longest:?}, more than CLI_EJECT_LONGEST {CLI_EJECT_LONGEST:?}"
        );
    }
}
