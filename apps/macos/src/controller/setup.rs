//! The setup check (D9 rev 1): does the bundled CLI start, and does a mount
//! work on this Mac?
//!
//! At start `chonkfs --version` says whether the CLI is there and links (it
//! fails in dyld without macFUSE, P-LINK). The full check, on request, makes a
//! throwaway image in a private temp folder, mounts it, ejects it and removes
//! the folder: the one way to learn that macFUSE's file-system extension is on.

use std::collections::hash_map::RandomState;
use std::fs::{self, DirBuilder};
use std::hash::{BuildHasher, Hasher};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;

use super::child::{self, Exit};
use super::jobs::{EjectOutcome, MountOutcome, eject_outcome, mount_outcome};
use crate::model::Setup;

/// The trial folder's mode: private, like the App's own files (D47).
const TRIAL_DIR_MODE: u32 = 0o700;
/// The trial folder's name starts with this.
pub(crate) const TRIAL_PREFIX: &str = "chonkfs-trial-";

/// What `chonkfs --version` says about the setup.
pub(crate) fn version_setup(exit: &Exit) -> Setup {
    match exit {
        Exit::SpawnFailed(_) => Setup::CliMissing,
        Exit::Code { code: 0, .. } => Setup::NotChecked,
        Exit::Code { code, said } => Setup::CantStart(
            said.first
                .clone()
                .unwrap_or_else(|| format!("chonkfs exited with status {code}")),
        ),
        Exit::Signal { signal, said } => Setup::CantStart(
            said.first
                .clone()
                .unwrap_or_else(|| format!("chonkfs stopped with signal {signal}")),
        ),
        Exit::NoAnswer => Setup::NoAnswer,
    }
}

/// What the trial needs: where the CLI is, the children's HOME, the folder the
/// trial folder goes in and the bounds of each child.
#[derive(Debug, Clone)]
pub(crate) struct Trial {
    /// The CLI.
    pub cli: PathBuf,
    /// The children's HOME.
    pub home: PathBuf,
    /// The trial folder is made in here.
    pub root: PathBuf,
    /// The bound of `create`.
    pub short: Duration,
    /// The bound of `mount`.
    pub mount: Duration,
    /// The bound of `eject`.
    pub eject: Duration,
}

impl Trial {
    /// The longest the whole trial can take: each child's bound plus the
    /// grace a finished child's reader gets, and the folder calls.
    pub(crate) fn longest(&self) -> Duration {
        self.short * 4 + self.mount + self.eject + Duration::from_secs(3)
    }

    /// Runs the trial on the calling (worker) thread; `abandon` gets every
    /// child that didn't answer, to be reaped later.
    pub(crate) fn run(&self, abandon: &dyn Fn(Child)) -> Setup {
        let dir = self.root.join(format!("{TRIAL_PREFIX}{:016x}", random()));
        if let Err(e) = DirBuilder::new().mode(TRIAL_DIR_MODE).create(&dir) {
            return Setup::TrialFailed(format!("can't create {}: {e}", dir.display()));
        }
        let left = |line: String| {
            Setup::TrialFailed(format!(
                "{line} (the trial's files are left in {})",
                dir.display()
            ))
        };
        let image = dir.join("trial.chonk");
        let mnt = dir.join("mnt");

        match self.child(&["create"], &[&image], self.short, abandon) {
            Exit::Code { code: 0, .. } => {}
            Exit::NoAnswer => return no_answer(&dir),
            other => return left(failure_line(&other)),
        }
        if let Err(e) = DirBuilder::new().mode(TRIAL_DIR_MODE).create(&mnt) {
            return left(format!("can't create {}: {e}", mnt.display()));
        }
        match mount_outcome(&self.child(&["mount"], &[&image, &mnt], self.mount, abandon)) {
            MountOutcome::Mounted => {}
            MountOutcome::NoAnswer => return no_answer(&dir),
            MountOutcome::Refused(line)
            | MountOutcome::Failed(line)
            | MountOutcome::Unconfirmed(line) => return left(line),
        }
        match eject_outcome(&self.child(&["eject"], &[&mnt], self.eject, abandon)) {
            EjectOutcome::Closed => {}
            EjectOutcome::NoAnswer => return no_answer(&dir),
            EjectOutcome::Busy(line) | EjectOutcome::Failed(line) => return left(line),
        }
        // Only now, with the volume ejected, is the folder plain files again.
        if let Err(e) = fs::remove_dir_all(&dir) {
            tracing::warn!(dir = %dir.display(), error = %e, "can't remove the trial folder");
        }
        Setup::Ready
    }

    fn child(
        &self,
        args: &[&str],
        paths: &[&Path],
        bound: Duration,
        abandon: &dyn Fn(Child),
    ) -> Exit {
        let cmd = match child::cli(&self.cli, &self.home, args, paths) {
            Ok(cmd) => cmd,
            Err(why) => return Exit::SpawnFailed(why),
        };
        let ran = child::run(cmd, bound);
        if let Some(c) = ran.abandoned {
            abandon(c);
        }
        ran.exit
    }
}

fn no_answer(dir: &Path) -> Setup {
    tracing::warn!(dir = %dir.display(), "the trial mount didn't answer; its folder is left");
    Setup::NoAnswer
}

/// The line for a failed `create`.
fn failure_line(exit: &Exit) -> String {
    match exit {
        Exit::SpawnFailed(why) => format!("can't run chonkfs: {why}"),
        other => match mount_outcome(other) {
            MountOutcome::Refused(line)
            | MountOutcome::Failed(line)
            | MountOutcome::Unconfirmed(line) => line,
            MountOutcome::Mounted | MountOutcome::NoAnswer => "stopped unexpectedly".into(),
        },
    }
}

/// A random number for the trial folder's name, from the standard library's
/// randomly keyed hasher (no extra crate for one name).
fn random() -> u64 {
    let mut h = RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::child::Said;

    #[test]
    fn version_states() {
        assert_eq!(
            version_setup(&Exit::SpawnFailed("No such file".into())),
            Setup::CliMissing
        );
        assert_eq!(
            version_setup(&Exit::Code {
                code: 0,
                said: Said::default()
            }),
            Setup::NotChecked
        );
        let dyld = Said {
            first: Some("dyld: Library not loaded: libfuse3.4.dylib".into()),
            last: Some("Reason: tried ...".into()),
        };
        assert_eq!(
            version_setup(&Exit::Signal {
                signal: 6,
                said: dyld.clone()
            }),
            Setup::CantStart("dyld: Library not loaded: libfuse3.4.dylib".into())
        );
        assert_eq!(
            version_setup(&Exit::Code {
                code: 1,
                said: Said::default()
            }),
            Setup::CantStart("chonkfs exited with status 1".into())
        );
        assert_eq!(version_setup(&Exit::NoAnswer), Setup::NoAnswer);
    }

    #[test]
    fn two_trial_names_differ() {
        assert_ne!(random(), random());
    }
}
