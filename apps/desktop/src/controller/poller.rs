//! The poller: what is mounted, read from the CLI's registry (C1).
//!
//! Every `poll` (or sooner, when the controller nudges it after a mount or an
//! eject) it lists the registry and reads each live entry's status file. It
//! reads only files under `<home>/Library/Application Support/chonkfs/`, never
//! a mount point or an image, so it can't hang on a dead mount. It runs on its
//! own thread and only sends what it read to the controller.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_registry::entry::{self, Liveness};
use chonkfs_registry::status;

use super::LettersSource;
use crate::model::Live;
use crate::mountpoint::LettersInUse;

/// One reading of the registry.
#[derive(Debug)]
pub(crate) struct Polled {
    /// When the reading started: a mount or eject that ended before this is
    /// in it.
    pub started: Instant,
    /// The live mounts, or why the registry couldn't be listed.
    pub live: Result<Vec<Live>, String>,
    /// The drive letters in use at the reading; 0 where mount points are
    /// folders.
    pub letters: LettersInUse,
}

/// Starts the poller thread. It sends each reading through `send` and stops
/// when `send` fails or the returned nudge sender is dropped. `letters` is
/// read with each reading where mount points are drive letters.
///
/// # Errors
/// When the thread can't be started.
pub(crate) fn spawn(
    home: &Path,
    trial_root: &Path,
    every: Duration,
    letters: Option<LettersSource>,
    send: impl Fn(Polled) -> bool + Send + 'static,
) -> std::io::Result<Sender<()>> {
    let (nudge_tx, nudge_rx) = mpsc::channel::<()>();
    let dir = entry::dir_in(home);
    let trial_root = trial_root.to_owned();
    thread::Builder::new()
        .name("chonkfs-app-poller".into())
        .spawn(move || {
            // The registry stores normalized images (`/private/var/…` for
            // `/var/…`), so the trial root is compared in both spellings.
            let roots = trial_roots(&trial_root);
            loop {
                let started = Instant::now();
                let live = read(&dir, &roots);
                let letters = letters.as_ref().map_or(0, LettersSource::read);
                if !send(Polled {
                    started,
                    live,
                    letters,
                }) {
                    return;
                }
                match nudge_rx.recv_timeout(every) {
                    Ok(()) => while nudge_rx.try_recv().is_ok() {},
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        })?;
    Ok(nudge_tx)
}

/// The trial root as given and, when it differs, as the registry spells it.
fn trial_roots(root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![root.to_owned()];
    match entry::normalize(root) {
        Ok(n) if n != root => roots.push(n),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "can't normalize the trial folder"),
    }
    roots
}

/// The live entries in the registry `dir` with their status files; entries
/// whose image is under one of `trial_roots` (the setup check's) are left out.
/// A status file that can't be read leaves that entry without one.
pub(crate) fn read(dir: &Path, trial_roots: &[PathBuf]) -> Result<Vec<Live>, String> {
    let entries = entry::list_in(dir).map_err(|e| e.to_string())?;
    Ok(entries
        .into_iter()
        .filter(|(e, liveness)| {
            *liveness == Liveness::Alive && !trial_roots.iter().any(|r| e.image.starts_with(r))
        })
        .map(|(entry, _)| {
            let status = status::read(&entry.status_path_in(dir)).unwrap_or_else(|e| {
                tracing::debug!(error = %e, "status file unreadable");
                None
            });
            Live { entry, status }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use super::*;

    /// Writes a registry entry for this test process and holds its lock, as a
    /// serving daemon does.
    fn register(dir: &Path, id: &str, image: &str) -> File {
        let text = chonkfs_registry::kv::encode(&[
            ("pid", &std::process::id().to_string()),
            ("image", image),
            ("mountpoint", "/Volumes/x"),
            ("uuid", "u"),
        ])
        .expect("encode");
        let path = dir.join(format!("{id}.mount"));
        fs::write(&path, text).expect("write");
        // Unix locks the entry itself; Windows locks the empty `<id>.lock`
        // beside it (the registry's sidecar).
        #[cfg(unix)]
        let file = File::open(&path).expect("open");
        #[cfg(windows)]
        let file = File::create(path.with_extension("lock")).expect("sidecar");
        file.lock().expect("lock");
        file
    }

    #[test]
    fn live_entries_come_with_their_status_and_trial_entries_are_ignored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let _a = register(dir, "1-a", "/i/a.chonk");
        let _t = register(dir, "2-t", "/trial/chonkfs-trial-1/trial.chonk");
        fs::write(dir.join("1-a.status"), "updated=5\nlogical_bytes=9\n").expect("status");
        fs::write(dir.join("2-t.status"), "updated=5\n").expect("status");
        // An entry nobody holds: its daemon is gone.
        fs::write(
            dir.join("3-g.mount"),
            format!(
                "pid={}\nimage=/i/g.chonk\nmountpoint=/m\n",
                std::process::id()
            ),
        )
        .expect("gone");

        let live = read(dir, &[PathBuf::from("/trial")]).expect("read");
        assert_eq!(live.len(), 1, "{live:?}");
        assert_eq!(live[0].entry.image, Path::new("/i/a.chonk"));
        let status = live[0].status.as_ref().expect("status");
        assert_eq!(status.logical_bytes(), Some(9));

        let all = read(dir, &[]).expect("read");
        assert_eq!(all.len(), 2, "without a trial root both live entries show");
    }

    #[test]
    fn a_missing_registry_is_no_mounts_and_a_bad_status_is_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            read(&tmp.path().join("none"), &[])
                .expect("read")
                .is_empty()
        );
        let _a = register(tmp.path(), "1-a", "/i/a.chonk");
        fs::write(tmp.path().join("1-a.status"), [0xff, 0xfe]).expect("status");
        let live = read(tmp.path(), &[]).expect("read");
        assert_eq!(live.len(), 1);
        assert!(live[0].status.is_none());
    }

    #[test]
    fn the_trial_root_is_also_compared_as_the_registry_spells_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("t");
        fs::create_dir(&root).expect("mkdir");
        let roots = trial_roots(&root);
        assert_eq!(roots[0], root);
        let spelled = entry::normalize(&root).expect("normalize");
        assert!(roots.contains(&spelled), "{roots:?}");
    }
}
