//! The controller: everything the App does besides drawing (D27).
//!
//! One thread owns all of the App's state and is the only writer of its files.
//! The surfaces talk to it only through [`Controller::send`] (which never
//! blocks) and get back an immutable [`Snapshot`] through the sink whenever
//! what they would draw changes.
//!
//! An encrypted volume is asked about first (`chonkfs unlock-info`), and
//! mounted only with a way in (see [`jobs::next`]); a conversion runs beside
//! the mounts, without a bound (see [`convert`]).
//!
//! Anything that can hang runs elsewhere: every `chonkfs` or `/usr/bin/open`
//! child, every call on a path the user named (normalizing an image path,
//! making a mount directory) and the setup trial run on worker threads, and
//! the registry is read by the [poller]. Each worker has a deadline; one that
//! passes it counts as no answer and whatever it sends later is ignored. A
//! child that doesn't answer is abandoned, never killed, and reaped when it
//! ends. The controller thread itself never waits on a child, a pipe or a path.

mod autostart;
mod child;
mod convert;
mod jobs;
mod poller;
mod setup;

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ChildCommand};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chonkfs_registry::status::Status;
use chonkfs_registry::{
    CLI_EJECT_LONGEST, CLI_MOUNT_LONGEST, CLI_UNLOCK_INFO_LONGEST, UNLOCK_PROMPT_LONGEST, entry,
};

use self::autostart::{AutoStart, Due};
use self::child::{Exit, Io};
use self::convert::{Conversion, Request};
use self::jobs::{EjectOutcome, MountJob, MountOutcome, Next, Queue, Work};
use self::poller::Polled;
use self::setup::Trial;
use crate::login::{self, LoginItems};
use crate::model::{
    self, Activity, After, ConvertKind, ConvertStep, Converting, EjectNote, EncryptKey, Inputs,
    Live, Setup, Snapshot, UnlockInfo, Way,
};
use crate::mountpoint::{self, LettersInUse, ResolveError, Target, TargetKind};
use crate::platform;
use crate::state;
use crate::state::images::{ImageRecord, Images, Totals};
use crate::state::settings::Settings;

/// The name of the CLI beside the App's own executable (D35).
pub const CLI_NAME: &str = "chonkfs";

/// How often the controller wakes without a message: to reap abandoned
/// children, notice deadlines and age the snapshot (stale status).
const TICK: Duration = Duration::from_millis(100);
/// How much longer than a child's own bound its worker may take before the
/// controller stops waiting for it (the runner's reader grace, scheduling).
const WORKER_GRACE: Duration = Duration::from_secs(2);
/// How long [`Controller::shutdown`] waits for the controller to save.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(1);
/// The state directory's mode (D47).
const STATE_DIR_MODE: u32 = 0o700;

/// How long the App waits for each kind of work (D33). Tests shrink them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// A `chonkfs mount` child: the CLI's longest mount plus 16 s. One that
    /// may prompt gets [`UNLOCK_PROMPT_LONGEST`] on top.
    pub mount: Duration,
    /// A `chonkfs unlock-info` child: its longest plus 10 s.
    pub unlock_info: Duration,
    /// A `chonkfs eject` child: the CLI's longest eject plus 20 s.
    pub eject: Duration,
    /// Everything quick: `--version`, `create`, `/usr/bin/open`, a mkdir, a
    /// path normalized.
    pub short: Duration,
    /// Between two readings of the registry.
    pub poll: Duration,
    /// After the first Mount-at-start pass at login, before the one retry
    /// (D23, plan step 9).
    pub login_retry: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            mount: CLI_MOUNT_LONGEST + Duration::from_secs(16),
            unlock_info: CLI_UNLOCK_INFO_LONGEST + Duration::from_secs(10),
            eject: CLI_EJECT_LONGEST + Duration::from_secs(20),
            short: Duration::from_secs(10),
            poll: Duration::from_secs(2),
            login_retry: Duration::from_secs(60),
        }
    }
}

/// What the controller is started with.
#[derive(Debug, Clone)]
pub struct Config {
    /// The `chonkfs` executable (D35: see [`cli_beside`]).
    pub cli: PathBuf,
    /// The home directory: the App's files, the CLI's registry and every
    /// child's root variable (`HOME`; `LOCALAPPDATA` on Windows).
    pub home: PathBuf,
    /// Started by the login item (`--login`): Mount at start's first pass
    /// gets one retry (D23).
    pub login: bool,
    /// The running bundle (macOS) or launcher (Windows), when the App runs
    /// from one (for Start at login).
    pub bundle: Option<PathBuf>,
    /// Which program may own the login item on this OS, from the OS profile.
    pub login_rule: login::Rule,
    /// The OS's record of Start at login (luneui's login item service in the
    /// App).
    pub login_items: Arc<dyn LoginItems>,
    /// The setup check makes its trial folder in here; registry entries under
    /// it are not the user's.
    pub trial_root: PathBuf,
    /// The bounds.
    pub limits: Limits,
    /// The pages [`Command::OpenUrl`] opens, from the OS profile.
    pub urls: Urls,
    /// What a mount point is on this OS, from the OS profile.
    pub target: TargetKind,
    /// Which drive letters are in use now (only asked when `target` is
    /// [`TargetKind::DriveLetters`]).
    pub letters: LettersSource,
    /// Whether a prompt for a saved key needs a window of the App in front
    /// (Windows), from the OS profile: then nothing that wasn't the user's
    /// click prompts.
    pub prompt_needs_window: bool,
    /// The window a prompt may belong to, as the host keeps it.
    pub prompt_window: PromptWindow,
}

/// The handle of the App window a prompt for a saved key may belong to
/// (Windows). The host sets it while that window is visible and has the focus,
/// and clears it otherwise: a prompt with a hidden or background parent shows
/// nowhere.
#[derive(Debug, Clone, Default)]
pub struct PromptWindow(Arc<AtomicU64>);

impl PromptWindow {
    /// The window in front now, or none.
    pub fn set(&self, handle: Option<u64>) {
        self.0.store(handle.unwrap_or(0), Ordering::Relaxed);
    }

    /// The window in front, if any.
    #[must_use]
    pub fn get(&self) -> Option<u64> {
        Some(self.0.load(Ordering::Relaxed)).filter(|&h| h != 0)
    }
}

/// Where the controller and the poller learn which drive letters are in use:
/// the OS's answer in the App, a fake in tests. It must not block: the OS
/// answers from its own tables, never from a volume (T3).
#[derive(Clone)]
pub struct LettersSource(Arc<dyn Fn() -> LettersInUse + Send + Sync>);

impl LettersSource {
    /// A source that asks `read` each time.
    pub fn new(read: impl Fn() -> LettersInUse + Send + Sync + 'static) -> Self {
        Self(Arc::new(read))
    }

    /// The letters in use now.
    #[must_use]
    pub fn read(&self) -> LettersInUse {
        (self.0)()
    }
}

impl std::fmt::Debug for LettersSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LettersSource")
    }
}

/// The CLI beside the executable `exe` (D35): `Contents/MacOS/chonkfs` in the
/// bundle, `target/<profile>/chonkfs` in a cargo build, `chonkfs.exe` beside
/// `chonkfs-app.exe` on Windows. Not canonicalized (C3): `exe` is the App's own
/// resolved executable, never a launcher stub's.
#[must_use]
pub fn cli_beside(exe: &Path) -> PathBuf {
    exe.with_file_name(format!("{CLI_NAME}{}", std::env::consts::EXE_SUFFIX))
}

/// What the mount sheet decided for the image it mounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remember {
    /// Its location; `None` = the default.
    pub location: Option<PathBuf>,
    /// Mount it at start.
    pub mount_at_start: bool,
}

/// A page [`Command::OpenUrl`] opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Url {
    /// Where the mount driver is turned on (macOS: System Settings at Login
    /// Items & Extensions, for macFUSE's file-system extension). Not every OS
    /// has one.
    DriverSettings,
    /// Where Start at login is switched off behind the App's back (macOS:
    /// Login Items & Extensions; Windows: the Startup apps page).
    LoginSettings,
    /// Where the mount driver comes from (macFUSE's site, Dokany's releases).
    DriverSite,
}

/// The address behind each [`Url`] on this OS. The host fills it from the OS
/// profile; an empty address opens nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Urls {
    /// [`Url::DriverSettings`]; `None` where the OS has no such page.
    pub driver_settings: Option<&'static str>,
    /// [`Url::LoginSettings`].
    pub login_settings: &'static str,
    /// [`Url::DriverSite`].
    pub driver_site: &'static str,
}

impl Urls {
    /// The address `url` stands for, if there is one.
    #[must_use]
    pub fn get(&self, url: Url) -> Option<&'static str> {
        let address = match url {
            Url::DriverSettings => self.driver_settings?,
            Url::LoginSettings => self.login_settings,
            Url::DriverSite => self.driver_site,
        };
        (!address.is_empty()).then_some(address)
    }
}

/// What the surfaces ask the controller for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Mount an image (from a document, a panel or a row). Already mounted:
    /// only `open_after` happens.
    Mount {
        /// The image, as given; the controller normalizes it.
        image: PathBuf,
        /// Open it in Finder once mounted.
        open_after: bool,
        /// The sheet's choices, stored with the image.
        remember: Option<Remember>,
    },
    /// Mount an encrypted image with the way in the user chose. The record
    /// keeps what the ticks say once it mounted.
    Unlock {
        /// The image, as the snapshot gives it.
        image: PathBuf,
        /// Open it once mounted.
        open_after: bool,
        /// The sheet's choices, stored with the image.
        remember: Option<Remember>,
        /// The way in; a key file path is absolute.
        way: Way,
        /// Remember where the key file is (D17).
        keep_key_file: bool,
        /// Also save a key on this computer.
        save_key: bool,
    },
    /// Mount a volume the App knew to be encrypted and that is plain now:
    /// the user's word that this is expected (D4).
    MountUnencrypted {
        /// The image, as the snapshot gives it.
        image: PathBuf,
        /// Open it once mounted.
        open_after: bool,
    },
    /// Encrypt an unmounted volume. It can't be mounted, ejected or forgotten
    /// while this runs; the row shows where it is.
    Encrypt {
        /// The image, as the snapshot gives it.
        image: PathBuf,
        /// Its key file; the path is absolute.
        key: EncryptKey,
        /// Make a recovery code, to be confirmed with
        /// [`Command::ConfirmCodeSaved`].
        recovery_code: bool,
        /// Remember where the key file is (D17).
        keep_key_file: bool,
        /// Also save a key on this computer.
        save_key: bool,
    },
    /// Decrypt an unmounted volume.
    Decrypt {
        /// The image, as the snapshot gives it.
        image: PathBuf,
        /// The way in.
        way: Way,
    },
    /// The encrypt sheet opened for this volume: ask whether this computer could
    /// save a key.
    AskCanSave {
        /// The image, as the snapshot gives it.
        image: PathBuf,
    },
    /// The user saved the recovery code: the conversion may start.
    ConfirmCodeSaved {
        /// The image being encrypted.
        image: PathBuf,
    },
    /// Stop a conversion; once the new volume is in place it finishes anyway.
    CancelConvert {
        /// The image being converted.
        image: PathBuf,
    },
    /// Eject the volume mounted at this mount point.
    Eject {
        /// The mount point, as the snapshot gives it.
        mountpoint: PathBuf,
    },
    /// Open a mounted volume in Finder.
    Open {
        /// The mount point of a live mount.
        mountpoint: PathBuf,
    },
    /// Set or clear an image's location.
    SetLocation {
        /// The image, as the snapshot gives it.
        image: PathBuf,
        /// The location (absolute); `None` = the default.
        location: Option<PathBuf>,
    },
    /// Turn Mount at start on or off for an image.
    SetMountAtStart {
        /// The image, as the snapshot gives it.
        image: PathBuf,
        /// On or off.
        on: bool,
    },
    /// Forget an image's record.
    Forget {
        /// The image, as the snapshot gives it.
        image: PathBuf,
    },
    /// Set or clear the default folder.
    SetDefaultFolder(Option<PathBuf>),
    /// Turn Start at login on or off.
    SetStartAtLogin(bool),
    /// Run the setup check's trial mount.
    CheckSetup,
    /// Open a page in the browser or System Settings.
    OpenUrl(Url),
    /// Mount the images with Mount at start on (D23), with the login retry
    /// when [`Config::login`] is set. The host sends it once, after the first
    /// snapshot; the controller queues them once the registry has been read,
    /// and ignores every later one.
    MountAtStart,
}

/// Where snapshots go: called on the controller thread, so it must only hand
/// the snapshot on (the host posts it to the event loop).
pub type Sink = Box<dyn Fn(Arc<Snapshot>) + Send>;

/// The surfaces' handle on the controller thread.
#[derive(Debug)]
pub struct Controller {
    tx: Sender<Msg>,
}

impl Controller {
    /// Starts the controller thread and returns at once; the first snapshot
    /// comes through `sink` once the App's files are read.
    #[must_use]
    pub fn start(cfg: Config, sink: Sink) -> Controller {
        let (tx, rx) = mpsc::channel();
        let worker_tx = tx.clone();
        let spawned = thread::Builder::new()
            .name("chonkfs-app-controller".into())
            .spawn(move || State::new(cfg, sink, worker_tx).run(&rx));
        if let Err(e) = spawned {
            tracing::error!(error = %e, "can't start the controller");
        }
        Controller { tx }
    }

    /// Hands the controller a command. Never blocks.
    pub fn send(&self, command: Command) {
        if self.tx.send(Msg::Cmd(command)).is_err() {
            tracing::warn!("the controller has stopped; command dropped");
        }
    }

    /// Stops the controller after it saved the last figures of the mounted
    /// images (D30). Waits at most 1 s; returns whether it saved in that time.
    /// Children still running are left to end on their own.
    pub fn shutdown(&self) -> bool {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.tx.send(Msg::Shutdown(ack_tx)).is_err() {
            return false;
        }
        ack_rx.recv_timeout(SHUTDOWN_WAIT).is_ok()
    }
}

/// What reaches the controller thread.
enum Msg {
    Cmd(Command),
    Polled(Polled),
    Finished(OpId, OpResult),
    /// A line or the end of the conversion of an image.
    Convert(PathBuf, convert::Event),
    /// A child that didn't answer, to be reaped.
    Abandoned(Child),
    Shutdown(Sender<()>),
}

type OpId = u64;

/// Work running on a worker thread, and what to do with its result.
#[derive(Debug)]
enum OpKind {
    /// Normalizing the image of a Mount command.
    Normalize {
        job: MountJob,
        remember: Option<Remember>,
    },
    /// Making the mount directory of a default-folder target.
    Mkdir { job: MountJob, dir: PathBuf },
    /// A `chonkfs unlock-info` child of a mount.
    Info { job: MountJob },
    /// A `chonkfs key save` child, before the mount it was asked with.
    SaveKey { job: MountJob },
    /// A `chonkfs mount` child.
    Mount { job: MountJob },
    /// A `chonkfs eject` child.
    Eject {
        mountpoint: PathBuf,
        image: Option<PathBuf>,
    },
    /// `/usr/bin/open`.
    Open { what: String },
    /// `chonkfs --version`.
    Version,
    /// The setup trial.
    Trial,
    /// Normalizing a new default folder.
    Folder,
    /// Changing or reading Start at login.
    Login,
    /// `unlock-info` after an encryption that was to save a key.
    SavedCheck { image: PathBuf },
    /// `unlock-info` for whether this computer can save a key.
    CanSave,
    /// `unlock-info` after a conversion that ended without saying how: what
    /// the volume is now.
    LookAfter(Look),
}

/// The App's own look at a volume after a conversion.
#[derive(Debug, Clone)]
struct Look {
    image: PathBuf,
    kind: ConvertKind,
    /// Tells it from another look at the same volume, after another try.
    number: u64,
    /// The CLI gave no account of itself: it was killed, or lost from view.
    /// Otherwise it ended by itself and claimed nothing, so what is under the
    /// name now may be anything.
    killed: bool,
    /// The key file to remember if the volume turns out encrypted.
    key_file: Option<PathBuf>,
}

impl OpKind {
    /// The mount job this work is a part of.
    fn job(&self) -> Option<&MountJob> {
        match self {
            Self::Mkdir { job, .. }
            | Self::Info { job }
            | Self::SaveKey { job }
            | Self::Mount { job } => Some(job),
            _ => None,
        }
    }

    fn job_mut(&mut self) -> Option<&mut MountJob> {
        match self {
            Self::Mkdir { job, .. }
            | Self::Info { job }
            | Self::SaveKey { job }
            | Self::Mount { job } => Some(job),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum OpResult {
    Path(Result<PathBuf, String>),
    Made(Result<(), String>),
    Child(Exit),
    /// A child whose stdout was kept.
    Answer(Exit, String),
    Setup(Setup),
    /// The state read, and why a change just asked for failed.
    Login(login::State, Option<String>),
}

/// Why a worker gave no result.
#[derive(Debug)]
enum Lost {
    /// Its deadline passed.
    NoAnswer,
    /// It couldn't be started.
    NoWorker(String),
}

struct Op {
    kind: OpKind,
    deadline: Instant,
}

/// A mount or eject that succeeded: its row keeps its activity until a
/// registry reading started after it shows the result.
struct Settle {
    image: PathBuf,
    after: Instant,
    open_after: bool,
    /// What the mounted row says once it shows.
    note: Option<EjectNote>,
}

/// Everything the controller thread owns.
struct State {
    cfg: Config,
    sink: Sink,
    tx: Sender<Msg>,
    nudge: Option<Sender<()>>,
    images: Images,
    settings: Settings,
    live: Vec<Live>,
    setup: Setup,
    login: login::State,
    /// Why the last change of Start at login failed (Q6).
    login_error: Option<String>,
    activity: HashMap<PathBuf, Activity>,
    /// The last mount outcome of each image this session (Mount at start's
    /// retry reads it).
    outcomes: HashMap<PathBuf, MountOutcome>,
    /// Images whose attempt didn't answer: no more attempts this session (D49).
    blocked: HashSet<PathBuf>,
    queue: Queue,
    /// Mount at start's schedule.
    autostart: AutoStart,
    /// The registry has been read at least once.
    registry_read: bool,
    /// The op holding the mount slot.
    slot: Option<OpId>,
    ops: HashMap<OpId, Op>,
    next_op: OpId,
    /// Mount points with an eject running (one per mount point).
    ejecting: HashSet<PathBuf>,
    settling: Vec<Settle>,
    abandoned: Vec<Child>,
    /// The conversions that run, by image.
    converts: HashMap<PathBuf, Conversion>,
    /// The number of the look each volume waits for ([`Look::number`]).
    looks: HashMap<PathBuf, u64>,
    /// The number of the last look.
    last_look: u64,
    /// Numbers the locked outcomes.
    locked_serial: u64,
    last_published: Option<Arc<Snapshot>>,
    poll_error: Option<String>,
    /// The drive letters in use at the poller's last reading.
    letters_in_use: LettersInUse,
    /// Whether this computer can save a key, as `unlock-info` last said.
    can_save: Option<bool>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn totals_of(status: &Status) -> Option<Totals> {
    Some(Totals {
        logical_bytes: status.logical_bytes()?,
        image_bytes: status.image_bytes()?,
        at: status.totals_at(),
    })
}

impl State {
    fn new(cfg: Config, sink: Sink, tx: Sender<Msg>) -> State {
        let now = unix_now();
        let images = Images::load(&state::images_path(&cfg.home), now);
        let settings = Settings::load(&state::settings_path(&cfg.home), now);
        let autostart = AutoStart::new(cfg.login);
        let login = match login::check_may_write(cfg.login_rule, &cfg.home, cfg.bundle.as_deref()) {
            Err(why) => login::State::Unavailable(why.to_string()),
            Ok(()) => login::State::Off,
        };
        // The first snapshot is published before the poller's first answer is
        // handled, and the host routes the documents it held back on it: it
        // must already say which letters are in use (a non-blocking query, T3).
        let letters_in_use = match cfg.target {
            TargetKind::DriveLetters => cfg.letters.read(),
            TargetKind::Folders => 0,
        };
        State {
            cfg,
            sink,
            tx,
            nudge: None,
            images,
            settings,
            live: Vec::new(),
            setup: Setup::NotChecked,
            login,
            login_error: None,
            activity: HashMap::new(),
            outcomes: HashMap::new(),
            blocked: HashSet::new(),
            queue: Queue::default(),
            autostart,
            registry_read: false,
            slot: None,
            ops: HashMap::new(),
            next_op: 0,
            ejecting: HashSet::new(),
            settling: Vec::new(),
            abandoned: Vec::new(),
            converts: HashMap::new(),
            looks: HashMap::new(),
            last_look: 0,
            locked_serial: 0,
            last_published: None,
            poll_error: None,
            letters_in_use,
            can_save: None,
        }
    }

    fn run(mut self, rx: &Receiver<Msg>) {
        self.start_poller();
        self.check_version();
        self.read_login(None);
        self.publish();
        loop {
            match rx.recv_timeout(TICK) {
                Ok(Msg::Shutdown(ack)) => {
                    self.save_images();
                    // Closing their input cancels them; the volumes stay.
                    self.converts.clear();
                    let _ = ack.send(());
                    break;
                }
                Ok(msg) => self.handle(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            child::reap(&mut self.abandoned);
            self.expire();
            self.mount_at_start();
            self.pump();
            self.publish();
        }
        tracing::info!(
            abandoned = self.abandoned.len(),
            "controller stopped; children still running are left to end"
        );
    }

    fn start_poller(&mut self) {
        let tx = self.tx.clone();
        let spawned = poller::spawn(
            &self.cfg.home,
            &self.cfg.trial_root,
            self.cfg.limits.poll,
            (self.cfg.target == TargetKind::DriveLetters).then(|| self.cfg.letters.clone()),
            move |polled| tx.send(Msg::Polled(polled)).is_ok(),
        );
        match spawned {
            Ok(nudge) => self.nudge = Some(nudge),
            Err(e) => tracing::error!(error = %e, "can't start the poller"),
        }
    }

    fn nudge_poller(&self) {
        if let Some(nudge) = &self.nudge {
            let _ = nudge.send(());
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Cmd(cmd) => self.command(cmd),
            Msg::Polled(polled) => self.polled(polled),
            Msg::Finished(id, result) => {
                // A result after its deadline was already handled as no answer.
                if let Some(op) = self.ops.remove(&id) {
                    self.free_slot(id);
                    self.finish(op.kind, Ok(result));
                }
            }
            Msg::Convert(image, event) => self.conversion_said(&image, event),
            Msg::Abandoned(child) => self.abandoned.push(child),
            Msg::Shutdown(_) => {}
        }
    }

    // ---- workers -------------------------------------------------------------------------

    /// Runs `work` on a worker thread; its result comes back as
    /// [`Msg::Finished`], or as no answer once `deadline_after` has passed.
    fn launch(
        &mut self,
        kind: OpKind,
        deadline_after: Duration,
        work: impl FnOnce(&Sender<Msg>) -> OpResult + Send + 'static,
    ) -> OpId {
        let id = self.next_op;
        self.next_op += 1;
        let tx = self.tx.clone();
        let spawned = thread::Builder::new()
            .name("chonkfs-app-worker".into())
            .spawn(move || {
                let result = work(&tx);
                let _ = tx.send(Msg::Finished(id, result));
            });
        match spawned {
            Ok(_) => {
                self.ops.insert(
                    id,
                    Op {
                        kind,
                        deadline: Instant::now() + deadline_after,
                    },
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "can't start a worker");
                self.finish(
                    kind,
                    Err(Lost::NoWorker(format!("can't start a worker: {e}"))),
                );
            }
        }
        id
    }

    /// Runs a child on a worker, bounded by `bound`; an abandoned child is
    /// sent back for reaping.
    fn launch_child(&mut self, kind: OpKind, cmd: ChildCommand, bound: Duration) -> OpId {
        self.launch_child_io(kind, cmd, bound, Io::default())
    }

    /// [`Self::launch_child`] with an input or a captured output.
    fn launch_child_io(
        &mut self,
        kind: OpKind,
        cmd: ChildCommand,
        bound: Duration,
        io: Io,
    ) -> OpId {
        self.launch(kind, bound + WORKER_GRACE, move |tx| {
            let capture = io.capture;
            let ran = child::run_io(cmd, bound, io);
            if let Some(c) = ran.abandoned {
                let _ = tx.send(Msg::Abandoned(c));
            }
            if capture {
                OpResult::Answer(ran.exit, ran.output)
            } else {
                OpResult::Child(ran.exit)
            }
        })
    }

    fn cli<A: AsRef<OsStr>>(&self, args: &[A], paths: &[&Path]) -> Result<ChildCommand, String> {
        child::cli(&self.cfg.cli, &self.cfg.home, args, paths)
    }

    /// Ops whose deadline passed are no answer.
    fn expire(&mut self) {
        let now = Instant::now();
        let late: Vec<OpId> = self
            .ops
            .iter()
            .filter(|(_, op)| op.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in late {
            if let Some(op) = self.ops.remove(&id) {
                tracing::warn!(kind = ?op.kind, "no answer in time");
                self.free_slot(id);
                self.finish(op.kind, Err(Lost::NoAnswer));
            }
        }
    }

    fn free_slot(&mut self, id: OpId) {
        if self.slot == Some(id) {
            self.slot = None;
        }
    }

    fn finish(&mut self, kind: OpKind, result: Result<OpResult, Lost>) {
        match kind {
            OpKind::Normalize { job, remember } => match result {
                Ok(OpResult::Path(Ok(image))) => {
                    self.accept_mount(MountJob { image, ..job }, remember)
                }
                Ok(OpResult::Path(Err(why))) => self.ended(&job, MountOutcome::Failed(why)),
                Err(Lost::NoAnswer) => self.ended(&job, MountOutcome::NoAnswer),
                Err(Lost::NoWorker(why)) => self.ended(&job, MountOutcome::Failed(why)),
                Ok(other) => unexpected(&other),
            },
            OpKind::Info { job } => match result {
                Ok(OpResult::Answer(exit, output)) => self.described(job, &exit, &output),
                Err(Lost::NoAnswer) => self.ended(&job, MountOutcome::NoAnswer),
                Err(Lost::NoWorker(why)) => self.ended(&job, MountOutcome::Failed(why)),
                Ok(other) => unexpected(&other),
            },
            OpKind::SaveKey { job } => match result {
                Ok(OpResult::Child(exit)) => self.key_saved(job, &exit),
                Err(Lost::NoAnswer) => self.ended(&job, MountOutcome::NoAnswer),
                Err(Lost::NoWorker(why)) => self.ended(&job, MountOutcome::Failed(why)),
                Ok(other) => unexpected(&other),
            },
            OpKind::SavedCheck { image } => {
                let saved = match result {
                    Ok(OpResult::Answer(Exit::Code { code: 0, .. }, output)) => {
                        UnlockInfo::decode(&output).is_ok_and(|info| info.saved_key)
                    }
                    _ => false,
                };
                self.key_checked(&image, saved);
            }
            OpKind::CanSave => {
                if let Ok(OpResult::Answer(Exit::Code { code: 0, .. }, output)) = result
                    && let Ok(info) = UnlockInfo::decode(&output)
                {
                    self.can_save = Some(info.cannot_save.is_none());
                }
            }
            OpKind::LookAfter(look) => {
                let encrypted = match result {
                    Ok(OpResult::Answer(Exit::Code { code: 0, .. }, output)) => {
                        UnlockInfo::decode(&output).ok().map(|info| info.encrypted)
                    }
                    _ => None,
                };
                self.looked_after(look, encrypted);
            }
            OpKind::Mkdir { job, dir } => match result {
                Ok(OpResult::Made(Ok(()))) => self.start_mount_child(job, Some(&dir)),
                Ok(OpResult::Made(Err(why))) | Err(Lost::NoWorker(why)) => {
                    self.ended(&job, MountOutcome::Failed(why));
                }
                Err(Lost::NoAnswer) => self.ended(&job, MountOutcome::NoAnswer),
                Ok(other) => unexpected(&other),
            },
            OpKind::Mount { job } => {
                let outcome = match result {
                    Ok(OpResult::Child(exit)) => jobs::mount_outcome(&exit),
                    Err(Lost::NoAnswer) => MountOutcome::NoAnswer,
                    Err(Lost::NoWorker(why)) => MountOutcome::Failed(why),
                    Ok(other) => return unexpected(&other),
                };
                self.ended(&job, outcome);
            }
            OpKind::Eject { mountpoint, image } => {
                self.ejecting.remove(&mountpoint);
                let outcome = match result {
                    Ok(OpResult::Child(exit)) => jobs::eject_outcome(&exit),
                    Err(Lost::NoAnswer) => EjectOutcome::NoAnswer,
                    Err(Lost::NoWorker(why)) => EjectOutcome::Failed(why),
                    Ok(other) => return unexpected(&other),
                };
                self.ejected(&mountpoint, image, outcome);
            }
            OpKind::Open { what } => match result {
                Ok(OpResult::Child(Exit::Code { code: 0, .. })) => {}
                // File Explorer answers 1 even when it opened the folder:
                // the status is only logged there, never judged (plan A1).
                other if !platform::OPENER_STATUS_IS_JUDGED => {
                    tracing::debug!(%what, result = ?other, "the opener ended");
                }
                other => tracing::warn!(%what, result = ?other, "open failed"),
            },
            OpKind::Version => {
                let setup = match result {
                    Ok(OpResult::Child(exit)) => setup::version_setup(&exit),
                    Err(Lost::NoAnswer) => Setup::NoAnswer,
                    Err(Lost::NoWorker(why)) => Setup::CantStart(why),
                    Ok(other) => return unexpected(&other),
                };
                // A trial already asked for decides from here on.
                if self.setup == Setup::NotChecked {
                    tracing::info!(?setup, "chonkfs --version");
                    self.setup = setup;
                }
            }
            OpKind::Trial => {
                self.setup = match result {
                    Ok(OpResult::Setup(setup)) => setup,
                    Err(Lost::NoAnswer) => Setup::NoAnswer,
                    Err(Lost::NoWorker(why)) => Setup::TrialFailed(why),
                    Ok(other) => return unexpected(&other),
                };
                tracing::info!(setup = ?self.setup, "setup check");
            }
            OpKind::Folder => match result {
                Ok(OpResult::Path(Ok(folder))) => {
                    self.settings.default_folder = Some(folder);
                    self.save_settings();
                }
                Ok(OpResult::Path(Err(why))) | Err(Lost::NoWorker(why)) => {
                    tracing::warn!(%why, "default folder not set");
                }
                Err(Lost::NoAnswer) => tracing::warn!("default folder not set: no answer"),
                Ok(other) => unexpected(&other),
            },
            OpKind::Login => match result {
                Ok(OpResult::Login(state, error)) => {
                    self.login = state;
                    self.login_error = error;
                }
                Err(why) => tracing::warn!(?why, "start at login unknown"),
                Ok(other) => unexpected(&other),
            },
        }
    }

    // ---- commands ------------------------------------------------------------------------

    fn command(&mut self, cmd: Command) {
        match cmd {
            Command::Mount {
                image,
                open_after,
                remember,
            } => {
                let job = MountJob {
                    open_after,
                    ..MountJob::new(image, false)
                };
                self.ask_mount(job, remember);
            }
            Command::Unlock {
                image,
                open_after,
                remember,
                way,
                keep_key_file,
                save_key,
            } => {
                if matches!(&way, Way::KeyFile(path) if !path.is_absolute()) {
                    tracing::warn!("a relative key file is not used");
                    return;
                }
                let job = MountJob {
                    open_after,
                    chosen: Some(way),
                    keep_key_file,
                    save_key,
                    ..MountJob::new(image, false)
                };
                self.ask_mount(job, remember);
            }
            Command::MountUnencrypted { image, open_after } => {
                let job = MountJob {
                    open_after,
                    plain_confirmed: true,
                    ..MountJob::new(image, false)
                };
                self.ask_mount(job, None);
            }
            Command::Encrypt {
                image,
                key,
                recovery_code,
                keep_key_file,
                save_key,
            } => self.start_conversion(
                image,
                Request::Encrypt {
                    key,
                    recovery_code,
                    keep_key_file,
                    save_key,
                },
            ),
            Command::Decrypt { image, way } => {
                self.start_conversion(image, Request::Decrypt { way });
            }
            Command::AskCanSave { image } => self.ask_can_save(&image),
            Command::ConfirmCodeSaved { image } => self.code_saved(&image),
            Command::CancelConvert { image } => self.cancel_conversion(&image),
            Command::Eject { mountpoint } => self.eject(mountpoint),
            Command::Open { mountpoint } => self.open_live(&mountpoint),
            Command::SetLocation { image, location } => {
                if location.as_deref().is_some_and(|l| !l.is_absolute()) {
                    tracing::warn!("a relative location is not stored");
                    return;
                }
                self.edit_record(&image, |r| r.location = location);
            }
            Command::SetMountAtStart { image, on } => {
                self.edit_record(&image, |r| r.mount_at_start = on);
            }
            Command::Forget { image } => {
                if self.converts.contains_key(&image) {
                    tracing::info!(image = %image.display(), "not forgotten: it is being converted");
                    return;
                }
                let recorded = self.images.forget(&image);
                // The row of an image that never had a record is its failure:
                // Forget dismisses it.
                if (recorded || self.live_mountpoint(&image).is_none())
                    && !matches!(
                        self.activity.get(&image),
                        Some(Activity::Waiting | Activity::Mounting | Activity::Ejecting)
                    )
                {
                    self.activity.remove(&image);
                }
                if recorded {
                    self.save_images();
                }
            }
            Command::SetDefaultFolder(None) => {
                self.settings.default_folder = None;
                self.save_settings();
            }
            Command::SetDefaultFolder(Some(folder)) => {
                if !folder.is_absolute() {
                    tracing::warn!("a relative default folder is not stored");
                    return;
                }
                self.launch(OpKind::Folder, self.cfg.limits.short, move |_| {
                    OpResult::Path(entry::normalize(&folder).map_err(|e| e.to_string()))
                });
            }
            Command::SetStartAtLogin(on) => self.read_login(Some(on)),
            Command::CheckSetup => {
                let running = self.setup == Setup::Checking || self.queue.has_trial();
                if !running {
                    self.setup = Setup::Checking;
                    self.queue.push_user(Work::Trial);
                }
            }
            Command::OpenUrl(url) => match self.cfg.urls.get(url) {
                Some(address) => self.open(OsStr::new(address)),
                None => tracing::warn!(?url, "no page for it on this system"),
            },
            Command::MountAtStart => self.autostart.ask(),
        }
    }

    /// Normalizes the job's image on a worker, then [`Self::accept_mount`].
    fn ask_mount(&mut self, job: MountJob, remember: Option<Remember>) {
        let image = job.image.clone();
        self.launch(
            OpKind::Normalize { job, remember },
            self.cfg.limits.short,
            move |_| OpResult::Path(entry::normalize(&image).map_err(|e| e.to_string())),
        );
    }

    /// A Mount command whose image is now normalized: remember it, then
    /// queue it unless it is mounted, waiting or blocked.
    fn accept_mount(&mut self, job: MountJob, remember: Option<Remember>) {
        let now = unix_now();
        let mut record = self
            .images
            .get(&job.image)
            .cloned()
            .unwrap_or_else(|| ImageRecord::new(job.image.clone(), now));
        record.last_used = now;
        if let Some(r) = remember {
            record.location = r.location;
            record.mount_at_start = r.mount_at_start;
        }
        if let Err(e) = self.images.put(record) {
            self.ended(&job, MountOutcome::Failed(e.to_string()));
            return;
        }
        self.save_images();

        if self.converts.contains_key(&job.image) {
            tracing::info!(image = %job.image.display(), "not mounted: it is being converted");
            return;
        }
        if self.blocked.contains(&job.image) {
            tracing::info!(image = %job.image.display(), "not mounted: it didn't answer before");
            return;
        }
        if let Some(mountpoint) = self.live_mountpoint(&job.image) {
            if job.open_after {
                self.open(mountpoint.as_os_str());
            }
            return;
        }
        // Already queued: the user's click takes the job over, so a
        // Mount-at-start job becomes the user's (ahead of the other
        // Mount-at-start jobs, not dropped when Mount at start is off, its
        // outcome not a start failure) and is this image's attempt.
        // The user's attempt stands: no prompt of Mount at start follows.
        self.autostart.no_prompt_for(&job.image);
        match self.queue.promote(&job) {
            Some(true) => {
                self.autostart.taken_by_user(&job.image);
                return;
            }
            Some(false) => return,
            None => {}
        }
        // Already running: it still opens in Finder once mounted. A way in or a
        // confirmation can't join a child that runs: it follows it.
        let says_more = job.chosen.is_some() || job.plain_confirmed;
        if let Some(running) = self.in_flight_mut(&job.image) {
            if says_more {
                self.queue.push_user(Work::Mount(job));
            } else {
                running.open_after |= job.open_after;
            }
            return;
        }
        self.activity.insert(job.image.clone(), Activity::Waiting);
        self.queue.push_user(Work::Mount(job));
    }

    /// Whether a mount of `image` holds the slot (any of its children, or its
    /// mkdir).
    fn in_flight(&self, image: &Path) -> bool {
        self.ops
            .values()
            .any(|op| op.kind.job().is_some_and(|job| job.image == image))
    }

    /// The job of the mount of `image` that holds the slot, if any; what it
    /// holds reaches the row's [`Settle`] when it ends.
    fn in_flight_mut(&mut self, image: &Path) -> Option<&mut MountJob> {
        self.ops
            .values_mut()
            .find_map(|op| op.kind.job_mut().filter(|job| job.image == image))
    }

    fn live_mountpoint(&self, image: &Path) -> Option<PathBuf> {
        self.live
            .iter()
            .find(|l| l.entry.image == image)
            .map(|l| l.entry.mountpoint.clone())
    }

    fn edit_record(&mut self, image: &Path, edit: impl FnOnce(&mut ImageRecord)) {
        let mut record = self
            .images
            .get(image)
            .cloned()
            .unwrap_or_else(|| ImageRecord::new(image.to_owned(), unix_now()));
        edit(&mut record);
        match self.images.put(record) {
            Ok(()) => self.save_images(),
            Err(e) => tracing::warn!(error = %e, "image record not stored"),
        }
    }

    fn eject(&mut self, mountpoint: PathBuf) {
        if self.ejecting.contains(&mountpoint)
            || self.live.iter().any(|l| {
                l.entry.mountpoint == mountpoint && self.converts.contains_key(&l.entry.image)
            })
        {
            return;
        }
        let cmd = match self.cli(&["eject"], &[&mountpoint]) {
            Ok(cmd) => cmd,
            Err(why) => {
                tracing::warn!(%why, "eject refused");
                return;
            }
        };
        let image = self
            .live
            .iter()
            .find(|l| l.entry.mountpoint == mountpoint)
            .map(|l| l.entry.image.clone());
        if let Some(image) = &image {
            self.activity.insert(image.clone(), Activity::Ejecting);
        }
        self.ejecting.insert(mountpoint.clone());
        let bound = self.cfg.limits.eject;
        self.launch_child(OpKind::Eject { mountpoint, image }, cmd, bound);
    }

    fn ejected(&mut self, mountpoint: &Path, image: Option<PathBuf>, outcome: EjectOutcome) {
        tracing::info!(mountpoint = %mountpoint.display(), ?outcome, "eject");
        let Some(image) = image else { return };
        match outcome {
            EjectOutcome::Closed => {
                self.settling.push(Settle {
                    image,
                    after: Instant::now(),
                    open_after: false,
                    note: None,
                });
                self.nudge_poller();
            }
            // Still mounted (or unknown): the row goes back to what the
            // registry says, with the reason (Q6) until the next eject.
            EjectOutcome::Busy(_) | EjectOutcome::Failed(_) | EjectOutcome::NoAnswer => {
                if self.activity.get(&image) == Some(&Activity::Ejecting)
                    && let Some(note) = outcome.note()
                {
                    self.activity.insert(image, Activity::EjectFailed(note));
                }
            }
        }
    }

    /// Opens the mount point of a live entry in Finder; anything else is
    /// refused (D42: only a mount the registry vouches for).
    fn open_live(&mut self, mountpoint: &Path) {
        if self.live.iter().any(|l| l.entry.mountpoint == mountpoint) {
            self.open(mountpoint.as_os_str());
        } else {
            tracing::warn!(mountpoint = %mountpoint.display(), "not opened: not a live mount");
        }
    }

    fn open(&mut self, target: &OsStr) {
        let what = target.to_string_lossy().into_owned();
        match child::open(&self.cfg.home, target) {
            Ok(cmd) => {
                let bound = self.cfg.limits.short;
                self.launch_child(OpKind::Open { what }, cmd, bound);
            }
            Err(why) => tracing::warn!(%what, %why, "not opened"),
        }
    }

    fn check_version(&mut self) {
        match self.cli(&["--version"], &[]) {
            Ok(cmd) => {
                let bound = self.cfg.limits.short;
                self.launch_child(OpKind::Version, cmd, bound);
            }
            Err(why) => self.setup = Setup::CantStart(why),
        }
    }

    /// Reads Start at login on a worker; with `Some(on)`, changes it first.
    /// At start (`None`) it also moves a login item that names an old bundle
    /// path (step 7's `refresh_on_start`).
    fn read_login(&mut self, set: Option<bool>) {
        let home = self.cfg.home.clone();
        let bundle = self.cfg.bundle.clone();
        let rule = self.cfg.login_rule;
        let items = Arc::clone(&self.cfg.login_items);
        self.launch(OpKind::Login, self.cfg.limits.short, move |_| {
            let bundle = bundle.as_deref();
            let changed = match set {
                Some(true) => login::enable(&*items, rule, &home, bundle).map(drop),
                Some(false) => login::disable(&*items),
                None => login::refresh_on_start(&*items, rule, &home, bundle).map(drop),
            };
            // Only a change the user asked for has an error to show.
            let error = match changed {
                Err(e) => {
                    tracing::warn!(error = %e, "start at login");
                    set.is_some().then(|| e.to_string())
                }
                Ok(()) => None,
            };
            OpResult::Login(login::state(&*items, rule, &home, bundle), error)
        });
    }

    // ---- Mount at start ------------------------------------------------------------------

    /// Queues Mount at start's first pass or its login retry when one is due.
    fn mount_at_start(&mut self) {
        let refused = self
            .autostart
            .queued()
            .iter()
            .any(|p| matches!(self.outcomes.get(p), Some(MountOutcome::Refused(_))));
        let due = self.autostart.due(
            Instant::now(),
            self.registry_read,
            self.at_start_running(),
            self.cfg.limits.login_retry,
            refused,
        );
        let images = match due {
            Due::Nothing => return,
            Due::FirstPass => {
                // Those that will prompt wait for all the others, the retry
                // included, so a prompt never delays one that needs none.
                let (prompting, pass): (Vec<_>, Vec<_>) =
                    autostart::first_pass(&self.images, |p| self.skip_at_start(p))
                        .into_iter()
                        .partition(|p| self.will_prompt(p));
                self.autostart.first_pass_queued(&pass, prompting);
                pass
            }
            Due::Retry => autostart::retry(
                self.autostart.queued(),
                &self.images,
                |p| matches!(self.outcomes.get(p), Some(MountOutcome::Refused(_))),
                |p| self.skip_at_start(p),
            ),
            Due::Prompting => {
                let mut prompting = self.autostart.take_prompting();
                prompting.retain(|p| !self.skip_at_start(p));
                prompting
            }
        };
        tracing::info!(?due, images = images.len(), "mount at start");
        for image in images {
            self.activity.insert(image.clone(), Activity::Waiting);
            self.queue
                .push_auto(Work::Mount(MountJob::new(image, true)));
        }
    }

    /// Whether a Mount-at-start job waits or holds the slot.
    fn at_start_running(&self) -> bool {
        self.queue.has_auto()
            || self
                .ops
                .values()
                .any(|op| op.kind.job().is_some_and(|job| job.at_start))
    }

    /// Whether mounting `image` at start shows a prompt: its saved key is the
    /// only way in the App has, and this OS may prompt on its own.
    fn will_prompt(&self, image: &Path) -> bool {
        !self.cfg.prompt_needs_window
            && self
                .images
                .get(image)
                .is_some_and(|r| r.encrypted && r.use_saved_key && r.key_file.is_none())
    }

    /// An image Mount at start leaves alone: live, blocked (D49), being
    /// converted, or already queued or being mounted.
    fn skip_at_start(&self, image: &Path) -> bool {
        self.converts.contains_key(image)
            || self.live_mountpoint(image).is_some()
            || self.blocked.contains(image)
            || self.queue.contains(image)
            || self.in_flight(image)
    }

    // ---- the mount slot ------------------------------------------------------------------

    /// Starts the next queued work when the slot is free.
    fn pump(&mut self) {
        while self.slot.is_none() {
            let Some(work) = self.queue.pop() else { return };
            match work {
                Work::Mount(job) => self.start_mount(job),
                Work::Trial => self.start_trial(),
            }
        }
    }

    fn start_mount(&mut self, job: MountJob) {
        if self.converts.contains_key(&job.image) {
            return;
        }
        if self.live_mountpoint(&job.image).is_some() {
            // Mounted elsewhere while it waited.
            self.activity.remove(&job.image);
            return;
        }
        // Turned off or forgotten while it waited.
        if job.at_start
            && !self
                .images
                .get(&job.image)
                .is_some_and(|r| r.mount_at_start)
        {
            if self.activity.get(&job.image) == Some(&Activity::Waiting) {
                self.activity.remove(&job.image);
            }
            return;
        }
        self.activity.insert(job.image.clone(), Activity::Mounting);
        let cmd = match self.cli(&["unlock-info"], &[&job.image]) {
            Ok(cmd) => cmd,
            Err(why) => return self.ended(&job, MountOutcome::Failed(why)),
        };
        let bound = self.cfg.limits.unlock_info;
        let io = Io {
            input: None,
            capture: true,
        };
        let id = self.launch_child_io(OpKind::Info { job }, cmd, bound, io);
        self.hold_slot(id);
    }

    /// `unlock-info` answered for `job`: mount it, or say why not.
    fn described(&mut self, mut job: MountJob, exit: &Exit, output: &str) {
        if !matches!(exit, Exit::Code { code: 0, .. }) {
            let outcome = jobs::mount_outcome(exit);
            return self.ended(&job, outcome);
        }
        let info = match UnlockInfo::decode(output) {
            Ok(info) => info,
            Err(e) => return self.ended(&job, MountOutcome::Failed(e.to_string())),
        };
        self.can_save = Some(info.cannot_save.is_none());
        if info.encrypted {
            self.remember_encrypted(&job.image);
        }
        let may_prompt = !self.cfg.prompt_needs_window
            || (!job.at_start && self.cfg.prompt_window.get().is_some());
        let next = jobs::next(&job, self.images.get(&job.image), &info, may_prompt);
        job.info = Some(info);
        match next {
            Next::Locked(why) => self.ended(&job, MountOutcome::Locked(why, None)),
            Next::Mount(way) => {
                job.used = way;
                match &job.used {
                    Some(way @ (Way::KeyFile(_) | Way::RecoveryCode(_))) if job.save_key => {
                        let way = way.clone();
                        self.save_key(job, &way);
                    }
                    _ => self.place(job),
                }
            }
        }
    }

    fn remember_encrypted(&mut self, image: &Path) {
        if let Some(record) = self.images.get_mut(image)
            && !record.encrypted
        {
            record.encrypted = true;
            self.save_images();
        }
    }

    /// Saves a key on this computer before the mount (the volume can't be
    /// changed once it is mounted).
    fn save_key(&mut self, job: MountJob, way: &Way) {
        let (extra, input) = jobs::way_args(way, None);
        let mut args: Vec<OsString> = vec!["key".into(), "save".into()];
        args.extend(extra);
        let cmd = match self.cli(&args, &[&job.image]) {
            Ok(cmd) => cmd,
            Err(why) => return self.ended(&job, MountOutcome::Failed(why)),
        };
        let bound = self.cfg.limits.mount;
        let io = Io {
            input,
            capture: false,
        };
        let id = self.launch_child_io(OpKind::SaveKey { job }, cmd, bound, io);
        self.hold_slot(id);
    }

    /// `key save` ended. A wrong or missing key ends the job; any other
    /// failure only means no key was saved, and the volume still mounts.
    fn key_saved(&mut self, mut job: MountJob, exit: &Exit) {
        match jobs::mount_outcome(exit) {
            MountOutcome::Mounted => {
                if let Some(record) = self.images.get_mut(&job.image) {
                    record.use_saved_key = true;
                    self.save_images();
                }
            }
            outcome @ (MountOutcome::Locked(..) | MountOutcome::NoAnswer) => {
                return self.ended(&job, outcome);
            }
            _ => {
                let line = jobs::cli_line(exit).unwrap_or_else(|| "chonkfs stopped".into());
                tracing::warn!(image = %job.image.display(), %line, "the key wasn't saved");
                job.not_saved = Some(line);
            }
        }
        self.place(job);
    }

    /// Picks the mount point of `job` and starts the mount.
    fn place(&mut self, job: MountJob) {
        let location = self.images.get(&job.image).and_then(|r| r.location.clone());
        // Read fresh: the snapshot's set is up to a poll old.
        let in_use = match self.cfg.target {
            TargetKind::DriveLetters => self.cfg.letters.read(),
            TargetKind::Folders => 0,
        };
        let target = job_target(
            self.cfg.target,
            in_use,
            &job,
            location.as_deref(),
            self.settings.default_folder.as_deref(),
        );
        match target {
            Err(e) => self.ended(&job, MountOutcome::Failed(e.to_string())),
            Ok(Target::Explicit(at)) => self.start_mount_child(job, Some(&at)),
            Ok(Target::CliDefault) => self.start_mount_child(job, None),
            Ok(Target::InFolder { dir }) => {
                let make = dir.clone();
                let id = self.launch(
                    OpKind::Mkdir { job, dir },
                    self.cfg.limits.short,
                    move |_| OpResult::Made(jobs::make_mount_dir(&make)),
                );
                self.hold_slot(id);
            }
        }
    }

    fn start_mount_child(&mut self, job: MountJob, at: Option<&Path>) {
        let mut paths: Vec<&Path> = vec![&job.image];
        paths.extend(at);
        let (extra, input) = job.used.as_ref().map_or_else(Default::default, |way| {
            jobs::way_args(way, self.cfg.prompt_window.get())
        });
        let mut args: Vec<OsString> = vec!["mount".into()];
        args.extend(extra);
        let cmd = match self.cli(&args, &paths) {
            Ok(cmd) => cmd,
            Err(why) => return self.ended(&job, MountOutcome::Failed(why)),
        };
        let mut bound = self.cfg.limits.mount;
        if job.used == Some(Way::SavedKey) {
            bound += UNLOCK_PROMPT_LONGEST;
        }
        let io = Io {
            input,
            capture: false,
        };
        let id = self.launch_child_io(OpKind::Mount { job }, cmd, bound, io);
        self.hold_slot(id);
    }

    fn start_trial(&mut self) {
        self.setup = Setup::Checking;
        let trial = Trial {
            cli: self.cfg.cli.clone(),
            home: self.cfg.home.clone(),
            root: self.cfg.trial_root.clone(),
            short: self.cfg.limits.short,
            mount: self.cfg.limits.mount,
            eject: self.cfg.limits.eject,
            target: self.cfg.target,
            letters: self.cfg.letters.clone(),
        };
        let longest = trial.longest();
        let id = self.launch(OpKind::Trial, longest, move |tx| {
            let abandon = |c: Child| {
                let _ = tx.send(Msg::Abandoned(c));
            };
            OpResult::Setup(trial.run(&abandon))
        });
        self.hold_slot(id);
    }

    /// The op `id` holds the slot, if it is still running (a worker that
    /// couldn't start has already finished).
    fn hold_slot(&mut self, id: OpId) {
        if self.ops.contains_key(&id) {
            self.slot = Some(id);
        }
    }

    /// A mount attempt is over: its row shows the outcome.
    fn ended(&mut self, job: &MountJob, outcome: MountOutcome) {
        tracing::info!(image = %job.image.display(), ?outcome, at_start = job.at_start, "mount");
        match &outcome {
            MountOutcome::Mounted => {
                self.record_mounted(job);
                self.settling.push(Settle {
                    image: job.image.clone(),
                    after: Instant::now(),
                    open_after: job.open_after,
                    note: job.not_saved.clone().map(EjectNote::KeyNotSaved),
                });
                self.nudge_poller();
            }
            MountOutcome::NoAnswer => {
                self.blocked.insert(job.image.clone());
            }
            MountOutcome::Locked(..) => self.locked_serial += 1,
            _ => {}
        }
        if let Some(activity) = outcome.activity(job, self.locked_serial) {
            self.activity.insert(job.image.clone(), activity);
        }
        self.outcomes.insert(job.image.clone(), outcome);
    }

    /// What a successful mount adds to the record: how the user wants it
    /// opened next time, and whether it is encrypted.
    fn record_mounted(&mut self, job: &MountJob) {
        if let Some(r) = self.images.get_mut(&job.image) {
            r.last_used = unix_now();
            match &job.info {
                Some(info) if info.encrypted => {
                    r.encrypted = true;
                    if let Some(Way::KeyFile(path)) = &job.chosen {
                        r.key_file = job.keep_key_file.then(|| path.clone());
                    }
                    if job.used == Some(Way::SavedKey) {
                        r.use_saved_key = true;
                    }
                }
                // Plain, and the user said so if it was encrypted before.
                Some(_) => {
                    r.encrypted = false;
                    r.key_file = None;
                    r.use_saved_key = false;
                }
                None => {}
            }
        }
        self.save_images();
    }

    // ---- conversions ---------------------------------------------------------------------

    /// Starts encrypting or decrypting `image`, unless it is in use.
    fn start_conversion(&mut self, image: PathBuf, request: Request) {
        let busy = self.converts.contains_key(&image)
            || self.live_mountpoint(&image).is_some()
            || self.queue.contains(&image)
            || self.in_flight(&image);
        if busy {
            tracing::warn!(image = %image.display(), "not converted: the volume is in use");
            return;
        }
        let kind = request.kind();
        if request.key_path().is_some_and(|p| !p.is_absolute()) {
            tracing::warn!("a relative key file is not used");
            return;
        }
        // A row to show it on, and no click of Mount at start meanwhile.
        self.edit_record(&image, |_| {});
        self.autostart.no_prompt_for(&image);
        // What the try before left is asked no more: the row is this one's.
        self.looks.remove(&image);
        let unresolved = matches!(
            self.activity.get(&image),
            Some(Activity::ConvertFailed { kind: of, after, .. })
                if *of == kind && after.unknown()
        );
        let (args, input) = request.args(self.cfg.prompt_window.get());
        let started = self.cli(&args, &[&image]).and_then(|cmd| {
            let (tx, of) = (self.tx.clone(), image.clone());
            convert::start(request, cmd, input, move |event| {
                let _ = tx.send(Msg::Convert(of.clone(), event));
            })
        });
        match started {
            Ok(mut conversion) => {
                conversion.unresolved = unresolved;
                self.converts.insert(image.clone(), conversion);
                self.show_converting(&image, kind, ConvertStep::Preparing, false);
            }
            Err(line) => {
                // It never ran.
                let failed = Activity::ConvertFailed {
                    kind,
                    line,
                    why: None,
                    after: if unresolved {
                        After::Unresolved
                    } else {
                        After::NotBegun
                    },
                    made_key: None,
                };
                self.activity.insert(image, failed);
            }
        }
    }

    fn show_converting(
        &mut self,
        image: &Path,
        kind: ConvertKind,
        step: ConvertStep,
        cancelling: bool,
    ) {
        self.activity.insert(
            image.to_owned(),
            Activity::Converting(Converting {
                kind,
                step,
                cancelling,
            }),
        );
    }

    /// The step shown for `image`, while it is being converted.
    fn convert_step(&self, image: &Path) -> Option<&Converting> {
        match self.activity.get(image) {
            Some(Activity::Converting(converting)) => Some(converting),
            _ => None,
        }
    }

    fn conversion_said(&mut self, image: &Path, event: convert::Event) {
        let Some(conversion) = self.converts.get_mut(image) else {
            return;
        };
        conversion.note(&event);
        let kind = conversion.request.kind();
        let cancelling = conversion.cancelled;
        let step = self.convert_step(image).map(|c| c.step.clone());
        match event {
            convert::Event::Code(code) if !cancelling => {
                self.show_converting(image, kind, ConvertStep::SaveCode(code), false);
            }
            // With no code to save, nothing waits for the user.
            convert::Event::Ready if step == Some(ConvertStep::Preparing) && !cancelling => {
                if let Some(conversion) = self.converts.get_mut(image) {
                    conversion.go();
                }
                let working = ConvertStep::Working { done: 0, total: 0 };
                self.show_converting(image, kind, working, false);
            }
            convert::Event::Progress { done, total } => {
                // A code still waiting to be saved stays on screen.
                if let Some(ConvertStep::Working {
                    done: was,
                    total: of,
                }) = step
                    && permille(was, of) == permille(done, total)
                {
                    return;
                }
                if matches!(step, Some(ConvertStep::Working { .. })) {
                    let working = ConvertStep::Working { done, total };
                    self.show_converting(image, kind, working, cancelling);
                }
            }
            convert::Event::Ended(exit) => self.conversion_ended(image, &exit),
            // Noted already, or not wanted now.
            _ => {}
        }
    }

    fn code_saved(&mut self, image: &Path) {
        let Some(Converting {
            kind,
            step: ConvertStep::SaveCode(_),
            ..
        }) = self.convert_step(image)
        else {
            return;
        };
        let kind = *kind;
        if let Some(conversion) = self.converts.get_mut(image) {
            conversion.go();
            // The code leaves the App's state here.
            let working = ConvertStep::Working { done: 0, total: 0 };
            self.show_converting(image, kind, working, false);
        }
    }

    fn cancel_conversion(&mut self, image: &Path) {
        let Some(conversion) = self.converts.get_mut(image) else {
            return;
        };
        conversion.cancel();
        let kind = conversion.request.kind();
        let step = match self.convert_step(image).map(|c| &c.step) {
            Some(step @ ConvertStep::Working { .. }) => step.clone(),
            _ => ConvertStep::Preparing,
        };
        self.show_converting(image, kind, step, true);
    }

    /// A conversion's child is gone. What the App says of the volume then
    /// follows [`After`]: "as it was" only on the CLI's `unchanged` line and
    /// an exit by itself; anything else is not known, and the App looks.
    fn conversion_ended(&mut self, image: &Path, exit: &Exit) {
        let Some(conversion) = self.converts.remove(image) else {
            return;
        };
        let kind = conversion.request.kind();
        let worked = conversion.done || matches!(exit, Exit::Code { code: 0, .. });
        tracing::info!(image = %image.display(), ?kind, worked, "conversion ended");
        if !worked {
            // Its last line is its own account only if it ended by itself:
            // before a signal it may be any warning.
            let by_itself = matches!(exit, Exit::Code { .. });
            let proven = conversion.unchanged && by_itself;
            let made_key = conversion.made_key();
            if proven && conversion.cancelled {
                let stopped = Activity::ConvertStopped { kind, made_key };
                self.activity.insert(image.to_owned(), stopped);
                return;
            }
            // A cancel that came too late, or one whose end proves nothing,
            // is a failure the user has to read about.
            let after = if proven {
                After::AsItWas
            } else if conversion.already && by_itself {
                After::AlreadyEncrypted
            } else if conversion.started {
                After::Looking
            } else if conversion.unresolved {
                After::Unresolved
            } else {
                After::NotBegun
            };
            let line = by_itself.then(|| jobs::cli_line(exit)).flatten();
            let failed = Activity::ConvertFailed {
                kind,
                line: line.unwrap_or_else(|| crate::model::NO_WORD.into()),
                why: match exit {
                    Exit::Code { code, .. } => jobs::lock_of(*code),
                    _ => None,
                },
                after,
                made_key,
            };
            self.activity.insert(image.to_owned(), failed);
            match after {
                After::Looking => self.look_after(image, &conversion.request, !by_itself),
                After::AlreadyEncrypted => self.edit_record(image, |r| r.encrypted = true),
                _ => {}
            }
            return;
        }
        self.activity.insert(
            image.to_owned(),
            Activity::Converted {
                kind,
                save_failed: false,
            },
        );
        match conversion.request.clone() {
            Request::Encrypt {
                key: EncryptKey::New(path) | EncryptKey::Existing(path),
                keep_key_file,
                save_key,
                ..
            } => {
                self.edit_record(image, |r| {
                    r.encrypted = true;
                    r.key_file = keep_key_file.then_some(path);
                    r.use_saved_key = false;
                });
                if save_key {
                    self.check_saved_key(image);
                }
            }
            Request::Decrypt { .. } => self.edit_record(image, |r| {
                r.encrypted = false;
                r.key_file = None;
                r.use_saved_key = false;
            }),
        }
    }

    /// Asks what `image` is after a conversion that didn't say how it ended.
    /// The CLI had been told to go, so it got past its refusals: the volume
    /// was plain before an encryption, and encrypted before a decryption.
    /// `killed`: see [`Look::killed`].
    fn look_after(&mut self, image: &Path, request: &Request, killed: bool) {
        let kind = request.kind();
        let key_file = match request {
            Request::Encrypt {
                key: EncryptKey::New(path) | EncryptKey::Existing(path),
                keep_key_file: true,
                ..
            } => Some(path.clone()),
            _ => None,
        };
        self.last_look += 1;
        let look = Look {
            image: image.to_owned(),
            kind,
            number: self.last_look,
            killed,
            key_file,
        };
        self.looks.insert(look.image.clone(), look.number);
        let cmd = match self.cli(&["unlock-info"], &[image]) {
            Ok(cmd) => cmd,
            Err(why) => {
                tracing::warn!(%why, "can't look at a volume after its conversion");
                return self.looked_after(look, None);
            }
        };
        let bound = self.cfg.limits.unlock_info;
        let io = Io {
            input: None,
            capture: true,
        };
        self.launch_child_io(OpKind::LookAfter(look), cmd, bound, io);
    }

    /// The App's own look at a volume whose conversion ended without proof:
    /// `encrypted` is what it is now, `None` if that can't be told. A volume
    /// found converted is recorded as such, but only what a conversion that was
    /// killed can have left lowers the guard: after a CLI that ended by itself
    /// and called nothing its own, a volume that turns up unencrypted is still
    /// one to ask about before it is mounted (D4), and the key file may be for
    /// another one.
    fn looked_after(&mut self, look: Look, encrypted: Option<bool>) {
        let Look {
            image,
            kind,
            number,
            killed,
            key_file,
        } = look;
        // Only the look the row waits for: a new try may have begun since, and
        // have ended with a look of its own.
        if self.looks.get(&image) != Some(&number) {
            return;
        }
        self.looks.remove(&image);
        let Some(Activity::ConvertFailed { after, .. }) = self.activity.get_mut(&image) else {
            return;
        };
        if *after != After::Looking {
            return;
        }
        let found = encrypted.map_or(After::NotKnown, |encrypted| After::Found { encrypted });
        *after = found;
        tracing::info!(image = %image.display(), ?kind, ?found, "looked after a conversion");
        let encrypting = kind == ConvertKind::Encrypt;
        if found.converted(kind) && (encrypting || killed) {
            self.edit_record(&image, |r| {
                r.encrypted = encrypting;
                r.key_file = key_file.filter(|_| killed);
                r.use_saved_key = false;
            });
        }
    }

    /// Asks whether this computer can save a key. No answer leaves it unknown,
    /// and then none is offered. Asked again each time a sheet needs it: the
    /// owner may have set up Windows Hello meanwhile.
    fn ask_can_save(&mut self, image: &Path) {
        let asked = |op: &Op| matches!(op.kind, OpKind::CanSave);
        if self.ops.values().any(asked) {
            return;
        }
        let cmd = match self.cli(&["unlock-info"], &[image]) {
            Ok(cmd) => cmd,
            Err(why) => return tracing::warn!(%why, "can't ask whether a key can be saved"),
        };
        let bound = self.cfg.limits.unlock_info;
        let io = Io {
            input: None,
            capture: true,
        };
        self.launch_child_io(OpKind::CanSave, cmd, bound, io);
    }

    /// The CLI saves a key after `done`, so whether it did is asked.
    fn check_saved_key(&mut self, image: &Path) {
        let cmd = match self.cli(&["unlock-info"], &[image]) {
            Ok(cmd) => cmd,
            Err(why) => {
                tracing::warn!(%why, "can't check the saved key");
                return self.key_checked(image, false);
            }
        };
        let bound = self.cfg.limits.unlock_info;
        let io = Io {
            input: None,
            capture: true,
        };
        let image = image.to_owned();
        self.launch_child_io(OpKind::SavedCheck { image }, cmd, bound, io);
    }

    fn key_checked(&mut self, image: &Path, saved: bool) {
        if saved {
            self.edit_record(image, |r| r.use_saved_key = true);
        } else if let Some(Activity::Converted { save_failed, .. }) = self.activity.get_mut(image) {
            *save_failed = true;
        }
    }

    // ---- the registry --------------------------------------------------------------------

    fn polled(&mut self, polled: Polled) {
        self.letters_in_use = polled.letters;
        let live = match polled.live {
            Ok(live) => {
                self.poll_error = None;
                self.registry_read = true;
                live
            }
            Err(why) => {
                if self.poll_error.as_ref() != Some(&why) {
                    tracing::warn!(%why, "can't read the registry");
                    self.poll_error = Some(why);
                }
                return;
            }
        };
        let mut save = false;
        // D30: an image seen mounted and now gone keeps its last figures.
        for old in &self.live {
            let gone = !live.iter().any(|l| l.entry.image == old.entry.image);
            if let (true, Some(totals)) = (gone, old.status.as_ref().and_then(totals_of))
                && let Some(record) = self.images.get_mut(&old.entry.image)
            {
                record.totals = Some(totals);
                save = true;
            }
        }
        let entries: Vec<_> = live.iter().map(|l| l.entry.clone()).collect();
        save |= self.images.merge_registry(
            &entries,
            self.settings.default_folder.as_deref(),
            Some(&self.cfg.trial_root),
            unix_now(),
        );
        self.live = live;

        // Mounts and ejects that this reading already shows.
        let settled: Vec<Settle> = {
            let (done, rest) = std::mem::take(&mut self.settling)
                .into_iter()
                .partition(|s| polled.started >= s.after);
            self.settling = rest;
            done
        };
        for s in settled {
            if matches!(
                self.activity.get(&s.image),
                Some(Activity::Mounting | Activity::Ejecting)
            ) {
                self.activity.remove(&s.image);
                if let Some(note) = s.note {
                    self.activity
                        .insert(s.image.clone(), Activity::EjectFailed(note));
                }
            }
            if s.open_after
                && let Some(mountpoint) = self.live_mountpoint(&s.image)
            {
                self.open(mountpoint.as_os_str());
            }
        }
        if save {
            self.save_images();
        }
    }

    // ---- files and the snapshot -----------------------------------------------------------

    fn ensure_state_dir(&self) -> bool {
        let dir = state::state_dir(&self.cfg.home);
        match platform::dir_builder(STATE_DIR_MODE)
            .recursive(true)
            .create(&dir)
        {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "can't create the state folder");
                false
            }
        }
    }

    /// Saves the images file, with the latest figures of every mounted image
    /// (D30: any save carries them).
    fn save_images(&mut self) {
        for live in &self.live {
            if let Some(totals) = live.status.as_ref().and_then(totals_of)
                && let Some(record) = self.images.get_mut(&live.entry.image)
            {
                record.totals = Some(totals);
            }
        }
        if !self.ensure_state_dir() {
            return;
        }
        if let Err(e) = self.images.save(&state::images_path(&self.cfg.home)) {
            tracing::warn!(error = %e, "can't save the images");
        }
    }

    fn save_settings(&mut self) {
        if self.ensure_state_dir()
            && let Err(e) = self.settings.save(&state::settings_path(&self.cfg.home))
        {
            tracing::warn!(error = %e, "can't save the settings");
        }
        // Any other save carries the figures too (D30).
        self.save_images();
    }

    /// Hands the surfaces a snapshot when it differs from the last one.
    fn publish(&mut self) {
        let snapshot = model::build(
            &Inputs {
                images: &self.images,
                live: &self.live,
                activity: &self.activity,
                default_folder: self.settings.default_folder.as_deref(),
                setup: &self.setup,
                login: &self.login,
                login_error: self.login_error.as_deref(),
                target: self.cfg.target,
                letters_in_use: self.letters_in_use,
                can_save: self.can_save,
            },
            unix_now(),
        );
        if self.last_published.as_deref() == Some(&snapshot) {
            return;
        }
        let snapshot = Arc::new(snapshot);
        self.last_published = Some(Arc::clone(&snapshot));
        (self.sink)(snapshot);
    }
}

/// The mount point of `job`. A user-started mount (a click, a document) of an
/// image whose saved drive letter is taken is an error: the sheet asks first
/// and nothing mounts on another letter by itself (D5). A Mount at start never
/// moves a saved letter either: it goes to the CLI as it is, and the CLI's
/// refusal of a taken letter is the failure the row shows (D5, F5).
fn job_target(
    kind: TargetKind,
    in_use: LettersInUse,
    job: &MountJob,
    location: Option<&Path>,
    default_folder: Option<&Path>,
) -> Result<Target, ResolveError> {
    let keeps_saved_letter = job.at_start && location.and_then(mountpoint::letter_of).is_some();
    let in_use = if keeps_saved_letter { 0 } else { in_use };
    mountpoint::resolve_for(kind, in_use, &job.image, location, default_folder)
}

/// `done` of `total` in thousandths, for publishing only visible progress.
fn permille(done: u64, total: u64) -> u64 {
    let whole = u128::from(total.max(1));
    u64::try_from(u128::from(done.min(total)) * 1000 / whole).unwrap_or(1000)
}

fn unexpected(result: &OpResult) {
    tracing::error!(?result, "a worker answered with the wrong kind of result");
}

// only-on: macos, linux: the harness is a `/bin/sh` fake CLI and Unix modes; Windows runs the real CLI in tests/mount.rs
#[cfg(test)]
#[cfg(unix)]
mod tests {
    //! The controller driven end to end with a fake `chonkfs`: a `/bin/sh`
    //! script that answers by the image's name (`ok…` exits 0, `refuse…` 2,
    //! `unsure…` 3, `hang…` waits while its flag file exists). Teardown removes
    //! every flag and waits for the scripts to end, so nothing is left running.
    //!
    //! Where the fake ends a conversion without `done`, it says what the real
    //! CLI says: `replay NAME` writes the lines of an outcome of the CLI's
    //! `tests/outcomes.txt` (`crate::model::said`) and ends as it did. The
    //! modes `replay:NAME` and `stopped:NAME` (after it was told to stop) pick
    //! one; `mute` ends without a word after a stop, and the `die-…` modes are
    //! a child that breaks, with a line no CLI says.

    use std::fs::{self, File};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc::Receiver;

    use super::*;
    use crate::model::{Attention, Lock, Locked, RowState, Secret, said};

    const WAIT: Duration = Duration::from_secs(10);

    const FAKE: &str = r#"#!/bin/sh
d='@DIR@'
all="$*"
echo "$all" >> "$d/calls"
cmd="$1"; shift
while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done
[ "$1" = "--" ] && shift
case "$all" in
*--recovery-code*) IFS= read -r code; echo "$code" >> "$d/stdin" ;;
esac
case "$cmd" in
--version) exit 0 ;;
unlock-info)
  name=$(basename "$1" .chonk)
  if [ -e "$d/info/$name.none" ]; then echo "chonkfs: can't open $1" >&2; exit 2; fi
  if [ -e "$d/info/$name" ]; then found=$(cat "$d/info/$name"); else
    found=$(printf 'encrypted=no\nways=\nsaved_key=no\ncan_save=no\n'); fi
  if hold=$(cat "$d/flags/look-$name" 2>/dev/null); then
    mv "$d/flags/look-$name" "$d/held-$hold"
    while [ -e "$d/held-$hold" ]; do sleep 0.05; done
  fi
  printf '%s\n' "$found"
  exit 0 ;;
key)
  name=$(basename "$1" .chonk)
  case "$name" in
  *nosave*) echo "chonkfs: no Hello here" >&2; exit 2 ;;
  *wrongsave*) echo "chonkfs: that key doesn't open it" >&2; exit 21 ;;
  esac
  exit 0 ;;
encrypt|decrypt)
  name=$(basename "$1" .chonk)
  mode=$(cat "$d/convert/$name" 2>/dev/null)
  say() { printf '%s\n' "$1"; }
  die() { echo "chonkfs: $name broke $mode" >&2; exit 2; }
  replay() {
    cat "$d/replay/$1.err" >&2
    cat "$d/replay/$1.out"
    end=$(cat "$d/replay/$1.end")
    [ "$end" = killed ] && kill -9 $$
    exit "$end"
  }
  [ "$mode" = die-early ] && die
  case "$mode" in refused:*) replay "${mode#refused:}" ;; esac
  case "$all" in *--new-key-file*) say key-file ;; esac
  if [ "$mode" = early ]; then
    IFS= read -r line; echo "$line" >> "$d/cancelled"; replay stopped-early
  fi
  if [ "$cmd" = encrypt ]; then say "recovery-code CODE-$name"; fi
  [ "$mode" = die-code ] && die
  say ready
  [ "$mode" = die-ready ] && die
  IFS= read -r line || { echo eof >> "$d/cancelled"; replay stopped; }
  [ "$line" = go ] || { echo "$line" >> "$d/cancelled"; replay stopped; }
  echo "$line" >> "$d/go"
  say "progress 5 10"
  case "$mode" in
  die-progress) die ;;
  slow)
    while IFS= read -r line; do echo "$line" >> "$d/cancelled"; done
    echo eof >> "$d/cancelled"; replay stopped ;;
  replay:*) replay "${mode#replay:}" ;;
  stopped:*)
    while IFS= read -r line; do :; done
    replay "${mode#stopped:}" ;;
  mute)
    while IFS= read -r line; do :; done
    exit 2 ;;
  held) while [ -e "$d/flags/$name" ]; do sleep 0.05; done ;;
  esac
  say done
  [ "$mode" = die-after-done ] && exit 1
  exit 0 ;;
create) exit 0 ;;
eject)
  if [ -e "$d/eject_fails" ]; then echo "chonkfs: it is busy" >&2; exit 1; fi
  exit 0 ;;
mount)
  name=$(basename "$1" .chonk)
  if [ -n "$(ls "$d/running")" ]; then echo "overlap $name" >> "$d/calls"; fi
  touch "$d/running/$name"
  case "$name" in
  *wrongkey*) echo "chonkfs: that key doesn't open it" >&2; rc=21 ;;
  *cancel*) echo "chonkfs: the prompt was cancelled" >&2; rc=22 ;;
  *lostkey*) echo "chonkfs: can't read the key file /k/gone: no such file" >&2; rc=23 ;;
  ok*|trial) rc=0 ;;
  refuse*) echo "chonkfs: refused $name" >&2; rc=2 ;;
  unsure*) echo "chonkfs: unsure $name" >&2; rc=3 ;;
  hang*) while [ -e "$d/flags/$name" ]; do sleep 0.05; done; rc=0 ;;
  *) rc=1 ;;
  esac
  rm -f "$d/running/$name"
  exit $rc ;;
esac
exit 1
"#;

    fn test_limits() -> Limits {
        Limits {
            mount: Duration::from_secs(10),
            unlock_info: Duration::from_secs(10),
            eject: Duration::from_secs(5),
            short: Duration::from_secs(5),
            poll: Duration::from_millis(100),
            login_retry: Duration::from_secs(1),
        }
    }

    struct Harness {
        dir: tempfile::TempDir,
        home: PathBuf,
        /// The window a prompt may belong to, as the host would set it.
        window: PromptWindow,
        rx: Receiver<Arc<Snapshot>>,
        /// The newest snapshot taken off `rx`.
        seen: std::cell::RefCell<Option<Arc<Snapshot>>>,
        ctl: Option<Controller>,
        /// Locks of registry entries this test holds live.
        _live: Vec<File>,
    }

    impl Harness {
        fn new(limits: Limits) -> Harness {
            Self::with_script(limits, FAKE)
        }

        fn with_script(limits: Limits, script: &str) -> Harness {
            let (dir, cli) = Self::prepare(script);
            Self::start(dir, cli, limits, false)
        }

        /// A temp dir with the fake CLI in it, nothing started.
        fn prepare(script: &str) -> (tempfile::TempDir, PathBuf) {
            let dir = tempfile::tempdir().expect("tempdir");
            let d = dir.path();
            for sub in [
                "home", "images", "running", "flags", "trial", "cli", "info", "convert", "replay",
            ] {
                fs::create_dir(d.join(sub)).expect("mkdir");
            }
            for said in said::all(&d.join("images").display().to_string()) {
                write_replay(d, &said);
            }
            let cli = d.join("cli/chonkfs");
            fs::write(&cli, script.replace("@DIR@", &d.display().to_string())).expect("script");
            fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).expect("chmod");
            (dir, cli)
        }

        /// Starts a controller on an images file holding `records` (name,
        /// last used, Mount at start), then asks for Mount at start as the
        /// host does after the first snapshot.
        /// `live` is registered as mounted before the start; every `hang…`
        /// image gets its flag first.
        fn at_start(
            limits: Limits,
            login: bool,
            records: &[(&str, u64, bool)],
            live: Option<&str>,
        ) -> Harness {
            let (dir, cli) = Self::prepare(FAKE);
            let home = dir.path().join("home");
            let lock =
                live.map(|name| register(&home, &image_path(dir.path(), name), "updated=1\n"));
            let mut images = Images::new();
            for (name, used, on) in records {
                if name.starts_with("hang") {
                    fs::write(dir.path().join(format!("flags/{name}")), b"").expect("flag");
                }
                let mut r = ImageRecord::new(image_path(dir.path(), name), *used);
                r.mount_at_start = *on;
                images.put(r).expect("put");
            }
            fs::create_dir_all(state::state_dir(&home)).expect("state dir");
            images.save(&state::images_path(&home)).expect("save");
            let mut h = Self::start(dir, cli, limits, login);
            h._live.extend(lock);
            h.wait("first snapshot", |_| true);
            h.ctl().send(Command::MountAtStart);
            h
        }

        fn start(dir: tempfile::TempDir, cli: PathBuf, limits: Limits, login: bool) -> Harness {
            Self::start_on(dir, cli, limits, login, TargetKind::Folders, 0)
        }

        /// The records `records` makes (from the harness dir) on file, the
        /// answers of `infos` in place, then Mount at start, as the host.
        /// With `window`, a prompt needs one in front, as on Windows, and
        /// that one is there from the start.
        fn at_start_with(
            login: bool,
            window: Option<Option<u64>>,
            infos: &[(&str, bool)],
            records: impl FnOnce(&Path) -> Vec<ImageRecord>,
        ) -> Harness {
            let (dir, cli) = Self::prepare(FAKE);
            let home = dir.path().join("home");
            for (name, saved) in infos {
                write_info(dir.path(), name, true, *saved);
            }
            let mut images = Images::new();
            for r in records(dir.path()) {
                images.put(r).expect("put");
            }
            fs::create_dir_all(state::state_dir(&home)).expect("state dir");
            images.save(&state::images_path(&home)).expect("save");
            let h = Self::start_cfg(
                dir,
                cli,
                test_limits(),
                login,
                TargetKind::Folders,
                0,
                window.is_some(),
            );
            h.window.set(window.flatten());
            h.wait("first snapshot", |_| true);
            h.ctl().send(Command::MountAtStart);
            h
        }

        /// What `unlock-info` answers for `name` from now on.
        fn info(&self, name: &str, encrypted: bool, saved_key: bool) {
            write_info(self.dir.path(), name, encrypted, saved_key);
        }

        /// How the fake `encrypt` and `decrypt` of `name` behave.
        fn convert_mode(&self, name: &str, mode: &str) {
            fs::write(self.path(&format!("convert/{name}")), mode).expect("mode");
        }

        /// Makes the conversion of `name` end as the real CLI did in
        /// `outcome` (at once after `go` with `replay`, once it is told to
        /// stop with `stopped`), and `unlock-info` find what it left.
        fn ends_as(&self, name: &str, how: &str, outcome: &str) -> said::Outcome {
            let said = said::outcome(outcome, &self.path("images").display().to_string());
            self.convert_mode(name, &format!("{how}:{outcome}"));
            self.found_after(name, said.after);
            said
        }

        /// What `unlock-info` finds `name` to be: `plain`, `encrypted`, `none`.
        fn found_after(&self, name: &str, after: &str) {
            match after {
                "none" => fs::write(self.path(&format!("info/{name}.none")), b"").expect("info"),
                _ => self.info(name, after == "encrypted", false),
            }
        }

        /// What the fake wrote to `file` (`stdin`, `go`, `cancelled`).
        fn lines(&self, file: &str) -> Vec<String> {
            fs::read_to_string(self.path(file))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn calls_of(&self, command: &str, name: &str) -> Vec<String> {
            let file = format!("/{name}.chonk");
            let start = format!("{command} ");
            self.calls()
                .into_iter()
                .filter(|c| c.starts_with(&start) && c.ends_with(&file))
                .collect()
        }

        /// The record of `name` as the file holds it now.
        fn record(&self, name: &str) -> Option<ImageRecord> {
            let text = fs::read_to_string(state::images_path(&self.home)).unwrap_or_default();
            Images::decode(&text)
                .images
                .get(&image_path(self.dir.path(), name))
                .cloned()
        }

        /// As [`Self::start`], on `target`, with `in_use` as the letters the
        /// fake OS reports.
        fn start_on(
            dir: tempfile::TempDir,
            cli: PathBuf,
            limits: Limits,
            login: bool,
            target: TargetKind,
            in_use: LettersInUse,
        ) -> Harness {
            Self::start_cfg(dir, cli, limits, login, target, in_use, false)
        }

        fn start_cfg(
            dir: tempfile::TempDir,
            cli: PathBuf,
            limits: Limits,
            login: bool,
            target: TargetKind,
            in_use: LettersInUse,
            needs_window: bool,
        ) -> Harness {
            let home = dir.path().join("home");
            let (tx, rx) = mpsc::channel();
            let prompt_window = PromptWindow::default();
            let cfg = Config {
                cli,
                home: home.clone(),
                login,
                bundle: None,
                login_rule: login::Rule::MacBundle,
                login_items: Arc::new(login::MemoryItems::new()),
                trial_root: dir.path().join("trial"),
                limits,
                urls: Urls::default(),
                target,
                letters: LettersSource::new(move || in_use),
                prompt_needs_window: needs_window,
                prompt_window: prompt_window.clone(),
            };
            let ctl = Controller::start(
                cfg,
                Box::new(move |s| {
                    let _ = tx.send(s);
                }),
            );
            Harness {
                dir,
                home,
                window: prompt_window,
                rx,
                seen: std::cell::RefCell::new(None),
                ctl: Some(ctl),
                _live: Vec::new(),
            }
        }

        fn ctl(&self) -> &Controller {
            self.ctl.as_ref().expect("running")
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        /// An image file: the controller normalizes its path, so it must exist.
        fn image(&self, name: &str) -> PathBuf {
            let p = self.path(&format!("images/{name}.chonk"));
            fs::write(&p, b"").expect("image");
            p
        }

        /// How many mount children `name` had.
        fn mounts_of(&self, name: &str) -> usize {
            let file = format!("/{name}.chonk");
            self.mount_calls()
                .iter()
                .filter(|c| c.split(' ').any(|w| w.ends_with(&file)))
                .count()
        }

        fn mount(&self, name: &str) {
            self.ctl().send(Command::Mount {
                image: self.image(name),
                open_after: false,
                remember: None,
            });
        }

        fn flag(&self, name: &str) {
            fs::write(self.path(&format!("flags/{name}")), b"").expect("flag");
        }

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.path("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn mount_calls(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .filter(|c| c.starts_with("mount "))
                .collect()
        }

        /// Waits for a snapshot that passes `pred`.
        fn wait(&self, what: &str, pred: impl Fn(&Snapshot) -> bool) -> Arc<Snapshot> {
            let deadline = Instant::now() + WAIT;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match self.rx.recv_timeout(left) {
                    Ok(s) => {
                        *self.seen.borrow_mut() = Some(Arc::clone(&s));
                        if pred(&s) {
                            return s;
                        }
                    }
                    Err(_) => break,
                }
            }
            unreachable!("no snapshot where {what}");
        }

        /// The newest snapshot published so far.
        fn latest(&self) -> Arc<Snapshot> {
            while let Ok(s) = self.rx.try_recv() {
                *self.seen.borrow_mut() = Some(s);
            }
            // Taken out first: `wait` borrows it again.
            let seen = self.seen.borrow().clone();
            match seen {
                Some(s) => s,
                None => self.wait("any", |_| true),
            }
        }

        /// Waits until the fake mount of `name` runs.
        fn wait_running(&self, name: &str) {
            let marker = self.path(&format!("running/{name}"));
            let deadline = Instant::now() + WAIT;
            while !marker.exists() {
                assert!(Instant::now() < deadline, "{name} never ran");
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn wait_calls(&self, what: &str, pred: impl Fn(&[String]) -> bool) {
            let deadline = Instant::now() + WAIT;
            while Instant::now() < deadline {
                if pred(&self.calls()) {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            unreachable!("calls never showed {what}: {:?}", self.calls());
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            if let Ok(flags) = fs::read_dir(self.path("flags")) {
                for f in flags.flatten() {
                    let _ = fs::remove_file(f.path());
                }
            }
            // The scripts end once their flags are gone; then the controller
            // reaps them on its next tick.
            let deadline = Instant::now() + WAIT;
            while fs::read_dir(self.path("running")).is_ok_and(|mut d| d.next().is_some())
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(20));
            }
            thread::sleep(TICK * 3);
            if let Some(ctl) = self.ctl.take() {
                ctl.shutdown();
            }
        }
    }

    /// The `unlock-info` answer of `name`.
    fn write_info(dir: &Path, name: &str, encrypted: bool, saved_key: bool) {
        let yes = |b| if b { "yes" } else { "no" };
        let text = format!(
            "encrypted={}\nways=key-file,recovery-code\nsaved_key={}\ncan_save=yes\n",
            yes(encrypted),
            yes(saved_key)
        );
        fs::write(dir.join(format!("info/{name}")), text).expect("info");
    }

    /// What the fake's `replay` says and how it ends, for one outcome.
    fn write_replay(dir: &Path, said: &said::Outcome) {
        // The CLI's own lines carry its name; its warnings don't.
        let err = match said.err.strip_prefix("warning: ") {
            Some(_) => format!("{}\n", said.err),
            None => format!("chonkfs: {}\n", said.err),
        };
        let out = match said.out {
            "-" => String::new(),
            line => format!("{line}\n"),
        };
        for (kind, text) in [
            ("err", err.as_str()),
            ("out", out.as_str()),
            ("end", said.end),
        ] {
            fs::write(dir.join(format!("replay/{}.{kind}", said.name)), text).expect("replay");
        }
    }

    /// The registry's spelling of image `name` under `dir` (as a record
    /// written by an earlier session holds it).
    fn image_path(dir: &Path, name: &str) -> PathBuf {
        dir.canonicalize()
            .expect("canonical")
            .join(format!("images/{name}.chonk"))
    }

    fn row<'a>(s: &'a Snapshot, name: &str) -> Option<&'a RowState> {
        s.rows.iter().find(|r| r.name == name).map(|r| &r.state)
    }

    fn not_mounted(s: &Snapshot, name: &str) -> bool {
        matches!(row(s, name), Some(RowState::NotMounted { .. }))
    }

    /// The conversion of `name` was stopped, and proven to have left the
    /// volume as it was.
    fn stopped(s: &Snapshot, name: &str) -> bool {
        matches!(row(s, name), Some(RowState::ConvertStopped { .. }))
    }

    /// The row of `name` once its conversion has failed and nothing is being
    /// looked at any more.
    fn failed_row(h: &Harness, name: &str) -> RowState {
        let settled = |s: &Snapshot| {
            matches!(row(s, name), Some(RowState::ConvertFailed { after, .. })
                if *after != After::Looking)
        };
        let s = h.wait("failed", settled);
        row(&s, name).expect("row").clone()
    }

    #[test]
    fn the_cli_answers_become_row_states_and_paths_follow_double_dash() {
        let h = Harness::new(test_limits());
        h.mount("ok-a");
        h.mount("refuse-b");
        h.mount("unsure-c");
        let s = h.wait("all three answered", |s| {
            not_mounted(s, "ok-a")
                && matches!(row(s, "refuse-b"), Some(RowState::Failed { .. }))
                && matches!(row(s, "unsure-c"), Some(RowState::Unconfirmed { .. }))
        });
        assert_eq!(
            row(&s, "refuse-b"),
            Some(&RowState::Failed {
                line: "refused refuse-b".into(),
                at_start: false
            })
        );
        assert_eq!(
            row(&s, "unsure-c"),
            Some(&RowState::Unconfirmed {
                line: "unsure unsure-c".into(),
                at_start: false
            })
        );
        let ok = s.rows.iter().find(|r| r.name == "ok-a").expect("row");
        assert!(ok.image.is_absolute());
        // Each Mount is normalized on its own worker: the order isn't fixed.
        let call = h
            .mount_calls()
            .into_iter()
            .find(|c| c.ends_with("/ok-a.chonk"));
        assert_eq!(
            call,
            Some(format!("mount -- {}", ok.image.display())),
            "no location, no default folder: the CLI's own default"
        );
        assert!(h.calls().iter().any(|c| c == "--version"));
    }

    #[test]
    fn never_two_mount_children_at_once() {
        let h = Harness::new(test_limits());
        h.flag("hang-a");
        h.mount("hang-a");
        h.wait_running("hang-a");
        // One at a time: each Mount is normalized on its own worker, so two
        // sent together could queue in either order.
        h.mount("ok-b");
        h.wait("b waits", |s| row(s, "ok-b") == Some(&RowState::Waiting));
        h.mount("ok-c");
        h.wait("c waits", |s| row(s, "ok-c") == Some(&RowState::Waiting));
        thread::sleep(Duration::from_millis(300));
        assert_eq!(h.mount_calls().len(), 1, "{:?}", h.calls());
        fs::remove_file(h.path("flags/hang-a")).expect("release");
        h.wait("all done", |s| {
            ["hang-a", "ok-b", "ok-c"].iter().all(|n| not_mounted(s, n))
        });
        let calls = h.calls();
        assert!(!calls.iter().any(|c| c.starts_with("overlap")), "{calls:?}");
        let mc = h.mount_calls();
        assert!(mc[0].contains("hang-a") && mc[1].contains("ok-b") && mc[2].contains("ok-c"));
    }

    #[test]
    fn an_abandon_frees_the_slot_and_the_image_gets_no_second_try() {
        let mut limits = test_limits();
        limits.mount = Duration::from_millis(300);
        let h = Harness::new(limits);
        h.flag("hang-a");
        h.mount("hang-a");
        h.wait("a didn't answer", |s| {
            row(s, "hang-a") == Some(&RowState::NoAnswer { at_start: false })
        });
        // Abandoned, not killed: it runs (on a busy machine it may only now
        // get going) until its flag goes.
        h.wait_running("hang-a");
        // D34: the next mount starts beside the stuck child.
        h.mount("ok-b");
        h.wait("b mounted", |s| not_mounted(s, "ok-b"));
        assert!(
            h.calls().iter().any(|c| c == "overlap ok-b"),
            "b ran while a still ran: {:?}",
            h.calls()
        );
        // D49: a didn't answer, so a click doesn't start another child.
        h.mount("hang-a");
        h.mount("ok-c");
        h.wait("c mounted", |s| not_mounted(s, "ok-c"));
        let a_calls = h
            .mount_calls()
            .iter()
            .filter(|c| c.contains("hang-a"))
            .count();
        assert_eq!(a_calls, 1);
        let s = h.latest();
        assert_eq!(
            row(&s, "hang-a"),
            Some(&RowState::NoAnswer { at_start: false })
        );
    }

    #[test]
    fn a_default_folder_target_gets_its_directory_made_and_a_missing_folder_is_named() {
        let h = Harness::new(test_limits());
        let vols = h.path("vols");
        fs::create_dir(&vols).expect("vols");
        h.ctl().send(Command::SetDefaultFolder(Some(vols.clone())));
        let s = h.wait("folder set", |s| s.default_folder.is_some());
        let folder = s.default_folder.clone().expect("folder");
        assert_eq!(folder, vols.canonicalize().expect("canonical"));
        h.mount("ok-d");
        h.wait("d mounted", |s| not_mounted(s, "ok-d"));
        let dir = folder.join("ok-d");
        let mode = fs::metadata(&dir).expect("made").permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        assert!(
            h.mount_calls()[0].ends_with(&format!(" {}", dir.display())),
            "{:?}",
            h.mount_calls()
        );
        // Already there is fine.
        h.mount("ok-d");
        h.wait_calls("a second mount of d", |c| {
            c.iter()
                .filter(|c| c.starts_with("mount ") && c.contains("ok-d"))
                .count()
                == 2
        });

        fs::remove_dir_all(&vols).expect("remove");
        h.mount("ok-e");
        let s = h.wait("e failed", |s| {
            matches!(row(s, "ok-e"), Some(RowState::Failed { .. }))
        });
        assert_eq!(
            row(&s, "ok-e"),
            Some(&RowState::Failed {
                line: format!("the default folder {} doesn't exist", folder.display()),
                at_start: false
            })
        );
        assert!(!h.mount_calls().iter().any(|c| c.contains("ok-e")));
    }

    #[test]
    fn a_location_is_passed_as_the_mount_point() {
        let h = Harness::new(test_limits());
        let image = h.image("ok-l");
        h.ctl().send(Command::Mount {
            image,
            open_after: false,
            remember: Some(Remember {
                location: Some("/mnt/-l".into()),
                mount_at_start: true,
            }),
        });
        let s = h.wait("l mounted", |s| not_mounted(s, "ok-l"));
        let r = s.rows.iter().find(|r| r.name == "ok-l").expect("row");
        assert!(r.mount_at_start);
        assert_eq!(r.location.as_deref(), Some(Path::new("/mnt/-l")));
        assert_eq!(
            h.mount_calls()[0],
            format!("mount -- {} /mnt/-l", r.image.display())
        );
    }

    /// Bit set of the letters `D:`..`Z:` in use.
    const D_TO_Z: LettersInUse = (1 << 26) - (1 << 3);

    /// Sends a mount of image `name` on a controller that mounts on drive
    /// letters with `in_use` taken, remembering `location`, and waits for its
    /// row to fail. Returns the harness and the row's line.
    fn refused_on_letters(
        name: &str,
        location: Option<&str>,
        in_use: LettersInUse,
    ) -> (Harness, String) {
        let (dir, cli) = Harness::prepare(FAKE);
        let h = Harness::start_on(
            dir,
            cli,
            test_limits(),
            false,
            TargetKind::DriveLetters,
            in_use,
        );
        h.wait("first snapshot", |_| true);
        h.ctl().send(Command::Mount {
            image: h.image(name),
            open_after: false,
            remember: Some(Remember {
                location: location.map(PathBuf::from),
                mount_at_start: false,
            }),
        });
        let s = h.wait("refused", |s| {
            matches!(row(s, name), Some(RowState::Failed { .. }))
        });
        let Some(RowState::Failed { line, at_start }) = row(&s, name) else {
            unreachable!("failed");
        };
        assert!(!at_start);
        let line = line.clone();
        (h, line)
    }

    #[test]
    fn a_taken_saved_letter_refuses_the_row_with_its_words_and_starts_no_child() {
        let (h, line) = refused_on_letters("ok-t", Some("Y:\\"), 1 << 24);
        assert_eq!(line, "drive Y: is in use now");
        thread::sleep(Duration::from_millis(300));
        assert!(h.mount_calls().is_empty(), "{:?}", h.calls());
    }

    #[test]
    fn no_free_letter_refuses_the_row_with_its_words_and_starts_no_child() {
        let (h, line) = refused_on_letters("ok-n", None, D_TO_Z);
        assert_eq!(line, "no free drive letter");
        thread::sleep(Duration::from_millis(300));
        assert!(h.mount_calls().is_empty(), "{:?}", h.calls());
    }

    #[test]
    fn the_trial_with_no_free_letter_fails_in_the_setups_words_and_leaves_no_files() {
        let (dir, cli) = Harness::prepare(FAKE);
        let h = Harness::start_on(
            dir,
            cli,
            test_limits(),
            false,
            TargetKind::DriveLetters,
            D_TO_Z,
        );
        h.wait("first snapshot", |_| true);
        h.ctl().send(Command::CheckSetup);
        let s = h.wait("failed", |s| matches!(s.setup, Setup::TrialFailed(_)));
        assert_eq!(s.setup, Setup::TrialFailed("no free drive letter".into()));
        assert!(h.mount_calls().is_empty(), "{:?}", h.calls());
        assert_eq!(
            fs::read_dir(h.path("trial")).expect("ls").count(),
            0,
            "nothing was mounted, so the trial folder is removed"
        );
    }

    #[test]
    fn the_first_snapshot_already_carries_the_letters_in_use() {
        let (dir, cli) = Harness::prepare(FAKE);
        let h = Harness::start_on(
            dir,
            cli,
            test_limits(),
            false,
            TargetKind::DriveLetters,
            0b1010,
        );
        let first = h.rx.recv_timeout(WAIT).expect("a first snapshot");
        assert_eq!(first.letters_in_use, 0b1010);
    }

    #[test]
    fn the_snapshot_carries_the_letters_the_poller_read_and_folders_never_ask() {
        let (dir, cli) = Harness::prepare(FAKE);
        let h = Harness::start_on(
            dir,
            cli,
            test_limits(),
            false,
            TargetKind::DriveLetters,
            0b1010,
        );
        h.wait("the letters arrive", |s| s.letters_in_use == 0b1010);
        let (dir, cli) = Harness::prepare(FAKE);
        let h = Harness::start_on(dir, cli, test_limits(), false, TargetKind::Folders, 0b1010);
        thread::sleep(Duration::from_millis(400));
        h.wait("a snapshot", |_| true);
        assert_eq!(h.latest().letters_in_use, 0, "never consulted on Folders");
    }

    /// Registers a live mount of `image` held by this test process.
    fn register(home: &Path, image: &Path, status: &str) -> File {
        let dir = entry::dir_in(home);
        fs::create_dir_all(&dir).expect("registry");
        let text = chonkfs_registry::kv::encode(&[
            ("pid", &std::process::id().to_string()),
            ("image", image.to_str().expect("utf8")),
            ("mountpoint", "/Volumes/live"),
        ])
        .expect("encode");
        fs::write(dir.join("1-live.mount"), text).expect("entry");
        fs::write(dir.join("1-live.status"), status).expect("status");
        let lock = File::open(dir.join("1-live.mount")).expect("open");
        lock.lock().expect("lock");
        lock
    }

    #[test]
    fn a_live_image_gets_no_child_and_its_figures_are_kept_when_it_goes() {
        let h = Harness::new(test_limits());
        let image = entry::normalize(&h.image("ok-live")).expect("normalize");
        let lock = register(
            &h.home,
            &image,
            "updated=1\nlogical_bytes=4000\nimage_bytes=1000\ntotals_at=7\n",
        );
        h.wait("live", |s| {
            matches!(row(s, "ok-live"), Some(RowState::Mounted { .. }))
        });
        h.mount("ok-live");
        thread::sleep(Duration::from_millis(300));
        assert!(h.mount_calls().is_empty(), "{:?}", h.calls());
        // The daemon goes (its lock is released): the figures stay with the record.
        drop(lock);
        let s = h.wait("gone", |s| not_mounted(s, "ok-live"));
        let RowState::NotMounted { last_figures } = row(&s, "ok-live").expect("row") else {
            unreachable!("not mounted");
        };
        assert_eq!(last_figures.expect("kept").ratio(), Some(4.0));
        let saved = fs::read_to_string(state::images_path(&h.home)).expect("saved");
        assert!(saved.contains("logical_bytes=4000"), "{saved}");
    }

    #[test]
    fn an_image_the_app_cannot_remember_shows_its_failure_until_forgotten() {
        let h = Harness::new(test_limits());
        let odd = entry::normalize(&h.image("bad\nname")).expect("normalize");
        h.ctl().send(Command::Mount {
            image: odd.clone(),
            open_after: false,
            remember: None,
        });
        let s = h.wait("failed row", |s| {
            s.rows
                .iter()
                .any(|r| matches!(r.state, RowState::Failed { .. }) && !r.remembered)
        });
        assert_eq!(s.rows.len(), 1);
        h.ctl().send(Command::Forget { image: odd });
        h.wait("row gone", |s| s.rows.is_empty());
    }

    #[test]
    fn an_eject_that_leaves_the_volume_mounted_tells_the_row_why() {
        let h = Harness::new(test_limits());
        let image = entry::normalize(&h.image("ok-busy")).expect("normalize");
        let _lock = register(&h.home, &image, "updated=1\n");
        h.wait("live", |s| {
            matches!(
                row(s, "ok-busy"),
                Some(RowState::Mounted { eject: None, .. })
            )
        });
        fs::write(h.path("eject_fails"), b"").expect("flag");
        h.ctl().send(Command::Eject {
            mountpoint: "/Volumes/live".into(),
        });
        let s = h.wait("busy", |s| {
            matches!(
                row(s, "ok-busy"),
                Some(RowState::Mounted { eject: Some(_), .. })
            )
        });
        let Some(RowState::Mounted { eject, .. }) = row(&s, "ok-busy") else {
            unreachable!("mounted");
        };
        assert_eq!(eject, &Some(EjectNote::Busy("it is busy".into())));
    }

    #[test]
    fn shutdown_saves_the_figures_of_mounted_images() {
        let mut h = Harness::new(test_limits());
        let image = entry::normalize(&h.image("ok-s")).expect("normalize");
        let _lock = register(
            &h.home,
            &image,
            "updated=1\nlogical_bytes=900\nimage_bytes=300\n",
        );
        h.wait("live", |s| {
            matches!(row(s, "ok-s"), Some(RowState::Mounted { .. }))
        });
        let ctl = h.ctl.take().expect("running");
        let started = Instant::now();
        assert!(ctl.shutdown(), "saved in time");
        assert!(started.elapsed() <= SHUTDOWN_WAIT);
        let saved = fs::read_to_string(state::images_path(&h.home)).expect("saved");
        assert!(saved.contains("logical_bytes=900"), "{saved}");
        let mode = fs::metadata(state::state_dir(&h.home))
            .expect("dir")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn a_snapshot_is_published_only_when_it_changes() {
        let h = Harness::new(test_limits());
        h.mount("ok-q");
        h.wait("q mounted", |s| not_mounted(s, "ok-q"));
        // Ticks (100 ms) and polls (100 ms) keep coming; nothing changes.
        thread::sleep(Duration::from_millis(200));
        while h.rx.try_recv().is_ok() {}
        thread::sleep(Duration::from_millis(800));
        assert!(
            h.rx.try_recv().is_err(),
            "an unchanged snapshot was published"
        );
    }

    #[test]
    fn mount_at_start_mounts_its_images_newest_first_once_and_without_login_never_retries() {
        let mut limits = test_limits();
        limits.login_retry = Duration::from_millis(200);
        let h = Harness::at_start(
            limits,
            false,
            &[
                ("ok-a", 10, true),
                ("ok-off", 99, false),
                ("refuse-c", 15, true),
                ("ok-b", 20, true),
            ],
            None,
        );
        let s = h.wait("the pass ended", |s| {
            not_mounted(s, "ok-a")
                && not_mounted(s, "ok-b")
                && matches!(row(s, "refuse-c"), Some(RowState::Failed { .. }))
        });
        assert_eq!(
            row(&s, "refuse-c"),
            Some(&RowState::Failed {
                line: "refused refuse-c".into(),
                at_start: true
            })
        );
        assert!(
            s.attention
                .contains(&crate::model::Attention::StartFailures { count: 1 }),
            "{:?}",
            s.attention
        );
        let order: Vec<String> = h
            .mount_calls()
            .iter()
            .filter_map(|c| c.rsplit('/').next().map(str::to_owned))
            .collect();
        assert_eq!(order, ["ok-b.chonk", "refuse-c.chonk", "ok-a.chonk"]);
        // A second ask is ignored, and without --login nothing is retried.
        h.ctl().send(Command::MountAtStart);
        thread::sleep(Duration::from_millis(800));
        assert_eq!(h.mount_calls().len(), 3, "{:?}", h.calls());
        assert_eq!(h.mounts_of("ok-off"), 0);
    }

    #[test]
    fn at_login_only_a_refused_image_is_tried_once_more_after_the_first_pass() {
        let mut limits = test_limits();
        // Long enough that only hang-h runs into it, even on a busy machine.
        limits.mount = Duration::from_secs(2);
        limits.login_retry = Duration::from_millis(300);
        let records = [
            ("live-l", 50, true),
            ("refuse-r", 40, true),
            ("unsure-u", 30, true),
            ("hang-h", 20, true),
            ("ok-o", 10, true),
        ];
        let h = Harness::at_start(limits, true, &records, Some("live-l"));
        h.wait("hang-h didn't answer", |s| {
            row(s, "hang-h") == Some(&RowState::NoAnswer { at_start: true })
        });
        h.wait_calls("the retry of refuse-r", |c| {
            c.iter()
                .filter(|c| c.starts_with("mount ") && c.ends_with("/refuse-r.chonk"))
                .count()
                == 2
        });
        // Long enough for another retry, if there were one.
        thread::sleep(Duration::from_millis(1000));
        let counts: Vec<usize> = records.iter().map(|(n, ..)| h.mounts_of(n)).collect();
        assert_eq!(counts, [0, 2, 1, 1, 1], "{:?}", h.calls());
        let s = h.latest();
        assert_eq!(
            row(&s, "refuse-r"),
            Some(&RowState::Failed {
                line: "refused refuse-r".into(),
                at_start: true
            })
        );
        assert!(matches!(
            row(&s, "unsure-u"),
            Some(RowState::Unconfirmed { at_start: true, .. })
        ));
        assert!(matches!(row(&s, "live-l"), Some(RowState::Mounted { .. })));
    }

    #[test]
    fn a_users_mount_of_a_waiting_mount_at_start_job_runs_next_even_with_mount_at_start_off() {
        // hang-h runs first and holds the slot; ok-y and ok-x wait behind it.
        let h = Harness::at_start(
            test_limits(),
            true,
            &[("hang-h", 30, true), ("ok-y", 20, true), ("ok-x", 10, true)],
            None,
        );
        h.wait_running("hang-h");
        h.wait("x waits", |s| row(s, "ok-x") == Some(&RowState::Waiting));
        h.ctl().send(Command::SetMountAtStart {
            image: image_path(h.dir.path(), "ok-x"),
            on: false,
        });
        h.mount("ok-x");
        h.wait("x stays queued with its record off", |s| {
            s.rows
                .iter()
                .any(|r| r.name == "ok-x" && !r.mount_at_start && r.state == RowState::Waiting)
        });
        // The click is merged in the same step that saves its last use.
        let x = image_path(h.dir.path(), "ok-x");
        let deadline = Instant::now() + WAIT;
        while Images::load(&state::images_path(&h.home), 0)
            .get(&x)
            .is_none_or(|r| r.last_used == 10)
        {
            assert!(Instant::now() < deadline, "the click never arrived");
            thread::sleep(Duration::from_millis(20));
        }
        fs::remove_file(h.path("flags/hang-h")).expect("release");
        h.wait("all mounted", |s| {
            ["hang-h", "ok-y", "ok-x"].iter().all(|n| not_mounted(s, n))
        });
        let order: Vec<String> = h
            .mount_calls()
            .iter()
            .filter_map(|c| c.rsplit('/').next().map(str::to_owned))
            .collect();
        assert_eq!(order, ["hang-h.chonk", "ok-x.chonk", "ok-y.chonk"]);
    }

    #[test]
    fn a_mount_merged_into_one_already_running_keeps_its_open_after() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config {
            cli: dir.path().join("cli/chonkfs"),
            home: dir.path().join("home"),
            login: false,
            bundle: None,
            login_rule: login::Rule::MacBundle,
            login_items: Arc::new(login::MemoryItems::new()),
            trial_root: dir.path().join("trial"),
            limits: test_limits(),
            urls: Urls::default(),
            target: TargetKind::Folders,
            letters: LettersSource::new(|| 0),
            prompt_needs_window: false,
            prompt_window: PromptWindow::default(),
        };
        let (tx, _rx) = mpsc::channel();
        // Not run: no thread, no worker, no child; only accept_mount is called.
        let mut state = State::new(cfg, Box::new(|_| {}), tx);
        let job = |open_after| MountJob {
            open_after,
            ..MountJob::new(dir.path().join("a.chonk"), true)
        };
        state.ops.insert(
            7,
            Op {
                kind: OpKind::Mount { job: job(false) },
                deadline: Instant::now() + WAIT,
            },
        );
        state.accept_mount(job(true), None);
        let Some(Op {
            kind: OpKind::Mount { job: running },
            ..
        }) = state.ops.get(&7)
        else {
            unreachable!("still running");
        };
        assert!(running.open_after);
        assert!(!state.queue.contains(&dir.path().join("a.chonk")));
    }

    fn version_script(body: &str) -> String {
        format!(
            "#!/bin/sh\nd='@DIR@'\necho \"$*\" >> \"$d/calls\"\nif [ \"$1\" = --version ]; then {body}; fi\nexit 0\n"
        )
    }

    #[test]
    fn setup_states_from_the_version_check() {
        let h = Harness::with_script(
            test_limits(),
            &version_script("echo 'dyld: Library not loaded' >&2; kill -ABRT $$"),
        );
        let s = h.wait("cant start", |s| matches!(s.setup, Setup::CantStart(_)));
        assert_eq!(s.setup, Setup::CantStart("dyld: Library not loaded".into()));

        let h = Harness::with_script(test_limits(), &version_script("exit 0"));
        h.wait_calls("the version check", |c| c.iter().any(|c| c == "--version"));
        thread::sleep(Duration::from_millis(300));
        assert_eq!(h.latest().setup, Setup::NotChecked);

        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("home")).expect("home");
        fs::create_dir(dir.path().join("trial")).expect("trial");
        let missing = dir.path().join("cli/chonkfs");
        let h = Harness::start(dir, missing, test_limits(), false);
        h.wait("cli missing", |s| s.setup == Setup::CliMissing);
    }

    #[test]
    fn a_refused_login_change_says_why_until_a_change_works() {
        // The harness runs outside a bundle: turning Start at login on is refused.
        let h = Harness::new(test_limits());
        let s = h.wait("unavailable", |s| {
            matches!(s.login, login::State::Unavailable(_))
        });
        assert_eq!(s.login_error, None, "nothing was asked yet");
        h.ctl().send(Command::SetStartAtLogin(true));
        let s = h.wait("the refusal", |s| s.login_error.is_some());
        assert!(
            s.login_error
                .as_deref()
                .is_some_and(|e| e.contains("app bundle")),
            "{:?}",
            s.login_error
        );
        // Turning it off removes a record that isn't there: that works.
        h.ctl().send(Command::SetStartAtLogin(false));
        h.wait("the error gone", |s| s.login_error.is_none());
    }

    #[test]
    fn the_trial_mount_runs_create_mount_eject_and_cleans_up_only_after_eject() {
        let h = Harness::new(test_limits());
        h.ctl().send(Command::CheckSetup);
        h.wait("ready", |s| s.setup == Setup::Ready);
        let calls = h.calls();
        let trial: Vec<&String> = calls
            .iter()
            .filter(|c| c.contains("chonkfs-trial-"))
            .collect();
        assert_eq!(trial.len(), 3, "{calls:?}");
        assert!(trial[0].starts_with("create -- ") && trial[0].ends_with("/trial.chonk"));
        assert!(
            trial[1].starts_with("mount -- ")
                && trial[1].contains("/trial.chonk ")
                && trial[1].ends_with("/mnt")
        );
        assert!(trial[2].starts_with("eject -- ") && trial[2].ends_with("/mnt"));
        assert_eq!(
            fs::read_dir(h.path("trial")).expect("ls").count(),
            0,
            "removed"
        );

        fs::write(h.path("eject_fails"), b"").expect("flag");
        h.ctl().send(Command::CheckSetup);
        let s = h.wait("failed", |s| matches!(s.setup, Setup::TrialFailed(_)));
        let Setup::TrialFailed(line) = &s.setup else {
            unreachable!("failed");
        };
        assert!(line.starts_with("it is busy"), "{line}");
        let left: Vec<_> = fs::read_dir(h.path("trial"))
            .expect("ls")
            .map(|e| e.expect("entry").path())
            .collect();
        assert_eq!(left.len(), 1, "left for the user");
        assert!(line.contains(&left[0].display().to_string()), "{line}");
        let mode = fs::metadata(&left[0]).expect("dir").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(s.rows.is_empty(), "the trial image is never remembered");
    }

    // ---- encrypted volumes ---------------------------------------------------------------------

    /// A record of `name` under `dir`, edited.
    fn stored(
        dir: &Path,
        name: &str,
        used: u64,
        edit: impl FnOnce(&mut ImageRecord),
    ) -> ImageRecord {
        let mut r = ImageRecord::new(image_path(dir, name), used);
        edit(&mut r);
        r
    }

    fn locked<'a>(s: &'a Snapshot, name: &str) -> Option<&'a Locked> {
        match row(s, name) {
            Some(RowState::Locked(locked)) => Some(locked),
            _ => None,
        }
    }

    fn converting<'a>(s: &'a Snapshot, name: &str) -> Option<&'a Converting> {
        match row(s, name) {
            Some(RowState::Converting(converting)) => Some(converting),
            _ => None,
        }
    }

    fn unlock(h: &Harness, name: &str, way: Way, keep_key_file: bool, save_key: bool) {
        h.ctl().send(Command::Unlock {
            image: h.image(name),
            open_after: false,
            remember: None,
            way,
            keep_key_file,
            save_key,
        });
    }

    /// Waits until the fake mounted `name` for the `n`th time and its row is
    /// over it.
    fn wait_mounted(h: &Harness, name: &str, n: usize) {
        h.wait_calls("the mount", |_| h.mounts_of(name) == n);
        h.wait("the mount over", |s| not_mounted(s, name));
    }

    #[test]
    fn an_encrypted_volume_without_a_way_in_is_locked_and_not_mounted() {
        let h = Harness::new(test_limits());
        h.info("enc-a", true, false);
        h.mount("enc-a");
        let s = h.wait("locked", |s| locked(s, "enc-a").is_some());
        let first = locked(&s, "enc-a").expect("locked").clone();
        assert_eq!(first.why, Lock::NeedsKey);
        assert!(!first.at_start);
        assert!(first.info.is_some_and(|i| i.encrypted && !i.saved_key));
        let listed = s.rows.iter().find(|r| r.name == "enc-a").expect("row");
        assert!(listed.encrypted);
        assert_eq!(h.mounts_of("enc-a"), 0);
        assert!(h.record("enc-a").is_some_and(|r| r.encrypted));
        // Not blocked: another click asks again, with a new number.
        h.mount("enc-a");
        h.wait("asked again", |s| {
            locked(s, "enc-a").is_some_and(|l| l.serial > first.serial)
        });
        assert_eq!(h.calls_of("unlock-info", "enc-a").len(), 2);
    }

    #[test]
    fn a_key_goes_to_the_cli_and_only_what_was_ticked_is_remembered() {
        let h = Harness::new(test_limits());
        h.info("ok-k", true, false);
        let (first, second) = (h.path("first.key"), h.path("second.key"));
        unlock(&h, "ok-k", Way::KeyFile(first.clone()), true, false);
        wait_mounted(&h, "ok-k", 1);
        let image = image_path(h.dir.path(), "ok-k");
        assert_eq!(
            h.mount_calls()[0],
            format!(
                "mount --key-file {} -- {}",
                first.display(),
                image.display()
            )
        );
        assert_eq!(
            h.record("ok-k").and_then(|r| r.key_file),
            Some(first.clone())
        );

        // Remembered: a plain click uses it.
        h.mount("ok-k");
        wait_mounted(&h, "ok-k", 2);
        assert!(h.mount_calls()[1].contains("--key-file"));

        // A code goes to standard input and nowhere else.
        let code = Way::RecoveryCode(Secret::new("SECRET-CODE"));
        unlock(&h, "ok-k", code, false, false);
        wait_mounted(&h, "ok-k", 3);
        assert_eq!(
            h.mount_calls()[2],
            format!("mount --recovery-code -- {}", image.display())
        );
        assert_eq!(h.lines("stdin"), ["SECRET-CODE"]);
        assert!(!h.calls().join("\n").contains("SECRET"));
        let file = fs::read_to_string(state::images_path(&h.home)).expect("images");
        assert!(!file.contains("SECRET"), "{file}");
        assert_eq!(h.record("ok-k").and_then(|r| r.key_file), Some(first));

        // Another key file, box unticked: nothing is remembered any more.
        unlock(&h, "ok-k", Way::KeyFile(second), false, false);
        wait_mounted(&h, "ok-k", 4);
        assert_eq!(h.record("ok-k").and_then(|r| r.key_file), None);
        assert!(h.record("ok-k").is_some_and(|r| r.encrypted));
    }

    #[test]
    fn a_wrong_missing_or_cancelled_key_locks_the_row_without_blocking_it() {
        let h = Harness::new(test_limits());
        for (name, why, line) in [
            ("wrongkey", Lock::WrongKey, "that key doesn't open it"),
            ("cancel", Lock::Cancelled, "the prompt was cancelled"),
            (
                "lostkey",
                Lock::KeyFile,
                "can't read the key file /k/gone: no such file",
            ),
        ] {
            h.info(name, true, false);
            for n in 1..3 {
                unlock(&h, name, Way::KeyFile(h.path("a.key")), true, false);
                h.wait_calls("the mount", |_| h.mounts_of(name) == n);
                let s = h.wait("locked", |s| locked(s, name).is_some());
                let shown = locked(&s, name).expect("locked");
                assert_eq!((shown.why, shown.line.as_deref()), (why, Some(line)));
            }
            assert_eq!(h.record(name).and_then(|r| r.key_file), None);
        }
    }

    #[test]
    fn mount_at_start_lists_locked_volumes_and_prompts_last_and_once() {
        let h = Harness::at_start_with(
            true,
            None,
            &[
                ("enc-none", false),
                ("lostkey", false),
                ("cancel-saved", true),
            ],
            |d| {
                let on = |r: &mut ImageRecord| r.mount_at_start = true;
                let locked = |r: &mut ImageRecord| {
                    r.mount_at_start = true;
                    r.encrypted = true;
                };
                vec![
                    // The newest use: it would be first, but it prompts.
                    stored(d, "cancel-saved", 9, |r| {
                        locked(r);
                        r.use_saved_key = true;
                    }),
                    stored(d, "enc-none", 8, locked),
                    stored(d, "lostkey", 7, |r| {
                        locked(r);
                        r.key_file = Some("/k/gone".into());
                    }),
                    stored(d, "refuse-r", 1, on),
                ]
            },
        );
        let s = h.wait("all settled", |s| {
            locked(s, "cancel-saved").is_some()
                && locked(s, "enc-none").is_some()
                && locked(s, "lostkey").is_some()
                && h.mounts_of("refuse-r") == 2
        });
        for (name, why) in [
            ("cancel-saved", Lock::Cancelled),
            ("enc-none", Lock::NeedsKey),
            ("lostkey", Lock::KeyFile),
        ] {
            let shown = locked(&s, name).expect("locked");
            assert_eq!((shown.why, shown.at_start), (why, true), "{name}");
        }
        assert_eq!(
            s.attention,
            [Attention::StartFailures { count: 1 }],
            "only the refused one needs a look"
        );
        // The prompt came after all the others, the retry included.
        let order: Vec<String> = h
            .mount_calls()
            .iter()
            .filter_map(|c| c.rsplit('/').next().map(str::to_owned))
            .collect();
        assert_eq!(
            order,
            [
                "lostkey.chonk",
                "refuse-r.chonk",
                "refuse-r.chonk",
                "cancel-saved.chonk"
            ]
        );
        assert!(h.mount_calls()[3].starts_with("mount --saved-key -- "));
        // Nothing is tried again.
        thread::sleep(test_limits().login_retry + Duration::from_millis(500));
        assert_eq!(h.mounts_of("cancel-saved"), 1);
        assert_eq!(h.mounts_of("lostkey"), 1);
        assert_eq!(h.mounts_of("enc-none"), 0);
        for name in ["cancel-saved", "enc-none", "lostkey"] {
            assert_eq!(h.calls_of("unlock-info", name).len(), 1, "{name}");
        }
    }

    #[test]
    fn where_a_prompt_needs_a_window_only_the_users_click_on_one_prompts() {
        // A window is in front already: Mount at start still doesn't prompt.
        let h = Harness::at_start_with(true, Some(Some(7)), &[("ok-saved", true)], |d| {
            vec![stored(d, "ok-saved", 1, |r| {
                r.mount_at_start = true;
                r.encrypted = true;
                r.use_saved_key = true;
            })]
        });
        let s = h.wait("locked", |s| locked(s, "ok-saved").is_some());
        let at_start = locked(&s, "ok-saved").expect("locked").clone();
        assert_eq!((at_start.why, at_start.at_start), (Lock::NeedsKey, true));
        assert!(at_start.info.is_some_and(|i| i.saved_key));
        assert_eq!(h.mounts_of("ok-saved"), 0);

        // A click with no window in front (the menu): locked, to ask in one.
        h.window.set(None);
        h.mount("ok-saved");
        h.wait("asked", |s| {
            locked(s, "ok-saved").is_some_and(|l| l.serial > at_start.serial && !l.at_start)
        });
        assert_eq!(h.mounts_of("ok-saved"), 0);

        h.window.set(Some(42));
        h.mount("ok-saved");
        wait_mounted(&h, "ok-saved", 1);
        assert!(
            h.mount_calls()[0].starts_with("mount --saved-key --prompt-window 42 -- "),
            "{:?}",
            h.mount_calls()
        );
    }

    #[test]
    fn a_mount_that_may_prompt_is_given_the_prompts_time_on_top() {
        let mut limits = test_limits();
        limits.mount = Duration::from_millis(300);
        let h = Harness::new(limits);
        h.info("hang-prompt", true, true);
        h.flag("hang-prompt");
        unlock(&h, "hang-prompt", Way::SavedKey, false, false);
        h.wait_running("hang-prompt");
        // Past the plain bound and the worker's grace: still waited for.
        thread::sleep(limits.mount + WORKER_GRACE + Duration::from_millis(500));
        assert_eq!(row(&h.latest(), "hang-prompt"), Some(&RowState::Mounting));
        fs::remove_file(h.path("flags/hang-prompt")).expect("release");
        wait_mounted(&h, "hang-prompt", 1);
        assert!(h.record("hang-prompt").is_some_and(|r| r.use_saved_key));
    }

    #[test]
    fn a_key_to_be_saved_is_saved_before_the_mount() {
        let h = Harness::new(test_limits());
        h.info("ok-s", true, false);
        let key = h.path("a.key");
        unlock(&h, "ok-s", Way::KeyFile(key.clone()), false, true);
        wait_mounted(&h, "ok-s", 1);
        let order: Vec<String> = h
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("key ") || c.starts_with("mount "))
            .collect();
        assert!(order[0].starts_with(&format!("key save --key-file {} -- ", key.display())));
        assert!(order[1].starts_with("mount --key-file "));
        assert!(h.record("ok-s").is_some_and(|r| r.use_saved_key));

        // A key that doesn't open it ends there.
        h.info("ok-wrongsave", true, false);
        unlock(&h, "ok-wrongsave", Way::KeyFile(key.clone()), false, true);
        let s = h.wait("locked", |s| locked(s, "ok-wrongsave").is_some());
        assert_eq!(
            locked(&s, "ok-wrongsave").map(|l| l.why),
            Some(Lock::WrongKey)
        );
        assert_eq!(h.mounts_of("ok-wrongsave"), 0);

        // Another failure to save only means no key was saved.
        h.info("hang-nosave", true, false);
        h.flag("hang-nosave");
        unlock(&h, "hang-nosave", Way::KeyFile(key), false, true);
        h.wait_running("hang-nosave");
        let _live = register(
            &h.home,
            &image_path(h.dir.path(), "hang-nosave"),
            "updated=1\n",
        );
        fs::remove_file(h.path("flags/hang-nosave")).expect("release");
        h.wait("mounted with the note", |s| {
            matches!(
                row(s, "hang-nosave"),
                Some(RowState::Mounted { eject: Some(EjectNote::KeyNotSaved(line)), .. })
                    if line == "no Hello here"
            )
        });
        assert!(h.record("hang-nosave").is_some_and(|r| !r.use_saved_key));
    }

    #[test]
    fn a_volume_that_is_plain_now_waits_for_the_users_word() {
        let (dir, cli) = Harness::prepare(FAKE);
        let home = dir.path().join("home");
        let mut images = Images::new();
        fs::write(dir.path().join("images/ok-p.chonk"), b"").expect("image");
        images
            .put(stored(dir.path(), "ok-p", 1, |r| {
                r.encrypted = true;
                r.key_file = Some("/k/a.key".into());
                r.use_saved_key = true;
            }))
            .expect("put");
        fs::create_dir_all(state::state_dir(&home)).expect("state dir");
        images.save(&state::images_path(&home)).expect("save");
        let h = Harness::start(dir, cli, test_limits(), false);
        h.mount("ok-p");
        let s = h.wait("held", |s| locked(s, "ok-p").is_some());
        assert_eq!(locked(&s, "ok-p").map(|l| l.why), Some(Lock::Downgraded));
        assert_eq!(h.mounts_of("ok-p"), 0);
        assert!(h.record("ok-p").is_some_and(|r| r.encrypted));

        h.ctl().send(Command::MountUnencrypted {
            image: h.path("images/ok-p.chonk"),
            open_after: false,
        });
        wait_mounted(&h, "ok-p", 1);
        assert!(h.mount_calls()[0].starts_with("mount -- "));
        assert!(
            h.record("ok-p")
                .is_some_and(|r| !r.encrypted && r.key_file.is_none() && !r.use_saved_key)
        );
    }

    // ---- conversions -----------------------------------------------------------------------------

    /// Encrypt, with the image as a row gives it.
    fn encrypt(h: &Harness, name: &str, save_key: bool) {
        h.image(name);
        h.ctl().send(Command::Encrypt {
            image: image_path(h.dir.path(), name),
            key: EncryptKey::New(h.path("new.key")),
            recovery_code: true,
            keep_key_file: true,
            save_key,
        });
    }

    /// Waits for the recovery code of `name`, then says it is saved.
    fn confirm(h: &Harness, name: &str) {
        let shows_code = |s: &Snapshot| {
            matches!(
                converting(s, name).map(|c| &c.step),
                Some(ConvertStep::SaveCode(_))
            )
        };
        let mut s = h.latest();
        if !shows_code(&s) {
            s = h.wait("the code", shows_code);
        }
        h.ctl().send(Command::ConfirmCodeSaved {
            image: s
                .rows
                .iter()
                .find(|r| r.name == name)
                .expect("row")
                .image
                .clone(),
        });
    }

    fn working_at_half(s: &Snapshot, name: &str) -> bool {
        converting(s, name).map(|c| &c.step) == Some(&ConvertStep::Working { done: 5, total: 10 })
    }

    #[test]
    fn a_conversion_child_that_dies_in_any_phase_leaves_a_failed_row_and_a_usable_volume() {
        let h = Harness::new(test_limits());
        for mode in ["die-early", "die-code", "die-ready", "die-progress"] {
            h.convert_mode(mode, mode);
            encrypt(&h, mode, false);
            if mode == "die-progress" {
                confirm(&h, mode);
            }
            // Before `go` it can't have begun. After it nothing says how it
            // ended, so the App looks: the volume is not encrypted.
            let after = match mode {
                "die-progress" => After::Found { encrypted: false },
                _ => After::NotBegun,
            };
            assert_eq!(
                failed_row(&h, mode),
                RowState::ConvertFailed {
                    kind: ConvertKind::Encrypt,
                    line: format!("{mode} broke {mode}"),
                    why: None,
                    after,
                    // The CLI said so before it broke.
                    made_key: (mode != "die-early").then(|| h.path("new.key")),
                }
            );
            let looks = usize::from(mode == "die-progress");
            assert_eq!(h.calls_of("unlock-info", mode).len(), looks, "{mode}");
            assert!(h.record(mode).is_some_and(|r| !r.encrypted), "{mode}");
            h.mount(mode);
            h.wait_calls("the volume mounts", |_| h.mounts_of(mode) == 1);
        }

        // Once `done` came, the new volume is in place whatever follows.
        h.convert_mode("die-after-done", "die-after-done");
        encrypt(&h, "die-after-done", false);
        confirm(&h, "die-after-done");
        h.wait("converted", |s| {
            matches!(row(s, "die-after-done"), Some(RowState::Converted { .. }))
        });
        assert!(h.record("die-after-done").is_some_and(|r| r.encrypted));
    }

    #[test]
    fn go_is_sent_only_after_the_code_is_confirmed_and_the_volume_is_left_alone() {
        let h = Harness::new(test_limits());
        h.convert_mode("enc-held", "held");
        h.flag("enc-held");
        encrypt(&h, "enc-held", false);
        let s = h.wait("the code", |s| {
            converting(s, "enc-held").map(|c| &c.step)
                == Some(&ConvertStep::SaveCode(Secret::new("CODE-enc-held")))
        });
        assert!(!format!("{s:?}").contains("CODE-"));
        thread::sleep(Duration::from_millis(400));
        assert!(h.lines("go").is_empty(), "nothing before the confirmation");

        confirm(&h, "enc-held");
        let s = h.wait("half way", |s| working_at_half(s, "enc-held"));
        assert_eq!(h.lines("go"), ["go"]);
        assert!(!format!("{s:?}").contains("CODE-"));

        h.mount("enc-held");
        h.ctl().send(Command::Forget {
            image: image_path(h.dir.path(), "enc-held"),
        });
        encrypt(&h, "enc-held", false);
        thread::sleep(Duration::from_millis(500));
        assert!(working_at_half(&h.latest(), "enc-held"));
        assert_eq!(h.mounts_of("enc-held"), 0);
        assert_eq!(h.calls_of("unlock-info", "enc-held").len(), 0);
        assert_eq!(h.calls_of("encrypt", "enc-held").len(), 1);
        assert!(h.record("enc-held").is_some(), "not forgotten");

        fs::remove_file(h.path("flags/enc-held")).expect("release");
        h.wait("converted", |s| {
            row(s, "enc-held")
                == Some(&RowState::Converted {
                    kind: ConvertKind::Encrypt,
                    save_failed: false,
                })
        });
        let record = h.record("enc-held").expect("record");
        assert!(record.encrypted && !record.use_saved_key);
        assert_eq!(record.key_file, Some(h.path("new.key")));
        let file = fs::read_to_string(state::images_path(&h.home)).expect("images");
        assert!(!file.contains("CODE-"), "{file}");
    }

    #[test]
    fn cancel_and_quit_close_the_input_of_a_conversion() {
        let h = Harness::new(test_limits());
        // Before the go.
        encrypt(&h, "enc-early", false);
        h.wait("the code", |s| converting(s, "enc-early").is_some());
        h.ctl().send(Command::CancelConvert {
            image: image_path(h.dir.path(), "enc-early"),
        });
        h.wait("stopped", |s| stopped(s, "enc-early"));
        assert_eq!(h.lines("cancelled"), ["stop"]);
        assert!(h.lines("go").is_empty());

        // While copying.
        fs::remove_file(h.path("cancelled")).expect("reset");
        h.convert_mode("enc-slow", "slow");
        encrypt(&h, "enc-slow", false);
        confirm(&h, "enc-slow");
        h.wait("half way", |s| working_at_half(s, "enc-slow"));
        h.ctl().send(Command::CancelConvert {
            image: image_path(h.dir.path(), "enc-slow"),
        });
        h.wait("stopped", |s| stopped(s, "enc-slow"));
        assert_eq!(h.lines("cancelled"), ["stop", "eof"]);
        // Proven by the CLI, so nothing had to be looked at; it mounts again.
        assert!(h.calls_of("unlock-info", "enc-slow").is_empty());
        h.mount("enc-slow");
        h.wait_calls("the volume mounts", |_| h.mounts_of("enc-slow") == 1);

        // Quitting the App.
        fs::remove_file(h.path("cancelled")).expect("reset");
        h.convert_mode("enc-quit", "slow");
        encrypt(&h, "enc-quit", false);
        confirm(&h, "enc-quit");
        h.wait("half way", |s| working_at_half(s, "enc-quit"));
        assert!(h.ctl().shutdown());
        h.wait_calls("the cancel", |_| h.lines("cancelled") == ["stop", "eof"]);
        assert!(h.record("enc-quit").is_some_and(|r| !r.encrypted));
    }

    /// The CLI's `unchanged` line and its exit by itself are the only proof
    /// that the volume is as it was.
    #[test]
    fn a_failure_the_cli_proves_harmless_is_as_it_was_without_a_look() {
        let h = Harness::new(test_limits());
        let said = h.ends_as("enc-failed", "replay", "failed");
        encrypt(&h, "enc-failed", false);
        confirm(&h, "enc-failed");
        assert_eq!(
            failed_row(&h, "enc-failed"),
            RowState::ConvertFailed {
                kind: ConvertKind::Encrypt,
                line: said.err,
                why: None,
                after: After::AsItWas,
                made_key: Some(h.path("new.key")),
            }
        );
        assert!(h.calls_of("unlock-info", "enc-failed").is_empty());
        assert!(h.record("enc-failed").is_some_and(|r| !r.encrypted));
    }

    /// Every end without that proof, each as the real CLI gave it: a kill
    /// after the swap (with a warning as its last line), the same after Stop,
    /// a kill before the swap, a last step that went half way (also after
    /// Stop: the CLI takes no cancel by then), the new file moved over the
    /// image, a Stop answered without a word, and the line followed by a
    /// signal. None is called as it was; the App looks and says what it found.
    #[test]
    fn an_end_without_proof_is_looked_at_and_never_called_as_it_was() {
        let h = Harness::new(test_limits());
        let late = said::Outcome {
            name: "line-then-killed",
            end: "killed",
            out: "unchanged",
            after: "plain",
            err: "warning: something".into(),
        };
        write_replay(h.dir.path(), &late);
        let found = |encrypted| After::Found { encrypted };
        for (name, how, outcome, after) in [
            ("enc-killed", "replay", "killed-swapped", found(true)),
            ("enc-stop-killed", "stopped", "killed-swapped", found(true)),
            ("enc-warned", "replay", "killed-copied", found(false)),
            ("enc-half", "replay", "half-way", After::NotKnown),
            ("enc-stop-half", "stopped", "half-way", After::NotKnown),
            ("enc-over", "replay", "taken-over", found(true)),
            ("enc-mute", "mute", "", found(false)),
            ("enc-late", "replay", "line-then-killed", found(false)),
        ] {
            let said = match outcome {
                "" => {
                    h.convert_mode(name, how);
                    None
                }
                "line-then-killed" => {
                    h.convert_mode(name, "replay:line-then-killed");
                    Some(late.clone())
                }
                _ => Some(h.ends_as(name, how, outcome)),
            };
            encrypt(&h, name, false);
            confirm(&h, name);
            if how != "replay" {
                h.wait("half way", |s| working_at_half(s, name));
                h.ctl().send(Command::CancelConvert {
                    image: image_path(h.dir.path(), name),
                });
            }
            // A line counts as the CLI's account only if it ended by itself.
            let line = match &said {
                Some(said) if said.end != "killed" => said.err.clone(),
                _ => crate::model::NO_WORD.to_owned(),
            };
            assert_eq!(
                failed_row(&h, name),
                RowState::ConvertFailed {
                    kind: ConvertKind::Encrypt,
                    line,
                    why: None,
                    after,
                    made_key: Some(h.path("new.key")),
                },
                "{name}"
            );
            assert_eq!(h.calls_of("unlock-info", name).len(), 1, "{name}");
            // A volume found encrypted is recorded so, with its key file if
            // nothing but the conversion can have made it that.
            let record = h.record(name).expect("record");
            assert_eq!(record.encrypted, after == found(true), "{name}");
            let ours = record.encrypted && outcome == "killed-swapped";
            let key = ours.then(|| h.path("new.key"));
            assert_eq!(record.key_file, key, "{name}");
        }
    }

    /// A conversion cancelled while it was still preparing: the key file it had
    /// made by then is named with the stop.
    #[test]
    fn a_stop_while_preparing_names_the_key_file_that_was_made() {
        let h = Harness::new(test_limits());
        h.convert_mode("enc-prep", "early");
        encrypt(&h, "enc-prep", false);
        h.wait("it runs", |s| converting(s, "enc-prep").is_some());
        h.ctl().send(Command::CancelConvert {
            image: image_path(h.dir.path(), "enc-prep"),
        });
        let s = h.wait("stopped", |s| stopped(s, "enc-prep"));
        let made = match row(&s, "enc-prep") {
            Some(RowState::ConvertStopped { made_key, .. }) => made_key.clone(),
            other => panic!("not stopped: {other:?}"),
        };
        assert_eq!(made, Some(h.path("new.key")));
    }

    /// After a try whose end isn't known, a refusal before the next one began
    /// says nothing new of the volume; that it is encrypted already does.
    #[test]
    fn a_new_try_after_an_unknown_end_keeps_or_settles_what_is_known() {
        let h = Harness::new(test_limits());
        h.ends_as("enc-again", "replay", "half-way");
        let ended = |s: &Snapshot, as_: After, with: &str| {
            matches!(row(s, "enc-again"), Some(RowState::ConvertFailed { after, line, .. })
                if *after == as_ && line.contains(with))
        };
        encrypt(&h, "enc-again", false);
        confirm(&h, "enc-again");
        h.wait("not known", |s| ended(s, After::NotKnown, ""));
        // As often as it is tried.
        for n in 2..4 {
            h.convert_mode("enc-again", "die-early");
            encrypt(&h, "enc-again", false);
            h.wait("the next try", |s| {
                h.calls_of("encrypt", "enc-again").len() == n
                    && ended(s, After::Unresolved, "enc-again broke die-early")
            });
        }
        let said = said::outcome("already", &h.path("images").display().to_string());
        write_replay(h.dir.path(), &said);
        h.convert_mode("enc-again", "refused:already");
        encrypt(&h, "enc-again", false);
        h.wait("refused", |s| ended(s, After::AlreadyEncrypted, &said.err));
        let record = h.record("enc-again").expect("record");
        assert!(record.encrypted, "a plain one is asked about from now on");
        assert_eq!(record.key_file, None);
        assert_eq!(h.calls_of("unlock-info", "enc-again").len(), 1);
    }

    /// The answer of a look that outlived a new try isn't taken for the look
    /// at what that try left.
    #[test]
    fn a_late_look_does_not_answer_for_a_newer_conversion() {
        let h = Harness::new(test_limits());
        let name = "enc-late-look";
        let looking = |s: &Snapshot| {
            matches!(row(s, name), Some(RowState::ConvertFailed { after, .. })
                if *after == After::Looking)
        };
        // Both looks are slow to answer: the first found an encrypted volume,
        // the second one that isn't encrypted.
        for (n, outcome) in [(1, "killed-swapped"), (2, "killed-copied")] {
            h.ends_as(name, "replay", outcome);
            fs::write(h.path(&format!("flags/look-{name}")), n.to_string()).expect("flag");
            encrypt(&h, name, false);
            confirm(&h, name);
            h.wait_calls("a look with its answer", |_| {
                h.path(&format!("held-{n}")).exists()
            });
            h.wait("the row waits for it", looking);
        }
        fs::remove_file(h.path("held-1")).expect("answer");
        thread::sleep(Duration::from_millis(600));
        assert!(looking(&h.latest()), "the first answer was taken");
        assert!(h.record(name).is_some_and(|r| !r.encrypted));
        fs::remove_file(h.path("held-2")).expect("answer");
        let RowState::ConvertFailed { after, .. } = failed_row(&h, name) else {
            unreachable!("failed_row gives a failed row");
        };
        assert_eq!(after, After::Found { encrypted: false });
        assert!(h.record(name).is_some_and(|r| !r.encrypted));
    }

    /// A decryption that was killed after its swap left a volume anyone can
    /// read: the App finds and records that.
    #[test]
    fn a_decryption_that_ends_without_proof_is_looked_at_too() {
        let (dir, cli) = Harness::prepare(FAKE);
        let home = dir.path().join("home");
        let mut images = Images::new();
        for name in ["dec-killed", "dec-failed", "dec-over"] {
            fs::write(dir.path().join(format!("images/{name}.chonk")), b"").expect("image");
            let record = stored(dir.path(), name, 1, |r| {
                r.encrypted = true;
                r.key_file = Some("/k/a.key".into());
            });
            images.put(record).expect("put");
        }
        fs::create_dir_all(state::state_dir(&home)).expect("state dir");
        images.save(&state::images_path(&home)).expect("save");
        let h = Harness::start(dir, cli, test_limits(), false);
        // It ended by itself and called nothing its own: whatever put a volume
        // that isn't encrypted there, mounting it is still asked about (D4).
        let over = said::Outcome {
            name: "decrypt-over",
            end: "2",
            out: "-",
            after: "plain",
            err: "something else is there".into(),
        };
        write_replay(h.dir.path(), &over);
        let plain = After::Found { encrypted: false };
        for (name, outcome, after, encrypted) in [
            ("dec-killed", "decrypt-killed-swapped", plain, false),
            ("dec-failed", "decrypt-failed", After::AsItWas, true),
            ("dec-over", "decrypt-over", plain, true),
        ] {
            if outcome == over.name {
                h.convert_mode(name, "replay:decrypt-over");
            } else {
                h.ends_as(name, "replay", outcome);
            }
            h.ctl().send(Command::Decrypt {
                image: image_path(h.dir.path(), name),
                way: Way::KeyFile("/k/a.key".into()),
            });
            let RowState::ConvertFailed {
                kind, after: got, ..
            } = failed_row(&h, name)
            else {
                unreachable!("failed_row gives a failed row");
            };
            assert_eq!((kind, got), (ConvertKind::Decrypt, after), "{name}");
            let record = h.record(name).expect("record");
            assert_eq!(record.encrypted, encrypted, "{name}");
            assert_eq!(record.key_file.is_some(), encrypted, "{name}");
        }
    }

    #[test]
    fn decrypting_sends_the_code_on_stdin_and_forgets_the_keys() {
        let h = Harness::new(test_limits());
        h.info("ok-d", true, true);
        unlock(&h, "ok-d", Way::KeyFile(h.path("a.key")), true, true);
        wait_mounted(&h, "ok-d", 1);
        h.ctl().send(Command::Decrypt {
            image: image_path(h.dir.path(), "ok-d"),
            way: Way::RecoveryCode(Secret::new("SECRET-CODE")),
        });
        h.wait("decrypted", |s| {
            row(s, "ok-d")
                == Some(&RowState::Converted {
                    kind: ConvertKind::Decrypt,
                    save_failed: false,
                })
        });
        assert_eq!(h.lines("stdin"), ["SECRET-CODE"]);
        assert_eq!(h.lines("go"), ["go"], "no code to save: it starts at once");
        assert!(!h.calls().join("\n").contains("SECRET"));
        assert!(
            h.record("ok-d")
                .is_some_and(|r| !r.encrypted && r.key_file.is_none() && !r.use_saved_key)
        );
    }

    #[test]
    fn whether_a_key_was_saved_is_asked_after_an_encryption() {
        let h = Harness::new(test_limits());
        for (name, saved) in [("enc-kept", true), ("enc-not", false)] {
            h.info(name, true, saved);
            encrypt(&h, name, true);
            confirm(&h, name);
            let want = RowState::Converted {
                kind: ConvertKind::Encrypt,
                save_failed: !saved,
            };
            h.wait_calls("asked", |_| h.calls_of("unlock-info", name).len() == 1);
            h.wait("known", |s| row(s, name) == Some(&want));
            h.wait_calls("recorded", |_| {
                h.record(name).is_some_and(|r| r.use_saved_key == saved)
            });
            assert!(h.calls_of("encrypt", name)[0].contains("--save-key"));
        }
    }

    #[test]
    fn whether_a_key_can_be_saved_is_asked_for_a_plain_volume_too() {
        let h = Harness::new(test_limits());
        let image = h.image("ok-plain");
        h.wait("loaded", |s| s.can_save.is_none());
        for can in ["yes", "no\ncan_save_reason=no Hello here"] {
            let said = format!("encrypted=no\nways=\nsaved_key=no\ncan_save={can}\n");
            fs::write(h.path("info/ok-plain"), said).expect("info");
            h.ctl().send(Command::AskCanSave {
                image: image.clone(),
            });
            h.wait("known", |s| s.can_save == Some(can == "yes"));
        }
        assert_eq!(h.calls_of("unlock-info", "ok-plain").len(), 2);
    }

    #[test]
    fn a_mounted_volume_is_not_converted() {
        let h = Harness::new(test_limits());
        let image = entry::normalize(&h.image("ok-up")).expect("normalize");
        let _live = register(&h.home, &image, "updated=1\n");
        h.wait("mounted", |s| {
            matches!(row(s, "ok-up"), Some(RowState::Mounted { .. }))
        });
        encrypt(&h, "ok-up", false);
        thread::sleep(Duration::from_millis(400));
        assert!(h.calls_of("encrypt", "ok-up").is_empty());
        assert!(matches!(
            row(&h.latest(), "ok-up"),
            Some(RowState::Mounted { .. })
        ));
    }
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    fn job(at_start: bool) -> MountJob {
        MountJob::new("/i/Photos.chonk".into(), at_start)
    }

    /// Bit set of the letters named in `letters`.
    fn used(letters: &str) -> LettersInUse {
        letters
            .bytes()
            .fold(0, |set, l| set | 1 << (l.to_ascii_uppercase() - b'A'))
    }

    #[test]
    fn a_user_mount_of_a_taken_saved_letter_is_refused_but_a_mount_at_start_goes_to_the_cli() {
        let saved = Some(Path::new("Y:\\"));
        let target = |at_start| {
            job_target(
                TargetKind::DriveLetters,
                used("ZY"),
                &job(at_start),
                saved,
                None,
            )
        };
        assert_eq!(target(false), Err(ResolveError::LetterInUse('Y')));
        assert_eq!(
            target(true),
            Ok(Target::Explicit("Y:\\".into())),
            "the CLI refuses the taken letter: no other letter, no sheet"
        );
    }

    #[test]
    fn a_mount_at_start_without_a_saved_letter_takes_the_nearest_free_one_or_none() {
        let target = |in_use| {
            job_target(
                TargetKind::DriveLetters,
                in_use,
                &job(true),
                None,
                Some(Path::new("/ignored")),
            )
        };
        assert_eq!(target(used("Z")), Ok(Target::Explicit("Y:\\".into())));
        assert_eq!(
            target(used("DEFGHIJKLMNOPQRSTUVWXYZ")),
            Err(ResolveError::NoFreeLetter)
        );
    }

    #[test]
    fn on_folders_the_letters_are_never_looked_at() {
        let target = job_target(TargetKind::Folders, !0, &job(false), None, None);
        assert_eq!(target, Ok(Target::CliDefault));
    }

    #[test]
    fn a_page_is_the_profiles_address_and_a_missing_one_opens_nothing() {
        let urls = Urls {
            driver_settings: None,
            login_settings: "login:",
            driver_site: "https://driver.example/",
        };
        assert_eq!(urls.get(Url::DriverSettings), None);
        assert_eq!(urls.get(Url::LoginSettings), Some("login:"));
        assert_eq!(urls.get(Url::DriverSite), Some("https://driver.example/"));
        let with = Urls {
            driver_settings: Some("settings:"),
            ..urls
        };
        assert_eq!(with.get(Url::DriverSettings), Some("settings:"));
        for url in [Url::DriverSettings, Url::LoginSettings, Url::DriverSite] {
            assert_eq!(Urls::default().get(url), None, "{url:?}");
        }
    }

    // only-on: macos, linux: the Windows CLI is `chonkfs.exe` beside the exe
    #[cfg(windows)]
    #[test]
    fn the_windows_cli_is_chonkfs_exe_beside_the_app() {
        assert_eq!(
            cli_beside(Path::new(r"C:\Program Files\chonkfs\chonkfs-app.exe")),
            Path::new(r"C:\Program Files\chonkfs\chonkfs.exe")
        );
    }

    #[test]
    fn the_cli_lives_beside_the_app() {
        assert_eq!(
            cli_beside(Path::new("/A/chonkfs.app/Contents/MacOS/chonkfs-app")),
            Path::new(&format!(
                "/A/chonkfs.app/Contents/MacOS/chonkfs{}",
                std::env::consts::EXE_SUFFIX
            ))
        );
        let d = Limits::default();
        assert_eq!(d.mount, Duration::from_secs(134));
        assert_eq!(d.eject, Duration::from_secs(90));
        assert_eq!(
            (d.short, d.poll, d.login_retry),
            (
                Duration::from_secs(10),
                Duration::from_secs(2),
                Duration::from_secs(60)
            )
        );
    }
}
