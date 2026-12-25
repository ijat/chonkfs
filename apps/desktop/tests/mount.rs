//! Mount at start, the login retry, the setup check and an eject, driven
//! through the controller and the real `chonkfs` CLI (plan step 9).
//!
//! Gated: `#[ignore]` and `CHONKFS_MOUNT_TESTS=1`; run it with
//! `cargo build -p chonkfs-cli && CHONKFS_MOUNT_TESTS=1 cargo test -p
//! chonkfs-app --test mount -- --ignored --test-threads=1`.
//!
//! Safety (CLAUDE.md T1-T3): the controller and the CLI run with a temp
//! `HOME`, so the registry, the logs and the App's files are the test's own;
//! mount points are fresh dirs under `$TMPDIR`, never `/Volumes`. Every exit
//! path ejects what the test's registry still lists with `chonkfs eject`,
//! bounded; a child that doesn't answer is reported and left alone, never
//! killed. Nothing here runs `diskutil`, lists the mount table or reads
//! inside a mount point.

// only-on: linux: the Linux App has no GUI and no controller mount path; macOS mounts through macFUSE and Windows through Dokany, each in its own test below
#![cfg(any(target_os = "macos", target_os = "windows"))]
#![allow(missing_docs)]
// A test reports failures by panicking.
#![allow(clippy::expect_used, clippy::panic)]

use std::cell::Cell;
use std::fs;
use std::io::Read;
// only-on: windows: the counting wrapper is a /bin/sh script with Unix modes
#[cfg(target_os = "macos")]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_app::controller::{
    Command, Config, Controller, LettersSource, Limits, PromptWindow, Urls,
};
use chonkfs_app::login;
use chonkfs_app::model::{
    ConvertStep, Converting, EncryptKey, Lock, Locked, RowState, Secret, Setup, Snapshot, Way,
};
use chonkfs_app::mountpoint::TargetKind;
use chonkfs_app::platform;
use chonkfs_app::state::{self, images::ImageRecord, images::Images};
use chonkfs_registry::entry::{self, Entry, Liveness};

/// Longest wait for a CLI command the test runs itself (create, eject).
const BOUND: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);
/// Longest wait for the controller to get somewhere: a mount child may take
/// the controller's whole mount bound.
const STEP: Duration = Duration::from_secs(150);
/// The login retry, short for the test.
const RETRY: Duration = Duration::from_secs(2);

fn enabled() -> bool {
    if std::env::var("CHONKFS_MOUNT_TESTS").as_deref() == Ok("1") {
        return true;
    }
    eprintln!("skipped: set CHONKFS_MOUNT_TESTS=1 to run mount tests");
    false
}

/// `target/<profile>/chonkfs`, beside this test's `deps/` (D35).
fn cli() -> PathBuf {
    let exe = std::env::current_exe().expect("test binary path");
    let cli = exe
        .parent()
        .and_then(Path::parent)
        .expect("target/<profile>/deps")
        .join(format!("chonkfs{}", std::env::consts::EXE_SUFFIX));
    assert!(
        cli.is_file(),
        "build chonkfs-cli first (cargo build -p chonkfs-cli): no {}",
        cli.display()
    );
    cli
}

/// A unique fresh dir under `$TMPDIR`, outside the temp dir that is removed
/// recursively (a mount left behind must never be walked into).
fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chonkfs-app-t-{}-{tag}", std::process::id()));
    fs::create_dir(&dir).expect("mkdir");
    entry::normalize(&dir).expect("normalize")
}

/// Runs the CLI with `home` and waits at most [`BOUND`]. `None`: it didn't
/// finish; it is left running (it may be stuck in the kernel, T3).
fn run(cli: &Path, home: &Path, args: &[&std::ffi::OsStr]) -> Option<(ExitStatus, String)> {
    let mut child = Process::new(cli)
        .args(args)
        .env(platform::ROOT_VAR, home)
        .env_remove(chonkfs_registry::PREFLIGHT_TIMEOUT_VAR)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn chonkfs");
    let mut stderr = child.stderr.take().expect("stderr");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let deadline = Instant::now() + BOUND;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let said = rx.recv_timeout(BOUND).unwrap_or_default();
                return Some((status, said));
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => {
                eprintln!(
                    "WEDGED? chonkfs {args:?} (pid {}) didn't finish within {BOUND:?}; stop and report",
                    child.id()
                );
                return None;
            }
        }
    }
}

// only-on: windows: a /bin/sh wrapper counts the mount children; Windows runs the real CLI and counts nothing
#[cfg(target_os = "macos")]
/// The CLI the controller runs: a `/bin/sh` wrapper around the real one
/// that logs `start`/`end` around every `chonkfs mount` (the setup trial's
/// included), so the test counts mount children, not rows. A row shows
/// Mounting until the registry is read again after its child exited 0, so two
/// Mounting rows at once don't mean two children.
const COUNTING: &str = r#"#!/bin/sh
if [ "$1" = mount ]; then
  echo "start $$" >> '@LOG@'
  '@CLI@' "$@"
  rc=$?
  echo "end $$" >> '@LOG@'
  exit $rc
fi
exec '@CLI@' "$@"
"#;

// only-on: windows: a /bin/sh wrapper counts the mount children; Windows runs the real CLI and counts nothing
#[cfg(target_os = "macos")]
/// Writes [`COUNTING`] into `dir`; returns the wrapper and its log.
fn counting_cli(dir: &Path, cli: &Path) -> (PathBuf, PathBuf) {
    let log = dir.join("mount-children.log");
    let (cli_s, log_s) = (cli.display().to_string(), log.display().to_string());
    assert!(
        !cli_s.contains('\'') && !log_s.contains('\''),
        "a quote in {cli_s} or {log_s}"
    );
    let wrapper = dir.join("chonkfs-counting");
    let script = COUNTING.replace("@CLI@", &cli_s).replace("@LOG@", &log_s);
    fs::write(&wrapper, script).expect("wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod");
    (wrapper, log)
}

// only-on: windows: a /bin/sh wrapper counts the mount children; Windows runs the real CLI and counts nothing
#[cfg(target_os = "macos")]
/// From the wrapper's log: how many mount children ran, and the most at once.
fn mount_children(log: &Path) -> (usize, usize) {
    let text = fs::read_to_string(log).unwrap_or_default();
    let (mut started, mut running, mut most) = (0, 0usize, 0);
    for line in text.lines() {
        if line.starts_with("start ") {
            started += 1;
            running += 1;
            most = most.max(running);
        } else if line.starts_with("end ") {
            running = running.saturating_sub(1);
        }
    }
    (started, most)
}

/// One test's world. Dropping it stops the controller and ejects every
/// mount its registry still lists.
struct World {
    dir: tempfile::TempDir,
    home: PathBuf,
    cli: PathBuf,
    /// The CLI the controller runs: the counting wrapper on macOS
    /// ([`COUNTING`]), the real one on Windows.
    controller_cli: PathBuf,
    /// The wrapper's log.
    // only-on: windows: the real CLI is not wrapped
    #[cfg(target_os = "macos")]
    mount_log: PathBuf,
    /// The drive letters in use before the world began: whatever is in use
    /// beyond them at the end is this test's and must be gone.
    // only-on: macos: drive letters are Windows mount points
    #[cfg(target_os = "windows")]
    letters_before: u32,
    /// Dirs under `$TMPDIR` (mount points, the trial root), removed at the
    /// end when empty.
    outside: Vec<PathBuf>,
    rx: Option<Receiver<Arc<Snapshot>>>,
    ctl: Option<Controller>,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("home");
        fs::create_dir(&home).expect("home");
        let cli = cli();
        // only-on: windows: the counting wrapper is a /bin/sh script
        #[cfg(target_os = "macos")]
        let (controller_cli, mount_log) = counting_cli(dir.path(), &cli);
        // only-on: macos: Windows runs the real CLI and counts nothing
        #[cfg(target_os = "windows")]
        let controller_cli = cli.clone();
        World {
            dir,
            home,
            cli,
            controller_cli,
            // only-on: windows: the real CLI is not wrapped
            #[cfg(target_os = "macos")]
            mount_log,
            // only-on: macos: drive letters are Windows mount points
            #[cfg(target_os = "windows")]
            letters_before: platform::drive_letters_in_use(),
            outside: Vec::new(),
            rx: None,
            ctl: None,
        }
    }

    fn outside(&mut self, tag: &str) -> PathBuf {
        let dir = fresh_dir(tag);
        self.outside.push(dir.clone());
        dir
    }

    fn registry(&self) -> Vec<(Entry, Liveness)> {
        entry::list_in(&entry::dir_in(&self.home)).expect("registry")
    }

    fn ctl(&self) -> &Controller {
        self.ctl.as_ref().expect("started")
    }

    fn start(&mut self, trial_root: PathBuf) {
        let (tx, rx) = mpsc::channel();
        // only-on: windows: macOS mounts on folders
        #[cfg(target_os = "macos")]
        let (target, letters) = (TargetKind::Folders, LettersSource::new(|| 0));
        // only-on: macos: Windows mounts on drive letters, with the OS's own answer
        #[cfg(target_os = "windows")]
        let (target, letters) = (
            TargetKind::DriveLetters,
            LettersSource::new(platform::drive_letters_in_use),
        );
        let cfg = Config {
            cli: self.controller_cli.clone(),
            home: self.home.clone(),
            login: true,
            bundle: None,
            login_rule: platform::PROFILE.login_rule,
            login_items: Arc::new(login::MemoryItems::new()),
            trial_root,
            limits: Limits {
                poll: Duration::from_millis(250),
                login_retry: RETRY,
                ..Limits::default()
            },
            urls: Urls::default(),
            target,
            letters,
            prompt_needs_window: platform::PROFILE.prompt_needs_window,
            prompt_window: PromptWindow::default(),
        };
        self.ctl = Some(Controller::start(
            cfg,
            Box::new(move |s| {
                let _ = tx.send(s);
            }),
        ));
        self.rx = Some(rx);
    }

    /// The next snapshot, or `None` when none came by `deadline`.
    fn next(&self, deadline: Instant) -> Option<Arc<Snapshot>> {
        let left = deadline.checked_duration_since(Instant::now())?;
        self.rx.as_ref().expect("started").recv_timeout(left).ok()
    }

    /// Waits for a snapshot that passes `pred`; every snapshot seen goes
    /// through `each` first.
    fn wait(
        &self,
        what: &str,
        each: impl Fn(&Snapshot),
        pred: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        let deadline = Instant::now() + STEP;
        let mut last = None;
        while let Some(s) = self.next(deadline) {
            each(&s);
            if pred(&s) {
                return s;
            }
            last = Some(s);
        }
        // What the rows said at the end, so a miss says where it stopped.
        let rows: Vec<_> = last
            .iter()
            .flat_map(|s| s.rows.iter().map(|r| (r.name.clone(), r.state.clone())))
            .collect();
        let setup = last.as_ref().map(|s| s.setup.clone());
        panic!("no snapshot where {what} within {STEP:?}; last rows {rows:?}, setup {setup:?}");
    }
}

/// Whether a failed eject is worth `--force`: on macOS exit 1 is "busy"; on
/// Windows only "the serving process can't be reached from this session"
/// (the CLI's own words), never a process to kill (T1).
fn needs_force(status: &ExitStatus, said: &str) -> bool {
    // only-on: windows: exit 1 means busy on macOS
    #[cfg(target_os = "macos")]
    {
        let _ = said;
        status.code() == Some(1)
    }
    // only-on: macos: the unreachable-session words are the Windows CLI's
    #[cfg(target_os = "windows")]
    {
        let _ = status;
        said.contains("can't be reached from this session")
    }
}

// only-on: macos: drive letters are Windows mount points
#[cfg(target_os = "windows")]
impl World {
    /// After the ejects: every letter that wasn't in use when the world began
    /// (the test's mounts and the setup trial's) must be free within
    /// [`BOUND`], a bounded poll of the object manager and never a file-system
    /// call. A letter that is not names itself: the cleanup is `chonkfs eject
    /// X:`, then the user's bounded `dokanctl /u X:`, never a reboot.
    fn check_letters_free(&self) {
        let new = |now: u32| now & !self.letters_before;
        let deadline = Instant::now() + BOUND;
        while new(platform::drive_letters_in_use()) != 0 && Instant::now() < deadline {
            thread::sleep(POLL);
        }
        let left: Vec<char> = ('A'..='Z')
            .filter(|l| {
                new(platform::drive_letters_in_use()) & (1 << (*l as u32 - 'A' as u32)) != 0
            })
            .collect();
        if left.is_empty() {
            return;
        }
        let names: Vec<String> = left.iter().map(|l| format!("{l}:")).collect();
        let message = format!(
            "LEFT BEHIND: {} still in use after the cleanup; run `chonkfs eject X:`, then (bounded, by the user) `dokanctl /u X:`, never a reboot",
            names.join(", ")
        );
        if thread::panicking() {
            eprintln!("{message}");
        } else {
            panic!("{message}");
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(ctl) = self.ctl.take() {
            ctl.shutdown();
        }
        let live: Vec<PathBuf> = entry::list_in(&entry::dir_in(&self.home))
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, l)| *l == Liveness::Alive)
            .map(|(e, _)| e.mountpoint)
            .collect();
        let mut wedged = false;
        for mp in &live {
            match run(
                &self.cli,
                &self.home,
                &["eject".as_ref(), "--".as_ref(), mp.as_ref()],
            ) {
                Some((status, _)) if status.success() => {}
                Some((status, said)) => {
                    eprintln!("cleanup: eject {} gave {status}: {said}", mp.display());
                    if needs_force(&status, &said) {
                        let forced = [
                            "eject".as_ref(),
                            "--force".as_ref(),
                            "--".as_ref(),
                            mp.as_ref(),
                        ];
                        if !run(&self.cli, &self.home, &forced).is_some_and(|(s, _)| s.success()) {
                            eprintln!("cleanup: forced eject of {} failed", mp.display());
                        }
                    }
                }
                None => wedged = true,
            }
        }
        if wedged {
            // Leave every dir as it is: one may still be a mount.
            return;
        }
        // only-on: macos: a letter is a Windows mount point; a folder that is still a mount is not removed below
        #[cfg(target_os = "windows")]
        self.check_letters_free();
        if thread::panicking() {
            let logs = entry::logs_dir_in(&self.home);
            for log in fs::read_dir(logs).into_iter().flatten().flatten() {
                eprintln!(
                    "--- {}\n{}",
                    log.path().display(),
                    fs::read_to_string(log.path()).unwrap_or_default()
                );
            }
        }
        for dir in self.outside.iter().rev() {
            // Only empty dirs: an unmounted mount point is; a trial left
            // behind is reported, not removed.
            if let Err(e) = fs::remove_dir(dir) {
                eprintln!("cleanup: {} left: {e}", dir.display());
            }
        }
    }
}

fn row<'a>(s: &'a Snapshot, image: &Path) -> Option<&'a RowState> {
    s.rows.iter().find(|r| r.image == image).map(|r| &r.state)
}

// only-on: windows: mounts on folders under $TMPDIR through macFUSE
#[cfg(target_os = "macos")]
#[test]
#[ignore = "mounts a real volume; needs CHONKFS_MOUNT_TESTS=1"]
fn mount_at_start_retries_a_refused_image_once_at_login_then_setup_and_eject() {
    if !enabled() {
        return;
    }
    let mut w = World::new();
    let images_dir = entry::normalize(w.dir.path()).expect("normalize");
    let a = images_dir.join("A.chonk");
    let b = images_dir.join("B.chonk");
    let created = run(
        &w.cli,
        &w.home,
        &["create".as_ref(), "--".as_ref(), a.as_ref()],
    )
    .expect("create finished");
    assert!(created.0.success(), "create A: {}", created.1);
    let mp_a = w.outside("a");
    let mp_b = w.outside("b");
    let trial_root = w.outside("trial");

    let mut images = Images::new();
    for (image, mp, used) in [(&a, &mp_a, 200), (&b, &mp_b, 100)] {
        let mut r = ImageRecord::new(image.clone(), used);
        r.location = Some(mp.clone());
        r.mount_at_start = true;
        images.put(r).expect("record");
    }
    fs::create_dir_all(state::state_dir(&w.home)).expect("state dir");
    images.save(&state::images_path(&w.home)).expect("save");

    w.start(trial_root.clone());
    // As the host: Mount at start after the first snapshot.
    w.wait("the first one", |_| {}, |_| true);
    w.ctl().send(Command::MountAtStart);

    // From every snapshot: B's attempts (each shows Mounting at least once:
    // the slot's start is published before the child can answer).
    let b_attempts = Cell::new(0);
    let b_was_mounting = Cell::new(false);
    let track = |s: &Snapshot| {
        let b_mounting = row(s, &b) == Some(&RowState::Mounting);
        if b_mounting && !b_was_mounting.get() {
            b_attempts.set(b_attempts.get() + 1);
        }
        b_was_mounting.set(b_mounting);
    };
    let failed_b =
        |s: &Snapshot| matches!(row(s, &b), Some(RowState::Failed { at_start: true, .. }));
    let mounted_a = |s: &Snapshot| matches!(row(s, &a), Some(RowState::Mounted { .. }));
    // The first pass: A mounts, then B fails.
    w.wait("A mounted and B failed", track, |s| {
        mounted_a(s) && failed_b(s) && b_attempts.get() >= 1
    });
    // The retry: B is tried once more, RETRY after the pass ended.
    let s = w.wait("B tried again", track, |s| {
        b_attempts.get() == 2 && failed_b(s)
    });
    let Some(RowState::Failed { line, .. }) = row(&s, &b) else {
        unreachable!("failed");
    };
    assert!(!line.is_empty());
    // Nothing more: no third try within twice the retry delay.
    let quiet = Instant::now() + RETRY * 2;
    while let Some(s) = w.next(quiet) {
        track(&s);
    }
    assert_eq!(
        b_attempts.get(),
        2,
        "B was tried {} times",
        b_attempts.get()
    );

    let live: Vec<Entry> = w
        .registry()
        .into_iter()
        .filter(|(_, l)| *l == Liveness::Alive)
        .map(|(e, _)| e)
        .collect();
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(live[0].image, a);
    assert_eq!(live[0].mountpoint, mp_a);

    // The setup check's trial mount, then its folder is gone.
    w.ctl().send(Command::CheckSetup);
    let s = w.wait(
        "setup checked",
        |_| {},
        |s| !matches!(s.setup, Setup::NotChecked | Setup::Checking),
    );
    assert_eq!(s.setup, Setup::Ready);
    assert_eq!(
        fs::read_dir(&trial_root).expect("trial root").count(),
        0,
        "the trial folder is removed"
    );

    // Eject A: closed, no entry left.
    let Some(RowState::Mounted { at, .. }) = row(&s, &a) else {
        unreachable!("A is mounted: {:?}", row(&s, &a));
    };
    w.ctl().send(Command::Eject {
        mountpoint: at.clone(),
    });
    w.wait(
        "A ejected",
        |_| {},
        |s| matches!(row(s, &a), Some(RowState::NotMounted { .. })),
    );
    let deadline = Instant::now() + BOUND;
    while !w.registry().is_empty() && Instant::now() < deadline {
        thread::sleep(POLL);
    }
    assert!(w.registry().is_empty(), "{:?}", w.registry());

    // One mount child at a time (D34), the trial's included: A and the trial.
    // B, which isn't there, ends both times at `unlock-info`, before a mount.
    let (started, most) = mount_children(&w.mount_log);
    assert_eq!(started, 2, "mount children started");
    assert!(most <= 1, "{most} mount children ran at once");
}

/// A free drive letter for the test's own mount, searched from `T:` down so
/// the setup trial (nearest `Z:`) takes another while this one is held.
// only-on: macos: drive letters are Windows mount points
#[cfg(target_os = "windows")]
fn free_letter() -> char {
    let in_use = platform::drive_letters_in_use();
    ('D'..='T')
        .rev()
        .find(|l| in_use & (1 << (*l as u32 - 'A' as u32)) == 0)
        .expect("a free drive letter between D: and T:")
}

/// The Windows twin of the macOS test: the same controller and the real CLI,
/// at drive letters. A is saved at a free letter; B is saved at `C:`, which is
/// always in use, so the CLI refuses it (exit 2) and the login retry tries it
/// once more. Nothing opens Explorer, nothing is killed.
// only-on: macos: mounts on drive letters through Dokany
#[cfg(target_os = "windows")]
#[test]
#[ignore = "mounts a real volume; needs CHONKFS_MOUNT_TESTS=1"]
fn mount_at_start_at_drive_letters_retries_a_refused_image_once_at_login_then_setup_and_eject() {
    if !enabled() {
        return;
    }
    let mut w = World::new();
    let images_dir = entry::normalize(w.dir.path()).expect("normalize");
    let a = images_dir.join("A.chonk");
    let b = images_dir.join("B.chonk");
    for image in [&a, &b] {
        let created = run(
            &w.cli,
            &w.home,
            &["create".as_ref(), "--".as_ref(), image.as_ref()],
        )
        .expect("create finished");
        assert!(
            created.0.success(),
            "create {}: {}",
            image.display(),
            created.1
        );
    }
    let letter = free_letter();
    let loc_a = PathBuf::from(format!("{letter}:\\"));
    let loc_b = PathBuf::from("C:\\");
    let trial_root = w.outside("trial");

    let mut images = Images::new();
    for (image, loc, used) in [(&a, &loc_a, 200), (&b, &loc_b, 100)] {
        let mut r = ImageRecord::new(image.clone(), used);
        r.location = Some(loc.clone());
        r.mount_at_start = true;
        images.put(r).expect("record");
    }
    fs::create_dir_all(state::state_dir(&w.home)).expect("state dir");
    images.save(&state::images_path(&w.home)).expect("save");
    // The file reads back as the two records the controller will load.
    let loaded = Images::load(&state::images_path(&w.home), 0);
    assert_eq!(
        loaded.iter().count(),
        2,
        "the saved images file: {:?}",
        fs::read_to_string(state::images_path(&w.home))
    );

    w.start(trial_root.clone());
    // As the host: Mount at start after the first snapshot.
    w.wait("the first one", |_| {}, |_| true);
    w.ctl().send(Command::MountAtStart);

    let b_attempts = Cell::new(0);
    let b_was_mounting = Cell::new(false);
    let track = |s: &Snapshot| {
        let b_mounting = row(s, &b) == Some(&RowState::Mounting);
        if b_mounting && !b_was_mounting.get() {
            b_attempts.set(b_attempts.get() + 1);
        }
        b_was_mounting.set(b_mounting);
    };
    let failed_b =
        |s: &Snapshot| matches!(row(s, &b), Some(RowState::Failed { at_start: true, .. }));
    let mounted_a = |s: &Snapshot| matches!(row(s, &a), Some(RowState::Mounted { .. }));
    // The first pass: A mounts, then B is refused.
    w.wait("A mounted and B failed", track, |s| {
        mounted_a(s) && failed_b(s) && b_attempts.get() >= 1
    });
    // The retry: B is tried once more, RETRY after the pass ended.
    let s = w.wait("B tried again", track, |s| {
        b_attempts.get() == 2 && failed_b(s)
    });
    let Some(RowState::Failed { line, .. }) = row(&s, &b) else {
        unreachable!("failed");
    };
    assert!(
        line.contains("C:") && line.contains("in use"),
        "the CLI's refusal of the taken letter: {line}"
    );
    // Nothing more: no third try within twice the retry delay.
    let quiet = Instant::now() + RETRY * 2;
    while let Some(s) = w.next(quiet) {
        track(&s);
    }
    assert_eq!(
        b_attempts.get(),
        2,
        "B was tried {} times",
        b_attempts.get()
    );

    // A is mounted at its letter, and nothing else is.
    let live: Vec<Entry> = w
        .registry()
        .into_iter()
        .filter(|(_, l)| *l == Liveness::Alive)
        .map(|(e, _)| e)
        .collect();
    assert_eq!(live.len(), 1, "{live:?}");
    assert_eq!(live[0].image, a);
    assert_eq!(live[0].mountpoint, loc_a);

    // The setup check's trial mount: Ready, its folder gone, and the letter it
    // used free again (the letters in use are what they were).
    let before = platform::drive_letters_in_use();
    w.ctl().send(Command::CheckSetup);
    let s = w.wait(
        "setup checked",
        |_| {},
        |s| !matches!(s.setup, Setup::NotChecked | Setup::Checking),
    );
    assert_eq!(s.setup, Setup::Ready);
    assert_eq!(
        fs::read_dir(&trial_root).expect("trial root").count(),
        0,
        "the trial folder is removed"
    );
    assert_eq!(
        platform::drive_letters_in_use(),
        before,
        "the trial's letter is free again"
    );

    // Eject A: closed, no entry left, its letter free within the bound.
    let Some(RowState::Mounted { at, .. }) = row(&s, &a) else {
        unreachable!("A is mounted: {:?}", row(&s, &a));
    };
    assert_eq!(at, &loc_a);
    w.ctl().send(Command::Eject {
        mountpoint: at.clone(),
    });
    w.wait(
        "A ejected",
        |_| {},
        |s| matches!(row(s, &a), Some(RowState::NotMounted { .. })),
    );
    let deadline = Instant::now() + BOUND;
    while (!w.registry().is_empty() || platform::drive_letters_in_use() != w.letters_before)
        && Instant::now() < deadline
    {
        thread::sleep(POLL);
    }
    assert!(w.registry().is_empty(), "{:?}", w.registry());
    assert_eq!(
        platform::drive_letters_in_use(),
        w.letters_before,
        "drive {letter}: is still in use after the eject"
    );
}

// only-on: windows: a /bin/sh wrapper counts the mount children; Windows runs the real CLI and counts nothing
#[cfg(target_os = "macos")]
/// The instrument itself, on logs whose answer is known.
#[test]
fn mount_children_counts_starts_and_the_most_at_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("log");
    for (text, want) in [
        ("", (0, 0)),
        ("start 1\nend 1\nstart 2\nend 2\n", (2, 1)),
        ("start 1\nstart 2\nend 1\nend 2\n", (2, 2)),
        ("start 1\nend 1\nstart 2\n", (2, 1)),
    ] {
        fs::write(&log, text).expect("log");
        assert_eq!(mount_children(&log), want, "{text:?}");
    }
}

/// Ejects `image`, which `s` shows mounted, and waits until its row and the
/// registry are empty of it.
fn eject(w: &World, s: &Snapshot, image: &Path) {
    let Some(RowState::Mounted { at, .. }) = row(s, image) else {
        unreachable!("mounted: {:?}", row(s, image));
    };
    w.ctl().send(Command::Eject {
        mountpoint: at.clone(),
    });
    w.wait(
        "ejected",
        |_| {},
        |s| matches!(row(s, image), Some(RowState::NotMounted { .. })),
    );
    let deadline = Instant::now() + BOUND;
    while !w.registry().is_empty() && Instant::now() < deadline {
        thread::sleep(POLL);
    }
    assert!(w.registry().is_empty(), "{:?}", w.registry());
}

fn mounted(w: &World, image: &Path) -> Arc<Snapshot> {
    w.wait(
        "mounted",
        |_| {},
        |s| matches!(row(s, image), Some(RowState::Mounted { .. })),
    )
}

/// An encrypted volume against the real CLI and no prompt (only key files and
/// a recovery code; a saved key would show a dialog): listed as locked at
/// start, mounted with its key file and then with the remembered one, locked
/// when that is gone, decrypted and encrypted again by the App, and opened
/// with the recovery code the App was shown.
#[test]
#[ignore = "mounts a real volume; needs CHONKFS_MOUNT_TESTS=1"]
fn an_encrypted_volume_is_locked_at_start_unlocked_converted_and_opened_with_its_code() {
    if !enabled() {
        return;
    }
    let mut w = World::new();
    let dir = entry::normalize(w.dir.path()).expect("normalize");
    let image = dir.join("E.chonk");
    let key = dir.join("first.key");
    let created = run(
        &w.cli,
        &w.home,
        &[
            "create".as_ref(),
            "--encrypt".as_ref(),
            "--new-key-file".as_ref(),
            key.as_ref(),
            "--no-recovery-code".as_ref(),
            "--".as_ref(),
            image.as_ref(),
        ],
    )
    .expect("create finished");
    assert!(created.0.success(), "create: {}", created.1);
    let trial_root = w.outside("trial");

    let mut record = ImageRecord::new(image.clone(), 100);
    record.mount_at_start = true;
    // only-on: windows: the App picks a free letter there
    #[cfg(target_os = "macos")]
    {
        record.location = Some(w.outside("enc"));
    }
    let mut images = Images::new();
    images.put(record).expect("record");
    fs::create_dir_all(state::state_dir(&w.home)).expect("state dir");
    images.save(&state::images_path(&w.home)).expect("save");
    w.start(trial_root);
    w.wait("the first one", |_| {}, |_| true);
    w.ctl().send(Command::MountAtStart);
    let locked = |s: &Snapshot, why: Lock| match row(s, &image) {
        Some(RowState::Locked(Locked { why: w, .. })) => *w == why,
        _ => false,
    };
    w.wait("locked at start", |_| {}, |s| locked(s, Lock::NeedsKey));
    assert!(w.registry().is_empty(), "{:?}", w.registry());

    let unlock = |way: Way, keep_key_file: bool| Command::Unlock {
        image: image.clone(),
        open_after: false,
        remember: None,
        way,
        keep_key_file,
        save_key: false,
    };
    w.ctl().send(unlock(Way::KeyFile(key.clone()), true));
    let s = mounted(&w, &image);
    eject(&w, &s, &image);

    // The remembered key file, gone: locked, and the row says which.
    let away = dir.join("first.key.away");
    fs::rename(&key, &away).expect("move the key");
    let click = || Command::Mount {
        image: image.clone(),
        open_after: false,
        remember: None,
    };
    w.ctl().send(click());
    let s = w.wait("no key file", |_| {}, |s| locked(s, Lock::KeyFile));
    let Some(RowState::Locked(shown)) = row(&s, &image) else {
        unreachable!("locked");
    };
    assert!(
        shown
            .line
            .as_deref()
            .is_some_and(|l| l.contains("first.key")),
        "{shown:?}"
    );
    fs::rename(&away, &key).expect("the key back");
    w.ctl().send(click());
    let s = mounted(&w, &image);
    eject(&w, &s, &image);

    // Decrypt, then encrypt with a new key file and a recovery code.
    w.ctl().send(Command::Decrypt {
        image: image.clone(),
        way: Way::KeyFile(key.clone()),
    });
    w.wait(
        "decrypted",
        |_| {},
        |s| matches!(row(s, &image), Some(RowState::Converted { .. })),
    );
    let second = dir.join("second.key");
    w.ctl().send(Command::Encrypt {
        image: image.clone(),
        key: EncryptKey::New(second),
        recovery_code: true,
        keep_key_file: false,
        save_key: false,
    });
    let s = w.wait(
        "the recovery code",
        |_| {},
        |s| {
            matches!(
                row(s, &image),
                Some(RowState::Converting(Converting {
                    step: ConvertStep::SaveCode(_),
                    ..
                }))
            )
        },
    );
    let Some(RowState::Converting(Converting {
        step: ConvertStep::SaveCode(code),
        ..
    })) = row(&s, &image)
    else {
        unreachable!("the code");
    };
    let code = Secret::new(code.expose());
    w.ctl().send(Command::ConfirmCodeSaved {
        image: image.clone(),
    });
    w.wait(
        "encrypted",
        |_| {},
        |s| {
            matches!(
                row(s, &image),
                Some(RowState::Converted { .. } | RowState::ConvertFailed { .. })
            )
        },
    );
    w.ctl().send(click());
    w.wait("no way remembered", |_| {}, |s| locked(s, Lock::NeedsKey));

    w.ctl().send(unlock(Way::RecoveryCode(code.clone()), false));
    let s = mounted(&w, &image);
    eject(&w, &s, &image);
    let stored = fs::read_to_string(state::images_path(&w.home)).expect("images");
    assert!(!stored.contains(code.expose()), "the code is never stored");
}
