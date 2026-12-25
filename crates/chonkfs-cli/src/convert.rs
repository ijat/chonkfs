//! `chonkfs encrypt` and `chonkfs decrypt`: a volume with other keys, or none,
//! under the name it had.
//!
//! The image may be its owner's only copy, so nothing writes to it. The whole
//! volume is copied into `<image>.converting` beside it, that file is checked
//! in full and made durable, and one rename puts it in the image's place. A
//! crash or power cut before the rename leaves the old volume (and a
//! `.converting` file, which the next run removes if its copying was never
//! finished, and otherwise names), one after it the new volume. The
//! image is locked from before the first refusal is decided until the rename
//! is durable, so no mount can write to a volume that is about to be replaced.
//! Everything read from it, its access rules too, is read from that open file:
//! whoever may write to the folder can put another file under its name.
//!
//! Until the rename is decided a conversion can be cancelled ([`attempt`]):
//! by Ctrl-C, or in machine mode by the line `stop` or the end of standard
//! input.
//!
//! Machine mode (`--machine`, for the App) prints only these lines on standard
//! output: `key-file` once a key file was made, `recovery-code <code>` if one
//! was made, `ready`, `progress <done> <total>` as it goes, and at the end
//! `done` once the image is the new volume. After `ready` it waits for the line
//! `go` on standard input, and makes nothing but the key file before it.
//! Failures are told on standard error and by the exit status, as always. A
//! conversion that fails or is cancelled ends with the line `unchanged` if, and
//! only if, the image was then seen to be the volume as it was and nothing is
//! left of a new one (`chonkfs_registry::convert`); nothing follows that line
//! but itself. With neither `done` nor `unchanged`, the App knows nothing of the
//! image and has to look. An encryption refused because the volume is encrypted
//! already says `already-encrypted`.

mod attempt;
mod stage;

use std::fs::{self, File};
use std::io::{self, StdoutLock, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_core::{CoreError, Progress, ProgressState, convert, create_target, estimate};
use chonkfs_crypt::{KeyFile, NewKeys, RecoveryCode, Unlock};
use chonkfs_format::{HeaderSlot, VolumeState};
use chonkfs_meta::{Meta, WALK_CACHE_BYTES};
use chonkfs_registry::convert::{
    ALREADY_ENCRYPTED_LINE, KEY_FILE_LINE, NEW_SUFFIX, UNCHANGED_LINE,
};
use chonkfs_store::{FileBacking, OpenOptions, PublicHeader, StoreError, read_header_copies};

use self::attempt::{Attempt, Canceller, Outcome};
use self::stage::{Stage, reached, renaming};
use crate::mount::QUARANTINE;
use crate::preflight::{self, Headers};
use crate::saved::{Saved, saved_slots};
use crate::unlock::{self as unlocking, Look, UnlockArgs, Wiped};
use crate::{key, platform, ui};

/// How often machine mode looks for progress to print.
const PROGRESS_EVERY: Duration = Duration::from_millis(200);
/// Problems of a new file that are listed; the rest is counted.
const MAX_PROBLEMS: usize = 5;

/// The key file an encrypted volume gets.
#[derive(Debug, Clone, clap::Args)]
#[group(required = true, multiple = false)]
pub(crate) struct KeyArgs {
    /// Make the volume's key file here (the path must not exist). Keep it
    /// apart from the image
    #[arg(long, value_name = "PATH")]
    new_key_file: Option<PathBuf>,
    /// Use a key file chonkfs made before, so that one file opens several
    /// volumes
    #[arg(long, value_name = "PATH")]
    use_key_file: Option<PathBuf>,
}

/// The header copies of an image as they were read.
type Copies = Vec<(HeaderSlot, Vec<u8>)>;

/// `chonkfs encrypt IMAGE`.
pub(crate) fn encrypt(
    image: &Path,
    key: &KeyArgs,
    recovery_code: bool,
    save_key: bool,
    machine: bool,
) -> Result<u8> {
    let copies = header_copies(image)?;
    match unlocking::look_at(&UnlockArgs::default(), image, &copies)? {
        Look::Plain => {}
        Look::Unreadable(why) => bail!(why),
        Look::Locked(_) | Look::Open { .. } => {
            if machine {
                let _ = say(&[ALREADY_ENCRYPTED_LINE.as_bytes()]);
            }
            bail!(
                "{} is already encrypted; `chonkfs key` changes what opens it, and to give it a \
                 new master key decrypt it, then encrypt it again",
                image.display()
            )
        }
    }
    // Before anything is created, so that a refusal leaves nothing behind.
    let saved = save_key
        .then(|| {
            let saved = Saved::open(None);
            key::check_can_save(&saved).map(|()| saved)
        })
        .transpose()?;
    let key_file = match (&key.new_key_file, &key.use_key_file) {
        (Some(path), _) => NewKeyFile::Make(path.clone()),
        (None, Some(path)) => NewKeyFile::Has(path.clone(), unlocking::read_key_file(path)?),
        // clap wants one of them.
        (None, None) => bail!("give --new-key-file PATH or --use-key-file PATH"),
    };
    let key_path = match &key_file {
        NewKeyFile::Make(path) | NewKeyFile::Has(path, _) => path.clone(),
    };
    let wanted = Wanted::Encrypted {
        key_file,
        recovery_code,
    };
    let code = run(Source::open(image, copies, None)?, wanted, machine)?;
    if let Some(saved) = saved {
        key::save_new_volume(&saved, image, &key_path);
    }
    Ok(code)
}

/// `chonkfs decrypt IMAGE`.
pub(crate) fn decrypt(image: &Path, args: &UnlockArgs, machine: bool) -> Result<u8> {
    let copies = header_copies(image)?;
    let (way, header) = match unlocking::look_at(args, image, &copies)? {
        Look::Open { way, header, .. } => (way, header),
        Look::Locked(header) => (unlocking::from_saved(args, image, &header)?, header),
        Look::Plain => bail!("{} is not encrypted", image.display()),
        Look::Unreadable(why) => bail!(why),
    };
    let volume = header.header().image_uuid;
    let code = run(
        Source::open(image, copies, Some(&way))?,
        Wanted::Plain,
        machine,
    )?;
    // Nothing opens the volume now, so nothing needs to be kept for it.
    key::forget_items(args.prompt_window, &volume, &saved_slots(header.slots()));
    Ok(code)
}

/// Reads the header of `image` in the supervised child: nothing in this
/// process touches the image before that answered.
fn header_copies(image: &Path) -> Result<Copies> {
    match preflight::read_headers(image)? {
        Headers::Copies(copies) => Ok(copies),
        Headers::Refused(why) => bail!(why),
    }
}

/// The key file of a volume to be encrypted.
enum NewKeyFile {
    /// To be made here.
    Make(PathBuf),
    /// Exists, and holds this key.
    Has(PathBuf, KeyFile),
}

/// What the volume is to become.
enum Wanted {
    Encrypted {
        key_file: NewKeyFile,
        recovery_code: bool,
    },
    Plain,
}

impl Wanted {
    fn verb(&self) -> &'static str {
        match self {
            Self::Encrypted { .. } => "encrypt",
            Self::Plain => "decrypt",
        }
    }
}

/// The image to convert, locked and open for reading. Everything that can be
/// refused has been.
struct Source {
    /// As the user named it.
    image: PathBuf,
    /// The file itself, symlinks resolved: what is replaced.
    path: PathBuf,
    /// Where the new file is made.
    temporary: PathBuf,
    copies: Copies,
    /// The open image: what its name leads to can change.
    file: File,
    uuid: [u8; 16],
    /// Holds the exclusive lock, though it only reads.
    meta: Meta,
}

impl Source {
    /// Screens, locks and opens `image`, whose header was read as `copies`,
    /// and refuses what can't be converted. Creates nothing; removes what an
    /// interrupted conversion of this very volume left.
    fn open(image: &Path, copies: Copies, way: Option<&Unlock>) -> Result<Self> {
        preflight::screen_root(image, 0, true, way)?;
        let path = image
            .canonicalize()
            .with_context(|| format!("can't open {}", image.display()))?;
        // Writable for the lock alone: exclusive, so a mounted image (or one
        // another command has open) is refused, and stays out until the end.
        let (file, backing) = open_locked(&path)
            .with_context(|| format!("can't open {} for writing", image.display()))?;
        if read_header_copies(&backing)? != copies {
            bail!(
                "{} changed while it was being looked at; try again",
                image.display()
            );
        }
        if !file.metadata()?.is_file() {
            bail!("{} is not a regular file", image.display());
        }
        let links = platform::identity_of(&file)?.links;
        if links > 1 {
            bail!(
                "{} has {} names (hard links), and only this one would be converted: the \
                 others would keep the volume as it is now; remove them first",
                image.display(),
                links
            );
        }
        if let Some(why) = platform::not_the_callers(&path, &file)
            .with_context(|| format!("can't tell who owns {}", image.display()))?
        {
            bail!("{} {why}", image.display());
        }
        let folder = path.parent().context("the image is in no folder")?;
        platform::folder_writable(folder).with_context(|| {
            format!(
                "can't write to the folder of {}, where the converted volume is made",
                image.display()
            )
        })?;
        let (store, _) = preflight::open_store(
            backing,
            OpenOptions {
                writable: false,
                rollback: 0,
            },
            way,
        )
        .with_context(|| format!("can't open {}", image.display()))?;
        let uuid = store.header()?.image_uuid;
        let encrypted = store.keys().is_some();
        let meta = Meta::open_with_cache(Arc::new(store), WALK_CACHE_BYTES)?;

        let temporary = with_suffix(&path);
        remove_leftover(&temporary, &uuid, !encrypted)?;
        let needed = estimate(&meta)?;
        if let Some(space) = meta.store().host_space()? {
            enough_space(needed, space.avail)?;
        }
        Ok(Self {
            image: image.to_owned(),
            path,
            temporary,
            copies,
            file,
            uuid,
            meta,
        })
    }
}

/// Opens the volume at `path` for reading and writing, and locks it. The lock
/// goes with the last handle to the open file.
fn open_locked(path: &Path) -> Result<(File, FileBacking), StoreError> {
    let file = File::options().read(true).write(true).open(path)?;
    let backing = FileBacking::from_file(file.try_clone()?, true)?;
    Ok((file, backing))
}

/// `<path>.converting`.
fn with_suffix(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(NEW_SUFFIX);
    PathBuf::from(name)
}

fn enough_space(needed: u64, free: u64) -> Result<()> {
    if free < needed {
        bail!(
            "not enough free space: the converted volume is made beside the old one and takes \
             at most {}, and {} are free",
            ui::bytes(needed),
            ui::bytes(free)
        );
    }
    Ok(())
}

/// Removes the unfinished new file of an interrupted conversion of the volume
/// `uuid`, which would have become `encrypted` or not. Anything else at `path`
/// ends the command. The volume as it was has the same id, and somebody may
/// have moved it, or a copy of it, there; and a new file is closed as soon as
/// everything is copied, so one that was closed is a whole volume, which may be
/// the only one with the latest files.
fn remove_leftover(path: &Path, uuid: &[u8; 16], encrypted: bool) -> Result<()> {
    let shown = attempt::shown(path);
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("can't look at {}", shown.display())),
        Ok(meta) if !meta.is_file() => bail!("{} is in the way", shown.display()),
        Ok(_) => {}
    }
    let ours = open_locked(path).and_then(|(file, backing)| {
        let header = PublicHeader::from_copies(&read_header_copies(&backing)?)?;
        let same_volume = header.header().image_uuid == *uuid;
        let unfinished =
            header.is_encrypted() == encrypted && header.header().state == VolumeState::Open;
        Ok((file, same_volume, unfinished))
    });
    let why = match ours {
        // `file` holds the lock until the file is gone.
        Ok((file, true, true)) => {
            attempt::remove(path, file)
                .with_context(|| format!("can't remove the unfinished {}", shown.display()))?;
            crate::step!(
                "removed {}, left by an interrupted conversion",
                shown.display()
            );
            return Ok(());
        }
        Ok((_, true, false)) => " (it may be a whole copy of it, even a newer one)",
        Ok((_, false, _)) => " (it is another volume)",
        Err(StoreError::Locked) => " (it is in use)",
        Err(e) => {
            // About its header, which says nothing to somebody who is only to
            // decide what to do with the file.
            tracing::warn!(path = %shown.display(), %e, "not a volume");
            ""
        }
    };
    bail!(
        "{} is in the way, and can't be told to be an unfinished conversion of this \
         volume{why}; give it another name, then run this again, and look at what is in it \
         before you delete it",
        shown.display()
    )
}

/// What opens the volume once it is encrypted, as its owner has it.
struct NewWays {
    key_file: PathBuf,
    /// The recovery code as text.
    code: Option<Wiped>,
}

impl NewWays {
    /// The ways in, taken from where their owner has them: the key file is
    /// read back from the disk.
    fn read_back(&self) -> Result<Vec<Unlock>> {
        let mut ways = vec![Unlock::KeyFile(unlocking::read_key_file(&self.key_file)?)];
        if let Some(code) = &self.code {
            ways.push(Unlock::RecoveryCode(RecoveryCode::parse(code)?));
        }
        Ok(ways)
    }
}

/// Converts `source` and says what came of it.
fn run(source: Source, wanted: Wanted, machine: bool) -> Result<u8> {
    let attempt = Attempt::new(&source.image, &source.path, source.file.try_clone()?);
    let front = Front::start(machine, attempt.canceller())?;
    let image = source.image.clone();
    let verb = wanted.verb();
    // Before anything is made, so that it can still be stopped.
    let nfs4 = matches!(platform::keeps_nfs4_lists(&source.path), Ok(true));
    if let Some(warning) = server_list_warning(nfs4, &image) {
        ui::ui().warning(format_args!("{warning}"));
    }
    let new = match carry_out(source, wanted, &attempt, &front) {
        Ok(new) => new,
        Err(e) => {
            // The clean-up and the look first: the words follow what was seen.
            let outcome = attempt.end();
            drop(tell(machine, &outcome));
            return Err(e.context(outcome.text));
        }
    };
    front.finished(&image, verb, new.as_ref())?;
    Ok(0)
}

/// What to tell before the volume `image` is converted if its file system keeps
/// NFSv4 access lists. There the new file can't be made without what its folder
/// hands down, and the server may write the copied list anew when the
/// permission bits are set.
fn server_list_warning(nfs4: bool, image: &Path) -> Option<String> {
    nfs4.then(|| {
        format!(
            "{} is on a file system with NFSv4 access lists: others whom the folder's list lets \
             in may be able to read the new volume while it is made, and an entry that denies \
             somebody access may be lost; check the volume's access list afterwards, or convert \
             it on a local disk",
            image.display()
        )
    })
}

/// Tells the App of a conversion that ended without converting the image: the
/// line `unchanged` if that is proven, and nothing otherwise. Nobody else writes
/// to standard output while the caller keeps what it returns.
fn tell(machine: bool, outcome: &Outcome) -> Option<StdoutLock<'static>> {
    let mut out = machine.then(|| io::stdout().lock())?;
    if outcome.unchanged {
        // An App that is gone needs no answer.
        let _ = write_line(&mut out, &[UNCHANGED_LINE.as_bytes()]);
    }
    Some(out)
}

/// The conversion itself. After an error [`Attempt::end`] says what the image
/// is; once it is replaced nothing is an error any more.
fn carry_out(
    source: Source,
    wanted: Wanted,
    attempt: &Attempt,
    front: &Front,
) -> Result<Option<NewWays>> {
    let verb = wanted.verb();
    let (keys, new) = match wanted {
        Wanted::Plain => (None, None),
        Wanted::Encrypted {
            key_file,
            recovery_code,
        } => {
            let (keys, new) = make_keys(&source.image, key_file, recovery_code, attempt, front)?;
            (Some(keys), Some(new))
        }
    };
    reached(Stage::Keyed)?;
    front.ready(new.as_ref().and_then(|n| n.code.as_ref()), attempt)?;

    let encrypted = keys.is_some();
    // From here on the new file is this handle. Its path is looked at only to
    // see that it still leads there: whoever may write to the folder can put
    // another file under the name, to be given the plain volume.
    let file = attempt.create(&source.temporary)?;
    reached(Stage::Created)?;
    attempt.verify()?;
    fill(&source, &file, keys, front, verb)?;
    reached(Stage::Copied)?;
    let ways = new
        .as_ref()
        .map_or_else(|| Ok(Vec::new()), NewWays::read_back)?;
    attempt.verify()?;
    check(&source, &file, encrypted, &ways, front)?;
    attempt.passed_check();
    reached(Stage::Checked)?;
    attempt.verify()?;
    dress(&source, &file)?;
    drop(file);
    reached(Stage::Dressed)?;
    replace(source, attempt)?;
    Ok(new)
}

/// Makes the keys of the volume, its key file first and durably: a volume
/// whose key was lost on the way could never be opened.
fn make_keys(
    image: &Path,
    key_file: NewKeyFile,
    recovery_code: bool,
    attempt: &Attempt,
    front: &Front,
) -> Result<(NewKeys, NewWays)> {
    let mut keys = NewKeys::generate()?;
    let (path, key) = match key_file {
        NewKeyFile::Has(path, key) => (path, key),
        NewKeyFile::Make(path) => {
            // It may ask a mounted volume, which no cancel should wait for.
            key::check_key_place(&path, image)?;
            let key = attempt.make_key_file(&path, || {
                let key = key::create_key_file(&path, image)?;
                // Only a pause: a failure here would leave the file unsaid.
                let _ = reached(Stage::Keying);
                front.made_key_file();
                Ok(key)
            })?;
            (path, key)
        }
    };
    keys.add(Unlock::KeyFile(key), key::file_label(&path)?);
    let and_code = if recovery_code {
        " and the recovery code just shown"
    } else {
        ""
    };
    attempt.opens_with(format!("the key file {}{and_code}", path.display()));
    let code = recovery_code
        .then(|| key::add_recovery_code(&mut keys))
        .transpose()?;
    let new = NewWays {
        key_file: path,
        code,
    };
    Ok((keys, new))
}

/// Copies the volume into the new file, makes it durable and unlocks it.
fn fill(
    source: &Source,
    file: &File,
    keys: Option<NewKeys>,
    front: &Front,
    verb: &str,
) -> Result<()> {
    let backing = FileBacking::from_file(file.try_clone()?, true)?;
    let target = Arc::new(create_target(&source.meta, backing, keys)?);
    let progress = Progress::new();
    // Cancels end the process themselves; only a test stops the copy here.
    let failed = Mutex::new(None);
    let stop = || {
        let s = progress.snapshot();
        let half = s.total.is_some_and(|t| s.done.saturating_mul(2) >= t);
        match half.then(|| reached(Stage::Copying)) {
            Some(Err(e)) => {
                *failed.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                true
            }
            _ => false,
        }
    };
    let copied = front.track(Part::Copy, verb, &progress, || {
        convert(&source.meta, target.clone(), Some(&progress), &stop)
    });
    if let Some(e) = failed.into_inner().unwrap_or_else(PoisonError::into_inner) {
        return Err(e);
    }
    let report = copied.map_err(|e| {
        let damaged = matches!(e, CoreError::DamagedData { .. });
        let e = anyhow::Error::from(e);
        if damaged {
            e.context(format!(
                "`chonkfs scrub --dry-run {0}` lists all damage and `chonkfs scrub {0}` repairs \
                 what can be repaired",
                source.image.display()
            ))
        } else {
            e
        }
    })?;
    if report.healed > 0 {
        ui::ui().warning(format_args!(
            "{} damaged packs were rebuilt from their recovery data",
            report.healed
        ));
    }
    // Marks it as closed only now: that is how `remove_leftover` knows a whole
    // volume.
    Arc::into_inner(target)
        .context("the new file is still in use after the copy")?
        .close()?;
    // `file` is the same open file, so closing the store didn't unlock it.
    file.unlock()?;
    Ok(())
}

/// Opens the new file with each of its `ways` in, as anybody would, and checks
/// all of it.
fn check(
    source: &Source,
    file: &File,
    encrypted: bool,
    ways: &[Unlock],
    front: &Front,
) -> Result<()> {
    let ways: Vec<Option<&Unlock>> = if ways.is_empty() {
        vec![None]
    } else {
        ways.iter().map(Some).collect()
    };
    let mut store = None;
    for way in ways {
        let read_only = OpenOptions {
            writable: false,
            rollback: 0,
        };
        let opened = FileBacking::from_file(file.try_clone()?, false)
            .and_then(|backing| preflight::open_store(backing, read_only, way));
        let (opened, _) = opened.context("the new volume doesn't open")?;
        let header = opened.header()?;
        if header.image_uuid != source.uuid || header.features.is_encrypted() != encrypted {
            bail!("the new volume isn't what was asked for");
        }
        store = Some(opened);
    }
    let store = store.context("the new volume has no way in")?;
    let mut meta = Meta::open_with_cache(Arc::new(store), WALK_CACHE_BYTES)
        .context("the new volume doesn't open")?;
    let progress = Progress::new();
    let report = front.track(Part::Check, "check", &progress, || {
        chonkfs_core::fsck_with(&mut meta, Some(&progress))
    })?;
    if report.is_ok() && report.stats.has_file_system {
        return Ok(());
    }
    let shown = report.problems.iter().take(MAX_PROBLEMS);
    let shown = shown.map(String::as_str).collect::<Vec<_>>().join("; ");
    bail!(
        "the new volume didn't pass its check, so it is not used ({} problems: {shown}); \
         `chonkfs check {}` tells whether the volume had them before",
        report.problems.len(),
        source.image.display()
    )
}

/// Gives the new file what the image has besides its contents, and makes it
/// durable.
fn dress(source: &Source, file: &File) -> Result<()> {
    let missed = platform::copy_attributes(&source.file, &source.image, file, QUARANTINE)?;
    for what in missed {
        ui::ui().warning(format_args!("{what}"));
    }
    platform::full_sync(file)
        .with_context(|| format!("can't make {} durable", source.temporary.display()))
}

/// Puts the new file in the image's place. The image's lock is let go when the
/// new name is durable.
fn replace(source: Source, attempt: &Attempt) -> Result<()> {
    let Source {
        image,
        path,
        copies,
        file,
        meta,
        ..
    } = source;
    // Only the attempt and the lock keep the image open, and the swap can let
    // go of both.
    drop(file);
    let held = Arc::into_inner(meta.close()?)
        .context("the image is still in use after the copy")?
        .into_backing();
    attempt.verify_image(read_header_copies(&held)? != copies)?;
    attempt.verify()?;
    attempt.decide();
    reached(Stage::Swapping)?;
    let held = attempt
        .swap(
            held,
            |from, to| renaming(|| platform::replace(from, to)),
            platform::replaces_only_closed,
        )
        .context("can't put the new volume in its place")?;
    if let Err(e) = reached(Stage::Swapped).and_then(|()| Ok(platform::sync_replaced(&path)?)) {
        ui::ui().warning(format_args!(
            "{} is converted, but the change of its name could not be flushed ({e:#}): a power \
             cut in the next moments may bring the old volume back",
            image.display()
        ));
    }
    drop(held);
    Ok(())
}

/// The two long parts of a conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Copy,
    Check,
}

/// Who the conversion talks to: a person at a terminal, or the App.
enum Front {
    Person,
    Machine {
        /// Gets a message when the App says `go`.
        go: Receiver<()>,
        line: Mutex<ProgressLine>,
    },
}

impl Front {
    /// Starts listening for what cancels: Ctrl-C, and in machine mode standard
    /// input.
    fn start(machine: bool, canceller: Canceller) -> Result<Self> {
        let interrupted = canceller.clone();
        platform::on_interrupt(move || interrupted.cancel(|outcome| tell(machine, outcome)))
            .context("can't watch for an interrupt")?;
        if !machine {
            return Ok(Self::Person);
        }
        let (said_go, go) = mpsc::channel();
        thread::Builder::new()
            .name("convert-stdin".into())
            .spawn(move || {
                for line in io::stdin().lines().map_while(io::Result::ok) {
                    match line.trim() {
                        "go" => {
                            let _ = said_go.send(());
                        }
                        "stop" => break,
                        _ => {}
                    }
                }
                canceller.cancel(|outcome| tell(true, outcome));
            })
            .context("can't start a thread to read standard input")?;
        Ok(Self::Machine {
            go,
            line: Mutex::default(),
        })
    }

    /// Tells the App that the key file is there, so that it can name it however
    /// this ends.
    fn made_key_file(&self) {
        if let Self::Machine { .. } = self {
            let _ = say(&[KEY_FILE_LINE.as_bytes()]);
        }
    }

    /// Hands out the recovery code and waits until its owner says that the
    /// conversion may start.
    fn ready(&self, code: Option<&Wiped>, attempt: &Attempt) -> Result<()> {
        if code.is_some() {
            attempt.shows_code();
        }
        match self {
            Self::Person => {
                let Some(code) = code else { return Ok(()) };
                key::print_code(code)?;
                eprint!("type yes once you have saved it, to encrypt the volume: ");
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                if !answer.trim().eq_ignore_ascii_case("yes") {
                    bail!(
                        "the recovery code was not confirmed (answer yes at the prompt or on \
                         standard input, or give --no-recovery-code)"
                    );
                }
                Ok(())
            }
            Self::Machine { go, .. } => {
                if let Some(code) = code {
                    say(&[b"recovery-code ", code])?;
                }
                say(&[b"ready"])?;
                go.recv().map_err(|_| anyhow!("nobody said go"))
            }
        }
    }

    /// Runs `op`, showing its `progress`.
    fn track<T>(&self, part: Part, what: &str, progress: &Progress, op: impl FnOnce() -> T) -> T {
        let Self::Machine { line, .. } = self else {
            return ui::ui().track(what, progress, op);
        };
        let show = |state: &ProgressState| {
            let mut line = line.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((done, total)) = line.next(part, state) {
                // An App that is gone also closed standard input.
                let _ = say(&[format!("progress {done} {total}").as_bytes()]);
            }
        };
        let done = ui::watch(progress, PROGRESS_EVERY, show, op);
        show(&progress.snapshot());
        done
    }

    /// Says that the image is converted.
    fn finished(&self, image: &Path, verb: &str, new: Option<&NewWays>) -> Result<()> {
        if let Self::Machine { .. } = self {
            // The swap is done, whoever still listens.
            let _ = say(&[b"done"]);
            return Ok(());
        }
        let len = fs::metadata(image).map_or(0, |m| m.len());
        crate::out!("{verb}ed {} ({})", image.display(), ui::bytes(len));
        if let Some(new) = new {
            crate::out!(
                "key file  {} (keep a copy somewhere safe)",
                new.key_file.display()
            );
            crate::out!(
                "note      without {}, nothing in this volume can ever be read",
                if new.code.is_some() {
                    "the key file or the recovery code"
                } else {
                    "the key file"
                }
            );
            crate::out!(
                "note      only this file is encrypted: backups, snapshots, other copies and \
                 freed disk blocks still hold the old, readable data; for sensitive data, \
                 encrypt a volume before you store it there"
            );
        } else {
            crate::out!(
                "note      whoever can read this file can now read the volume; its key files \
                 and recovery code still open older, encrypted copies"
            );
        }
        Ok(())
    }
}

/// Writes one line of machine mode.
fn say(parts: &[&[u8]]) -> io::Result<()> {
    write_line(&mut io::stdout().lock(), parts)
}

fn write_line(out: &mut impl Write, parts: &[&[u8]]) -> io::Result<()> {
    for part in parts {
        out.write_all(part)?;
    }
    out.write_all(b"\n")?;
    out.flush()
}

/// Turns the progress of the copy and of the check into one count that only
/// goes up: twice the bytes to copy, the second half for the check.
#[derive(Debug, Default)]
struct ProgressLine {
    /// Bytes to copy, once known.
    copy: u64,
    last: Option<u64>,
}

impl ProgressLine {
    /// The numbers to print for `state`, if they are new.
    fn next(&mut self, part: Part, state: &ProgressState) -> Option<(u64, u64)> {
        let of = state.total?;
        let done = state.done.min(of);
        let done = match part {
            Part::Copy => {
                self.copy = of;
                done
            }
            Part::Check => {
                // At most `copy`, so it fits.
                let share = u128::from(self.copy) * u128::from(done) / u128::from(of.max(1));
                self.copy + u64::try_from(share).unwrap_or(self.copy)
            }
        };
        if self.last.is_some_and(|last| done <= last) {
            return None;
        }
        self.last = Some(done);
        Some((done, self.copy.saturating_mul(2)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_core::Unit;

    use super::*;

    fn state(done: u64, total: Option<u64>) -> ProgressState {
        ProgressState {
            done,
            total,
            unit: Unit::Bytes,
            ..ProgressState::default()
        }
    }

    #[test]
    fn a_conversion_warns_where_a_server_keeps_the_access_list() {
        let image = Path::new("/share/v.chonk");
        assert_eq!(server_list_warning(false, image), None);
        let said = server_list_warning(true, image).unwrap();
        for part in [
            "/share/v.chonk is on a file system with NFSv4 access lists",
            "may be able to read the new volume while it is made",
            "denies somebody access may be lost",
            "check the volume's access list afterwards",
            "on a local disk",
        ] {
            assert!(said.contains(part), "no {part:?} in {said}");
        }
    }

    #[test]
    fn progress_goes_up_once_through_both_parts() {
        let mut line = ProgressLine::default();
        assert_eq!(line.next(Part::Copy, &state(0, None)), None);
        assert_eq!(line.next(Part::Copy, &state(0, Some(100))), Some((0, 200)));
        assert_eq!(line.next(Part::Copy, &state(0, Some(100))), None);
        assert_eq!(
            line.next(Part::Copy, &state(130, Some(100))),
            Some((100, 200))
        );
        // The check scans tables first, without a total.
        assert_eq!(line.next(Part::Check, &state(7, None)), None);
        assert_eq!(line.next(Part::Check, &state(0, Some(40))), None);
        assert_eq!(
            line.next(Part::Check, &state(20, Some(40))),
            Some((150, 200))
        );
        assert_eq!(
            line.next(Part::Check, &state(40, Some(40))),
            Some((200, 200))
        );
    }

    #[test]
    fn too_little_space_names_both_amounts_and_that_it_is_a_bound() {
        assert!(enough_space(10 << 20, 10 << 20).is_ok());
        let said = enough_space(10 << 20, 3 << 20).unwrap_err().to_string();
        assert!(said.contains("at most 10.00 MiB"), "{said}");
        assert!(said.contains("3.00 MiB are free"), "{said}");
    }
}
