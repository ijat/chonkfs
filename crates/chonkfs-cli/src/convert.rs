//! `chonkfs encrypt` and `chonkfs decrypt`: a volume with other keys, or none,
//! under the name it had.
//!
//! The image may be its owner's only copy, so nothing writes to it. The whole
//! volume is copied into `<image>.converting` beside it, that file is checked
//! in full and made durable, and one rename puts it in the image's place. A
//! crash or power cut before the rename leaves the old volume (and a
//! `.converting` file the next run removes), one after it the new volume. The
//! image is locked from before the first refusal is decided until the rename
//! is durable, so no mount can write to a volume that is about to be replaced.
//!
//! Until the rename is decided a conversion can be cancelled ([`attempt`]):
//! by Ctrl-C, or in machine mode by the line `stop` or the end of standard
//! input.
//!
//! Machine mode (`--machine`, for the App) prints only these lines on standard
//! output: `recovery-code <code>` if one was made, `ready`, `progress <done>
//! <total>` as it goes, `done`. After `ready` it waits for the line `go` on
//! standard input. Failures are told on standard error and by the exit status,
//! as always.

mod attempt;
mod stage;

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_core::{CoreError, Progress, ProgressState, convert, create_target, estimate};
use chonkfs_crypt::{KeyFile, NewKeys, RecoveryCode, Unlock};
use chonkfs_format::HeaderSlot;
use chonkfs_meta::{Meta, WALK_CACHE_BYTES};
use chonkfs_store::{
    Backing, FileBacking, OpenOptions, PublicHeader, StoreError, read_header_copies,
};

use self::attempt::{Attempt, Canceller};
use self::stage::{Stage, reached};
use crate::mount::QUARANTINE;
use crate::preflight::{self, Headers};
use crate::saved::{Saved, saved_slots};
use crate::unlock::{self as unlocking, Look, UnlockArgs, Wiped};
use crate::{key, platform, ui};

/// What the new file is called until it is the image.
const SUFFIX: &str = ".converting";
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
        Look::Locked(_) | Look::Open { .. } => bail!(
            "{} is already encrypted; `chonkfs key` changes what opens it, and to give it a \
             new master key decrypt it, then encrypt it again",
            image.display()
        ),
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
    host: fs::Metadata,
    id: platform::FileId,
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
        let backing = FileBacking::open(&path, true)
            .with_context(|| format!("can't open {} for writing", image.display()))?;
        if read_header_copies(&backing)? != copies {
            bail!(
                "{} changed while it was being looked at; try again",
                image.display()
            );
        }
        let host = fs::metadata(&path)?;
        let identity = platform::identity(&path, &host)?;
        if !host.is_file() {
            bail!("{} is not a regular file", image.display());
        }
        if identity.links > 1 {
            bail!(
                "{} has {} names (hard links), and only this one would be converted: the \
                 others would keep the volume as it is now; remove them first",
                image.display(),
                identity.links
            );
        }
        if let Some(why) = platform::not_the_callers(&path, &host)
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
        let meta = Meta::open_with_cache(Arc::new(store), WALK_CACHE_BYTES)?;

        let temporary = with_suffix(&path);
        remove_leftover(&temporary, &uuid)?;
        let needed = estimate(&meta)?;
        if let Some(space) = meta.store().host_space()? {
            enough_space(needed, space.avail)?;
        }
        Ok(Self {
            image: image.to_owned(),
            path,
            temporary,
            copies,
            host,
            id: identity.id,
            uuid,
            meta,
        })
    }
}

/// `<path>.converting`.
fn with_suffix(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(SUFFIX);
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
/// `uuid`. Anything else at `path` ends the command.
fn remove_leftover(path: &Path, uuid: &[u8; 16]) -> Result<()> {
    let shown = chonkfs_registry::entry::normalize(path).unwrap_or_else(|_| path.to_owned());
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("can't look at {}", shown.display())),
        Ok(meta) if !meta.is_file() => bail!("{} is in the way", shown.display()),
        Ok(_) => {}
    }
    // The lock is held until the file is gone.
    let ours = FileBacking::open(path, true)
        .and_then(|backing| Ok((read_header_copies(&backing)?, backing)))
        .and_then(|(copies, backing)| Ok((PublicHeader::from_copies(&copies)?, backing)))
        .map(|(header, backing)| (header.header().image_uuid == *uuid).then_some(backing));
    let why = match ours {
        Ok(Some(_locked)) => {
            platform::remove_unfinished(path)
                .with_context(|| format!("can't remove the unfinished {}", shown.display()))?;
            crate::step!(
                "removed {}, left by an interrupted conversion",
                shown.display()
            );
            return Ok(());
        }
        Ok(None) => " (it is another volume)",
        Err(StoreError::Locked) => " (it is in use)",
        Err(e) => {
            // About its header, which says nothing to somebody who is only to
            // decide whether to delete the file.
            tracing::warn!(path = %shown.display(), %e, "not a volume");
            ""
        }
    };
    bail!(
        "{} is in the way, and can't be told to be an unfinished conversion of this \
         volume{why}; if you don't need it, delete it and run this again",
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
    let attempt = Attempt::default();
    let front = Front::start(machine, attempt.canceller(&source.image))?;
    let image = source.image.clone();
    let verb = wanted.verb();
    let new = carry_out(source, wanted, &attempt, &front).map_err(|e| {
        let left = attempt
            .left()
            .map_or_else(String::new, |left| format!("; {left}"));
        e.context(format!("{} is unchanged{left}", image.display()))
    })?;
    front.finished(&image, verb, new.as_ref())?;
    Ok(0)
}

/// The conversion itself. An error means that the image is as it was; once it
/// is replaced nothing is an error any more.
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
            let (keys, new) = make_keys(&source.image, key_file, recovery_code, attempt)?;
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
) -> Result<(NewKeys, NewWays)> {
    let mut keys = NewKeys::generate()?;
    let (path, key) = match key_file {
        NewKeyFile::Has(path, key) => (path, key),
        NewKeyFile::Make(path) => {
            let key = key::make_key_file(&path, image)?;
            attempt.leaves(format!(
                "the key file {} was made and is kept (--use-key-file takes it next time)",
                path.display()
            ));
            (path, key)
        }
    };
    keys.add(Unlock::KeyFile(key), key::file_label(&path)?);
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
    let missed = platform::copy_attributes(
        &source.path,
        &source.host,
        &source.temporary,
        file,
        QUARANTINE,
    )?;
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
        temporary,
        copies,
        id,
        meta,
        ..
    } = source;
    let held = Arc::into_inner(meta.close()?)
        .context("the image is still in use after the copy")?
        .into_backing();
    let unchanged = || -> Result<()> {
        let now = platform::identity(&path, &fs::symlink_metadata(&path)?)?;
        if now.id != id || now.links != 1 || read_header_copies(&held)? != copies {
            bail!("it was changed or replaced meanwhile by something else");
        }
        Ok(())
    };
    unchanged()?;
    attempt.verify()?;
    attempt.decide();
    reached(Stage::Swapping)?;
    let mut held = Some(held);
    attempt
        .swap(|| {
            replace_held(
                &mut held,
                || platform::replace(&temporary, &path),
                platform::replaces_only_closed,
            )
        })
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

/// Runs `rename`, which replaces the file `held` holds open and locked. Where
/// the file system can only replace a closed file, `held` is closed right
/// before a second try.
fn replace_held(
    held: &mut Option<Box<dyn Backing>>,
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
        platform::on_interrupt(move || interrupted.cancel())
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
                canceller.cancel();
            })
            .context("can't start a thread to read standard input")?;
        Ok(Self::Machine {
            go,
            line: Mutex::default(),
        })
    }

    /// Hands out the recovery code and waits until its owner says that the
    /// conversion may start.
    fn ready(&self, code: Option<&Wiped>, attempt: &Attempt) -> Result<()> {
        if code.is_some() {
            let kept = attempt
                .left()
                .map_or_else(String::new, |l| format!("{l}; "));
            attempt.leaves(format!("{kept}the recovery code just shown opens nothing"));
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
    let mut out = io::stdout().lock();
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

    /// The image is replaced while this process holds it open and locked, so
    /// nothing else can take it in between.
    #[test]
    fn a_locked_open_file_is_replaced_without_closing_it() {
        let dir = tempfile::tempdir().unwrap();
        let (new, image) = (dir.path().join("new"), dir.path().join("image"));
        fs::write(&new, "new").unwrap();
        let mut held: Option<Box<dyn Backing>> =
            Some(Box::new(FileBacking::create(&image).unwrap()));
        replace_held(
            &mut held,
            || platform::replace(&new, &image),
            platform::replaces_only_closed,
        )
        .unwrap();
        assert!(held.is_some(), "it had to be closed first");
        assert_eq!(fs::read(&image).unwrap(), b"new");
        assert!(!new.exists());
        platform::sync_replaced(&image).unwrap();
    }

    #[test]
    fn an_open_file_is_closed_only_where_that_is_needed() {
        let dir = tempfile::tempdir().unwrap();
        let backing = || -> Option<Box<dyn Backing>> {
            let path = dir.path().join("held");
            let _ = fs::remove_file(&path);
            Some(Box::new(FileBacking::create(&path).unwrap()))
        };
        let busy = |e: &io::Error| e.kind() == io::ErrorKind::PermissionDenied;

        let mut held = backing();
        replace_held(&mut held, || Ok(()), busy).unwrap();
        assert!(held.is_some());

        // Refused while open: closed, and tried once more.
        let mut held = backing();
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
        let mut held = backing();
        let rename = || Err(io::ErrorKind::StorageFull.into());
        assert!(replace_held(&mut held, rename, busy).is_err());
        assert!(held.is_some());
    }
}
