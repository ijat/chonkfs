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
//! The only thing ever done to a mount is `platform::end_mount` while its
//! daemon is verifiably alive: on Unix the serving backend's `unmount` with a
//! bounded wait (plan C-DEADMOUNT, T3; no mount-table queries, no `stat`), on
//! Windows a request on the process's named stop event. Nothing is ever
//! killed.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chonkfs_registry::EJECT_EXIT_BUSY;
use chonkfs_registry::entry::{self as registry, Entry, Liveness, Release};
use chonkfs_vfs::{UNMOUNT_TIMEOUT, UnmountOutcome};

/// Seconds `--timeout` waits for the image to close, unless given. With
/// [`UNMOUNT_TIMEOUT`] it makes the longest an eject takes, which
/// `chonkfs_registry::CLI_EJECT_LONGEST` tells the apps (a test pins it).
pub(crate) const DEFAULT_WAIT_SECS: u64 = 60;
const POLL: Duration = Duration::from_millis(50);

pub(crate) fn run(target: &Path, force: bool, timeout: Duration) -> Result<u8> {
    let wanted = registry::normalize(target)?;
    let mut found: Vec<_> = registry::list()?
        .into_iter()
        .filter(|(entry, _)| {
            registry::same_path(&entry.mountpoint, &wanted)
                || registry::same_path(&entry.image, &wanted)
        })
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
                 its last commit (`chonkfs check {image}`); {note}",
                mp = entry.mountpoint.display(),
                note = crate::platform::gone_mount_note(&entry.mountpoint),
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
    match crate::platform::end_mount(entry, force) {
        UnmountOutcome::Done => {}
        UnmountOutcome::Busy => {
            eprintln!(
                "chonkfs: {} is busy: files on it are open (close them, or eject with --force)",
                mp.display()
            );
            return Ok(EJECT_EXIT_BUSY);
        }
        UnmountOutcome::Failed(why) => bail!("can't eject {}: {why}", mp.display()),
        UnmountOutcome::Stuck { pid } => bail!(
            "umount didn't return within {} s; the mount may be stuck (umount pid {pid})",
            UNMOUNT_TIMEOUT.as_secs()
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

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_registry::CLI_EJECT_LONGEST;

    #[test]
    fn the_longest_eject_fits_the_bound_the_apps_wait_for() {
        let longest = UNMOUNT_TIMEOUT + Duration::from_secs(DEFAULT_WAIT_SECS);
        assert!(
            longest <= CLI_EJECT_LONGEST,
            "an eject can take {longest:?}, more than CLI_EJECT_LONGEST {CLI_EJECT_LONGEST:?}"
        );
    }
}
