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
//!
//! What is said of an attempt that didn't convert the image ([`Outcome`])
//! follows one rule: "is unchanged" and "the recovery code opens nothing" are
//! said on proof only, and the proof is made first. The image's name is looked
//! up and the new file removed, then the words are chosen from what was seen;
//! whatever was not seen is not claimed. If the image's name leads to the new
//! file (something else moved it there), that is said, with what opens it.
//! Every file that stays is named: the key file, which is made under the same
//! lock ([`Attempt::make_key_file`]), and whatever is left of the new file
//! ([`Remains`]). A name is called unfinished only if it was seen to lead to the
//! new file: the volume as it was can have been moved there.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use chonkfs_registry::convert::{
    CODE_LEFT, CODE_VOID, COMPLETE, KEY_FILE_HINT, MOVED, NEW_ELSEWHERE, NEW_STAYS, NEW_UNSEEN,
    UNCHANGED, UNCLEAR,
};
use chonkfs_store::Backing;

use super::stage::{Stage, reached};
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

    /// Removes the file, and nothing that took its place. Returns what is left
    /// of it.
    fn discard(self) -> Remains {
        let path = shown(&self.path);
        // With no name left it goes with this handle.
        let links = platform::identity_of(&self.file).map(|id| id.links);
        match self.in_place() {
            Ok(true) => {}
            // Somebody took it from its name: it is wherever they put it.
            Ok(false) if matches!(links, Ok(0)) => return Remains::Nothing,
            Ok(false) => return Remains::Elsewhere,
            Err(e) => {
                // Whatever is there may be the volume as it was.
                crate::ui::ui().warning(format_args!(
                    "can't look at {}, where the new volume was made: {e}; it was left alone",
                    path.display()
                ));
                return Remains::Unseen;
            }
        }
        let removed = links.and_then(|links| {
            remove(&self.path, self.file)?;
            Ok(links)
        });
        match removed {
            Ok(1) => Remains::Nothing,
            Ok(_) => {
                crate::ui::ui().warning(format_args!(
                    "the unfinished new volume was given another name meanwhile by something \
                     else, and is still there under it"
                ));
                Remains::Elsewhere
            }
            Err(e) => {
                crate::ui::ui().warning(format_args!(
                    "can't remove the unfinished {}: {e}; delete it yourself",
                    path.display()
                ));
                Remains::InPlace(path)
            }
        }
    }
}

/// What is left of the new file once this process is done with it.
#[derive(Debug)]
enum Remains {
    Nothing,
    /// It has the name it was made with, seen right before its removal failed.
    InPlace(PathBuf),
    /// It may have another name. The one it was made with is gone, or leads to
    /// something else, which can be the volume as it was.
    Elsewhere,
    /// What has the name it was made with can't be told.
    Unseen,
}

impl Remains {
    /// The words for it: none if nothing is left.
    fn words(&self) -> Option<String> {
        match self {
            Self::Nothing => None,
            // Without the folder: an app keeps only the start of the line.
            Self::InPlace(path) => Some(format!(
                "{NEW_STAYS}{}",
                Path::new(path.file_name().unwrap_or(path.as_os_str())).display()
            )),
            Self::Elsewhere => Some(NEW_ELSEWHERE.to_owned()),
            Self::Unseen => Some(NEW_UNSEEN.to_owned()),
        }
    }
}

/// Where a name leads at the end of an attempt.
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
    /// Where `path` leads: to the file `new`, to the volume whose identity
    /// was `old` when it was last held open, or elsewhere. An empty file is
    /// neither: its number proves nothing, and no volume is empty.
    fn of(path: &Path, old: platform::FileId, new: Option<&File>) -> Self {
        let found = look(path).and_then(|there| {
            let file = match there {
                There::Nothing => return Ok(Self::Nowhere),
                There::NoFile => return Ok(Self::Else),
                There::File(file) => file,
            };
            if let Some(new) = new
                && same(new, &file)?
            {
                return Ok(Self::New);
            }
            let old = platform::identity_of(&file)?.id == old && file.metadata()?.len() > 0;
            Ok(if old { Self::Old } else { Self::Else })
        });
        found.unwrap_or_else(Self::Unknown)
    }
}

/// How an attempt ended that didn't convert the image.
#[derive(Debug, Clone)]
pub(super) struct Outcome {
    /// What is true of the image now, and what stays behind.
    pub(super) text: String,
    /// The proof that nothing happened: the image's name was seen to lead to
    /// the volume as it was, and nothing is left of a new one. Only then may
    /// anybody say that the volume is as it was, and that what was made to
    /// open a new one opens nothing.
    pub(super) unchanged: bool,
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
    /// The new file passed its check: it is a whole volume.
    checked: bool,
    /// The swap was decided: too late to cancel.
    decided: bool,
    /// The key file this attempt made, which stays whatever comes of it.
    kept: Option<String>,
    /// A recovery code was shown, which opens the new volume only.
    code_shown: bool,
    /// What opens the new volume, if it is encrypted.
    opened_by: Option<String>,
    /// How it ended without converting the image, once that was settled.
    ended: Option<Outcome>,
}

impl State {
    /// Removes the new file, if this process made one.
    fn discard(&mut self) {
        if let Some(new) = self.new_file.take() {
            new.discard();
        }
    }

    /// Ends an attempt that didn't convert the image, and says what is true
    /// now. Settled once: the first answer stands.
    fn end(&mut self) -> Outcome {
        if let Some(ended) = &self.ended {
            return ended.clone();
        }
        let outcome = self.settle();
        self.ended = Some(outcome.clone());
        outcome
    }

    /// Looks where the image's name leads, removes the new file unless it is
    /// the image by now, and only then chooses the words.
    fn settle(&mut self) -> Outcome {
        let Some(image) = &self.image else {
            // Only a swap lets go of the image, and it leaves its own outcome.
            return Outcome {
                text: format!(
                    "{}{UNCLEAR}: what became of it was not seen",
                    self.named.display()
                ),
                unchanged: false,
            };
        };
        let new = self.new_file.take();
        let file = new.as_ref().map(|new| &new.file);
        // Whether the volume as it was is under the new file's name now.
        let mut renamed = false;
        let image = match platform::identity_of(&image.file) {
            Err(e) => Leads::Unknown(e),
            Ok(old) => {
                renamed = new
                    .as_ref()
                    .is_some_and(|new| matches!(Leads::of(&new.path, old.id, file), Leads::Old));
                Leads::of(&image.path, old.id, file)
            }
        };
        if matches!(image, Leads::New) {
            // Something else made the new file the image: nothing is removed.
            return Outcome {
                text: self.taken_over(),
                unchanged: false,
            };
        }
        let made = new.as_ref().map(|new| shown(&new.path));
        let remains = new.map_or(Remains::Nothing, NewFile::discard);
        match (image, &made) {
            (Leads::Old, _) if !self.altered => Outcome {
                text: self.say(UNCHANGED, &remains),
                unchanged: matches!(remains, Remains::Nothing),
            },
            (_, Some(made)) if renamed => Outcome {
                text: format!(
                    "{}{UNCLEAR}: the volume as it was is called {} now{}",
                    self.named.display(),
                    made.display(),
                    self.left(&remains)
                ),
                unchanged: false,
            },
            _ => Outcome {
                text: self.say(MOVED, &remains),
                unchanged: false,
            },
        }
    }

    /// The image's name, `what` is true of it, and what stays behind.
    fn say(&self, what: &str, remains: &Remains) -> String {
        format!("{}{what}{}", self.named.display(), self.left(remains))
    }

    /// What stays behind when nothing comes of the attempt: what `remains` of the
    /// new file, the key file it made, and a recovery code, which opens nothing
    /// only if nothing remains.
    fn left(&self, remains: &Remains) -> String {
        let mut left = String::new();
        if let Some(words) = remains.words() {
            // Said here too, not only in a warning: `-q` drops those, and an
            // app shows the last line alone.
            left.push_str("; ");
            left.push_str(&words);
        }
        if let Some(kept) = &self.kept {
            left.push_str("; ");
            left.push_str(kept);
        }
        if self.code_shown {
            left.push_str("; ");
            left.push_str(if matches!(remains, Remains::Nothing) {
                CODE_VOID
            } else {
                CODE_LEFT
            });
        }
        left
    }

    /// Says that something else gave the image's name to the new file before
    /// the swap was decided: the new file is the image now, whole only if it
    /// had passed its check, and what was made for it opens it.
    fn taken_over(&self) -> String {
        let when = if self.checked {
            "after it had passed its check"
        } else {
            "before it was checked, so it may be incomplete"
        };
        let keep = self.opened_by.as_ref().map_or_else(String::new, |keys| {
            format!("; keep {keys}, which it opens with")
        });
        format!(
            "{}{UNCLEAR}: something else put the new volume under its name {when}{keep}",
            self.named.display()
        )
    }

    /// Says which file is which after a swap that went half way: the names lead
    /// to `image` and `new`, and none of it is touched. The file to keep and
    /// what opens it come first, and the image is named once: an app keeps
    /// only the start of a long line
    /// ([`LINE_KEPT`](chonkfs_registry::convert::LINE_KEPT)).
    fn half_way(&self, new_path: &Path, image: &Leads, new: &Leads) -> String {
        let new_path = shown(new_path);
        let new_path = new_path.display();
        let opens = self.opened_by.as_ref();
        if let Leads::New = new {
            let with = opens.map_or_else(String::new, |keys| format!(", which opens with {keys}"));
            let image = match image {
                Leads::Old => "the volume's own name still leads to the volume as it was".into(),
                Leads::New => "the volume's own name leads to it too".into(),
                Leads::Else => "something else has the volume's own name now".into(),
                Leads::Nowhere => "nothing has the volume's own name any more".into(),
                Leads::Unknown(e) => {
                    format!("what has the volume's own name can't be looked at ({e})")
                }
            };
            return format!(
                "keep {new_path}{with}{COMPLETE}{image}; give it that name once nothing else has \
                 it"
            );
        }
        let image = match image {
            Leads::Old => "it is still the volume as it was".into(),
            Leads::New => "it is the converted volume".into(),
            Leads::Else => "something else has its name now".into(),
            Leads::Nowhere => "nothing has its name any more".into(),
            Leads::Unknown(e) => format!("it can't be looked at ({e})"),
        };
        let new = match new {
            Leads::Old => format!("the volume as it was is called {new_path} now"),
            Leads::Unknown(e) => {
                format!("where the converted volume was made can't be looked at ({e})")
            }
            Leads::New | Leads::Else | Leads::Nowhere => {
                "the converted volume is not where it was made any more".into()
            }
        };
        let keep = opens.map_or_else(String::new, |keys| {
            format!("; keep {keys}, which it opens with")
        });
        format!(
            "{}{UNCLEAR}: {image}, and {new}{keep}",
            self.named.display()
        )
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
            checked: false,
            decided: false,
            kept: None,
            code_shown: false,
            opened_by: None,
            ended: None,
        })))
    }

    /// What cancels this attempt.
    pub(super) fn canceller(&self) -> Canceller {
        Canceller(self.0.clone())
    }

    /// Makes the key file `path` with `make`, which leaves none if it fails, and
    /// notes that it stays whatever comes of the attempt.
    pub(super) fn make_key_file<T>(
        &self,
        path: &Path,
        make: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        // Held across it: a cancel waits, and then sees either no key file or a
        // finished one that it names.
        let mut state = lock(&self.0);
        let made = make()?;
        state.kept = Some(format!(
            "the key file {} was made and is kept {KEY_FILE_HINT}",
            path.display()
        ));
        Ok(made)
    }

    /// Notes that a recovery code is shown: it opens the new volume only.
    pub(super) fn shows_code(&self) {
        lock(&self.0).code_shown = true;
    }

    /// Notes what opens the new volume.
    pub(super) fn opens_with(&self, keys: String) {
        lock(&self.0).opened_by = Some(keys);
    }

    /// Notes that the new file passed its check.
    pub(super) fn passed_check(&self) {
        lock(&self.0).checked = true;
    }

    /// Ends an attempt that failed: removes the new file where that is safe,
    /// and says what became of the image, looked up and not assumed.
    pub(super) fn end(&self) -> Outcome {
        lock(&self.0).end()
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
    ///   whole volume left, and [`end`](Self::end) says what is where.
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
        let image = Leads::of(&path, old, Some(&new.file));
        let made = Leads::of(&new.path, old, Some(&new.file));
        let outcome = match (&image, &made) {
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
            // Nothing happened, or somebody took the new file away before the
            // rename was tried.
            (Leads::Old, made) if matches!(made, Leads::New) || !tried => {
                let remains = new.discard();
                Outcome {
                    text: state.say(UNCHANGED, &remains),
                    unchanged: matches!(remains, Remains::Nothing),
                }
            }
            _ => Outcome {
                text: state.half_way(&new.path, &image, &made),
                unchanged: false,
            },
        };
        state.ended = Some(outcome);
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
    /// Ends the attempt and the process, unless the swap was decided: the new
    /// file is removed, what became of the image is said on standard error,
    /// and `tell` gets it too. What `tell` returns is held until the process
    /// has ended: the rest of the conversion still runs meanwhile, and must not
    /// say anything after it.
    pub(super) fn cancel<T>(&self, tell: impl FnOnce(&Outcome) -> T) {
        // Held to the end, so that the conversion can't go on meanwhile.
        let mut state = lock(&self.0);
        if state.decided {
            return;
        }
        let outcome = state.end();
        crate::ui::ui().last_words(format_args!("chonkfs: cancelled: {}", outcome.text));
        let _told = tell(&outcome);
        // Only a test waits here; it can't fail in any way that matters now.
        let _ = reached(Stage::Cancelled);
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
        assert_eq!(t.attempt.end().text, "v is unchanged");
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
                assert_eq!(t.attempt.end().text, "v is unchanged");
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
        t.attempt.canceller().cancel(|_| panic!("it was cancelled"));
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
        assert_eq!(t.attempt.end().text, "v is unchanged");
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
        t.attempt.shows_code();
        t.attempt
            .opens_with("the key file k and the recovery code just shown".into());
        assert!(
            t.swap(|_, to| fs::remove_file(to).and(Err(lost_answer())))
                .is_err()
        );
        let Outcome {
            text: said,
            unchanged,
        } = t.attempt.end();
        assert!(!unchanged);
        let (start, rest) = said.split_once(": ").unwrap();
        assert!(start.starts_with("keep "), "{said}");
        assert!(
            start.ends_with(
                "v.chonk.converting, which opens with the key file k and the recovery code just \
                 shown"
            ),
            "{said}"
        );
        assert_eq!(
            rest,
            "it is the converted volume, complete, and nothing has the volume's own name any \
             more; give it that name once nothing else has it"
        );
        assert!(!said.contains("unchanged") && !said.contains("opens nothing"));
        assert_eq!(t.end(), (None, text("new")));

        let t = Try::filled();
        let failed = t.swap(|_, to| {
            fs::remove_file(to)?;
            fs::write(to, "theirs").and(Err(lost_answer()))
        });
        assert!(failed.is_err());
        let said = t.attempt.end().text;
        assert!(
            said.contains("something else has the volume's own name now"),
            "{said}"
        );
        assert_eq!(t.end(), (text("theirs"), text("new")));

        // The new one vanished in the attempt, and the old one is still there:
        // a stale answer looks the same, so it isn't called unchanged.
        let t = Try::filled();
        let failed = t.swap(|from, _| fs::remove_file(from).and(Err(lost_answer())));
        assert!(failed.is_err());
        let Outcome {
            text: said,
            unchanged,
        } = t.attempt.end();
        assert_eq!(
            said,
            "v was not converted as planned: it is still the volume as it was, and the \
             converted volume is not where it was made any more"
        );
        assert!(!unchanged);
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
        let Outcome {
            text: said,
            unchanged,
        } = t.attempt.end();
        assert!(!said.contains("unchanged") && !unchanged, "{said}");

        let t = Try::filled();
        fs::rename(&t.image, &second).unwrap();
        for theirs in [None, Some("theirs")] {
            if let Some(theirs) = theirs {
                fs::write(&t.image, theirs).unwrap();
            }
            assert!(t.attempt.verify_image(false).is_err());
        }
        let Outcome {
            text: said,
            unchanged,
        } = t.attempt.end();
        assert!(said.starts_with("v was not converted, and "), "{said}");
        assert!(!unchanged);
        assert_eq!(t.end(), (text("theirs"), None));
    }

    /// What a failed attempt with a code shown says, and whether it is proof.
    fn ended(t: &Try) -> (String, bool) {
        t.attempt.make_key_file(Path::new("k"), || Ok(())).unwrap();
        t.attempt.shows_code();
        let Outcome { text, unchanged } = t.attempt.end();
        // Proof that nothing happened covers the code too.
        assert!(!unchanged || text.contains(CODE_VOID), "{text}");
        (text, unchanged)
    }

    /// "Unchanged" for the App, and "opens nothing" for anybody, need the
    /// image seen under its name and nothing left of the new file.
    #[test]
    fn nothing_is_called_void_while_the_new_file_may_be_somewhere() {
        let kept = format!("the key file k was made and is kept {KEY_FILE_HINT}");
        let void = format!("v is unchanged; {kept}; {CODE_VOID}");
        let alone = format!("v is unchanged; {NEW_ELSEWHERE}");
        let left = format!("{alone}; {kept}; {CODE_LEFT}");

        // None was made; one was, and is removed.
        assert_eq!(ended(&Try::start()), (void.clone(), true));
        let t = Try::filled();
        assert_eq!(ended(&t), (void, true));
        assert_eq!(t.end(), (text("old"), None));

        // It has a second name, so it is still there.
        let t = Try::filled();
        let second = t.dir.path().join("second");
        fs::hard_link(&t.new, &second).unwrap();
        assert_eq!(ended(&t), (left.clone(), false));
        assert_eq!(Try::read(&second), text("new"));

        // Somebody moved it away.
        let t = Try::filled();
        fs::rename(&t.new, &second).unwrap();
        assert_eq!(ended(&t), (left, false));
        assert_eq!(Try::read(&second), text("new"));

        // With no code there is nothing else that would say it.
        let t = Try::filled();
        fs::rename(&t.new, &second).unwrap();
        let Outcome { text, unchanged } = t.attempt.end();
        assert_eq!(text, alone);
        assert!(!unchanged);

        // Somebody deleted it: nothing false is said, wherever the system
        // can tell that no name is left.
        let t = Try::filled();
        fs::remove_file(&t.new).unwrap();
        assert!(ended(&t).0.starts_with("v is unchanged; "));

        // What was said first stands.
        let t = Try::filled();
        let first = ended(&t);
        fs::remove_file(&t.image).unwrap();
        assert_eq!(ended(&t), first);
    }

    /// The name the new file was made with is called unfinished only if it was
    /// seen to be: the volume as it was may have it.
    #[test]
    fn the_volume_as_it_was_is_never_called_unfinished() {
        // Somebody moves the new file away and the image onto its name.
        let t = Try::filled();
        let moved = t.dir.path().join("moved");
        fs::rename(&t.new, &moved).unwrap();
        fs::rename(&t.image, &t.new).unwrap();
        let (said, unchanged) = ended(&t);
        assert!(!unchanged);
        assert_eq!(
            said,
            format!(
                "v{UNCLEAR}: the volume as it was is called {} now; {NEW_ELSEWHERE}; the key file \
                 k was made and is kept {KEY_FILE_HINT}; {CODE_LEFT}",
                shown(&t.new).display()
            )
        );
        assert_eq!(Try::read(&t.new), text("old"));
        assert_eq!(Try::read(&moved), text("new"));

        // Or gives the image that name as a second one.
        let t = Try::filled();
        fs::rename(&t.new, t.dir.path().join("moved")).unwrap();
        fs::hard_link(&t.image, &t.new).unwrap();
        let (said, unchanged) = ended(&t);
        assert!(!unchanged);
        assert!(
            said.starts_with(&format!("v is unchanged; {NEW_ELSEWHERE}; ")),
            "{said}"
        );
        assert!(!said.contains(".converting"), "{said}");

        // Of the three ends, one names the file.
        let named = |remains: Remains| remains.words().unwrap().contains(".converting");
        assert!(named(Remains::InPlace("/a/v.chonk.converting".into())));
        assert!(!named(Remains::Elsewhere));
        assert!(!named(Remains::Unseen));
        assert!(Remains::Nothing.words().is_none());
    }

    /// The key file is named once it is there, and one that wasn't made isn't.
    #[test]
    fn a_key_file_is_said_to_be_kept_only_if_it_was_made() {
        let t = Try::start();
        let failed = t
            .attempt
            .make_key_file(Path::new("k"), || Err::<(), _>(anyhow::anyhow!("no room")));
        assert!(failed.is_err());
        let Outcome { text, unchanged } = t.attempt.end();
        assert_eq!(text, "v is unchanged");
        assert!(unchanged);
    }

    /// Before the swap is decided somebody moves the new file over the image:
    /// it is the volume now, and the old one has no name.
    #[test]
    fn a_new_file_moved_over_the_image_is_said_to_be_the_volume_now() {
        for checked in [false, true] {
            let t = Try::filled();
            t.attempt
                .opens_with("the key file k and the recovery code just shown".into());
            if checked {
                t.attempt.passed_check();
            }
            fs::rename(&t.new, &t.image).unwrap();
            assert!(t.attempt.verify().is_err());
            let (said, unchanged) = ended(&t);
            let when = if checked {
                "after it had passed its check"
            } else {
                "before it was checked, so it may be incomplete"
            };
            assert_eq!(
                said,
                format!(
                    "v was not converted as planned: something else put the new volume under \
                     its name {when}; keep the key file k and the recovery code just shown, \
                     which it opens with"
                )
            );
            assert!(!unchanged);
            assert_eq!(t.end(), (text("new"), None));
        }

        // With both names it keeps both: it is not this attempt's to remove.
        let t = Try::filled();
        fs::rename(&t.new, &t.image).unwrap();
        fs::hard_link(&t.image, &t.new).unwrap();
        assert!(ended(&t).0.contains("put the new volume under its name"));
        assert_eq!(t.end(), (text("new"), text("new")));
    }

    /// Somebody moves the image onto the new file's name: the old volume is
    /// what that name leads to, and it stays.
    #[test]
    fn an_image_moved_onto_the_new_files_name_is_found_there_and_kept() {
        let t = Try::filled();
        fs::rename(&t.image, &t.new).unwrap();
        let (said, unchanged) = ended(&t);
        let (start, rest) = said.split_once(".converting").unwrap();
        assert!(
            start.starts_with("v was not converted as planned: the volume as it was is called "),
            "{said}"
        );
        assert!(rest.starts_with(" now; the key file k "), "{said}");
        assert!(!unchanged);
        assert_eq!(t.end(), (None, text("old")));
    }

    /// An app keeps the first [`LINE_KEPT`] characters of the line: the file
    /// to keep and what opens it have to be within them.
    #[test]
    fn a_half_way_line_with_long_paths_starts_with_what_must_not_be_lost() {
        use chonkfs_registry::convert::LINE_KEPT;
        let long = |name: &str| format!("/{}/{name}", "d".repeat(200 - 2 - name.len()));
        let (image, key) = (long("v.chonk"), long("v.key"));
        assert_eq!((image.len(), key.len()), (200, 200));
        let made = format!("{image}.converting");
        let attempt = Attempt::new(
            Path::new(&image),
            Path::new(&image),
            tempfile::tempfile().unwrap(),
        );
        let keys = format!("the key file {key} and the recovery code just shown");
        attempt.opens_with(keys.clone());
        let said = lock(&attempt.0).half_way(Path::new(&made), &Leads::Nowhere, &Leads::New);
        let line = format!("chonkfs: {said}: can't put the new volume in its place");
        let kept: String = line.chars().take(LINE_KEPT).collect();
        assert!(
            kept.starts_with(&format!("chonkfs: keep {made}, which opens with {keys}: ")),
            "{kept}"
        );
        // The image is named once, inside the name of the file to keep.
        assert_eq!(said.matches(&image).count(), 1, "{said}");
    }

    /// An image that something else emptied is the same file, and not the
    /// volume as it was.
    #[test]
    fn an_emptied_image_is_not_called_unchanged() {
        let t = Try::filled();
        let emptied = File::options().write(true).truncate(true).open(&t.image);
        drop(emptied.unwrap());
        let Outcome { text, unchanged } = t.attempt.end();
        assert!(text.starts_with("v was not converted, and "), "{text}");
        assert!(!unchanged);
        assert_eq!(t.end(), (Some(String::new()), None));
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
