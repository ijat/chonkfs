//! What the surfaces draw: one [`Snapshot`] of everything the App knows.
//!
//! [`build`] is pure: it merges the App's records ([`crate::state`]), the live
//! mounts the poller read from the registry and their status files, and what
//! the controller is doing, into rows, the menu bar summary and the attention
//! items. Row states are enums, not prose: the wording belongs to the surfaces.
//!
//! The ratio shown for an image comes only from the status file (C1): live for
//! a mounted row, the last-known figures the App copied from it (D30) for the
//! rest, none for an image never seen mounted.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use chonkfs_registry::entry::Entry;
use chonkfs_registry::names;
use chonkfs_registry::status::{self, Squeeze, Status};
pub use chonkfs_registry::unlock::{UnlockInfo, WayKind};

use crate::login;
use crate::mountpoint::{LettersInUse, TargetKind, default_target};
use crate::state::images::{ImageRecord, Images, Totals};

/// A status file older than this many seconds is stale: the daemon stopped
/// publishing (hung, or gone without ending its mount).
pub const STALE_AFTER_SECS: u64 = 10;

/// A live mount: its registry entry and its status file, when there is a
/// readable one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    /// The registry entry of the serving process.
    pub entry: Entry,
    /// Its status file; `None` before the daemon first writes it, or when it
    /// can't be read.
    pub status: Option<Status>,
}

/// A recovery code. It exists to be handed to the CLI's standard input or
/// shown once on screen; `Debug` never prints it, so it can't reach a log.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a code.
    #[must_use]
    pub fn new(code: impl Into<String>) -> Self {
        Self(code.into())
    }

    /// The code itself, for the CLI's stdin and the page that shows it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// The way into an encrypted volume that the user chose (D16): a key file goes
/// to the CLI by its path, a recovery code on its standard input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Way {
    /// This key file.
    KeyFile(PathBuf),
    /// This recovery code.
    RecoveryCode(Secret),
    /// The key saved on this computer, which asks first (D12).
    SavedKey,
}

/// The key file a volume is encrypted with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncryptKey {
    /// Make one at this path, which must not exist.
    New(PathBuf),
    /// Use one chonkfs made before (also after a conversion that failed: the
    /// file it made stays).
    Existing(PathBuf),
}

/// Why an encrypted volume isn't mounted (the CLI's exit codes 20 to 24, and
/// the App's own two).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// It needs a way in and nothing is remembered.
    NeedsKey,
    /// The key or code given doesn't open it.
    WrongKey,
    /// The prompt for the saved key was cancelled or timed out.
    Cancelled,
    /// The key file is missing or unreadable.
    KeyFile,
    /// The saved key can't be used.
    SavedKey,
    /// It was encrypted before and isn't now: nothing mounts until the user
    /// says so (D4).
    Downgraded,
}

/// A volume that isn't mounted because it is locked: what the unlock sheet
/// needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locked {
    /// Why.
    pub why: Lock,
    /// The CLI's line, when it said one.
    pub line: Option<String>,
    /// What `unlock-info` said; `None` when the App never got that far.
    pub info: Option<UnlockInfo>,
    /// The kind of way that was tried and didn't open it; `None` when none was.
    pub tried: Option<WayKind>,
    /// The attempt wanted the volume opened once mounted.
    pub open_after: bool,
    /// It was a Mount at start: listed, with no dialog.
    pub at_start: bool,
    /// Differs for every locked outcome, so a surface opens its sheet once.
    pub serial: u64,
}

/// Which way a conversion goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertKind {
    /// Plain volume to encrypted.
    Encrypt,
    /// Encrypted volume to plain.
    Decrypt,
}

/// Where a running conversion is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvertStep {
    /// Making keys; nothing to show.
    Preparing,
    /// The recovery code is shown; nothing starts before the user says it is
    /// saved.
    SaveCode(Secret),
    /// Copying, then checking: `done` of `total` (0 of 0 until the first
    /// figures).
    Working {
        /// Done so far.
        done: u64,
        /// The whole.
        total: u64,
    },
}

/// A running conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Converting {
    /// Which way.
    pub kind: ConvertKind,
    /// Where it is.
    pub step: ConvertStep,
    /// Cancel was asked and the CLI hasn't ended yet.
    pub cancelling: bool,
}

/// What the controller is doing with an image that isn't simply mounted or
/// idle. The controller keeps one per image until its next attempt (D23).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activity {
    /// Queued behind another mount.
    Waiting,
    /// A mount child is running.
    Mounting,
    /// An eject child is running.
    Ejecting,
    /// The CLI refused or failed (exit 2, or a clean failure).
    Failed {
        /// The CLI's own line.
        line: String,
        /// The attempt was a Mount at start.
        at_start: bool,
    },
    /// The CLI couldn't confirm the outcome (exit 3, D29).
    Unconfirmed {
        /// The CLI's own line.
        line: String,
        /// The attempt was a Mount at start.
        at_start: bool,
    },
    /// The CLI didn't answer in time and was abandoned (D49).
    NoAnswer {
        /// The attempt was a Mount at start.
        at_start: bool,
    },
    /// An eject ended and the volume is still mounted (Q6). Shown on the
    /// mounted row until the next eject; an image that is no longer mounted
    /// ignores it.
    EjectFailed(EjectNote),
    /// Not mounted: it needs a way in, or the user's word (D4).
    Locked(Locked),
    /// Being encrypted or decrypted.
    Converting(Converting),
    /// The last conversion worked.
    Converted {
        /// Which way it went.
        kind: ConvertKind,
        /// Saving a key on this computer was asked for and didn't happen.
        save_failed: bool,
    },
    /// The last conversion was stopped by the user, and the CLI proved that
    /// the volume is as it was ([`After::AsItWas`]).
    ConvertStopped {
        /// Which way it went.
        kind: ConvertKind,
        /// The key file it made, which stays.
        made_key: Option<PathBuf>,
    },
    /// The last conversion didn't end with the CLI's `done`.
    ConvertFailed {
        /// Which way it went.
        kind: ConvertKind,
        /// The CLI's line, to show; it decides nothing.
        line: String,
        /// The CLI's exit code said the volume stayed locked, and how.
        why: Option<Lock>,
        /// What is known of the volume.
        after: After,
        /// The key file it made (the CLI said so), which stays.
        made_key: Option<PathBuf>,
    },
}

/// The line of a [`RowState::ConvertFailed`] whose CLI didn't end by itself,
/// or ended without a word.
pub const NO_WORD: &str = "stopped unexpectedly";

/// What the App knows of a volume whose conversion ended without the CLI's
/// `done`.
///
/// The rule (`chonkfs_registry::convert`): that the volume is as it was, and
/// that what was made to open a new one opens nothing, is said only on proof.
/// The proof is the CLI's `unchanged` line and its exit by itself, with a
/// code. A signal, no line, another line, a line cut short, a CLI that can't
/// be watched: not known, and silence is never read as "nothing happened".
/// The App then looks at the volume itself and says what it found; until it
/// knows, it tells its user to keep the key file and the recovery code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// Proven: the volume is as it was, and nothing is left of a new one.
    AsItWas,
    /// The CLI ended before the App told it to go. It makes nothing but the
    /// key file before that, so the conversion didn't begin; no more is
    /// claimed.
    NotBegun,
    /// As [`Self::NotBegun`], and what the try before it left isn't known
    /// ([`Self::Looking`], [`Self::NotKnown`]): this one learned nothing of it.
    Unresolved,
    /// Proven: the CLI refused to encrypt the volume, for it is encrypted
    /// already. It made nothing.
    AlreadyEncrypted,
    /// Not known: the App is looking at the volume.
    Looking,
    /// Not known from the CLI. The App looked, and the file under the volume's
    /// name is encrypted or not; that it is this volume is not known.
    Found {
        /// What `unlock-info` said.
        encrypted: bool,
    },
    /// Not known, and the App's look didn't tell either.
    NotKnown,
}

impl After {
    /// Whether the volume was found to be what a conversion of `kind` makes
    /// it, though the CLI never said `done`.
    #[must_use]
    pub fn converted(self, kind: ConvertKind) -> bool {
        let encrypting = kind == ConvertKind::Encrypt;
        match self {
            Self::Found { encrypted } => encrypted == encrypting,
            Self::AlreadyEncrypted => encrypting,
            _ => false,
        }
    }

    /// Whether what the volume is now isn't known, so that nothing that may
    /// open it is to be lost.
    #[must_use]
    pub fn unknown(self) -> bool {
        matches!(self, Self::Looking | Self::NotKnown | Self::Unresolved)
    }
}

/// Why an eject left the volume mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EjectNote {
    /// Files on the volume are open (`chonkfs eject` exited 1); the CLI's line.
    Busy(String),
    /// The eject failed for another reason; the CLI's line.
    Failed(String),
    /// The CLI didn't answer in time and was abandoned.
    NoAnswer,
    /// Not an eject: the volume mounted, but saving its key on this computer
    /// failed; the CLI's line.
    KeyNotSaved(String),
}

/// Whether the setup check has run and what it found (D9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setup {
    /// The CLI starts; the trial mount hasn't been run.
    NotChecked,
    /// The trial mount is running.
    Checking,
    /// There is no `chonkfs` beside the App.
    CliMissing,
    /// The CLI doesn't start (for example macFUSE isn't installed); the first
    /// line of what it said.
    CantStart(String),
    /// The trial mount worked.
    Ready,
    /// The trial mount failed; the CLI's line.
    TrialFailed(String),
    /// The trial mount didn't answer in time.
    NoAnswer,
}

/// The squeeze of a mounted volume, as its status file reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqueezeView {
    /// Off, waiting, running or failed.
    pub state: Squeeze,
    /// The running phase.
    pub phase: Option<String>,
    /// Bytes done in the phase.
    pub done: Option<u64>,
    /// Bytes the phase has to do.
    pub total: Option<u64>,
    /// The line that says why it is off or what failed.
    pub detail: Option<String>,
    /// Everything cold enough is squeezed.
    pub caught_up: bool,
    /// Milliseconds since the last pass ended, corrected for the age of the
    /// status file (D4).
    pub last_pass_ago_ms: Option<u64>,
    /// Milliseconds until the next pass may start, corrected for the age of
    /// the status file and floored at 0; only while waiting.
    pub next_in_ms: Option<u64>,
    /// Milliseconds the volume has had no requests, as of the file's write.
    pub idle_ms: Option<u64>,
    /// Configured idle time before a pass starts, in milliseconds.
    pub cfg_idle_ms: Option<u64>,
}

impl SqueezeView {
    /// How far the running phase is, 0 to 100; `None` without a positive
    /// total.
    #[must_use]
    pub fn percent(&self) -> Option<u8> {
        let (done, total) = (self.done?, self.total?);
        if total == 0 {
            return None;
        }
        let pct = u128::from(done.min(total)) * 100 / u128::from(total);
        u8::try_from(pct).ok()
    }
}

/// What a row shows about its image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowState {
    /// Mounted now (from the registry).
    Mounted {
        /// The mount point.
        at: PathBuf,
        /// The live figures; `None` until the status file has them.
        figures: Option<Totals>,
        /// The squeeze; `None` without a status file. Boxed: with its timing
        /// it would make this variant far larger than the others.
        squeeze: Option<Box<SqueezeView>>,
        /// The status file is older than [`STALE_AFTER_SECS`].
        stale: bool,
        /// Reads rebuilt from recovery data.
        healed: u64,
        /// Metadata reads served from the second copy.
        degraded: u64,
        /// The last eject left it mounted, and why (Q6); `None` otherwise.
        eject: Option<EjectNote>,
    },
    /// Not mounted. `last_figures` is the ratio from the last time it was
    /// seen mounted (D30).
    NotMounted {
        /// The figures copied from the last status file; `None` if never
        /// seen mounted.
        last_figures: Option<Totals>,
    },
    /// Queued.
    Waiting,
    /// Being mounted.
    Mounting,
    /// Being ejected.
    Ejecting,
    /// The mount failed.
    Failed {
        /// The CLI's line.
        line: String,
        /// It was a Mount at start.
        at_start: bool,
    },
    /// The outcome isn't known (exit 3).
    Unconfirmed {
        /// The CLI's line.
        line: String,
        /// It was a Mount at start.
        at_start: bool,
    },
    /// The CLI didn't answer; the image gets no more attempts this session.
    NoAnswer {
        /// It was a Mount at start.
        at_start: bool,
    },
    /// Locked: it needs a way in, or the user's word.
    Locked(Locked),
    /// Being encrypted or decrypted.
    Converting(Converting),
    /// The last conversion worked.
    Converted {
        /// Which way it went.
        kind: ConvertKind,
        /// Saving a key on this computer was asked for and didn't happen.
        save_failed: bool,
    },
    /// The user stopped the last conversion, and the volume is proven to be
    /// as it was. Shown like [`RowState::NotMounted`]; the conversion sheet
    /// takes its words from it.
    ConvertStopped {
        /// Which way it went.
        kind: ConvertKind,
        /// The key file it made, which stays.
        made_key: Option<PathBuf>,
        /// As for [`RowState::NotMounted`].
        last_figures: Option<Totals>,
    },
    /// The last conversion didn't end with the CLI's `done`.
    ConvertFailed {
        /// Which way it went.
        kind: ConvertKind,
        /// The CLI's line, to show; it decides nothing.
        line: String,
        /// The CLI's exit code said the volume stayed locked, and how.
        why: Option<Lock>,
        /// What is known of the volume.
        after: After,
        /// The key file it made (the CLI said so), which stays.
        made_key: Option<PathBuf>,
    },
}

/// One image in the Images list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The image's absolute path.
    pub image: PathBuf,
    /// Its volume name (the file name without extension), or the whole path
    /// when it has none.
    pub name: String,
    /// What it is doing.
    pub state: RowState,
    /// The user's location for it, if any.
    pub location: Option<PathBuf>,
    /// Where it mounts when it has no location (shown as the field's
    /// placeholder, D21); `None` when it has no name.
    pub default_target: Option<PathBuf>,
    /// Mount at start is on.
    pub mount_at_start: bool,
    /// When it was last used, seconds since the epoch; 0 when unknown.
    pub last_used: u64,
    /// The App has a record of it (so Forget applies); a mounted image the
    /// App hasn't recorded yet has none.
    pub remembered: bool,
    /// The App knows it to be encrypted (the lock mark).
    pub encrypted: bool,
    /// The key file the user asked the App to remember, if any.
    pub key_file: Option<PathBuf>,
    /// The App knows a key for it is saved on this computer.
    pub saved_key: bool,
}

/// The menu bar surface's summary of the mounted images.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    /// How many images are mounted.
    pub mounted: usize,
    /// Bytes saved over the mounted images that have figures.
    pub saved: u64,
}

/// Something that needs the user's eye.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attention {
    /// Images that didn't mount at start (failed, unconfirmed, no answer, or
    /// encrypted once and not any more), counted as one item.
    StartFailures {
        /// How many.
        count: usize,
    },
    /// A mounted volume read through damage.
    Damage {
        /// The image.
        image: PathBuf,
        /// Reads rebuilt from recovery data.
        healed: u64,
        /// Metadata reads served from the second copy.
        degraded: u64,
    },
    /// A mounted volume's status file stopped updating.
    StaleStatus {
        /// The image.
        image: PathBuf,
    },
    /// A mounted volume's squeeze stopped after an error.
    SqueezeFailed {
        /// The image.
        image: PathBuf,
    },
}

/// Everything a surface draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The Images list, in the D48 order.
    pub rows: Vec<Row>,
    /// The menu bar summary.
    pub menu: Menu,
    /// The setup check.
    pub setup: Setup,
    /// Start at login.
    pub login: login::State,
    /// Why the last change of Start at login failed; cleared by the next
    /// change that works (Q6).
    pub login_error: Option<String>,
    /// What needs attention, most important first.
    pub attention: Vec<Attention>,
    /// The default folder from Settings.
    pub default_folder: Option<PathBuf>,
    /// The drive letters in use when the registry was last read; 0 where
    /// mount points are folders.
    pub letters_in_use: LettersInUse,
    /// Whether this computer can save a key, as `unlock-info` last said;
    /// `None` until it was asked.
    pub can_save: Option<bool>,
}

/// What [`build`] reads.
#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    /// The App's records.
    pub images: &'a Images,
    /// The live mounts from the registry.
    pub live: &'a [Live],
    /// What the controller is doing, per image path.
    pub activity: &'a HashMap<PathBuf, Activity>,
    /// The default folder from Settings.
    pub default_folder: Option<&'a Path>,
    /// The setup check.
    pub setup: &'a Setup,
    /// Start at login.
    pub login: &'a login::State,
    /// Why the last change of Start at login failed.
    pub login_error: Option<&'a str>,
    /// What a mount point is on this OS: where it is drive letters there is no
    /// default folder and no default place to show.
    pub target: TargetKind,
    /// The drive letters in use (the poller's reading).
    pub letters_in_use: LettersInUse,
    /// Whether this computer can save a key, once known.
    pub can_save: Option<bool>,
}

fn totals_of(status: &Status) -> Option<Totals> {
    Some(Totals {
        logical_bytes: status.logical_bytes()?,
        image_bytes: status.image_bytes()?,
        at: status.totals_at(),
    })
}

/// The squeeze of one status file at `now` (unix seconds). The daemon writes
/// its times as of the write, so "ago" grows and "in" shrinks by the file's age
/// (D4); both saturate, so a file dated after `now` is read as fresh.
fn squeeze_of(status: &Status, now: u64) -> Option<SqueezeView> {
    let state = status.squeeze()?;
    let fields = status.fields();
    let age_ms = status.updated().map_or(0, |updated| {
        now.saturating_sub(updated).saturating_mul(1000)
    });
    let detail = fields.get(status::key::DETAIL);
    let next_in_ms = match state {
        Squeeze::Waiting => detail
            .and_then(|d| d.parse::<u64>().ok())
            .map(|ms| ms.saturating_sub(age_ms)),
        _ => None,
    };
    Some(SqueezeView {
        state,
        phase: status.phase().map(str::to_owned),
        done: status.done(),
        total: status.total(),
        detail: detail.map(str::to_owned),
        caught_up: fields.get(status::key::CAUGHT_UP) == Some("1"),
        last_pass_ago_ms: fields
            .u64(status::key::LAST_PASS_AGO_MS)
            .map(|ms| ms.saturating_add(age_ms)),
        next_in_ms,
        idle_ms: fields.u64(status::key::IDLE_MS),
        cfg_idle_ms: fields.u64(status::key::CFG_IDLE_MS),
    })
}

fn stale(status: &Status, now: u64) -> bool {
    status
        .updated()
        .is_some_and(|updated| now.saturating_sub(updated) > STALE_AFTER_SECS)
}

fn state_of_idle(activity: Option<&Activity>, last_figures: Option<Totals>) -> RowState {
    match activity {
        None => RowState::NotMounted { last_figures },
        Some(Activity::Waiting) => RowState::Waiting,
        Some(Activity::Mounting) => RowState::Mounting,
        Some(Activity::Ejecting) => RowState::Ejecting,
        Some(Activity::Failed { line, at_start }) => RowState::Failed {
            line: line.clone(),
            at_start: *at_start,
        },
        Some(Activity::Unconfirmed { line, at_start }) => RowState::Unconfirmed {
            line: line.clone(),
            at_start: *at_start,
        },
        Some(Activity::NoAnswer { at_start }) => RowState::NoAnswer {
            at_start: *at_start,
        },
        // Unmounted since: the note is about a mount that is gone.
        Some(Activity::EjectFailed(_)) => RowState::NotMounted { last_figures },
        Some(Activity::Locked(locked)) => RowState::Locked(locked.clone()),
        Some(Activity::Converting(converting)) => RowState::Converting(converting.clone()),
        Some(Activity::Converted { kind, save_failed }) => RowState::Converted {
            kind: *kind,
            save_failed: *save_failed,
        },
        Some(Activity::ConvertStopped { kind, made_key }) => RowState::ConvertStopped {
            kind: *kind,
            made_key: made_key.clone(),
            last_figures,
        },
        Some(Activity::ConvertFailed {
            kind,
            line,
            why,
            after,
            made_key,
        }) => RowState::ConvertFailed {
            kind: *kind,
            line: line.clone(),
            why: *why,
            after: *after,
            made_key: made_key.clone(),
        },
    }
}

/// Builds the snapshot at `now` (unix seconds).
///
/// Mounted images always show, with a record or not, and so does an image
/// whose last try failed without ever getting a record. A live image shows as
/// mounted whatever its last outcome was, unless an eject is running. Order
/// (D48): mounted first, newest mount first, then the rest by last use, newest
/// first; ties by path, so the order is deterministic.
#[must_use]
pub fn build(inputs: &Inputs<'_>, now: u64) -> Snapshot {
    let mut live_by_image: HashMap<&Path, &Live> = HashMap::new();
    for live in inputs.live {
        live_by_image
            .entry(live.entry.image.as_path())
            .or_insert(live);
    }

    // (sort key, row): mounted rows carry the mount time, the others last use.
    let mut mounted: Vec<(u64, Row)> = Vec::new();
    let mut idle: Vec<(u64, Row)> = Vec::new();

    for record in inputs.images.iter() {
        match live_by_image.remove(record.image.as_path()) {
            Some(live) => {
                let (row, since) = mounted_row(Some(record), live, inputs, now);
                mounted.push((since, row));
            }
            None => idle.push((record.last_used, idle_row(record, inputs))),
        }
    }
    // Live images the App has no record of (yet).
    for live in inputs.live {
        if let Some(live) = live_by_image.remove(live.entry.image.as_path()) {
            let (row, since) = mounted_row(None, live, inputs, now);
            mounted.push((since, row));
        }
    }

    // An image the App won't remember (a path it can't store, D28) or couldn't
    // find still shows what went wrong, until its next try or Forget.
    for (image, activity) in inputs.activity {
        let ended = matches!(
            activity,
            Activity::Failed { .. }
                | Activity::Unconfirmed { .. }
                | Activity::NoAnswer { .. }
                | Activity::Locked(_)
                | Activity::ConvertFailed { .. }
        );
        let known = inputs.images.get(image).is_some()
            || inputs.live.iter().any(|l| l.entry.image == *image);
        if ended && !known {
            let state = state_of_idle(Some(activity), None);
            idle.push((now, row_base(image, None, inputs, state)));
        }
    }

    let by_newest =
        |a: &(u64, Row), b: &(u64, Row)| b.0.cmp(&a.0).then_with(|| a.1.image.cmp(&b.1.image));
    mounted.sort_by(by_newest);
    idle.sort_by(by_newest);
    let rows: Vec<Row> = mounted
        .into_iter()
        .chain(idle)
        .map(|(_, row)| row)
        .collect();

    Snapshot {
        menu: menu_of(&rows),
        attention: attention_of(&rows),
        rows,
        setup: inputs.setup.clone(),
        login: inputs.login.clone(),
        login_error: inputs.login_error.map(str::to_owned),
        default_folder: inputs.default_folder.map(Path::to_owned),
        letters_in_use: inputs.letters_in_use,
        can_save: inputs.can_save,
    }
}

fn row_base(
    image: &Path,
    record: Option<&ImageRecord>,
    inputs: &Inputs<'_>,
    state: RowState,
) -> Row {
    Row {
        image: image.to_owned(),
        name: names::mount_name(image).unwrap_or_else(|| image.display().to_string()),
        state,
        location: record.and_then(|r| r.location.clone()),
        default_target: match inputs.target {
            TargetKind::Folders => default_target(image, inputs.default_folder),
            // The App picks a free letter at each mount: nothing is "the default".
            TargetKind::DriveLetters => None,
        },
        mount_at_start: record.is_some_and(|r| r.mount_at_start),
        last_used: record.map_or(0, |r| r.last_used),
        remembered: record.is_some(),
        encrypted: record.is_some_and(|r| r.encrypted),
        key_file: record.and_then(|r| r.key_file.clone()),
        saved_key: record.is_some_and(|r| r.use_saved_key),
    }
}

fn idle_row(record: &ImageRecord, inputs: &Inputs<'_>) -> Row {
    let state = state_of_idle(inputs.activity.get(&record.image), record.totals);
    row_base(&record.image, Some(record), inputs, state)
}

/// A mounted row and its sort key: when the mount started (the status file's
/// `since`), else the record's last use, else 0.
fn mounted_row(
    record: Option<&ImageRecord>,
    live: &Live,
    inputs: &Inputs<'_>,
    now: u64,
) -> (Row, u64) {
    let image = live.entry.image.as_path();
    let state = if matches!(inputs.activity.get(image), Some(Activity::Ejecting)) {
        RowState::Ejecting
    } else {
        let status = live.status.as_ref();
        RowState::Mounted {
            at: live.entry.mountpoint.clone(),
            figures: status.and_then(totals_of),
            squeeze: status.and_then(|s| squeeze_of(s, now)).map(Box::new),
            stale: status.is_some_and(|s| stale(s, now)),
            healed: status.map_or(0, Status::healed),
            degraded: status.map_or(0, Status::degraded),
            eject: match inputs.activity.get(image) {
                Some(Activity::EjectFailed(note)) => Some(note.clone()),
                _ => None,
            },
        }
    };
    let since = live
        .status
        .as_ref()
        .and_then(|s| s.fields().u64(status::key::SINCE))
        .or_else(|| record.map(|r| r.last_used))
        .unwrap_or(0);
    (row_base(image, record, inputs, state), since)
}

pub(crate) fn menu_of(rows: &[Row]) -> Menu {
    let mut mounted = 0;
    let mut saved = 0u64;
    for row in rows {
        if let RowState::Mounted { figures, .. } = &row.state {
            mounted += 1;
            if let Some(figures) = figures {
                saved = saved.saturating_add(figures.saved());
            }
        }
    }
    Menu { mounted, saved }
}

fn attention_of(rows: &[Row]) -> Vec<Attention> {
    let start_failures = rows
        .iter()
        .filter(|row| {
            matches!(
                row.state,
                RowState::Failed { at_start: true, .. }
                    | RowState::Unconfirmed { at_start: true, .. }
                    | RowState::NoAnswer { at_start: true }
                    // Unlike a volume that is merely locked: somebody may have
                    // replaced the file.
                    | RowState::Locked(Locked {
                        at_start: true,
                        why: Lock::Downgraded,
                        ..
                    })
            )
        })
        .count();
    let mut items = Vec::new();
    if start_failures > 0 {
        items.push(Attention::StartFailures {
            count: start_failures,
        });
    }
    for row in rows {
        let RowState::Mounted {
            squeeze,
            stale,
            healed,
            degraded,
            ..
        } = &row.state
        else {
            continue;
        };
        if healed.saturating_add(*degraded) > 0 {
            items.push(Attention::Damage {
                image: row.image.clone(),
                healed: *healed,
                degraded: *degraded,
            });
        }
        if *stale {
            items.push(Attention::StaleStatus {
                image: row.image.clone(),
            });
        }
        if squeeze.as_ref().is_some_and(|s| s.state == Squeeze::Failed) {
            items.push(Attention::SqueezeFailed {
                image: row.image.clone(),
            });
        }
    }
    items
}

/// How the real CLI ends a conversion that it doesn't call done: its
/// `tests/outcomes.txt`, which its own tests compare with what it says and
/// leaves. The App's tests take the CLI's words from here, never made-up ones.
#[cfg(test)]
pub(crate) mod said {
    /// One end of a conversion, as the App sees it.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Outcome {
        /// Its name in the list.
        pub name: &'static str,
        /// The exit status, or `killed`.
        pub end: &'static str,
        /// Its last line on standard output if that says how it ended, else `-`.
        pub out: &'static str,
        /// What `unlock-info` finds afterwards: `plain`, `encrypted`, `none`.
        pub after: &'static str,
        /// Its last line on standard error, without `chonkfs: `.
        pub err: String,
    }

    /// Every listed end, with `dir` as the image's folder.
    pub(crate) fn all(dir: &str) -> Vec<Outcome> {
        let listed = include_str!("../../../crates/chonkfs-cli/tests/outcomes.txt");
        let lines = listed.lines().filter(|l| !l.starts_with('#'));
        lines
            .map(|line| {
                let fields: Vec<&str> = line.splitn(5, '|').collect();
                let [name, end, out, after, err] = fields[..] else {
                    panic!("five fields: {line}");
                };
                Outcome {
                    name,
                    end,
                    out,
                    after,
                    err: err.replace("{dir}", dir),
                }
            })
            .collect()
    }

    /// The end called `name`.
    pub(crate) fn outcome(name: &str, dir: &str) -> Outcome {
        let found = all(dir).into_iter().find(|o| o.name == name);
        found.unwrap_or_else(|| panic!("no outcome {name}"))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn base() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs()
    }

    fn entry(image: &str, mountpoint: &str) -> Entry {
        Entry {
            id: image.into(),
            pid: 1,
            image: image.into(),
            mountpoint: mountpoint.into(),
            uuid: "u".into(),
            read_only: false,
            rollback: 0,
        }
    }

    fn status(pairs: &[(&str, &str)]) -> Status {
        let text = chonkfs_registry::kv::encode(pairs).expect("encode");
        Status::decode(&text).expect("decode")
    }

    fn live(image: &str, mountpoint: &str, pairs: &[(&str, &str)]) -> Live {
        Live {
            entry: entry(image, mountpoint),
            status: Some(status(pairs)),
        }
    }

    fn images(records: &[(&str, u64)]) -> Images {
        let mut images = Images::new();
        for (image, last_used) in records {
            images
                .put(ImageRecord::new((*image).into(), *last_used))
                .expect("put");
        }
        images
    }

    struct World {
        images: Images,
        live: Vec<Live>,
        activity: HashMap<PathBuf, Activity>,
        default_folder: Option<PathBuf>,
    }

    impl World {
        fn new(images: Images) -> Self {
            Self {
                images,
                live: Vec::new(),
                activity: HashMap::new(),
                default_folder: None,
            }
        }

        fn snapshot(&self, now: u64) -> Snapshot {
            build(
                &Inputs {
                    images: &self.images,
                    live: &self.live,
                    activity: &self.activity,
                    default_folder: self.default_folder.as_deref(),
                    setup: &Setup::NotChecked,
                    login: &login::State::Off,
                    login_error: None,
                    target: TargetKind::Folders,
                    letters_in_use: 0,
                    can_save: None,
                },
                now,
            )
        }
    }

    fn names_of(s: &Snapshot) -> Vec<&str> {
        s.rows.iter().map(|r| r.name.as_str()).collect()
    }

    #[test]
    fn mounted_first_newest_mount_first_then_the_rest_by_last_use() {
        let now = base();
        let mut w = World::new(images(&[
            ("/i/old.chonk", 10),
            ("/i/new.chonk", 90),
            ("/i/m1.chonk", 1),
            ("/i/m2.chonk", 2),
        ]));
        w.live = vec![
            live(
                "/i/m1.chonk",
                "/Volumes/m1",
                &[("since", "100"), ("updated", "1000")],
            ),
            live(
                "/i/m2.chonk",
                "/Volumes/m2",
                &[("since", "200"), ("updated", "1000")],
            ),
        ];
        let s = w.snapshot(now);
        assert_eq!(names_of(&s), ["m2", "m1", "new", "old"]);
    }

    #[test]
    fn a_mounted_image_without_a_record_shows_and_a_missing_status_falls_back_to_last_use() {
        let now = base();
        let mut w = World::new(images(&[("/i/a.chonk", 50)]));
        w.live = vec![
            Live {
                entry: entry("/i/a.chonk", "/Volumes/a"),
                status: None,
            },
            Live {
                entry: entry("/i/b.chonk", "/Volumes/b"),
                status: None,
            },
        ];
        let s = w.snapshot(now);
        assert_eq!(
            names_of(&s),
            ["a", "b"],
            "a's last use 50 beats b's unknown 0"
        );
        assert!(s.rows[0].remembered);
        assert!(!s.rows[1].remembered);
        assert_eq!(s.menu.mounted, 2);
        assert!(matches!(
            s.rows[1].state,
            RowState::Mounted {
                figures: None,
                squeeze: None,
                stale: false,
                ..
            }
        ));
    }

    #[test]
    fn ties_are_ordered_by_path() {
        let now = base();
        let w = World::new(images(&[
            ("/i/b.chonk", 5),
            ("/i/a.chonk", 5),
            ("/i/c.chonk", 5),
        ]));
        assert_eq!(names_of(&w.snapshot(now)), ["a", "b", "c"]);
    }

    #[test]
    fn a_mounted_row_carries_live_figures_and_a_not_mounted_row_the_last_known_ones() {
        let now = base();
        let mut images = images(&[
            ("/i/up.chonk", 5),
            ("/i/down.chonk", 4),
            ("/i/never.chonk", 3),
        ]);
        images
            .get_mut(Path::new("/i/down.chonk"))
            .expect("rec")
            .totals = Some(Totals {
            logical_bytes: 800,
            image_bytes: 200,
            at: Some(7),
        });
        let mut w = World::new(images);
        w.live = vec![live(
            "/i/up.chonk",
            "/Volumes/up",
            &[
                ("updated", &now.to_string()),
                ("logical_bytes", "1000"),
                ("image_bytes", "250"),
                ("totals_at", "9"),
            ],
        )];
        let s = w.snapshot(now);
        let RowState::Mounted { figures, at, .. } = &s.rows[0].state else {
            unreachable!("first row is mounted");
        };
        assert_eq!(at, Path::new("/Volumes/up"));
        let figures = figures.expect("live figures");
        assert_eq!(
            (figures.logical_bytes, figures.image_bytes, figures.at),
            (1000, 250, Some(9))
        );
        assert_eq!(figures.ratio(), Some(4.0));
        assert_eq!(figures.saved(), 750);
        let RowState::NotMounted { last_figures } = &s.rows[1].state else {
            unreachable!("second row is idle");
        };
        assert_eq!(last_figures.expect("last").ratio(), Some(4.0));
        assert_eq!(
            s.rows[2].state,
            RowState::NotMounted { last_figures: None },
            "never seen mounted: no ratio"
        );
        assert_eq!(
            s.menu,
            Menu {
                mounted: 1,
                saved: 750
            }
        );
    }

    #[test]
    fn a_status_with_only_one_of_the_two_figures_has_no_ratio() {
        let now = base();
        let mut w = World::new(Images::new());
        w.live = vec![live(
            "/i/a.chonk",
            "/Volumes/a",
            &[("updated", &now.to_string()), ("logical_bytes", "5")],
        )];
        let s = w.snapshot(now);
        assert!(matches!(
            s.rows[0].state,
            RowState::Mounted { figures: None, .. }
        ));
        assert_eq!(s.menu.saved, 0);
    }

    #[test]
    fn stale_means_more_than_ten_seconds_old() {
        let now = base();
        let is_stale = |age: u64| {
            let mut w = World::new(Images::new());
            w.live = vec![live(
                "/i/a.chonk",
                "/Volumes/a",
                &[("updated", &(now - age).to_string())],
            )];
            let s = w.snapshot(now);
            let RowState::Mounted { stale, .. } = s.rows[0].state else {
                unreachable!("mounted");
            };
            (stale, s.attention)
        };
        assert_eq!(is_stale(0), (false, vec![]));
        assert_eq!(is_stale(10), (false, vec![]));
        let (stale, attention) = is_stale(11);
        assert!(stale);
        assert_eq!(
            attention,
            [Attention::StaleStatus {
                image: "/i/a.chonk".into()
            }]
        );
        // A status from the future (clock skew) isn't stale.
        let mut w = World::new(Images::new());
        w.live = vec![live(
            "/i/a.chonk",
            "/Volumes/a",
            &[("updated", &(now + 99).to_string())],
        )];
        assert!(w.snapshot(now).attention.is_empty());
    }

    #[test]
    fn attention_lists_start_failures_once_then_damage_stale_and_failed_squeezes() {
        let now = base();
        let n = now.to_string();
        let mut w = World::new(images(&[
            ("/i/f1.chonk", 1),
            ("/i/f2.chonk", 2),
            ("/i/f3.chonk", 3),
            ("/i/click.chonk", 4),
            ("/i/plain-now.chonk", 5),
            ("/i/locked.chonk", 6),
            ("/i/plain-click.chonk", 7),
        ]));
        w.activity.insert(
            "/i/f1.chonk".into(),
            Activity::Failed {
                line: "no".into(),
                at_start: true,
            },
        );
        w.activity.insert(
            "/i/f2.chonk".into(),
            Activity::Unconfirmed {
                line: "?".into(),
                at_start: true,
            },
        );
        w.activity
            .insert("/i/f3.chonk".into(), Activity::NoAnswer { at_start: true });
        // A volume that is no longer encrypted counts, one that waits for its
        // key doesn't (it has a line of its own).
        for (image, why, at_start) in [
            ("/i/plain-now.chonk", Lock::Downgraded, true),
            ("/i/locked.chonk", Lock::NeedsKey, true),
            ("/i/plain-click.chonk", Lock::Downgraded, false),
        ] {
            let locked = Locked {
                why,
                line: None,
                info: None,
                tried: None,
                open_after: false,
                at_start,
                serial: 1,
            };
            w.activity.insert(image.into(), Activity::Locked(locked));
        }
        // A failure of the user's own click isn't a Mount-at-start failure.
        w.activity.insert(
            "/i/click.chonk".into(),
            Activity::Failed {
                line: "no".into(),
                at_start: false,
            },
        );
        w.live = vec![
            live(
                "/i/hurt.chonk",
                "/Volumes/hurt",
                &[("updated", &n), ("healed", "2"), ("degraded", "1")],
            ),
            live(
                "/i/sick.chonk",
                "/Volumes/sick",
                &[
                    ("updated", &n),
                    ("squeeze", "failed"),
                    ("detail", "disk full"),
                ],
            ),
            live(
                "/i/fine.chonk",
                "/Volumes/fine",
                &[("updated", &n), ("squeeze", "running")],
            ),
        ];
        let s = w.snapshot(now);
        assert_eq!(s.attention.len(), 3, "{:?}", s.attention);
        assert_eq!(s.attention[0], Attention::StartFailures { count: 4 });
        assert!(s.attention.contains(&Attention::Damage {
            image: "/i/hurt.chonk".into(),
            healed: 2,
            degraded: 1
        }));
        assert!(s.attention.contains(&Attention::SqueezeFailed {
            image: "/i/sick.chonk".into()
        }));
    }

    #[test]
    fn a_live_image_shows_as_mounted_despite_an_old_failure_unless_an_eject_runs() {
        let now = base();
        let mut w = World::new(images(&[("/i/a.chonk", 1)]));
        w.activity.insert(
            "/i/a.chonk".into(),
            Activity::Failed {
                line: "x".into(),
                at_start: true,
            },
        );
        w.live = vec![live(
            "/i/a.chonk",
            "/Volumes/a",
            &[("updated", &now.to_string())],
        )];
        let s = w.snapshot(now);
        assert!(matches!(s.rows[0].state, RowState::Mounted { .. }));
        assert!(s.attention.is_empty(), "the failure is over: it is mounted");
        w.activity.insert("/i/a.chonk".into(), Activity::Ejecting);
        assert_eq!(w.snapshot(now).rows[0].state, RowState::Ejecting);
    }

    #[test]
    fn a_failed_eject_shows_on_the_mounted_row_and_is_ignored_once_unmounted() {
        let now = base();
        let note = EjectNote::Busy("in use".into());
        let mut w = World::new(images(&[("/i/a.chonk", 1)]));
        w.activity
            .insert("/i/a.chonk".into(), Activity::EjectFailed(note.clone()));
        w.live = vec![live(
            "/i/a.chonk",
            "/Volumes/a",
            &[("updated", &now.to_string())],
        )];
        let RowState::Mounted { eject, .. } = &w.snapshot(now).rows[0].state else {
            unreachable!("mounted");
        };
        assert_eq!(eject, &Some(note));
        assert!(w.snapshot(now).attention.is_empty());
        w.live.clear();
        assert!(matches!(
            w.snapshot(now).rows[0].state,
            RowState::NotMounted { .. }
        ));
    }

    #[test]
    fn an_image_that_failed_without_a_record_still_has_a_failed_row() {
        let now = base();
        let mut w = World::new(Images::new());
        w.activity.insert(
            "/i/bad\nname.chonk".into(),
            Activity::Failed {
                line: "no".into(),
                at_start: false,
            },
        );
        // A try in progress or an eject note without a record shows nothing.
        w.activity.insert("/i/x.chonk".into(), Activity::Mounting);
        let s = w.snapshot(now);
        assert_eq!(s.rows.len(), 1);
        assert!(matches!(s.rows[0].state, RowState::Failed { .. }));
        assert!(!s.rows[0].remembered);
    }

    #[test]
    fn every_activity_maps_to_its_row_state() {
        let now = base();
        let cases = [
            (Activity::Waiting, RowState::Waiting),
            (Activity::Mounting, RowState::Mounting),
            (Activity::Ejecting, RowState::Ejecting),
            (
                Activity::Failed {
                    line: "l".into(),
                    at_start: false,
                },
                RowState::Failed {
                    line: "l".into(),
                    at_start: false,
                },
            ),
            (
                Activity::Unconfirmed {
                    line: "l".into(),
                    at_start: true,
                },
                RowState::Unconfirmed {
                    line: "l".into(),
                    at_start: true,
                },
            ),
            (
                Activity::NoAnswer { at_start: false },
                RowState::NoAnswer { at_start: false },
            ),
        ];
        for (activity, want) in cases {
            let mut w = World::new(images(&[("/i/a.chonk", 1)]));
            w.activity.insert("/i/a.chonk".into(), activity);
            assert_eq!(w.snapshot(now).rows[0].state, want);
        }
    }

    #[test]
    fn rows_carry_the_choices_and_where_the_default_goes() {
        let now = base();
        let mut images = images(&[("/i/Photos.chonk", 1)]);
        {
            let r = images.get_mut(Path::new("/i/Photos.chonk")).expect("rec");
            r.location = Some("/mine".into());
            r.mount_at_start = true;
        }
        let mut w = World::new(images);
        let row = w.snapshot(now).rows.remove(0);
        assert_eq!(row.location.as_deref(), Some(Path::new("/mine")));
        assert!(row.mount_at_start);
        // only-on: macos: the CLI's default mount point is /Volumes/<name> only on macOS
        #[cfg(target_vendor = "apple")]
        assert_eq!(
            row.default_target.as_deref(),
            Some(Path::new("/Volumes/Photos"))
        );
        // only-on: linux: only Linux has no default mount point (D4)
        #[cfg(target_os = "linux")]
        assert_eq!(row.default_target, None);
        w.default_folder = Some("/vols".into());
        let s = w.snapshot(now);
        assert_eq!(
            s.rows[0].default_target.as_deref(),
            Some(Path::new("/vols/Photos"))
        );
        assert_eq!(s.default_folder.as_deref(), Some(Path::new("/vols")));
    }

    #[test]
    fn the_squeeze_view_reads_phase_and_progress() {
        let now = base();
        let mut w = World::new(Images::new());
        w.live = vec![live(
            "/i/a.chonk",
            "/Volumes/a",
            &[
                ("updated", &now.to_string()),
                ("squeeze", "running"),
                ("phase", "pack"),
                ("done", "42"),
                ("total", "100"),
                ("detail", "x"),
            ],
        )];
        let s = w.snapshot(now);
        let RowState::Mounted {
            squeeze: Some(view),
            ..
        } = &s.rows[0].state
        else {
            unreachable!("mounted with a squeeze");
        };
        assert_eq!(view.state, Squeeze::Running);
        assert_eq!(view.phase.as_deref(), Some("pack"));
        assert_eq!(view.percent(), Some(42));
        assert_eq!(view.detail.as_deref(), Some("x"));
    }

    fn squeeze_at(now: u64, pairs: &[(&str, &str)]) -> SqueezeView {
        squeeze_of(&status(pairs), now).expect("squeeze state")
    }

    #[test]
    fn a_caught_up_file_reads_its_ago_corrected_by_its_age() {
        let now = base();
        let updated = (now - 4).to_string();
        let view = squeeze_at(
            now,
            &[
                ("updated", &updated),
                ("squeeze", "waiting"),
                ("detail", "120000"),
                ("caught_up", "1"),
                ("last_pass_ago_ms", "180000"),
                ("idle_ms", "5000"),
                ("cfg_idle_ms", "30000"),
            ],
        );
        assert!(view.caught_up);
        assert_eq!(view.last_pass_ago_ms, Some(184_000));
        assert_eq!(view.next_in_ms, Some(116_000));
        assert_eq!(view.idle_ms, Some(5000));
        assert_eq!(view.cfg_idle_ms, Some(30_000));
    }

    #[test]
    fn waiting_next_in_is_corrected_and_floored() {
        let now = base();
        let updated = (now - 4).to_string();
        let view = squeeze_at(
            now,
            &[
                ("updated", &updated),
                ("squeeze", "waiting"),
                ("detail", "18000"),
            ],
        );
        assert_eq!(view.next_in_ms, Some(14_000));
        assert!(!view.caught_up);
        assert_eq!(view.last_pass_ago_ms, None);
        // Older than the countdown: floored at 0, no underflow.
        let old = (now - 60).to_string();
        let view = squeeze_at(
            now,
            &[
                ("updated", &old),
                ("squeeze", "waiting"),
                ("detail", "18000"),
            ],
        );
        assert_eq!(view.next_in_ms, Some(0));
    }

    #[test]
    fn a_file_dated_after_now_counts_as_fresh() {
        let now = base();
        let future = (now + 50).to_string();
        let view = squeeze_at(
            now,
            &[
                ("updated", &future),
                ("squeeze", "waiting"),
                ("detail", "18000"),
                ("last_pass_ago_ms", "1000"),
            ],
        );
        assert_eq!(view.next_in_ms, Some(18_000));
        assert_eq!(view.last_pass_ago_ms, Some(1000));
    }

    #[test]
    fn next_in_needs_waiting_and_a_number() {
        let now = base();
        let updated = now.to_string();
        let junk = squeeze_at(
            now,
            &[
                ("updated", &updated),
                ("squeeze", "waiting"),
                ("detail", "abc"),
            ],
        );
        assert_eq!(junk.next_in_ms, None);
        assert_eq!(junk.detail.as_deref(), Some("abc"));
        let missing = squeeze_at(now, &[("updated", &updated), ("squeeze", "waiting")]);
        assert_eq!(missing.next_in_ms, None);
        let running = squeeze_at(
            now,
            &[
                ("updated", &updated),
                ("squeeze", "running"),
                ("detail", "18000"),
            ],
        );
        assert_eq!(running.next_in_ms, None);
        let off = squeeze_at(
            now,
            &[("updated", &updated), ("squeeze", "off"), ("detail", "no")],
        );
        assert_eq!(off.next_in_ms, None);
        assert_eq!(off.detail.as_deref(), Some("no"));
    }

    #[test]
    fn a_file_without_updated_gets_no_correction() {
        let view = squeeze_at(
            base(),
            &[
                ("squeeze", "waiting"),
                ("detail", "18000"),
                ("last_pass_ago_ms", "1000"),
            ],
        );
        assert_eq!(view.next_in_ms, Some(18_000));
        assert_eq!(view.last_pass_ago_ms, Some(1000));
    }

    #[test]
    fn percent_is_bounded_and_needs_a_total() {
        let view = |done, total| SqueezeView {
            state: Squeeze::Running,
            phase: None,
            done,
            total,
            detail: None,
            caught_up: false,
            last_pass_ago_ms: None,
            next_in_ms: None,
            idle_ms: None,
            cfg_idle_ms: None,
        };
        assert_eq!(view(Some(1), Some(0)).percent(), None);
        assert_eq!(view(None, Some(10)).percent(), None);
        assert_eq!(view(Some(50), None).percent(), None);
        assert_eq!(view(Some(500), Some(100)).percent(), Some(100));
        assert_eq!(view(Some(u64::MAX), Some(u64::MAX)).percent(), Some(100));
        assert_eq!(view(Some(0), Some(7)).percent(), Some(0));
    }

    #[test]
    fn on_drive_letters_a_row_has_no_default_target_and_the_snapshot_carries_the_letters() {
        let mut images = Images::new();
        images
            .put(ImageRecord::new("/i/Photos.chonk".into(), 5))
            .expect("put");
        let activity = HashMap::new();
        let inputs = |target| Inputs {
            images: &images,
            live: &[],
            activity: &activity,
            default_folder: Some(Path::new("/vols")),
            setup: &Setup::NotChecked,
            login: &login::State::Off,
            login_error: None,
            target,
            letters_in_use: 0b1100,
            can_save: None,
        };
        let on_folders = build(&inputs(TargetKind::Folders), base());
        assert_eq!(
            on_folders.rows[0].default_target.as_deref(),
            Some(Path::new("/vols/Photos"))
        );
        let on_letters = build(&inputs(TargetKind::DriveLetters), base());
        assert_eq!(on_letters.rows[0].default_target, None);
        assert_eq!(on_letters.letters_in_use, 0b1100);
    }

    #[test]
    fn setup_and_login_pass_through() {
        let images = Images::new();
        let activity = HashMap::new();
        let setup = Setup::CantStart("dyld".into());
        let login = login::State::Unavailable("not installed".into());
        let s = build(
            &Inputs {
                images: &images,
                live: &[],
                activity: &activity,
                default_folder: None,
                setup: &setup,
                login: &login,
                login_error: Some("can't write the plist"),
                target: TargetKind::Folders,
                letters_in_use: 0,
                can_save: None,
            },
            base(),
        );
        assert_eq!(s.setup, setup);
        assert_eq!(s.login, login);
        assert_eq!(s.login_error.as_deref(), Some("can't write the plist"));
        assert!(s.rows.is_empty());
        assert_eq!(
            s.menu,
            Menu {
                mounted: 0,
                saved: 0
            }
        );
    }
}
