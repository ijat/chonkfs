//! The App's part of a lunepack install (M4 D1, D2): the two calls an installed
//! app makes, and where the installer's launcher lives.
//!
//! `lunepack::startup()` runs at every start. It reads local files only (never
//! the network) and does two things: it hands the app the events queued for
//! this version, and, when a new version failed its health check three times,
//! it rolls back, starts the previous version in this one's place and says
//! `Exit`. `lunepack::confirm_healthy()` runs once the tray icon is up: it is
//! what tells lunepack this version works. The App calls neither `check` nor
//! `download` in M4.
//!
//! A run that is not an installed copy (a cargo build, `bundle.sh`'s bundle,
//! the tests) has no update config next to it: lunepack says
//! `NoUpdateConfig`, and everything here goes on silently. Every other
//! failure is logged (the error's own words: lunepack's errors name no URL
//! query, user path or key) and the App goes on, as Luneterm and Whipspot do:
//! an updater that can't read its state is never a reason to leave the user
//! without the App.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use lunepack::{ConfirmOutcome, Error, Installation, StartupAction};

/// What the start-up call decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// Go on starting.
    Continue,
    /// This version was rolled back and the previous one started in its place:
    /// the process ends now, before any window, tray icon or lock.
    Exit,
}

/// What the start-up call found, kept until the log exists: the call runs
/// before the App has a log (a copy that only hands its documents over never
/// opens one), so the words wait in here and [`Started::log`] writes them.
#[derive(Debug)]
pub struct Started {
    /// What the call decided.
    pub next: Next,
    note: Note,
}

#[derive(Debug)]
enum Note {
    Ran { events: usize, pending: bool },
    NotInstalled,
    Failed(String),
}

impl Started {
    /// Writes what the call found to the log: nothing for a run that isn't an
    /// installed copy beyond a debug line, a warning for a failure.
    pub fn log(&self) {
        match &self.note {
            Note::Ran { events, pending } => {
                tracing::info!(events, pending, "install lifecycle: started");
            }
            Note::NotInstalled => {
                tracing::debug!("install lifecycle: not an installed copy");
            }
            Note::Failed(why) => tracing::warn!(%why, "install lifecycle: start-up failed"),
        }
    }
}

/// Runs lunepack's start of the running app with the process's own arguments
/// (a rollback relaunches the previous version with them).
///
/// Blocks for as long as lunepack does: a held install lock is retried for at
/// most 2 s, so call it once, early, on the main thread.
#[must_use]
pub fn startup() -> Started {
    match lunepack::startup() {
        Ok(started) => Started {
            next: next_of(started.action),
            note: Note::Ran {
                events: started.events.len(),
                pending: started.pending,
            },
        },
        Err(Error::NoUpdateConfig) => Started {
            next: Next::Continue,
            note: Note::NotInstalled,
        },
        Err(e) => Started {
            next: Next::Continue,
            note: Note::Failed(e.to_string()),
        },
    }
}

/// Tells lunepack this version works, once per process, on a thread of its
/// own: the call takes the install lock and touches the disk, and the event
/// loop must never wait for it. Later calls do nothing.
pub fn confirm_healthy_once() {
    static CLAIMED: AtomicBool = AtomicBool::new(false);
    if !claim(&CLAIMED) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("lifecycle-confirm".to_owned())
        .spawn(|| match lunepack::confirm_healthy() {
            Ok(outcome) => tracing::info!(
                outcome = outcome_word(outcome),
                "install lifecycle: confirmed"
            ),
            Err(e) => report("health confirm", &e),
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "install lifecycle: can't start the health confirm");
    }
}

/// The launcher stub of this installed copy: the program Start at login
/// registers, so a login starts the installed version of the day and not the
/// version tree this process happens to run from.
///
/// `None` when this isn't an installed copy, when lunepack can't say where the
/// install lives, or when the stub isn't a regular file at the install root.
/// The root comes from lunepack and is never built from a data folder here
/// (RUNTIME.md "Locating the runtime"); the stub carries the entry's own file
/// name.
#[must_use]
pub fn launcher_stub() -> Option<PathBuf> {
    let installation = Installation::from_current_exe().ok()?;
    if !installation.is_installed() {
        return None;
    }
    let root = installation.install_root().ok()?;
    stub_in(&root, &installation.entry_path())
}

/// `root`'s stub for the entry `entry`: `root/<entry's file name>`, when it is
/// a regular file (not a link, not a folder).
fn stub_in(root: &Path, entry: &Path) -> Option<PathBuf> {
    let stub = root.join(entry.file_name()?);
    fs::symlink_metadata(&stub)
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .map(|_| stub)
}

fn next_of(action: StartupAction) -> Next {
    match action {
        StartupAction::Continue => Next::Continue,
        StartupAction::Exit => Next::Exit,
    }
}

/// Logs a failure of the health confirm; a run with no install is not one.
fn report(what: &str, error: &Error) {
    if matches!(error, Error::NoUpdateConfig) {
        tracing::debug!(what, "install lifecycle: not an installed copy");
    } else {
        tracing::warn!(what, %error, "install lifecycle");
    }
}

fn outcome_word(outcome: ConfirmOutcome) -> &'static str {
    match outcome {
        ConfirmOutcome::Confirmed => "confirmed",
        _ => "nothing pending",
    }
}

/// True once per flag: the first caller takes it.
fn claim(flag: &AtomicBool) -> bool {
    !flag.swap(true, Ordering::AcqRel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_that_is_not_installed_continues() {
        // The test binary has no `lunepack-update.json` above it.
        let started = startup();
        assert_eq!(started.next, Next::Continue);
        assert!(matches!(started.note, Note::NotInstalled), "{started:?}");
        assert_eq!(launcher_stub(), None);
    }

    #[test]
    fn a_rollback_ends_the_process_and_every_other_action_goes_on() {
        assert_eq!(next_of(StartupAction::Exit), Next::Exit);
        assert_eq!(next_of(StartupAction::Continue), Next::Continue);
    }

    #[test]
    fn the_confirm_is_claimed_once() {
        let flag = AtomicBool::new(false);
        assert!(claim(&flag));
        assert!(!claim(&flag));
        assert!(!claim(&flag));
    }

    #[test]
    fn the_stub_is_the_regular_file_with_the_entrys_name_at_the_root() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let entry = root.join("app").join("0.4.0").join("chonkfs-app.exe");
        assert_eq!(stub_in(root, &entry), None, "no stub yet");

        fs::write(root.join("chonkfs-app.exe"), b"MZ").expect("write stub");
        assert_eq!(stub_in(root, &entry), Some(root.join("chonkfs-app.exe")));

        // Another file name is not this entry's stub.
        let other = root.join("app").join("0.4.0").join("other.exe");
        assert_eq!(stub_in(root, &other), None);
    }

    #[test]
    fn a_folder_at_the_stubs_place_is_not_a_stub() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        fs::create_dir(root.join("chonkfs-app.exe")).expect("folder");
        let entry = root.join("app").join("0.4.0").join("chonkfs-app.exe");
        assert_eq!(stub_in(root, &entry), None);
    }

    // only-on: windows: a symlink needs a privilege or developer mode there
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_stubs_place_is_not_a_stub() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        let real = root.join("real.exe");
        fs::write(&real, b"MZ").expect("write");
        std::os::unix::fs::symlink(&real, root.join("chonkfs-app.exe")).expect("link");
        let entry = root.join("app").join("0.4.0").join("chonkfs-app.exe");
        assert_eq!(stub_in(root, &entry), None);
    }

    #[test]
    fn the_outcome_words_are_fixed() {
        assert_eq!(outcome_word(ConfirmOutcome::Confirmed), "confirmed");
        assert_eq!(
            outcome_word(ConfirmOutcome::NothingPending),
            "nothing pending"
        );
    }
}
