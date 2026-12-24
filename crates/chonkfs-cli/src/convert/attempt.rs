//! What becomes of the new file of a conversion, whoever ends it: the
//! conversion itself, a failure, or a cancel from another thread.
//!
//! One lock decides between a cancel and the swap. A cancel that gets it first
//! removes the new file and ends the process, wherever the conversion is (a
//! full check has no way to stop early); once the conversion has it
//! ([`Attempt::decide`]), cancels do nothing.
//!
//! The image and the new file are both held open, and names are only ever
//! compared with those two files: whoever may write to the folder can move
//! anything there at any time. So the clean-up removes the new file's name only
//! while it leads to the new file, never empties or writes a file (it may have
//! become the image), and calls the image unchanged only after a look. An error
//! of the swap itself proves nothing either: a server can rename and then lose
//! its answer. Where the two names lead afterwards decides what is said and
//! done ([`Attempt::swap`]).

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use chonkfs_registry::convert::{MOVED, UNCHANGED, UNCLEAR};
use chonkfs_store::Backing;

use crate::platform;

/// The exit status of a cancelled conversion.
const CANCELLED: i32 = 2;

/// `path` as it is shown to people.
pub(super) fn shown(path: &Path) -> PathBuf {
    chonkfs_registry::entry::normalize(path).unwrap_or_else(|_| path.to_owned())
}

/// What is under a name.
enum There {
    Nothing,
    /// A folder, a link, a device.
    NoFile,
    File(File),
}

/// Looks up `path`, following no link. A file is opened: some network file
/// systems answer anything less from what they remember.
fn look(path: &Path) -> io::Result<There> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Ok(There::NoFile),
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(There::Nothing),
        Err(e) => return Err(e),
    }
    match platform::open_itself(path) {
        Ok(file) if file.metadata()?.is_file() => Ok(There::File(file)),
        Ok(_) => Ok(There::NoFile),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(There::Nothing),
        Err(e) => Err(e),
    }
}

/// Whether `a` and `b` are one file, read from both at this moment. `false` for
/// an empty one: on FAT and exFAT a file has no number of its own before its
/// first data, so equal ones prove nothing (and one kept from then is wrong
/// later).
fn same(a: &File, b: &File) -> io::Result<bool> {
    let alike = platform::identity_of(a)?.id == platform::identity_of(b)?.id;
    Ok(alike && a.metadata()?.len() > 0 && b.metadata()?.len() > 0)
}

/// Removes the unfinished new volume `file`, which `path` leads to.
pub(super) fn remove(path: &Path, file: File) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // An access rule taken over from the image can forbid it. The same
            // rule forbids renaming the file, so it is not the image by now,
            // and with one name it is not any other file either.
            if platform::identity_of(&file)?.links == 1 {
                platform::allow_removal(&file)?;
            }
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => {}
        // Gone, or gone already.
        _ => return Ok(()),
    }
    // Some file systems remove only a closed file.
    drop(file);
    fs::remove_file(path)
}

/// The volume as it was found, open since before anything was made.
#[derive(Debug)]
struct Image {
    path: PathBuf,
    file: File,
}

/// The new file as this process made it, open since then.
#[derive(Debug)]
struct NewFile {
    path: PathBuf,
    file: File,
}

impl NewFile {
    /// Whether the path leads to the file this process made.
    fn in_place(&self) -> io::Result<bool> {
        let There::File(there) = look(&self.path)? else {
            return Ok(false);
        };
        if self.file.metadata()?.len() > 0 {
            return same(&self.file, &there);
        }
        // Empty: change something through one, and see it through the other.
        // No file made just now has this time.
        self.file
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))?;
        let (ours, theirs) = (self.file.metadata()?, there.metadata()?);
        Ok(theirs.len() == 0
            && ours.modified()? == theirs.modified()?
            && platform::identity_of(&self.file)?.id == platform::identity_of(&there)?.id)
    }

    /// Fails unless the path leads to the file this process made, and nothing
    /// else does: whoever may write to the folder can put another file there,
    /// or give this one a second name.
    fn verify(&self) -> Result<()> {
        if !self
            .in_place()
            .with_context(|| format!("can't look at {}", self.path.display()))?
        {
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

    /// Removes the file, and nothing that took its place.
    fn discard(self) {
        let removed = self.in_place().and_then(|ours| {
            if !ours {
                return Ok(());
            }
            let links = platform::identity_of(&self.file)?.links;
            remove(&self.path, self.file)?;
            if links > 1 {
                crate::ui::ui().warning(format_args!(
                    "the unfinished new volume was given another name meanwhile by something \
                     else, and is still there under it"
                ));
            }
            Ok(())
        });
        if let Err(e) = removed {
            crate::ui::ui().warning(format_args!(
                "can't remove the unfinished {}: {e}; delete it yourself",
                shown(&self.path).display()
            ));
        }
    }
}

/// Where a name leads after a swap that reported an error.
enum Leads {
    /// To the volume as it was.
    Old,
    /// To the converted volume.
    New,
    /// To something else.
    Else,
    Nowhere,
    Unknown(io::Error),
}

impl Leads {
    /// Where `path` leads: to the file `new`, to the one whose identity was
    /// `old` right before the swap, or elsewhere.
    fn of(path: &Path, old: platform::FileId, new: &File) -> Self {
        let found = look(path).and_then(|there| {
            Ok(match there {
                There::Nothing => Self::Nowhere,
                There::NoFile => Self::Else,
                There::File(file) if same(new, &file)? => Self::New,
                There::File(file) if platform::identity_of(&file)?.id == old => Self::Old,
                There::File(_) => Self::Else,
            })
        });
        found.unwrap_or_else(Self::Unknown)
    }
}

#[derive(Debug)]
struct State {
    /// The image as the user named it.
    named: PathBuf,
    /// The image, until the swap.
    image: Option<Image>,
    /// What was in the image was changed by something else.
    altered: bool,
    /// The new file, from its creation by this process until the swap.
    new_file: Option<NewFile>,
    /// The swap was decided: too late to cancel.
    decided: bool,
    /// What the user should know if nothing comes of it.
    left: Option<String>,
    /// What opens the new volume, if it is encrypted.
    opened_by: Option<String>,
    /// What a failed swap was found to have done.
    ended: Option<String>,
}

impl State {
    /// Removes the new file, if this process made one.
    fn discard(&mut self) {
        if let Some(new) = self.new_file.take() {
            new.discard();
        }
    }

    /// `image` with what is true of it now that nothing comes of the attempt,
    /// and what stays behind.
    fn outcome(&self) -> String {
        if let Some(ended) = &self.ended {
            return ended.clone();
        }
        let unchanged = !self.altered
            && self.image.as_ref().is_some_and(|image| {
                matches!(look(&image.path), Ok(There::File(there))
                    if same(&image.file, &there).unwrap_or(false))
            });
        self.say(if unchanged { UNCHANGED } else { MOVED })
    }

    fn say(&self, what: &str) -> String {
        let left = self
            .left
            .as_ref()
            .map_or_else(String::new, |left| format!("; {left}"));
        format!("{}{what}{left}", self.named.display())
    }

    /// Says which file is which after a swap that went half way: the names lead
    /// to `image` and `new`, and none of it is touched.
    fn half_way(&self, new_path: &Path, image: &Leads, new: &Leads) -> String {
        let named = self.named.display();
        let image = match image {
            Leads::Old => format!("{named} is still the volume as it was"),
            Leads::New => format!("{named} is the converted volume"),
            Leads::Else => format!("{named} is something else now"),
            Leads::Nowhere => format!("nothing is called {named} any more"),
            Leads::Unknown(e) => format!("{named} can't be looked at ({e})"),
        };
        let new_path = shown(new_path);
        let new_path = new_path.display();
        let new = match new {
            Leads::New => format!(
                "the converted volume is complete and is called {new_path}: keep that file, and \
                 give it the volume's name once nothing else has it"
            ),
            Leads::Unknown(e) => format!("{new_path} can't be looked at ({e})"),
            Leads::Old | Leads::Else | Leads::Nowhere => {
                format!("the converted volume is not called {new_path} any more")
            }
        };
        let keep = self.opened_by.as_ref().map_or_else(String::new, |keys| {
            format!("; keep {keys}, which it opens with")
        });
        format!("{named}{UNCLEAR}: {image}, and {new}{keep}")
    }
}

/// One try at converting an image; dropping it removes an unfinished new file.
#[derive(Debug)]
pub(super) struct Attempt(Arc<Mutex<State>>);

/// Cancels an [`Attempt`] from another thread.
#[derive(Debug, Clone)]
pub(super) struct Canceller(Arc<Mutex<State>>);

/// The image that was replaced, still open and locked if the file system could
/// replace it so.
pub(super) type Replaced = Option<(Box<dyn Backing>, File)>;

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Attempt {
    /// An attempt at the volume `file`, found at `path`, which the user named
    /// `named`.
    pub(super) fn new(named: &Path, path: &Path, file: File) -> Self {
        Self(Arc::new(Mutex::new(State {
            named: named.to_owned(),
            image: Some(Image {
                path: path.to_owned(),
                file,
            }),
            altered: false,
            new_file: None,
            decided: false,
            left: None,
            opened_by: None,
            ended: None,
        })))
    }

    /// What cancels this attempt.
    pub(super) fn canceller(&self) -> Canceller {
        Canceller(self.0.clone())
    }

    /// Notes what stays behind if nothing comes of the attempt.
    pub(super) fn leaves(&self, what: String) {
        lock(&self.0).left = Some(what);
    }

    /// What [`leaves`](Self::leaves) noted.
    pub(super) fn left(&self) -> Option<String> {
        lock(&self.0).left.clone()
    }

    /// Notes what opens the new volume.
    pub(super) fn opens_with(&self, keys: String) {
        lock(&self.0).opened_by = Some(keys);
    }

    /// What became of the image, for the message of a failure: looked up, not
    /// assumed.
    pub(super) fn outcome(&self) -> String {
        lock(&self.0).outcome()
    }

    /// Creates the new file at `path`, which must not exist, open to its owner
    /// alone. Everything the conversion does to it goes through the result:
    /// the path may lead elsewhere a moment later.
    pub(super) fn create(&self, path: &Path) -> Result<File> {
        // Held across the creation: a cancel sees either no file or this one.
        let mut state = lock(&self.0);
        let failed = || format!("can't create {}", path.display());
        let file = platform::create_private(path).with_context(failed)?;
        let new = state.new_file.insert(NewFile {
            path: path.to_owned(),
            file,
        });
        new.file.try_clone().with_context(failed)
    }

    /// Fails unless the new file is still under its name, and only there.
    pub(super) fn verify(&self) -> Result<()> {
        lock(&self.0)
            .new_file
            .as_ref()
            .context("there is no new file")?
            .verify()
    }

    /// Fails unless the image still has its name, that name only, and holds
    /// what it held (`altered`: it doesn't).
    pub(super) fn verify_image(&self, altered: bool) -> Result<()> {
        let mut state = lock(&self.0);
        state.altered |= altered;
        let image = state.image.as_ref().context("the image was let go")?;
        let there = look(&image.path)?;
        if altered || !matches!(there, There::File(there) if same(&image.file, &there)?) {
            bail!("it was changed or replaced meanwhile by something else");
        }
        if platform::identity_of(&image.file)?.links != 1 {
            bail!(
                "it was given another name meanwhile by something else, which would keep the \
                 volume as it is now"
            );
        }
        Ok(())
    }

    /// The point of no return: from here on cancels are ignored.
    pub(super) fn decide(&self) {
        lock(&self.0).decided = true;
    }

    /// Gives the new file the image's name with `rename`, if it still is the
    /// file this process made. `held` is the image's lock; it is let go early
    /// only where `only_closed` says that an open file can't be replaced.
    ///
    /// If anything here reports an error, the names tell what happened:
    /// - the image's leads to the new file: it is converted, whoever did it;
    /// - it leads to the old one, and the new file is still where it was made:
    ///   nothing happened, and the new file is removed;
    /// - anything else: nothing is touched, since the new file may be the only
    ///   whole volume left, and [`outcome`](Self::outcome) says what is where.
    pub(super) fn swap(
        &self,
        held: Box<dyn Backing>,
        rename: impl Fn(&Path, &Path) -> io::Result<()>,
        only_closed: impl Fn(&io::Error) -> bool,
    ) -> Result<Replaced> {
        let mut state = lock(&self.0);
        let image = state.image.as_ref().context("the image was let go")?;
        // Read now, as its file may have to be closed.
        let old = platform::identity_of(&image.file)?.id;
        let (Some(new), Some(Image { path, file })) = (state.new_file.take(), state.image.take())
        else {
            bail!("there is no new file");
        };
        let mut held = Some((held, file));
        let mut tried = false;
        let swapped = new.verify().and_then(|()| {
            tried = true;
            Ok(replace_held(
                &mut held,
                || rename(&new.path, &path),
                only_closed,
            )?)
        });
        let Err(e) = swapped else {
            return Ok(held);
        };
        let image = Leads::of(&path, old, &new.file);
        let made = Leads::of(&new.path, old, &new.file);
        state.ended = Some(match (&image, &made) {
            (Leads::New, _) => {
                let also = match made {
                    Leads::New => format!("; it is also called {}", shown(&new.path).display()),
                    _ => String::new(),
                };
                crate::ui::ui().warning(format_args!(
                    "the last step reported an error ({e:#}), but {} is the converted \
                     volume{also}",
                    state.named.display()
                ));
                return Ok(held);
            }
            (Leads::Old, Leads::New) => {
                new.discard();
                state.say(UNCHANGED)
            }
            // Somebody took the new file away before the rename was tried.
            (Leads::Old, _) if !tried => state.say(UNCHANGED),
            _ => state.half_way(&new.path, &image, &made),
        });
        Err(e)
    }
}

/// Runs `rename`, which replaces the file `held` holds open and locked. Where
/// the file system can only replace a closed file, `held` is closed right
/// before a second try.
fn replace_held<T>(
    held: &mut Option<T>,
    rename: impl Fn() -> io::Result<()>,
    only_closed: impl Fn(&io::Error) -> bool,
) -> io::Result<()> {
    match rename() {
        Err(e) if only_closed(&e) => {
            drop(held.take());
            rename()
        }
        other => other,
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        lock(&self.0).discard();
    }
}

impl Canceller {
    /// Ends the process with the new file gone and the image as it was, unless
    /// the swap was decided.
    pub(super) fn cancel(&self) {
        // Held to the end, so that the conversion can't go on meanwhile.
        let mut state = lock(&self.0);
        if state.decided {
            return;
        }
        state.discard();
        crate::ui::ui().last_words(format_args!("chonkfs: cancelled: {}", state.outcome()));
        std::process::exit(CANCELLED);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use chonkfs_store::FileBacking;

    use super::*;

    /// A folder with an image that holds "old", and an attempt at it.
    struct Try {
        dir: tempfile::TempDir,
        image: PathBuf,
        new: PathBuf,
        attempt: Attempt,
    }

    impl Try {
        fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let image = dir.path().join("v.chonk");
            fs::write(&image, "old").unwrap();
            let file = File::options().read(true).write(true).open(&image).unwrap();
            Self {
                new: dir.path().join("v.chonk.converting"),
                attempt: Attempt::new(Path::new("v"), &image, file),
                dir,
                image,
            }
        }

        /// One whose new file is written.
        fn filled() -> Self {
            let t = Self::start();
            t.attempt.create(&t.new).unwrap();
            fs::write(&t.new, "new").unwrap();
            t
        }

        fn swap(&self, rename: impl Fn(&Path, &Path) -> io::Result<()>) -> Result<Replaced> {
            let file = File::options().read(true).write(true).open(&self.image);
            let held = FileBacking::from_file(file.unwrap(), true).unwrap();
            self.attempt.decide();
            self.attempt
                .swap(Box::new(held), rename, platform::replaces_only_closed)
        }

        /// What `path` holds; `None` if nothing is there.
        fn read(path: &Path) -> Option<String> {
            fs::read_to_string(path).ok()
        }

        /// Ends the attempt; what the image and the new file's name hold then.
        fn end(self) -> (Option<String>, Option<String>) {
            let Self {
                dir: _dir,
                image,
                new,
                attempt,
            } = self;
            drop(attempt);
            (Self::read(&image), Self::read(&new))
        }
    }

    fn text(s: &str) -> Option<String> {
        Some(s.to_owned())
    }

    fn lost_answer() -> io::Error {
        io::Error::other("the answer was lost")
    }

    #[test]
    fn an_unfinished_new_file_goes_with_the_attempt() {
        // Empty, and with something in it.
        let t = Try::start();
        drop(t.attempt.create(&t.new).unwrap());
        t.attempt.verify().unwrap();
        assert!(t.new.exists());
        assert_eq!(t.attempt.outcome(), "v is unchanged");
        assert_eq!(t.end(), (text("old"), None));
        assert_eq!(Try::filled().end(), (text("old"), None));
    }

    #[test]
    fn a_file_somebody_else_made_is_never_removed() {
        let t = Try::start();
        fs::write(&t.new, "mine").unwrap();
        assert!(t.attempt.create(&t.new).is_err());
        assert_eq!(t.end(), (text("old"), text("mine")));
    }

    #[test]
    fn a_file_put_in_the_new_ones_place_is_neither_used_nor_removed() {
        // Ours empty or not, theirs empty or not.
        for ours in ["", "ours"] {
            for theirs in ["", "theirs"] {
                let t = Try::start();
                t.attempt.create(&t.new).unwrap();
                fs::write(&t.new, ours).unwrap();
                t.attempt.verify().unwrap();
                let planted = t.dir.path().join("planted");
                fs::write(&planted, theirs).unwrap();
                fs::rename(&planted, &t.new).unwrap();
                let said = t.attempt.verify().unwrap_err().to_string();
                assert!(said.contains("was replaced meanwhile"), "{said}");
                assert!(t.swap(|_, _| panic!("it was swapped in")).is_err());
                assert_eq!(t.attempt.outcome(), "v is unchanged");
                assert_eq!(t.end(), (text("old"), text(theirs)));
            }
        }
    }

    /// Two empty files can have one number on FAT and exFAT; here they never
    /// do, so this looks at how the proof is made.
    #[test]
    fn the_number_of_an_empty_file_proves_nothing() {
        let t = Try::start();
        let ours = t.attempt.create(&t.new).unwrap();
        let there = platform::open_itself(&t.new).unwrap();
        assert!(!same(&ours, &there).unwrap());
        // A change made through one and seen through the other does.
        t.attempt.verify().unwrap();
        let mark = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        assert_eq!(there.metadata().unwrap().modified().unwrap(), mark);
        fs::write(&t.new, "new").unwrap();
        assert!(same(&ours, &there).unwrap());
    }

    #[test]
    fn a_new_file_with_a_second_name_is_not_used_and_never_emptied() {
        let t = Try::filled();
        let second = t.dir.path().join("second");
        fs::hard_link(&t.new, &second).unwrap();
        let said = t.attempt.verify().unwrap_err().to_string();
        assert!(said.contains("another name"), "{said}");
        t.attempt.0.lock().unwrap().discard();
        assert!(!t.new.exists());
        assert_eq!(Try::read(&second), text("new"));
    }

    #[test]
    fn a_new_file_that_is_gone_is_no_error_to_the_clean_up() {
        let t = Try::filled();
        fs::remove_file(&t.new).unwrap();
        assert!(t.attempt.verify().is_err());
        assert_eq!(t.end(), (text("old"), None));
    }

    #[test]
    fn a_done_swap_leaves_everything_alone() {
        let t = Try::filled();
        t.attempt.decide();
        // Too late: this must return, not end the test process.
        t.attempt.canceller().cancel();
        let held = t.swap(platform::replace).unwrap();
        assert!(held.is_some(), "it had to be closed first");
        // Something new under the old temporary name is not ours.
        fs::write(&t.new, "later").unwrap();
        assert_eq!(t.end(), (text("new"), text("later")));
    }

    /// The errors a rename can report, and what the names then say of it.
    #[test]
    fn a_swap_that_fails_before_the_rename_leaves_the_old_volume_alone() {
        let t = Try::filled();
        assert!(t.swap(|_, _| Err(lost_answer())).is_err());
        assert!(!t.new.exists());
        assert_eq!(t.attempt.outcome(), "v is unchanged");
        assert_eq!(t.end(), (text("old"), None));
    }

    #[test]
    fn a_swap_that_worked_and_reports_an_error_is_done() {
        let t = Try::filled();
        t.swap(|from, to| fs::rename(from, to).and(Err(lost_answer())))
            .unwrap();
        assert_eq!(t.end(), (text("new"), None));
    }

    /// Some servers make the new name first and drop the old one after it.
    #[test]
    fn a_new_volume_with_both_names_is_the_image_and_keeps_both() {
        let t = Try::filled();
        t.swap(|from, to| {
            fs::remove_file(to)?;
            fs::hard_link(from, to).and(Err(lost_answer()))
        })
        .unwrap();
        assert_eq!(t.end(), (text("new"), text("new")));
    }

    #[test]
    fn somebody_who_moves_the_new_volume_over_the_image_has_converted_it() {
        let t = Try::filled();
        fs::rename(&t.new, &t.image).unwrap();
        // The lock of the file that was the image is not what is tested.
        t.attempt.decide();
        let other = FileBacking::create(&t.dir.path().join("other")).unwrap();
        t.attempt
            .swap(
                Box::new(other),
                |_, _| panic!("nothing is left to rename"),
                platform::replaces_only_closed,
            )
            .unwrap();
        assert_eq!(t.end(), (text("new"), None));
    }

    /// The new volume may be the only one left, so it stays, whatever has the
    /// image's name.
    #[test]
    fn a_swap_that_went_half_way_touches_nothing_and_says_what_is_where() {
        let t = Try::filled();
        t.attempt.leaves("the code opens nothing".into());
        t.attempt.opens_with("the key file k".into());
        assert!(
            t.swap(|_, to| fs::remove_file(to).and(Err(lost_answer())))
                .is_err()
        );
        let said = t.attempt.outcome();
        for part in [
            "v was not converted as planned: nothing is called v any more",
            "the converted volume is complete and is called ",
            "v.chonk.converting: keep that file",
            "keep the key file k",
        ] {
            assert!(said.contains(part), "no {part:?} in {said}");
        }
        assert!(!said.contains("unchanged") && !said.contains("opens nothing"));
        assert_eq!(t.end(), (None, text("new")));

        let t = Try::filled();
        let failed = t.swap(|_, to| {
            fs::remove_file(to)?;
            fs::write(to, "theirs").and(Err(lost_answer()))
        });
        assert!(failed.is_err());
        let said = t.attempt.outcome();
        assert!(said.contains("v is something else now"), "{said}");
        assert_eq!(t.end(), (text("theirs"), text("new")));

        // The new one vanished in the attempt, and the old one is still there:
        // a stale answer looks the same, so it isn't called unchanged.
        let t = Try::filled();
        let failed = t.swap(|from, _| fs::remove_file(from).and(Err(lost_answer())));
        assert!(failed.is_err());
        let said = t.attempt.outcome();
        assert!(said.contains("v is still the volume as it was"), "{said}");
        assert!(said.contains("is not called "), "{said}");
        assert!(!said.contains("unchanged"), "{said}");
        assert_eq!(t.end(), (text("old"), None));
    }

    #[test]
    fn an_image_that_is_not_the_one_converted_is_not_called_unchanged() {
        let t = Try::filled();
        t.attempt.verify_image(false).unwrap();
        let second = t.dir.path().join("second");
        fs::hard_link(&t.image, &second).unwrap();
        let said = t.attempt.verify_image(false).unwrap_err().to_string();
        assert!(said.contains("another name"), "{said}");
        fs::remove_file(&second).unwrap();

        assert!(t.attempt.verify_image(true).is_err());
        assert!(!t.attempt.outcome().contains("unchanged"));

        let t = Try::filled();
        fs::rename(&t.image, &second).unwrap();
        for theirs in [None, Some("theirs")] {
            if let Some(theirs) = theirs {
                fs::write(&t.image, theirs).unwrap();
            }
            assert!(t.attempt.verify_image(false).is_err());
            let said = t.attempt.outcome();
            assert!(said.starts_with("v was not converted, and "), "{said}");
        }
        assert_eq!(t.end(), (text("theirs"), None));
    }

    #[test]
    fn an_open_file_is_closed_only_where_that_is_needed() {
        let busy = |e: &io::Error| e.kind() == io::ErrorKind::PermissionDenied;

        let mut held = Some(());
        replace_held(&mut held, || Ok(()), busy).unwrap();
        assert!(held.is_some());

        // Refused while open: closed, and tried once more.
        let mut held = Some(());
        let tries = std::cell::Cell::new(0);
        let rename = || {
            tries.set(tries.get() + 1);
            match tries.get() {
                1 => Err(io::ErrorKind::PermissionDenied.into()),
                _ => Ok(()),
            }
        };
        replace_held(&mut held, rename, busy).unwrap();
        assert!(held.is_none());
        assert_eq!(tries.get(), 2);

        // Any other failure is one, with the lock kept.
        let mut held = Some(());
        let rename = || Err(io::ErrorKind::StorageFull.into());
        assert!(replace_held(&mut held, rename, busy).is_err());
        assert!(held.is_some());
    }
}
