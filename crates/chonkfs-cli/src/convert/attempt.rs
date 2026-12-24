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

use anyhow::{Context, Result, bail};

use crate::platform;

/// The exit status of a cancelled conversion.
const CANCELLED: i32 = 2;

/// The new file as this process made it.
#[derive(Debug)]
struct NewFile {
    path: PathBuf,
    /// Kept open, so that no other file can get its identity.
    file: File,
    id: platform::FileId,
}

impl NewFile {
    /// Whether the path still leads to the file this process made.
    fn in_place(&self) -> io::Result<bool> {
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(platform::identity(&self.path, &meta)?.id == self.id)
    }

    /// Fails unless the path leads to the file this process made, and nothing
    /// else does: whoever may write to the folder can put another file there,
    /// or give this one a second name.
    fn verify(&self) -> Result<()> {
        if !self.in_place()? {
            bail!(
                "{} was replaced meanwhile by something else, which is left as it is",
                self.path.display()
            );
        }
        let links = platform::identity_of(&self.file)?.links;
        if links != 1 {
            bail!(
                "{} was given another name meanwhile by something else",
                self.path.display()
            );
        }
        Ok(())
    }

    /// Removes the file, and nothing that took its place. Emptied first, so
    /// that no other name it may have keeps a plain volume.
    fn remove(self) -> io::Result<()> {
        let _ = self.file.set_len(0);
        if !self.in_place()? {
            return Ok(());
        }
        let Self { path, file, .. } = self;
        // Some file systems remove only a closed file.
        drop(file);
        platform::remove_unfinished(&path)
    }
}

#[derive(Debug, Default)]
struct State {
    /// The new file, from its creation by this process until it is the image.
    new_file: Option<NewFile>,
    /// The swap was decided: too late to cancel.
    decided: bool,
    /// What the user should know if nothing comes of it.
    left: Option<String>,
}

impl State {
    /// Removes the new file, if this process made one.
    fn discard(&mut self) {
        let Some(new) = self.new_file.take() else {
            return;
        };
        let path = new.path.clone();
        if let Err(e) = new.remove() {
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

    /// Creates the new file at `path`, which must not exist, open to its owner
    /// alone. Everything the conversion does to it goes through the result:
    /// the path may lead elsewhere a moment later.
    pub(super) fn create(&self, path: &Path) -> Result<File> {
        // Held across the creation: a cancel sees either no file or this one.
        let mut state = lock(&self.0);
        let failed = || format!("can't create {}", path.display());
        let file = platform::create_private(path).with_context(failed)?;
        let own = platform::identity_of(&file).and_then(|i| Ok((i.id, file.try_clone()?)));
        let (id, ours) = own
            .inspect_err(|_| {
                // This call made it.
                let _ = platform::remove_unfinished(path);
            })
            .with_context(failed)?;
        state.new_file = Some(NewFile {
            path: path.to_owned(),
            file: ours,
            id,
        });
        Ok(file)
    }

    /// Fails unless the new file is still under its name, and only there.
    pub(super) fn verify(&self) -> Result<()> {
        lock(&self.0)
            .new_file
            .as_ref()
            .context("there is no new file")?
            .verify()
    }

    /// The point of no return: from here on cancels are ignored.
    pub(super) fn decide(&self) {
        lock(&self.0).decided = true;
    }

    /// Gives the new file the image's name with `swap`, if it still is the file
    /// this process made. If that fails, the image is as it was.
    pub(super) fn swap(&self, swap: impl FnOnce() -> io::Result<()>) -> Result<()> {
        let mut state = lock(&self.0);
        state
            .new_file
            .as_ref()
            .context("there is no new file")?
            .verify()?;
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
#[allow(clippy::unwrap_used, clippy::panic)]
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
        drop(attempt.create(&new).unwrap());
        assert!(new.exists() && image.exists());
        drop(attempt);
        assert!(!new.exists());
    }

    #[test]
    fn a_file_somebody_else_made_is_never_removed() {
        let (_dir, _image, new) = files();
        fs::write(&new, "mine").unwrap();
        let attempt = Attempt::default();
        assert!(attempt.create(&new).is_err());
        drop(attempt);
        assert_eq!(fs::read(&new).unwrap(), b"mine");
    }

    #[test]
    fn a_file_put_in_the_new_ones_place_is_neither_used_nor_removed() {
        let (dir, image, new) = files();
        let theirs = dir.path().join("theirs");
        fs::write(&theirs, "theirs").unwrap();
        let attempt = Attempt::default();
        let _file = attempt.create(&new).unwrap();
        attempt.verify().unwrap();
        fs::rename(&theirs, &new).unwrap();
        let said = attempt.verify().unwrap_err().to_string();
        assert!(said.contains("was replaced meanwhile"), "{said}");
        attempt.decide();
        let swapped = attempt.swap(|| panic!("it was swapped in"));
        assert!(swapped.is_err());
        drop(attempt);
        assert_eq!(fs::read(&new).unwrap(), b"theirs");
        assert_eq!(fs::read(&image).unwrap(), b"old");
    }

    #[test]
    fn a_new_file_with_a_second_name_is_not_used_and_one_that_is_gone_is_no_error() {
        let (dir, _image, new) = files();
        let attempt = Attempt::default();
        let _file = attempt.create(&new).unwrap();
        fs::hard_link(&new, dir.path().join("second")).unwrap();
        let said = attempt.verify().unwrap_err().to_string();
        assert!(said.contains("another name"), "{said}");
        fs::write(&new, "plain").unwrap();
        drop(attempt);
        assert!(!new.exists());
        assert_eq!(fs::read(dir.path().join("second")).unwrap(), b"");

        let attempt = Attempt::default();
        let _file = attempt.create(&new).unwrap();
        fs::remove_file(&new).unwrap();
        assert!(attempt.verify().is_err());
    }

    #[test]
    fn a_failed_swap_removes_the_new_file_and_a_done_one_removes_nothing() {
        let (_dir, image, new) = files();
        let attempt = Attempt::default();
        drop(attempt.create(&new).unwrap());
        attempt.decide();
        assert!(attempt.swap(|| Err(io::Error::other("no"))).is_err());
        drop(attempt);
        assert!(!new.exists() && image.exists());

        let attempt = Attempt::default();
        drop(attempt.create(&new).unwrap());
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
