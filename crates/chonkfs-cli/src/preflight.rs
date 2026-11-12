//! Checks an image before a command opens it: first in a short-lived child
//! process (the crash screen), then, for commands that write, without
//! writing to it.
//!
//! **Crash screen.** redb can panic or abort on crafted or damaged metadata
//! (the M1 fuzz campaign found both; an abort kills a serving mount). So
//! `mount`, `squeeze`, `import`, `check` and `scrub` first run `chonkfs __preflight`
//! ([`child`]) under [`supervise`]: it opens the image, runs redb's integrity
//! check, a bounded walk and a bounded scan of `fs.recovery`, and (for
//! commands that write) rehearses a writable open, one write and a commit in
//! memory. A crash or timeout there refuses the image before this process has
//! touched it. The child is spawned before this process opens the image, so
//! it never finds the image locked by its own parent.
//!
//! **Read-only probe.** A writable `Store::open` commits (it marks the image
//! open), and closing it again marks it clean: an image a command then
//! refuses would come out changed, and a crashed one would lose its "not
//! closed cleanly" marker. So commands that write first read the image
//! through a read-only open, and the refusals that depend on its contents (no
//! file system, unknown schema, missing features) happen here, before any
//! writable open.

pub(crate) mod child;
mod supervise;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_core::{Volume, VolumeOptions};
use chonkfs_format::FeatureSet;
use chonkfs_meta::Meta;
use chonkfs_registry::PREFLIGHT_TIMEOUT_VAR;
use chonkfs_store::{FileBacking, OpenOptions, Store};

/// Opens `path` read-only through store, metadata and volume, then closes it
/// again, and returns its feature bits. Takes the shared lock, so an image in
/// use elsewhere is refused here; the lock is gone when this returns.
///
/// What only a writable open can hit (unknown read-only-compatible features,
/// writing orphan purges) still fails in the writable open, which refuses
/// those before it writes.
pub(crate) fn probe(path: &Path) -> Result<FeatureSet> {
    open_read_only(path).map(|(_, features)| features)
}

/// Like [`probe`], but hands over the volume, for refusals that depend on
/// its contents. It holds the shared lock until dropped.
pub(crate) fn open_read_only(path: &Path) -> Result<(Volume, FeatureSet)> {
    let store = open_store_read_only(path, 0)?;
    let features = store.features()?;
    let meta = Meta::open(Arc::new(store))?;
    Ok((Volume::open(meta, VolumeOptions::default())?, features))
}

/// The read-only store of `path` at the root `rollback` commits back (0 = the
/// newest), with the shared lock; its errors read as every command's "can't
/// open".
pub(crate) fn open_store_read_only(path: &Path, rollback: usize) -> Result<Store> {
    let backing =
        FileBacking::open(path, false).with_context(|| format!("can't open {}", path.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable: false,
            rollback,
        },
    )
    .with_context(|| format!("can't open {}", path.display()))?;
    Ok(store)
}

/// Opens `path` for writing through store, metadata and volume, for a
/// command that changes an unmounted image. Call [`probe`] or
/// [`open_read_only`] first. Takes the exclusive lock, so a mounted image is
/// refused. A failure after the store opened closes it again, so the refusal
/// doesn't leave the image looking crashed.
pub(crate) fn open_writable(path: &Path, opts: VolumeOptions) -> Result<Volume> {
    let backing = FileBacking::open(path, true)
        .with_context(|| format!("can't open {} for writing", path.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .with_context(|| format!("can't open {}", path.display()))?;
    let store = Arc::new(store);
    let opened = Meta::open(store.clone())
        .map_err(anyhow::Error::from)
        .and_then(|meta| Ok(Volume::open(meta, opts)?));
    if opened.is_err() {
        // Nothing else holds the store now (meta and volume were dropped).
        if let Some(store) = Arc::into_inner(store) {
            let _ = store.close();
        }
    }
    opened
}

/// Preflight deadline without [`PREFLIGHT_TIMEOUT_VAR`]. A preflight
/// normally takes well under a second; the margin is for big images on slow
/// disks.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Largest deadline [`PREFLIGHT_TIMEOUT_VAR`] may ask for, in seconds.
const MAX_TIMEOUT_SECS: u64 = 3600;

/// How long the parent may wait for its preflight child at most: the
/// deadline, plus what [`supervise`] spends ending a child that overran it
/// and collecting both pipes.
pub(crate) fn longest_wait(deadline: Duration) -> Duration {
    deadline + supervise::TERM_GRACE + supervise::KILL_GRACE + 2 * supervise::PIPE_GRACE
}

/// The preflight deadline: [`PREFLIGHT_TIMEOUT_VAR`] if set, else 60 s. A value that
/// isn't a whole number of seconds from 1 to 3600 is an error, not a
/// fallback to the default, so a typo can't silently change the limit.
pub(crate) fn timeout() -> Result<Duration> {
    match std::env::var_os(PREFLIGHT_TIMEOUT_VAR) {
        None => Ok(DEFAULT_TIMEOUT),
        Some(v) => parse_timeout(v.to_str()),
    }
}

/// [`timeout`]'s parser; `None` is a value that isn't UTF-8.
fn parse_timeout(value: Option<&str>) -> Result<Duration> {
    value
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| (1..=MAX_TIMEOUT_SECS).contains(s))
        .map(Duration::from_secs)
        .ok_or_else(|| {
            anyhow!(
                "{PREFLIGHT_TIMEOUT_VAR} must be a whole number of seconds from 1 to {MAX_TIMEOUT_SECS}, \
                 not {:?}",
                value.unwrap_or("(not UTF-8)")
            )
        })
}

/// What the preflight child found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Exit 0: opened, checked and walked (and rehearsed, if asked) cleanly.
    Passed,
    /// Exit 10: redb's integrity check failed; the child's line.
    Damaged(String),
    /// Exit 11: the image can't be opened for an ordinary reason (in use,
    /// unknown features, no file system); the child's line, which is the
    /// error the command itself would give.
    Refused(String),
    /// Any other exit code (101 is a Rust panic) or a signal (an abort);
    /// what it was.
    Crashed(String),
    /// Still running at the deadline, which is given.
    TimedOut(Duration),
}

pub(crate) use supervise::{Ended, describe, run as run_supervised, supervise};

/// Runs the preflight child on the newest root of `image` (with `rehearse`:
/// also the writable rehearsal) under the deadline of [`timeout`].
pub(crate) fn preflight(image: &Path, rehearse: bool) -> Result<Verdict> {
    let flag = rehearse.then(|| "--rehearse".to_owned());
    run_child(image, flag)
}

/// Runs the preflight child on the root of `image` that is `rollback` commits
/// back, read-only, so `check --rollback`, `mount --rollback` and `rollback`
/// screen the root they will read or make the newest. It never rehearses
/// writes: `chonkfs rollback` opens the older root for writing, but through
/// the store alone (no redb, no volume), and `Store::open` is what refuses
/// there.
pub(crate) fn preflight_root(image: &Path, rollback: usize) -> Result<Verdict> {
    run_child(image, Some(format!("--rollback={rollback}")))
}

fn run_child(image: &Path, flag: Option<String>) -> Result<Verdict> {
    let deadline = timeout()?;
    let mut cmd = own_command()?;
    // Errors only: the child must not draw progress or log at the parent's
    // verbosity (its stderr is kept for the debug log alone).
    cmd.arg("-q").arg(child::SUBCOMMAND);
    cmd.args(flag);
    cmd.arg("--").arg(image);
    supervise(cmd, deadline, true)
}

/// A command running this executable, as the background mount's child does.
pub(crate) fn own_command() -> Result<Command> {
    Ok(Command::new(
        std::env::current_exe().context("can't find own executable")?,
    ))
}

/// Runs the preflight child on `image` and turns what it found into a
/// refusal, or `Ok` if the command may go on. `rehearse` is for commands
/// that will open the image writable (writable mount, `squeeze`, `import`).
/// Call it before this process opens the image.
///
/// A failed integrity check refuses a command that writes; a read-only mount
/// goes ahead (plan R1-D4), so data can still be copied out of a damaged
/// image. That is the `Ok(Some(warning))` case: the warning is logged here,
/// and the caller must also get it to the user, which the log alone doesn't
/// do for a background mount.
pub(crate) fn screen(image: &Path, rehearse: bool) -> Result<Option<String>> {
    let outcome = judge(preflight(image, rehearse)?, rehearse)?;
    if let Some(warning) = &outcome {
        tracing::warn!(image = %image.display(), "{warning}");
    }
    Ok(outcome)
}

/// Screens the root of `image` that is `rollback` commits back, like
/// [`screen`] does the newest. With `refuse_damaged`, a failed integrity check
/// refuses (a command that makes the root the newest); without it, it is the
/// `Ok(Some(warning))` of a read-only mount. Call it before this process
/// opens the image.
pub(crate) fn screen_root(
    image: &Path,
    rollback: usize,
    refuse_damaged: bool,
) -> Result<Option<String>> {
    let outcome = judge(preflight_root(image, rollback)?, refuse_damaged)?;
    if let Some(warning) = &outcome {
        tracing::warn!(image = %image.display(), rollback, "{warning}");
    }
    Ok(outcome)
}

/// What a command that `rehearse`s (or not) does with `verdict`: `Err` is the
/// refusal, `Ok(Some(warning))` goes ahead with a warning, `Ok(None)` goes
/// ahead. Pure, so every arm is unit-tested; [`screen`] adds the logging.
fn judge(verdict: Verdict, rehearse: bool) -> Result<Option<String>> {
    match verdict {
        Verdict::Passed => Ok(None),
        Verdict::Damaged(line) if rehearse => Err(anyhow!(line)),
        Verdict::Damaged(line) => Ok(Some(format!("{line}; mounting read-only anyway"))),
        Verdict::Refused(line) => Err(anyhow!(line)),
        Verdict::Crashed(kind) => {
            bail!("image damaged or crafted: its metadata crashed redb ({kind}); not opened")
        }
        Verdict::TimedOut(deadline) => bail!(
            "image damaged or crafted: the preflight check took longer than {} s \
             (set {PREFLIGHT_TIMEOUT_VAR} to allow more); not opened",
            deadline.as_secs()
        ),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    #[test]
    fn the_timeout_variable_takes_whole_seconds_from_1_to_3600() {
        assert_eq!(parse_timeout(Some("5")).unwrap(), Duration::from_secs(5));
        assert_eq!(parse_timeout(Some("1")).unwrap(), Duration::from_secs(1));
        assert_eq!(
            parse_timeout(Some("3600")).unwrap(),
            Duration::from_secs(3600)
        );
        for bad in [
            Some("0"),
            Some("abc"),
            Some("4000"),
            Some(""),
            Some("-1"),
            None,
        ] {
            let e = parse_timeout(bad).unwrap_err().to_string();
            assert!(e.contains(PREFLIGHT_TIMEOUT_VAR), "{bad:?}: {e}");
        }
    }

    #[test]
    fn the_timeout_variable_is_the_one_the_registry_names() {
        assert_eq!(PREFLIGHT_TIMEOUT_VAR, "CHONKFS_PREFLIGHT_TIMEOUT");
        let e = parse_timeout(Some("0")).unwrap_err().to_string();
        assert!(e.starts_with("CHONKFS_PREFLIGHT_TIMEOUT must be"), "{e}");
    }

    fn refusal(verdict: Verdict, rehearse: bool) -> String {
        judge(verdict, rehearse).unwrap_err().to_string()
    }

    #[test]
    fn a_passed_check_goes_ahead_without_a_warning() {
        for rehearse in [true, false] {
            assert_eq!(judge(Verdict::Passed, rehearse).unwrap(), None);
        }
    }

    #[test]
    fn a_damaged_image_refuses_a_command_that_writes() {
        assert_eq!(
            refusal(Verdict::Damaged("integrity check failed".into()), true),
            "integrity check failed"
        );
    }

    #[test]
    fn a_damaged_image_mounts_read_only_with_a_warning() {
        assert_eq!(
            judge(Verdict::Damaged("integrity check failed".into()), false).unwrap(),
            Some("integrity check failed; mounting read-only anyway".to_owned())
        );
    }

    #[test]
    fn an_ordinary_refusal_is_the_childs_line_whatever_rehearse_says() {
        for rehearse in [true, false] {
            assert_eq!(
                refusal(Verdict::Refused("image is in use".into()), rehearse),
                "image is in use"
            );
        }
    }

    #[test]
    fn a_crash_refuses_and_names_how_it_ended() {
        for rehearse in [true, false] {
            assert_eq!(
                refusal(Verdict::Crashed("exit code 101".into()), rehearse),
                "image damaged or crafted: its metadata crashed redb (exit code 101); not opened"
            );
        }
    }

    #[test]
    fn a_timeout_refuses_and_names_the_seconds_and_the_variable() {
        for rehearse in [true, false] {
            assert_eq!(
                refusal(Verdict::TimedOut(Duration::from_secs(30)), rehearse),
                "image damaged or crafted: the preflight check took longer than 30 s \
                 (set CHONKFS_PREFLIGHT_TIMEOUT to allow more); not opened"
            );
        }
    }
}
