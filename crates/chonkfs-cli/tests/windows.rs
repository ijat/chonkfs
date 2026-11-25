//! What the CLI does on Windows (plan M5, M6): `mount` takes a drive letter and
//! refuses every other form before anything opens, `eject` ends a registered
//! process through its named stop event (and, with `--force`, removes the
//! drive through Dokany when the process can't be reached), a registered path
//! matches whatever its case, the background start leaves the starting
//! session's job object when it may, and `import` takes a Windows tree. Every
//! other command runs in `cli.rs`, on every OS.
//!
//! The tests that run without a mount (every plain `cargo test`) serve
//! nothing: the helpers only hold a registry entry and (for the stop test)
//! the event `eject` signals. A helper that has to go is ended with
//! `Child::kill`, which T1 allows because it serves no mount. The one test
//! that mounts is `#[ignore]` and needs `CHONKFS_MOUNT_TESTS=1`.

// only-on: windows: the Dokany mount, the stop event, drive letters and the Windows import (M5 D6, D7, D11; M6 D4, D7, D8)
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use chonkfs_core::Volume;
use chonkfs_meta::Meta;
use chonkfs_registry::entry::{Entry, normalize};
use chonkfs_store::{FileBacking, OpenOptions, Store};
use chonkfs_vfs::{Filesystem, Ino, Timestamp};
use chonkfs_win32::StopEvent;
use common::{BOUND, Env, os, text, wait_child_for};

/// Set (to `stoppable` or `silent`) in the helper process: this test binary
/// re-executed on [`helper_entry`].
const HELPER_ENV: &str = "CHONKFS_WINDOWS_TEST_HELPER";
const HELPER_IMAGE: &str = "CHONKFS_WINDOWS_TEST_IMAGE";
const HELPER_MOUNTPOINT: &str = "CHONKFS_WINDOWS_TEST_MOUNTPOINT";

/// The helper: registers a mount entry in the registry its `LOCALAPPDATA`
/// names, says `READY`, then
/// - `stoppable`: makes its stop event, waits up to 30 s for it, removes the
///   registration and exits 0 if the event was set (1 if not);
/// - `silent`: makes no event and sleeps for 60 s (the test ends it).
///
/// In a normal run it does nothing.
#[test]
fn helper_entry() {
    let Ok(mode) = std::env::var(HELPER_ENV) else {
        return;
    };
    let image = PathBuf::from(std::env::var_os(HELPER_IMAGE).unwrap());
    let mountpoint = PathBuf::from(std::env::var_os(HELPER_MOUNTPOINT).unwrap());
    let registration = Entry::new(image, mountpoint, "00".into(), false, 0)
        .unwrap()
        .register()
        .unwrap();
    match mode.as_str() {
        "stoppable" => {
            let event = StopEvent::create().unwrap();
            println!("READY");
            let stopped = event.wait(Some(Duration::from_secs(30))).unwrap();
            registration.remove().unwrap();
            std::process::exit(if stopped { 0 } else { 1 });
        }
        _ => {
            println!("READY");
            thread::sleep(Duration::from_secs(60));
            drop(registration);
        }
    }
}

/// A started helper: the entry is registered once it exists. Ended with
/// `Child::kill` on drop if it is still running (it serves nothing).
struct Helper {
    child: Child,
}

impl Helper {
    fn start(env: &Env, mode: &str, image: &Path, mountpoint: &Path) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "helper_entry", "--nocapture"])
            .env(HELPER_ENV, mode)
            .env(HELPER_IMAGE, image)
            .env(HELPER_MOUNTPOINT, mountpoint)
            .env("LOCALAPPDATA", env.home())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        // libtest prints its own banner lines before the helper's READY.
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if line.is_ok_and(|l| l == "READY") {
                    let _ = tx.send(());
                    return;
                }
            }
        });
        let helper = Self { child };
        rx.recv_timeout(BOUND)
            .expect("the helper didn't say READY (it ended or hung before registering)");
        helper
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Ends the helper with `Child::kill` and waits for it.
    fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A mount point name that doesn't exist, under the env's scratch directory,
/// in the form the registry stores it.
fn absent_mountpoint(env: &Env, name: &str) -> PathBuf {
    normalize(&env.dir().join(name)).unwrap()
}

/// A mount point that is a drive letter and free on any test machine that
/// isn't using Z:; the tests below that name it never mount on it (they stop
/// before anything is served), the one that does is gated.
const LETTER: &str = "Z:";

/// Whether this build of `chonkfs` lacks Dokany (no SDK headers at build
/// time): its `mount` can't serve and says so before anything else.
fn stub_build() -> bool {
    os::mount_layer().is_err_and(|e| e.contains("built without Dokany"))
}

/// A stub build refuses at its first call: before anything is resolved,
/// opened or registered, whatever the paths are. (A build with Dokany takes
/// the paths on to the checks the other tests pin.)
#[test]
fn a_stub_build_refuses_a_background_mount_before_anything_is_opened_or_registered() {
    if !stub_build() {
        eprintln!("skipped: this build has Dokany");
        return;
    }
    let env = Env::new();
    let image = env.dir().join("absent.chonk");
    let o = env.chonkfs(&[Path::new("mount"), image.as_path(), Path::new(LETTER)]);
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert_eq!(o.status.code(), Some(2), "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains("built without Dokany"),
        "an unavailable mount layer is what is reported, not a missing image: {err}"
    );
    assert!(env.registry_entries().is_empty(), "nothing is registered");
    assert!(!image.exists(), "the image was never opened or created");
    assert!(
        env.log("absent").contains("built without Dokany"),
        "the background child logged why: {:?}",
        env.log("absent")
    );
}

#[test]
fn a_stub_build_refuses_a_foreground_mount_the_same_way() {
    if !stub_build() {
        eprintln!("skipped: this build has Dokany");
        return;
    }
    let env = Env::new();
    let image = env.dir().join("absent.chonk");
    let o = env.chonkfs(&[
        Path::new("mount"),
        Path::new("--foreground"),
        image.as_path(),
        Path::new(LETTER),
    ]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("built without Dokany"), "{err}");
    assert!(env.registry_entries().is_empty(), "nothing is registered");
    assert!(!image.exists());
}

/// D4: every mount point that isn't a drive letter is refused from its text
/// alone, by the starting process, before a child is started, a log made, a
/// path resolved (a network path would ask the network) or the image opened.
#[test]
fn a_folder_a_network_path_or_a_verbatim_path_is_refused_before_anything_opens() {
    let env = Env::new();
    let image = env.dir().join("absent.chonk");
    let folder = env.dir().join("a-folder");
    fs::create_dir(&folder).unwrap();
    let refused = [
        folder.to_str().unwrap().to_owned(),
        // A folder that doesn't exist: still the form that is refused.
        env.dir()
            .join("no-such-folder")
            .to_str()
            .unwrap()
            .to_owned(),
        "\\\\no-such-server.invalid\\share\\x".to_owned(),
        format!("\\\\?\\{}", folder.display()),
        "Z:\\sub".to_owned(),
        "ZZ:".to_owned(),
        ".".to_owned(),
    ];
    for mountpoint in &refused {
        let o = env.chonkfs(&[
            Path::new("mount"),
            Path::new("--"),
            image.as_path(),
            Path::new(mountpoint),
        ]);
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{mountpoint}: {o:?}");
        assert!(
            err.contains("free drive letter such as X:"),
            "{mountpoint}: names the form: {err}"
        );
        assert!(env.registry_entries().is_empty(), "nothing is registered");
        assert!(!env.registry_dir().exists(), "nothing started: no registry");
        assert!(
            !chonkfs_registry::entry::logs_dir_in(env.home()).exists(),
            "nothing started: no log"
        );
        assert!(!image.exists(), "the image was never opened or created");
    }
    assert_eq!(
        fs::read_dir(&folder).unwrap().count(),
        0,
        "the folder is untouched"
    );
}

/// A letter in use is refused by the serving process before it opens the
/// image: the system drive always is.
#[test]
fn a_letter_in_use_is_refused_before_the_image_is_opened() {
    if stub_build() {
        eprintln!("skipped: a stub build never gets as far as the letter");
        return;
    }
    let env = Env::new();
    let image = env.dir().join("absent.chonk");
    let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let o = env.chonkfs(&[
        Path::new("mount"),
        Path::new("--foreground"),
        image.as_path(),
        Path::new(&system),
    ]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("already in use"), "{err}");
    assert!(env.registry_entries().is_empty());
    assert!(!image.exists());
}

/// The background start resolves the image path before it spawns the child,
/// so a missing parent folder is reported as such, not as a missing mount
/// layer (README, Windows; DESIGN §3). A drive-letter mount point has no
/// parent to miss.
#[test]
fn mount_with_a_missing_parent_folder_says_it_cannot_resolve_it() {
    let env = Env::new();
    let missing_dir = env.dir().join("no-such-dir");
    let image = missing_dir.join("a.chonk");
    let o = env.chonkfs(&[Path::new("mount"), image.as_path(), Path::new(LETTER)]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("can't resolve"), "{err}");
    assert!(
        err.contains(missing_dir.to_str().unwrap()),
        "names the missing folder: {err}"
    );
    assert!(
        !err.contains("built without Dokany"),
        "the backend is not asked first: {err}"
    );
    assert!(env.registry_entries().is_empty(), "nothing is registered");
    assert!(!missing_dir.exists(), "nothing was created");
}

/// The Windows twin of `cli.rs`'s line-break test: Windows can't create files
/// with a line break in the name, so the path is one that doesn't exist, and
/// the refusal still comes first (before the backend). A mount point can't
/// carry a line break at all: only a drive letter is a mount point, and the
/// form check refuses anything else (pinned above).
#[test]
fn mount_refuses_an_image_path_with_a_line_break_before_starting_anything() {
    let env = Env::new();
    let broken = env.dir().join("a\nb.chonk");
    let o = env.chonkfs(&[
        Path::new("mount"),
        Path::new("--"),
        broken.as_path(),
        Path::new(LETTER),
    ]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("line break"), "{err}");
    assert!(env.registry_entries().is_empty());
    assert!(!env.registry_dir().exists(), "nothing started: no registry");
    assert!(
        !chonkfs_registry::entry::logs_dir_in(env.home()).exists(),
        "nothing started: no log"
    );
}

/// Whether the job object this process runs in forbids breakaway: a spawn
/// with `CREATE_BREAKAWAY_FROM_JOB` then fails with `ERROR_ACCESS_DENIED`.
/// `cargo test` runs its test binaries in cargo's own job (A1): which way it
/// goes is printed, and recorded in the task's notes.
fn breakaway_refused() -> bool {
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let tried = Command::new("cmd")
        .args(["/C", "exit", "0"])
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match tried {
        Ok(_) => false,
        Err(e) => {
            assert_eq!(e.raw_os_error(), Some(5), "unexpected spawn error: {e}");
            true
        }
    }
}

/// D8: the background start asks to leave the starter's job, and only when
/// the job forbids that does it start the child inside it, with one warning
/// that the mount then ends with the session. Nothing is mounted: the image
/// is absent, so the child ends with its error either way.
#[test]
fn the_background_start_warns_exactly_when_the_job_forbids_breakaway() {
    let env = Env::new();
    let image = env.dir().join("absent.chonk");
    let refused = breakaway_refused();
    eprintln!("breakaway refused by this test run's job: {refused}");
    let o = env.chonkfs(&[Path::new("mount"), image.as_path(), Path::new(LETTER)]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "the child's error: {o:?}");
    assert_eq!(
        err.matches("ends when this session ends").count(),
        usize::from(refused),
        "the warning is printed once if breakaway is refused, never otherwise: {err}"
    );
    if refused {
        assert!(err.contains("warning: "), "{err}");
    }
    assert!(env.registry_entries().is_empty());
}

#[test]
fn eject_asks_a_live_process_to_stop_through_its_event_and_waits_for_its_entry() {
    let env = Env::new();
    let image = env.dir().join("served.chonk");
    let mountpoint = absent_mountpoint(&env, "served-mp");
    let mut helper = Helper::start(&env, "stoppable", &image, &mountpoint);
    assert_eq!(env.registry_entries().len(), 1, "the helper registered");

    let o = env.eject(&mountpoint);
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert_eq!(o.status.code(), Some(0), "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("ejected "), "{out}");
    let status = wait_child_for(&mut helper.child, Duration::from_secs(5))
        .expect("the helper did not end within 5 s of the stop request");
    assert!(status.success(), "the helper saw the event: {status}");
    assert!(env.registry_entries().is_empty(), "its entry is gone");
}

#[test]
fn eject_of_a_process_with_no_stop_event_says_it_cannot_be_reached() {
    let env = Env::new();
    let image = env.dir().join("served.chonk");
    let mountpoint = absent_mountpoint(&env, "served-mp");
    let helper = Helper::start(&env, "silent", &image, &mountpoint);

    let o = env.eject(&mountpoint);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("can't be reached from this session"), "{err}");
    assert!(
        err.contains("can't eject ") && !err.contains("umount") && !err.contains("Dokany"),
        "no umount happens on Windows, and without --force Dokany is not asked: {err}"
    );
    assert!(
        err.contains(&format!("pid {}", helper.pid())),
        "names the process: {err}"
    );
    assert_eq!(
        env.registry_entries().len(),
        1,
        "a live entry is left alone"
    );
}

#[test]
fn eject_of_a_dead_process_removes_its_entry_and_exits_2() {
    let env = Env::new();
    let image = env.dir().join("served.chonk");
    let mountpoint = absent_mountpoint(&env, "served-mp");
    let mut helper = Helper::start(&env, "silent", &image, &mountpoint);
    assert_eq!(env.registry_entries().len(), 1);
    helper.kill();

    let o = env.eject(&mountpoint);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("is gone"), "{err}");
    assert!(
        env.registry_entries().is_empty(),
        "the stale entry is removed"
    );
    let leftovers: Vec<_> = fs::read_dir(env.registry_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(leftovers.is_empty(), "no sidecar either: {leftovers:?}");
}

#[test]
fn eject_of_an_unregistered_path_says_so() {
    let env = Env::new();
    let o = env.eject(&env.dir().join("nothing-here"));
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        text(&o.stderr).contains("no chonkfs mount registered"),
        "{o:?}"
    );
}

/// The registry stores `X:\`; a user may type `x:`, `X:` or `x:\`, and an
/// image path in any case: the same entry is found (D4, `same_path`).
#[test]
fn a_letter_or_an_image_path_in_another_case_finds_the_same_entry() {
    let env = Env::new();
    let image = normalize(&env.dir().join("Served.chonk")).unwrap();
    let wrong_case_image = image.with_file_name("SERVED.chonk");
    let letter = Path::new("Y:\\");
    for target in [
        Path::new("Y:"),
        Path::new("y:"),
        Path::new("y:\\"),
        Path::new("Y:/"),
        wrong_case_image.as_path(),
    ] {
        let mut helper = Helper::start(&env, "stoppable", &image, letter);
        let o = env.eject(target);
        let (out, err) = (text(&o.stdout), text(&o.stderr));
        assert_eq!(
            o.status.code(),
            Some(0),
            "{}: stdout:\n{out}\nstderr:\n{err}",
            target.display()
        );
        let status = wait_child_for(&mut helper.child, Duration::from_secs(5))
            .expect("the helper did not end within 5 s of the stop request");
        assert!(status.success(), "{status}");
        assert!(env.registry_entries().is_empty());
    }
}

/// `mount` finds a registered mount on its letter whatever the spelling, and
/// refuses before it checks the letter or opens the image.
#[test]
fn mount_refuses_a_letter_that_is_registered_whatever_its_spelling() {
    if stub_build() {
        eprintln!("skipped: a stub build never gets as far as the registry");
        return;
    }
    let env = Env::new();
    let image = env.dir().join("served.chonk");
    let _helper = Helper::start(&env, "silent", &image, Path::new("Y:\\"));
    let wanted = env.dir().join("absent.chonk");
    for spelling in ["Y:", "y:", "y:\\"] {
        let o = env.chonkfs(&[
            Path::new("mount"),
            Path::new("--foreground"),
            wanted.as_path(),
            Path::new(spelling),
        ]);
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{spelling}: {o:?}");
        assert!(
            err.contains("already has a chonkfs mount"),
            "{spelling}: {err}"
        );
        assert!(!wanted.exists());
    }
    assert_eq!(
        env.registry_entries().len(),
        1,
        "the live entry is left alone"
    );
}

/// `--force` falls back to removing the drive through Dokany when the stop
/// event can't be reached; for a letter nothing is mounted on, Dokany has
/// nothing to remove, so the eject fails (2) and the live entry stays. The
/// message names both what was tried. Without `--force` Dokany isn't asked
/// (pinned above: no "Dokany" in that message).
#[test]
fn eject_force_with_no_stop_event_falls_back_to_removing_the_drive() {
    let env = Env::new();
    let image = env.dir().join("served.chonk");
    let _helper = Helper::start(&env, "silent", &image, Path::new("Y:\\"));

    let o = env.chonkfs(&[Path::new("eject"), Path::new("--force"), Path::new("Y:")]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("can't eject "), "{err}");
    assert!(err.contains("can't be reached from this session"), "{err}");
    assert!(
        err.contains("removing the drive through Dokany failed"),
        "{err}"
    );
    assert!(!err.contains("umount"), "{err}");
    assert_eq!(
        env.registry_entries().len(),
        1,
        "a live entry is left alone"
    );
}

/// Mounts [`LETTER`] through Dokany, writes a file, ejects, and checks the
/// image: the product path of the milestone, from the command line.
#[test]
#[ignore = "mounts Z: through Dokany; needs CHONKFS_MOUNT_TESTS=1"]
fn a_drive_letter_mounts_serves_a_file_and_ejects_cleanly() {
    if !common::enabled() {
        return;
    }
    let env = Env::new();
    let image = env.image("round-trip");
    let mp = Path::new(LETTER);
    env.track(mp);
    let o = env.mount_bg(&image, mp, &[]);
    assert!(text(&o.stdout).contains("Z:"), "{o:?}");
    assert_eq!(env.registry_entries().len(), 1, "registered once mounted");
    let entry = env.registry_entries().remove(0);
    let entry_text = fs::read_to_string(&entry).unwrap();
    assert!(entry_text.contains("mountpoint=Z:\\"), "{entry_text}");

    let file = PathBuf::from("Z:\\hello.txt");
    let wrote = common::within("write and read on Z:", move || {
        fs::write(&file, b"through dokany").unwrap();
        fs::read(&file).unwrap()
    });
    assert_eq!(wrote, b"through dokany");

    // A second mount on the same letter, in any spelling, is refused.
    let other = env.image("second");
    let o = env.chonkfs(&[Path::new("mount"), other.as_path(), Path::new("z:")]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        text(&o.stderr).contains("already has a chonkfs mount"),
        "{o:?}"
    );

    let o = env.eject(Path::new("z:"));
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert_eq!(o.status.code(), Some(0), "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("closed cleanly"), "{out}");
    assert!(env.registry_entries().is_empty(), "the entry is gone");
    assert!(
        !chonkfs_win32::drive_letter_in_use(b'Z'),
        "the letter is free"
    );
    env.assert_check_clean(&image);
}

/// `eject --force` when the daemon can't be asked to stop (another session):
/// the entry is repointed at a process with no stop event, as a daemon of
/// another session looks from here, and the drive is removed through Dokany
/// by this process, which never mounted anything. The daemon sees its volume
/// removed from outside and closes the image cleanly.
#[test]
#[ignore = "mounts Z: through Dokany; needs CHONKFS_MOUNT_TESTS=1"]
fn eject_force_removes_the_drive_of_a_daemon_it_cannot_ask_to_stop() {
    if !common::enabled() {
        return;
    }
    let env = Env::new();
    let image = env.image("force");
    let mp = Path::new(LETTER);
    env.track(mp);
    env.mount_bg(&image, mp, &[]);
    let silent = Helper::start(
        &env,
        "silent",
        &env.dir().join("other.chonk"),
        Path::new("Y:\\"),
    );
    let entry = env
        .registry_entries()
        .into_iter()
        .find(|e| fs::read_to_string(e).unwrap().contains("mountpoint=Z:\\"))
        .expect("the daemon's entry");
    let text_before = fs::read_to_string(&entry).unwrap();
    let repointed: String = text_before
        .lines()
        .map(|l| {
            if l.starts_with("pid=") {
                format!("pid={}\n", silent.pid())
            } else {
                format!("{l}\n")
            }
        })
        .collect();
    assert_ne!(repointed, text_before);
    fs::write(&entry, repointed).unwrap();

    // Without --force: not reachable, nothing happens to the mount.
    let o = env.eject(mp);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        text(&o.stderr).contains("can't be reached from this session"),
        "{o:?}"
    );
    assert!(chonkfs_win32::drive_letter_in_use(b'Z'), "still mounted");

    let o = env.chonkfs(&[Path::new("eject"), Path::new("--force"), mp]);
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert_eq!(o.status.code(), Some(0), "stdout:\n{out}\nstderr:\n{err}");
    assert!(out.contains("closed cleanly"), "{out}");
    assert!(
        !chonkfs_win32::drive_letter_in_use(b'Z'),
        "the letter is free"
    );
    env.assert_check_clean(&image);
}

/// Writes `text` as the image's `Zone.Identifier` stream (its Mark-of-the-Web).
fn mark(image: &Path, text: &str) {
    fs::write(zone_stream(image), text).unwrap();
}

fn zone_stream(image: &Path) -> PathBuf {
    let mut stream = image.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    PathBuf::from(stream)
}

/// D9: an image marked as from the Internet, or marked in a way chonkfs can't
/// read as local, is refused by the serving process before it opens the
/// image: exit 2, the zone and the way to unblock named, the image's bytes and
/// modification time untouched, nothing registered. `check` still runs.
#[test]
fn an_image_with_a_mark_of_the_web_is_refused_before_it_is_opened() {
    if stub_build() {
        eprintln!("skipped: a stub build never gets as far as the image");
        return;
    }
    let env = Env::new();
    let image = env.image("marked");
    let bytes = fs::read(&image).unwrap();
    let cases = [
        ("[ZoneTransfer]\r\nZoneId=3\r\n", "zone 3"),
        ("[ZoneTransfer]\r\nZoneId=4\r\n", "zone 4"),
        ("[ZoneTransfer]\r\nZoneId=2\r\nZoneId=3\r\n", "zone 3"),
        ("[ZoneTransfer]\r\nzoneid=3\r\n", "zone 3"),
        (
            "[ZoneTransfer]\r\nHostUrl=about:internet\r\n",
            "no readable zone",
        ),
        (
            "[ZoneTransfer]\r\nZoneId=Internet\r\n",
            "zone chonkfs doesn't recognise",
        ),
    ];
    for (stream, says) in cases {
        mark(&image, stream);
        // Written after the stream: writing a stream moves the file's own time.
        let modified = fs::metadata(&image).unwrap().modified().unwrap();
        for foreground in [false, true] {
            let mut args = vec![Path::new("mount")];
            if foreground {
                args.push(Path::new("--foreground"));
            }
            args.extend([image.as_path(), Path::new(LETTER)]);
            let o = env.chonkfs(&args);
            let (out, err) = (text(&o.stdout), text(&o.stderr));
            let ctx =
                format!("{stream:?} (foreground: {foreground})\nstdout:\n{out}\nstderr:\n{err}");
            assert_eq!(o.status.code(), Some(2), "{ctx}");
            assert!(err.contains(says), "names {says:?}: {ctx}");
            assert!(err.contains("Unblock-File"), "says how to unblock: {ctx}");
            assert!(
                env.registry_entries().is_empty(),
                "nothing is registered: {ctx}"
            );
            assert!(
                !chonkfs_win32::drive_letter_in_use(b'Z'),
                "nothing was mounted: {ctx}"
            );
        }
        assert_eq!(fs::read(&image).unwrap(), bytes, "the image is untouched");
        assert_eq!(
            fs::metadata(&image).unwrap().modified().unwrap(),
            modified,
            "the image's modification time is untouched"
        );
        // Every other command still reads the image.
        env.assert_check_clean(&image);
    }
}

/// Q38: `import` writes into the image, and Windows has no way to mark what
/// it writes, so a marked image is refused there as for `mount`: nothing is
/// imported and the image's bytes stay as they were; with the stream gone the
/// same import runs.
#[test]
fn import_into_an_image_with_a_mark_of_the_web_is_refused_too() {
    let env = Env::new();
    let image = env.image("marked-import");
    let src = env.dir().join("tree");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    mark(&image, "[ZoneTransfer]\r\nZoneId=3\r\n");
    let bytes = fs::read(&image).unwrap();

    let o = env.chonkfs(&[Path::new("import"), image.as_path(), src.as_path()]);
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert_eq!(o.status.code(), Some(2), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("zone 3"), "{err}");
    assert!(
        err.contains("imported into"),
        "says import is refused: {err}"
    );
    assert!(err.contains("Unblock-File"), "{err}");
    assert_eq!(fs::read(&image).unwrap(), bytes, "the image is untouched");

    fs::remove_file(zone_stream(&image)).unwrap();
    let o = env.chonkfs(&[Path::new("import"), image.as_path(), src.as_path()]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&image);
}

/// D9, the other side: an image with no mark mounts, and so does one whose
/// mark is zone 1 or 2; the same image refused as zone 3 mounts once its
/// stream is removed.
#[test]
#[ignore = "mounts Z: through Dokany; needs CHONKFS_MOUNT_TESTS=1"]
fn an_image_mounts_once_its_mark_of_the_web_is_gone_or_local() {
    if !common::enabled() {
        return;
    }
    let env = Env::new();
    let image = env.image("unblocked");
    let mp = Path::new(LETTER);
    env.track(mp);

    mark(&image, "[ZoneTransfer]\r\nZoneId=3\r\n");
    let o = env.chonkfs(&[Path::new("mount"), image.as_path(), mp]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(text(&o.stderr).contains("zone 3"), "{o:?}");
    assert!(env.registry_entries().is_empty());

    fs::remove_file(zone_stream(&image)).unwrap();
    env.mount_bg(&image, mp, &[]);
    assert_eq!(env.eject(mp).status.code(), Some(0));

    for zone in [1, 2] {
        mark(&image, &format!("[ZoneTransfer]\r\nZoneId={zone}\r\n"));
        env.mount_bg(&image, mp, &[]);
        let o = env.eject(mp);
        assert_eq!(o.status.code(), Some(0), "zone {zone}: {o:?}");
    }
    env.assert_check_clean(&image);
}

/// The core API's view of an imported image (closed, so the lock is free).
fn open_volume(image: &Path) -> Volume {
    use std::sync::Arc;

    let backing = FileBacking::open(image, false).unwrap();
    let (store, _) = Store::open(backing, OpenOptions::default()).unwrap();
    Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap()
}

fn lookup(volume: &Volume, parent: Ino, name: &str) -> Option<chonkfs_vfs::Attr> {
    volume
        .lookup(parent, name.as_bytes())
        .ok()
        .map(|entry| entry.attr)
}

fn timestamp(t: std::time::SystemTime) -> Timestamp {
    let d = t.duration_since(std::time::UNIX_EPOCH).unwrap();
    Timestamp {
        secs: i64::try_from(d.as_secs()).unwrap(),
        nanos: d.subsec_nanos(),
    }
}

#[test]
fn import_takes_a_windows_tree_and_never_follows_a_junction_or_a_symlink() {
    let env = Env::new();
    let image = env.image("tree");
    // Outside the tree: nothing of it may reach the image.
    let outside = env.dir().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("secret.txt"), b"outside-the-tree").unwrap();

    let src = env.dir().join("src");
    fs::create_dir_all(src.join("sub").join("nested")).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    fs::write(src.join("ro.txt"), b"read-only").unwrap();
    let mut perms = fs::metadata(src.join("ro.txt")).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(src.join("ro.txt"), perms).unwrap();
    fs::write(src.join("sub").join("nested").join("b.txt"), b"bravo").unwrap();
    fs::hard_link(src.join("a.txt"), src.join("sub").join("a-link.txt")).unwrap();

    // A junction needs no privilege; a symlink may not be creatable here.
    let junction = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(src.join("junction"))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(junction.status.success(), "mklink /J: {junction:?}");
    let mut skipped = 1;
    match std::os::windows::fs::symlink_dir(&outside, src.join("sym-dir")) {
        Ok(()) => skipped += 1,
        Err(e) => eprintln!("no directory symlink here ({e}); the junction covers the skip"),
    }
    match std::os::windows::fs::symlink_file(outside.join("secret.txt"), src.join("sym-file")) {
        Ok(()) => skipped += 1,
        Err(e) => eprintln!("no file symlink here ({e}); the junction covers the skip"),
    }

    let o = env.chonkfs(&[Path::new("import"), image.as_path(), src.as_path()]);
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    // Skipping something is exit 1, with the item named; nothing else failed.
    assert_eq!(o.status.code(), Some(1), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("junction"), "the junction is named: {err}");
    assert!(
        err.matches("symbolic links and junctions are not imported")
            .count()
            == skipped,
        "{skipped} items skipped, each with its warning: {err}"
    );
    assert!(
        !err.contains("secret"),
        "nothing outside the tree was read: {err}"
    );

    env.assert_check_clean(&image);
    let o = env.chonkfs(&[Path::new("info"), image.as_path()]);
    // Three files: the hard link is one inode.
    assert!(
        text(&o.stdout).contains("contents  19 B in 3 files"),
        "alpha + read-only + bravo, the link counted once: {}",
        text(&o.stdout)
    );

    let volume = open_volume(&image);
    let root = lookup(&volume, Ino::ROOT, "src").expect("the tree landed as /src");
    let a = lookup(&volume, root.ino, "a.txt").unwrap();
    let ro = lookup(&volume, root.ino, "ro.txt").unwrap();
    let sub = lookup(&volume, root.ino, "sub").unwrap();
    let link = lookup(&volume, sub.ino, "a-link.txt").unwrap();
    let nested = lookup(&volume, sub.ino, "nested").unwrap();
    let b = lookup(&volume, nested.ino, "b.txt").unwrap();
    assert_eq!(
        (a.perm, ro.perm, root.perm, sub.perm),
        (0o644, 0o444, 0o755, 0o755)
    );
    assert_eq!((a.uid, a.gid, root.uid, root.gid), (0, 0, 0, 0));
    assert_eq!(link.ino, a.ino, "the hard link is one inode");
    assert_eq!(a.nlink, 2);
    assert_eq!(b.size, 5);
    assert_eq!(
        volume.read(a.ino, None, 0, a.size as u32).unwrap(),
        b"alpha"
    );
    assert_eq!(
        volume.read(link.ino, None, 0, link.size as u32).unwrap(),
        b"alpha"
    );
    for skipped_name in ["junction", "sym-dir", "sym-file"] {
        assert!(
            lookup(&volume, root.ino, skipped_name).is_none(),
            "{skipped_name} is not in the image"
        );
    }
    assert!(
        lookup(&volume, Ino::ROOT, "secret.txt").is_none()
            && lookup(&volume, root.ino, "secret.txt").is_none()
    );
    let modified = fs::metadata(src.join("a.txt")).unwrap().modified().unwrap();
    assert_eq!(a.mtime, timestamp(modified), "mtime is std's `modified`");
}
