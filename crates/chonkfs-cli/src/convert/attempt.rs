//! What becomes of the new file of a conversion, whoever ends it: the
//! conversion itself, a failure, or a cancel from another thread.
//!
//! One lock decides between a cancel and the swap. A cancel that gets it first
//! removes the new file and ends the process, wherever the conversion is (a
//! full check has no way to stop early); once the conversion has it
//! ([`Attempt::decide`]), cancels do nothing.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};

use crate::platform;

/// The exit status of a cancelled conversion.
const CANCELLED: i32 = 2;

#[derive(Debug, Default)]
struct State {
    /// The new file, from its creation by this process until it is the image.
    new_file: Option<PathBuf>,
    /// The swap was decided: too late to cancel.
    decided: bool,
    /// What the user should know if nothing comes of it.
    left: Option<String>,
}

impl State {
    /// Removes the new file, if this process made one.
    fn discard(&mut self) {
        if let Some(path) = self.new_file.take()
            && let Err(e) = platform::remove_unfinished(&path)
        {
            crate::ui::ui().warning(format_args!(
                "can't remove the unfinished {}: {e}; delete it yourself",
                path.display()
            ));
        }
    }
}

/// One try at converting an image; dropping it removes an unfinished new file.
#[derive(Debug, Default)]
pub(super) struct Attempt(Arc<Mutex<State>>);

/// Cancels an [`Attempt`] from another thread.
#[derive(Debug, Clone)]
pub(super) struct Canceller {
    state: Arc<Mutex<State>>,
    image: PathBuf,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Attempt {
    /// What cancels this attempt at `image` (named in the message).
    pub(super) fn canceller(&self, image: &Path) -> Canceller {
        Canceller {
            state: self.0.clone(),
            image: image.to_owned(),
        }
    }

    /// Notes what stays behind if nothing comes of the attempt.
    pub(super) fn leaves(&self, what: String) {
        lock(&self.0).left = Some(what);
    }

    /// What [`leaves`](Self::leaves) noted.
    pub(super) fn left(&self) -> Option<String> {
        lock(&self.0).left.clone()
    }

    /// Creates the new file at `path`, which must not exist, open to nobody
    /// who can't open the image `like`.
    pub(super) fn create(&self, path: &Path, like: &Path) -> Result<File> {
        // Held across the creation: a cancel sees either no file or this one.
        let mut state = lock(&self.0);
        let file = platform::create_private(path, like)
            .with_context(|| format!("can't create {}", path.display()))?;
        state.new_file = Some(path.to_owned());
        Ok(file)
    }

    /// The point of no return: from here on cancels are ignored.
    pub(super) fn decide(&self) {
        lock(&self.0).decided = true;
    }

    /// Gives the new file the image's name with `swap`. If that fails, the
    /// image is as it was.
    pub(super) fn swap(&self, swap: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let mut state = lock(&self.0);
        swap()?;
        state.new_file = None;
        Ok(())
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        lock(&self.0).discard();
    }
}

impl Canceller {
    /// Ends the process with the image unchanged and the new file gone, unless
    /// the swap was decided.
    pub(super) fn cancel(&self) {
        // Held to the end, so that the conversion can't go on meanwhile.
        let mut state = lock(&self.state);
        if state.decided {
            return;
        }
        state.discard();
        let left = state
            .left
            .as_ref()
            .map_or_else(String::new, |l| format!("; {l}"));
        crate::ui::ui().last_words(format_args!(
            "chonkfs: cancelled: {} is unchanged{left}",
            self.image.display()
        ));
        std::process::exit(CANCELLED);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::fs;

    use super::*;

    fn files() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("v.chonk");
        fs::write(&image, "old").unwrap();
        let new = dir.path().join("v.chonk.converting");
        (dir, image, new)
    }

    #[test]
    fn an_unfinished_new_file_goes_with_the_attempt() {
        let (_dir, image, new) = files();
        let attempt = Attempt::default();
        drop(attempt.create(&new, &image).unwrap());
        assert!(new.exists());
        drop(attempt);
        assert!(!new.exists());
    }

    #[test]
    fn a_file_somebody_else_made_is_never_removed() {
        let (_dir, image, new) = files();
        fs::write(&new, "mine").unwrap();
        let attempt = Attempt::default();
        assert!(attempt.create(&new, &image).is_err());
        drop(attempt);
        assert_eq!(fs::read(&new).unwrap(), b"mine");
    }

    #[test]
    fn a_failed_swap_removes_the_new_file_and_a_done_one_removes_nothing() {
        let (_dir, image, new) = files();
        let attempt = Attempt::default();
        drop(attempt.create(&new, &image).unwrap());
        attempt.decide();
        assert!(attempt.swap(|| Err(io::Error::other("no"))).is_err());
        drop(attempt);
        assert!(!new.exists() && image.exists());

        let attempt = Attempt::default();
        drop(attempt.create(&new, &image).unwrap());
        attempt.decide();
        // Too late: this must return, not end the test process.
        attempt.canceller(&image).cancel();
        attempt.swap(|| platform::replace(&new, &image)).unwrap();
        // Something new under the old temporary name is not ours.
        fs::write(&new, "later").unwrap();
        drop(attempt);
        assert_eq!(fs::read(&image).unwrap(), b"");
        assert_eq!(fs::read(&new).unwrap(), b"later");
    }
}
