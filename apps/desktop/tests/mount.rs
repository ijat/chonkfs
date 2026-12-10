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

// only-on: linux, windows: needs a mount (macFUSE) through a macOS App; the Linux App has no GUI, and the Windows arm is plan M3 step 5
#![cfg(target_os = "macos")]
#![allow(missing_docs)]
// A test reports failures by panicking.
#![allow(clippy::expect_used, clippy::panic)]

use std::cell::Cell;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_app::controller::{Command, Config, Controller, LettersSource, Limits, Urls};
use chonkfs_app::login;
use chonkfs_app::model::{RowState, Setup, Snapshot};
use chonkfs_app::mountpoint::TargetKind;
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
        .join("chonkfs");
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
        .env("HOME", home)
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
    /// The wrapper the controller runs, and its log ([`COUNTING`]).
    counting: PathBuf,
    mount_log: PathBuf,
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
        let (counting, mount_log) = counting_cli(dir.path(), &cli);
        World {
            dir,
            home,
            cli,
            counting,
            mount_log,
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
        let cfg = Config {
            cli: self.counting.clone(),
            home: self.home.clone(),
            login: true,
            bundle: None,
            login_items: Arc::new(login::MemoryItems::new()),
            trial_root,
            limits: Limits {
                poll: Duration::from_millis(250),
                login_retry: RETRY,
                ..Limits::default()
            },
            urls: Urls::default(),
            target: TargetKind::Folders,
            letters: LettersSource::new(|| 0),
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
        while let Some(s) = self.next(deadline) {
            each(&s);
            if pred(&s) {
                return s;
            }
        }
        panic!("no snapshot where {what} within {STEP:?}");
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
                    if status.code() == Some(1) {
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

    // One mount child at a time (D34), the trial's included: A, B twice, the
    // trial.
    let (started, most) = mount_children(&w.mount_log);
    assert_eq!(started, 4, "mount children started");
    assert!(most <= 1, "{most} mount children ran at once");
}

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
