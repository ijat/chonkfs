//! The mount queue, what a job does about an encrypted volume and what the
//! CLI's answers mean (D4, D23, D29, D34).
//!
//! One mount child at a time: the [`Queue`] holds what waits, the user's own
//! mounts ahead of Mount-at-start jobs. The controller holds the one slot and
//! frees it when the running job ends or is abandoned, so a child that never
//! answers doesn't stall the rest (D34).

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chonkfs_registry::{
    EJECT_EXIT_BUSY, EXIT_KEY_CANCELLED, EXIT_KEY_FILE, EXIT_KEY_NEEDED, EXIT_SAVED_KEY,
    EXIT_WRONG_KEY, MOUNT_EXIT_UNCONFIRMED,
};

use super::child::Exit;
use crate::model::{Activity, EjectNote, Lock, Locked, Secret, UnlockInfo, Way, WayKind};
use crate::platform;
use crate::state::images::ImageRecord;

/// The mode of a mount directory the App creates in the default folder (D47).
const MOUNT_DIR_MODE: u32 = 0o755;
/// The CLI's exit status for a refusal or a clean failure.
const MOUNT_EXIT_FAILED: i32 = 2;
/// The CLI prefixes its error line with this; the App shows the rest.
const CLI_PREFIX: &str = "chonkfs: ";

/// One image to mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MountJob {
    /// The image, normalized (absolute, the registry's spelling).
    pub image: PathBuf,
    /// Open the mount point in Finder once it is mounted.
    pub open_after: bool,
    /// A Mount-at-start job (D23), not the user's click.
    pub at_start: bool,
    /// The way in the user chose, if this is their unlock.
    pub chosen: Option<Way>,
    /// Remember where the chosen key file is (D17).
    pub keep_key_file: bool,
    /// Save a key on this computer before mounting.
    pub save_key: bool,
    /// The user confirmed a volume that is no longer encrypted (D4).
    pub plain_confirmed: bool,
    /// What `unlock-info` said, once it has.
    pub info: Option<UnlockInfo>,
    /// The way in this attempt uses, once decided.
    pub used: Option<Way>,
    /// Why the key asked to be saved wasn't.
    pub not_saved: Option<String>,
}

impl MountJob {
    /// A job for `image` with nothing chosen.
    pub(crate) fn new(image: PathBuf, at_start: bool) -> Self {
        Self {
            image,
            open_after: false,
            at_start,
            chosen: None,
            keep_key_file: false,
            save_key: false,
            plain_confirmed: false,
            info: None,
            used: None,
            not_saved: None,
        }
    }

    /// Takes over what a newer request of the user's for the same image says:
    /// `open_after` and a confirmation add up, a chosen way in replaces the
    /// earlier one with its ticks.
    pub(crate) fn adopt(&mut self, newer: &MountJob) {
        self.open_after |= newer.open_after;
        self.plain_confirmed |= newer.plain_confirmed;
        if newer.chosen.is_some() {
            self.chosen.clone_from(&newer.chosen);
            self.keep_key_file = newer.keep_key_file;
            self.save_key = newer.save_key;
        }
    }
}

/// What a job does once `unlock-info` has answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Next {
    /// Mount with this way in (`None`: the volume isn't encrypted).
    Mount(Option<Way>),
    /// Don't: it is locked.
    Locked(Lock),
}

/// Decides how `job` mounts a volume that `info` describes. What the user
/// chose wins; else the remembered key file, which needs no prompt; else the
/// saved key, when the record says to use it, this computer has one and a
/// prompt may be shown (`may_prompt`). A volume recorded as encrypted that is
/// plain now needs the user's word first (D4).
pub(crate) fn next(
    job: &MountJob,
    record: Option<&ImageRecord>,
    info: &UnlockInfo,
    may_prompt: bool,
) -> Next {
    if !info.encrypted {
        if record.is_some_and(|r| r.encrypted) && !job.plain_confirmed {
            return Next::Locked(Lock::Downgraded);
        }
        return Next::Mount(None);
    }
    let way = job
        .chosen
        .clone()
        .or_else(|| record.and_then(|r| r.key_file.clone()).map(Way::KeyFile))
        .or_else(|| {
            (info.saved_key && record.is_some_and(|r| r.use_saved_key)).then_some(Way::SavedKey)
        });
    match way {
        Some(Way::SavedKey) if !may_prompt => Next::Locked(Lock::NeedsKey),
        Some(way) => Next::Mount(Some(way)),
        None => Next::Locked(Lock::NeedsKey),
    }
}

/// The CLI's options for `way` and what goes to its standard input: a recovery
/// code goes there only, never into an argument. `window` is the handle a
/// prompt for the saved key belongs to.
pub(crate) fn way_args(way: &Way, window: Option<u64>) -> (Vec<OsString>, Option<Secret>) {
    match way {
        Way::KeyFile(path) => (vec!["--key-file".into(), path.into()], None),
        Way::RecoveryCode(code) => (vec!["--recovery-code".into()], Some(code.clone())),
        Way::SavedKey => {
            let mut args: Vec<OsString> = vec!["--saved-key".into()];
            if let Some(window) = window {
                args.push("--prompt-window".into());
                args.push(window.to_string().into());
            }
            (args, None)
        }
    }
}

/// The exit codes that mean the volume is locked, for every command.
pub(crate) fn lock_of(code: i32) -> Option<Lock> {
    let is = |want: u8| code == i32::from(want);
    if is(EXIT_KEY_NEEDED) {
        Some(Lock::NeedsKey)
    } else if is(EXIT_WRONG_KEY) {
        Some(Lock::WrongKey)
    } else if is(EXIT_KEY_CANCELLED) {
        Some(Lock::Cancelled)
    } else if is(EXIT_KEY_FILE) {
        Some(Lock::KeyFile)
    } else if is(EXIT_SAVED_KEY) {
        Some(Lock::SavedKey)
    } else {
        None
    }
}

/// What waits for the mount slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Work {
    /// Mount an image.
    Mount(MountJob),
    /// The setup check's trial mount (it is a mount child too).
    Trial,
}

/// The jobs waiting for the slot: the user's first, then Mount at start.
#[derive(Debug, Default)]
pub(crate) struct Queue {
    user: VecDeque<Work>,
    auto: VecDeque<Work>,
}

impl Queue {
    /// Queues the user's own work, behind the user's earlier work and ahead of
    /// every Mount-at-start job.
    pub(crate) fn push_user(&mut self, work: Work) {
        self.user.push_back(work);
    }

    /// Queues a Mount-at-start job, behind everything already queued.
    pub(crate) fn push_auto(&mut self, work: Work) {
        self.auto.push_back(work);
    }

    /// The next work to run.
    pub(crate) fn pop(&mut self) -> Option<Work> {
        self.user.pop_front().or_else(|| self.auto.pop_front())
    }

    /// Merges the user's mount `newer` into the job of the same image already
    /// queued ([`MountJob::adopt`]), and a Mount-at-start job becomes the
    /// user's (no longer `at_start`), moved behind the user's earlier work and
    /// ahead of every Mount-at-start job. `None` when no job of the image
    /// waits; `Some(true)` when a Mount-at-start job was moved.
    pub(crate) fn promote(&mut self, newer: &MountJob) -> Option<bool> {
        let is_image = |w: &Work| matches!(w, Work::Mount(job) if job.image == newer.image);
        if let Some(Work::Mount(job)) = self.user.iter_mut().find(|w| is_image(w)) {
            job.adopt(newer);
            return Some(false);
        }
        let at = self.auto.iter().position(is_image)?;
        let mut work = self.auto.remove(at)?;
        if let Work::Mount(job) = &mut work {
            job.adopt(newer);
            job.at_start = false;
        }
        self.user.push_back(work);
        Some(true)
    }

    /// Whether a mount job of `image` waits.
    pub(crate) fn contains(&self, image: &Path) -> bool {
        self.user
            .iter()
            .chain(self.auto.iter())
            .any(|w| matches!(w, Work::Mount(job) if job.image == image))
    }

    /// Whether a Mount-at-start job waits.
    pub(crate) fn has_auto(&self) -> bool {
        !self.auto.is_empty()
    }

    /// Whether a trial mount waits.
    pub(crate) fn has_trial(&self) -> bool {
        self.user
            .iter()
            .chain(self.auto.iter())
            .any(|w| *w == Work::Trial)
    }
}

/// What a mount attempt came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MountOutcome {
    /// Exit 0.
    Mounted,
    /// Exit 2: the CLI refused or failed cleanly (Mount at start retries only
    /// these at login, D29).
    Refused(String),
    /// Anything else that failed: another code, a signal, a spawn error, a
    /// mount directory that couldn't be made.
    Failed(String),
    /// Exit 3: the CLI couldn't confirm the outcome (D29); never retried.
    Unconfirmed(String),
    /// No answer in time: abandoned (D49).
    NoAnswer,
    /// Exits 20 to 24, or the App's own reasons: it isn't blocked and Mount
    /// at start doesn't retry it.
    Locked(Lock, Option<String>),
}

impl MountOutcome {
    /// What the row shows after `job` ended so; `None` for a mount (the
    /// registry shows that). `serial` numbers a locked outcome.
    pub(crate) fn activity(&self, job: &MountJob, serial: u64) -> Option<Activity> {
        let at_start = job.at_start;
        match self {
            MountOutcome::Mounted => None,
            MountOutcome::Refused(line) | MountOutcome::Failed(line) => Some(Activity::Failed {
                line: line.clone(),
                at_start,
            }),
            MountOutcome::Unconfirmed(line) => Some(Activity::Unconfirmed {
                line: line.clone(),
                at_start,
            }),
            MountOutcome::NoAnswer => Some(Activity::NoAnswer { at_start }),
            MountOutcome::Locked(why, line) => Some(Activity::Locked(Locked {
                why: *why,
                line: line.clone(),
                info: job.info.clone(),
                tried: job.used.as_ref().or(job.chosen.as_ref()).map(way_kind),
                open_after: job.open_after,
                at_start,
                serial,
            })),
        }
    }
}

/// The kind of a way in, as a row says what was tried.
fn way_kind(way: &Way) -> WayKind {
    match way {
        Way::KeyFile(_) => WayKind::KeyFile,
        Way::RecoveryCode(_) => WayKind::RecoveryCode,
        Way::SavedKey => WayKind::SavedKey,
    }
}

/// What an eject came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EjectOutcome {
    /// Exit 0: unmounted and closed.
    Closed,
    /// Exit 1: files on it are open; it stays mounted.
    Busy(String),
    /// Anything else.
    Failed(String),
    /// No answer in time: abandoned.
    NoAnswer,
}

impl EjectOutcome {
    /// What the row says when the volume is still mounted after this outcome;
    /// `None` for a volume that closed.
    pub(crate) fn note(&self) -> Option<EjectNote> {
        match self {
            Self::Closed => None,
            Self::Busy(line) => Some(EjectNote::Busy(line.clone())),
            Self::Failed(line) => Some(EjectNote::Failed(line.clone())),
            Self::NoAnswer => Some(EjectNote::NoAnswer),
        }
    }
}

/// The CLI's line: the last one it wrote on stderr, without its `chonkfs: `.
pub(crate) fn cli_line(exit: &Exit) -> Option<String> {
    let last = exit.said()?.last.as_deref()?;
    Some(last.strip_prefix(CLI_PREFIX).unwrap_or(last).to_owned())
}

fn spawn_failed(why: &str) -> String {
    format!("can't run chonkfs: {why}")
}

/// What a `chonkfs mount` child's end means (C2 rev 1, D29).
pub(crate) fn mount_outcome(exit: &Exit) -> MountOutcome {
    let line = cli_line(exit);
    if let Exit::Code { code, .. } = exit
        && let Some(why) = lock_of(*code)
    {
        return MountOutcome::Locked(why, line);
    }
    match exit {
        Exit::Code { code: 0, .. } => MountOutcome::Mounted,
        Exit::Code {
            code: MOUNT_EXIT_FAILED,
            ..
        } => MountOutcome::Refused(line.unwrap_or_else(|| "chonkfs couldn't mount it".into())),
        Exit::Code { code, .. } if *code == i32::from(MOUNT_EXIT_UNCONFIRMED) => {
            MountOutcome::Unconfirmed(
                line.unwrap_or_else(|| "chonkfs couldn't confirm the mount".into()),
            )
        }
        Exit::Code { .. } | Exit::Signal { .. } => {
            MountOutcome::Failed(line.unwrap_or_else(|| "stopped unexpectedly".into()))
        }
        Exit::NoAnswer => MountOutcome::NoAnswer,
        Exit::SpawnFailed(why) => MountOutcome::Failed(spawn_failed(why)),
    }
}

/// What a `chonkfs eject` child's end means.
pub(crate) fn eject_outcome(exit: &Exit) -> EjectOutcome {
    let line = cli_line(exit);
    match exit {
        Exit::Code { code: 0, .. } => EjectOutcome::Closed,
        Exit::Code { code, .. } if *code == i32::from(EJECT_EXIT_BUSY) => {
            EjectOutcome::Busy(line.unwrap_or_else(|| "the volume is in use".into()))
        }
        Exit::Code { .. } | Exit::Signal { .. } => {
            EjectOutcome::Failed(line.unwrap_or_else(|| "stopped unexpectedly".into()))
        }
        Exit::NoAnswer => EjectOutcome::NoAnswer,
        Exit::SpawnFailed(why) => EjectOutcome::Failed(spawn_failed(why)),
    }
}

/// Creates the mount directory `dir` of a default-folder target: one level,
/// mode 0755; one that is already there is fine and is never changed. Runs on
/// a bounded worker: the folder may be on a volume that has gone away.
///
/// # Errors
/// The words for the row: the default folder doesn't exist, or why `dir`
/// couldn't be made.
pub(crate) fn make_mount_dir(dir: &Path) -> Result<(), String> {
    match platform::dir_builder(MOUNT_DIR_MODE).create(dir) {
        // Set again: the umask may have narrowed it.
        Ok(()) => platform::set_mode(dir, MOUNT_DIR_MODE)
            .map_err(|e| format!("can't create {}: {e}", dir.display())),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Err(format!(
            "the default folder {} doesn't exist",
            dir.parent().unwrap_or(dir).display()
        )),
        Err(e) => Err(format!("can't create {}: {e}", dir.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controller::child::Said;

    fn mount_job(image: &str, at_start: bool) -> MountJob {
        MountJob::new(image.into(), at_start)
    }

    fn job(image: &str) -> Work {
        Work::Mount(mount_job(image, false))
    }

    fn code(code: i32, last: Option<&str>) -> Exit {
        Exit::Code {
            code,
            said: Said {
                first: Some("first".into()),
                last: last.map(str::to_owned),
            },
        }
    }

    #[test]
    fn user_jobs_run_before_mount_at_start_jobs_each_in_order() {
        let mut q = Queue::default();
        q.push_auto(job("/a1"));
        q.push_auto(job("/a2"));
        q.push_user(job("/u1"));
        q.push_user(Work::Trial);
        q.push_user(job("/u2"));
        assert!(q.has_trial() && q.has_auto());
        let order: Vec<Work> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(
            order,
            [job("/u1"), Work::Trial, job("/u2"), job("/a1"), job("/a2")]
        );
        assert!(!q.has_trial() && !q.has_auto());
    }

    fn auto_job(image: &str) -> Work {
        Work::Mount(mount_job(image, true))
    }

    /// A newer click on `image`.
    fn click(image: &str, open_after: bool) -> MountJob {
        MountJob {
            open_after,
            ..mount_job(image, false)
        }
    }

    #[test]
    fn a_user_mount_of_a_queued_user_job_only_adds_open_after() {
        let mut q = Queue::default();
        q.push_user(job("/u"));
        q.push_user(job("/v"));
        assert_eq!(q.promote(&click("/u", true)), Some(false));
        assert_eq!(q.promote(&click("/b", true)), None);
        assert!(q.contains(Path::new("/u")) && !q.contains(Path::new("/b")));
        let mut opened = click("/u", true);
        assert_eq!(q.pop(), Some(Work::Mount(opened.clone())));
        // A later click without open_after doesn't take it back.
        q.push_user(Work::Mount(opened.clone()));
        assert_eq!(q.promote(&click("/u", false)), Some(false));
        opened.open_after = true;
        assert_eq!(q.pop(), Some(job("/v")));
        assert_eq!(q.pop(), Some(Work::Mount(opened)));
    }

    #[test]
    fn a_user_mount_of_a_queued_mount_at_start_job_makes_it_the_users_ahead_of_the_rest() {
        let mut q = Queue::default();
        q.push_auto(auto_job("/a1"));
        q.push_auto(auto_job("/a2"));
        q.push_auto(auto_job("/a3"));
        q.push_user(job("/u"));
        assert_eq!(q.promote(&click("/a2", true)), Some(true));
        assert!(q.has_auto());
        let order: Vec<Work> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(
            order,
            [
                job("/u"),
                Work::Mount(click("/a2", true)),
                auto_job("/a1"),
                auto_job("/a3"),
            ]
        );
        q.push_auto(auto_job("/a"));
        assert_eq!(q.promote(&click("/a", false)), Some(true));
        assert!(
            !q.has_auto(),
            "the last Mount-at-start job left the auto queue"
        );
    }

    #[test]
    fn the_mount_exit_mapping_table() {
        let cases = [
            (code(0, Some("x")), MountOutcome::Mounted),
            (
                code(2, Some("chonkfs: in use")),
                MountOutcome::Refused("in use".into()),
            ),
            (
                code(2, Some("no prefix")),
                MountOutcome::Refused("no prefix".into()),
            ),
            (
                code(3, Some("chonkfs: not ready")),
                MountOutcome::Unconfirmed("not ready".into()),
            ),
            (
                code(1, Some("chonkfs: odd")),
                MountOutcome::Failed("odd".into()),
            ),
            (
                code(101, None),
                MountOutcome::Failed("stopped unexpectedly".into()),
            ),
            (
                Exit::Signal {
                    signal: 6,
                    said: Said::default(),
                },
                MountOutcome::Failed("stopped unexpectedly".into()),
            ),
            (
                code(20, Some("chonkfs: give a key")),
                MountOutcome::Locked(Lock::NeedsKey, Some("give a key".into())),
            ),
            (code(21, None), MountOutcome::Locked(Lock::WrongKey, None)),
            (code(22, None), MountOutcome::Locked(Lock::Cancelled, None)),
            (code(23, None), MountOutcome::Locked(Lock::KeyFile, None)),
            (code(24, None), MountOutcome::Locked(Lock::SavedKey, None)),
            (
                code(25, None),
                MountOutcome::Failed("stopped unexpectedly".into()),
            ),
            (Exit::NoAnswer, MountOutcome::NoAnswer),
            (
                Exit::SpawnFailed("No such file".into()),
                MountOutcome::Failed("can't run chonkfs: No such file".into()),
            ),
        ];
        for (exit, want) in cases {
            assert_eq!(mount_outcome(&exit), want, "{exit:?}");
        }
    }

    #[test]
    fn only_an_eject_that_left_the_volume_mounted_has_a_note() {
        assert_eq!(EjectOutcome::Closed.note(), None);
        assert_eq!(
            EjectOutcome::Busy("in use".into()).note(),
            Some(EjectNote::Busy("in use".into()))
        );
        assert_eq!(
            EjectOutcome::Failed("x".into()).note(),
            Some(EjectNote::Failed("x".into()))
        );
        assert_eq!(EjectOutcome::NoAnswer.note(), Some(EjectNote::NoAnswer));
    }

    #[test]
    fn the_eject_exit_mapping_table() {
        let cases = [
            (code(0, None), EjectOutcome::Closed),
            (
                code(1, Some("chonkfs: busy")),
                EjectOutcome::Busy("busy".into()),
            ),
            (
                code(2, Some("chonkfs: not mounted")),
                EjectOutcome::Failed("not mounted".into()),
            ),
            (
                Exit::Signal {
                    signal: 9,
                    said: Said::default(),
                },
                EjectOutcome::Failed("stopped unexpectedly".into()),
            ),
            (Exit::NoAnswer, EjectOutcome::NoAnswer),
            (
                Exit::SpawnFailed("gone".into()),
                EjectOutcome::Failed("can't run chonkfs: gone".into()),
            ),
        ];
        for (exit, want) in cases {
            assert_eq!(eject_outcome(&exit), want, "{exit:?}");
        }
    }

    #[test]
    fn outcomes_become_row_activities() {
        let (user, auto) = (mount_job("/i", false), mount_job("/i", true));
        assert_eq!(MountOutcome::Mounted.activity(&user, 1), None);
        assert_eq!(
            MountOutcome::Refused("r".into()).activity(&auto, 1),
            Some(Activity::Failed {
                line: "r".into(),
                at_start: true
            })
        );
        assert_eq!(
            MountOutcome::Unconfirmed("u".into()).activity(&user, 1),
            Some(Activity::Unconfirmed {
                line: "u".into(),
                at_start: false
            })
        );
        assert_eq!(
            MountOutcome::NoAnswer.activity(&auto, 1),
            Some(Activity::NoAnswer { at_start: true })
        );
        assert_eq!(
            MountOutcome::Locked(Lock::Cancelled, None).activity(&auto, 7),
            Some(Activity::Locked(Locked {
                why: Lock::Cancelled,
                line: None,
                info: None,
                tried: None,
                open_after: false,
                at_start: true,
                serial: 7,
            }))
        );
    }

    fn info(encrypted: bool, saved_key: bool) -> UnlockInfo {
        UnlockInfo {
            encrypted,
            ways: Vec::new(),
            saved_key,
            cannot_save: None,
        }
    }

    fn record(encrypted: bool, key_file: Option<&str>, use_saved_key: bool) -> ImageRecord {
        ImageRecord {
            encrypted,
            key_file: key_file.map(PathBuf::from),
            use_saved_key,
            ..ImageRecord::new("/i".into(), 1)
        }
    }

    #[test]
    fn what_a_job_does_about_the_volume_it_finds() {
        let plain = info(false, false);
        let locked = info(true, false);
        let saved = info(true, true);
        let code = Way::RecoveryCode(Secret::new("AAAA"));
        let key = Way::KeyFile("/k".into());
        let chosen = |way: &Way| MountJob {
            chosen: Some(way.clone()),
            ..mount_job("/i", false)
        };
        let confirmed = MountJob {
            plain_confirmed: true,
            ..mount_job("/i", false)
        };
        let none = mount_job("/i", false);
        use Next::{Locked as L, Mount as M};
        let cases = [
            (&none, None, &plain, true, M(None)),
            (
                &none,
                Some(record(false, None, false)),
                &plain,
                true,
                M(None),
            ),
            // Recorded as encrypted, plain now: not without the user's word.
            (
                &none,
                Some(record(true, Some("/k"), false)),
                &plain,
                true,
                L(Lock::Downgraded),
            ),
            (
                &chosen(&key),
                Some(record(true, None, false)),
                &plain,
                true,
                L(Lock::Downgraded),
            ),
            (
                &confirmed,
                Some(record(true, None, false)),
                &plain,
                true,
                M(None),
            ),
            (&none, None, &locked, true, L(Lock::NeedsKey)),
            (
                &none,
                Some(record(true, Some("/k"), true)),
                &saved,
                true,
                M(Some(key.clone())),
            ),
            (
                &chosen(&code),
                Some(record(true, Some("/k"), true)),
                &saved,
                true,
                M(Some(code.clone())),
            ),
            (
                &none,
                Some(record(true, None, true)),
                &saved,
                true,
                M(Some(Way::SavedKey)),
            ),
            // No prompt may be shown: a saved key is of no use.
            (
                &none,
                Some(record(true, None, true)),
                &saved,
                false,
                L(Lock::NeedsKey),
            ),
            (
                &chosen(&Way::SavedKey),
                None,
                &saved,
                false,
                L(Lock::NeedsKey),
            ),
            // The computer no longer has it, or the App wasn't told to use it.
            (
                &none,
                Some(record(true, None, true)),
                &locked,
                true,
                L(Lock::NeedsKey),
            ),
            (
                &none,
                Some(record(true, None, false)),
                &saved,
                true,
                L(Lock::NeedsKey),
            ),
        ];
        for (job, record, info, may_prompt, want) in cases {
            assert_eq!(
                next(job, record.as_ref(), info, may_prompt),
                want,
                "{job:?} {record:?} {info:?} {may_prompt}"
            );
        }
    }

    #[test]
    fn a_code_goes_to_stdin_and_shows_in_no_debug_output() {
        let code = Way::RecoveryCode(Secret::new("AAAA-BBBB-CCCC"));
        let (args, input) = way_args(&code, Some(5));
        assert_eq!(args, ["--recovery-code"]);
        assert_eq!(input.as_ref().map(Secret::expose), Some("AAAA-BBBB-CCCC"));
        let job = MountJob {
            chosen: Some(code.clone()),
            used: Some(code.clone()),
            ..mount_job("/i", false)
        };
        for text in [
            format!("{job:?}"),
            format!("{input:?}"),
            format!("{:?}", Work::Mount(job.clone())),
        ] {
            assert!(!text.contains("AAAA"), "{text}");
        }
        assert_eq!(
            way_args(&Way::SavedKey, Some(5)).0,
            ["--saved-key", "--prompt-window", "5"]
        );
        assert_eq!(way_args(&Way::SavedKey, None).0, ["--saved-key"]);
        assert_eq!(
            way_args(&Way::KeyFile("/k".into()), Some(5)).0,
            ["--key-file", "/k"]
        );
    }

    #[test]
    fn a_mount_dir_is_made_one_level_and_one_already_there_is_fine() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("Photos");
        make_mount_dir(&dir).expect("made");
        assert!(dir.is_dir());
        make_mount_dir(&dir).expect("already there");
        assert!(dir.is_dir());
    }

    // only-on: macos, linux: file modes are Unix permission bits; Windows has none (plan A5)
    #[cfg(unix)]
    #[test]
    fn a_mount_dir_gets_0755_and_an_existing_one_keeps_its_mode() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("Photos");
        make_mount_dir(&dir).expect("made");
        let mode = fs::metadata(&dir).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).expect("chmod");
        make_mount_dir(&dir).expect("already there");
        let mode = fs::metadata(&dir).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "an existing dir is left as it is");
    }

    #[test]
    fn a_missing_default_folder_is_named_and_nothing_is_created() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let folder = tmp.path().join("gone");
        let err = make_mount_dir(&folder.join("Photos")).expect_err("no parent");
        assert_eq!(
            err,
            format!("the default folder {} doesn't exist", folder.display())
        );
        assert!(!folder.exists());
    }

    // only-on: windows: a path below a file is "not found" there, not an mkdir error; the Windows App makes no folders
    #[cfg(unix)]
    #[test]
    fn another_mkdir_error_names_the_dir() {
        use std::fs;
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = tmp.path().join("file");
        fs::write(&file, b"").expect("write");
        let err = make_mount_dir(&file.join("x")).expect_err("parent is a file");
        assert!(err.starts_with("can't create"), "{err}");
    }
}
