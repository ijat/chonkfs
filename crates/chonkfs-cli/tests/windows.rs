//! What the CLI does on Windows, where there is no mount layer yet (plan M5):
//! `mount` says so before it opens anything, `eject` ends a registered
//! process through its named stop event, and `import` takes a Windows tree.
//! Every other command runs in `cli.rs`, on every OS.
//!
//! No test here mounts anything or ends a serving process: the helpers serve
//! nothing, they only hold a registry entry and (for the stop test) the event
//! `eject` signals. A helper that has to go is ended with `Child::kill`, which
//! T1 allows because it serves no mount.

// only-on: windows: the placeholder mount backend, the stop event and the Windows import (D6, D7, D11)
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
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
use common::{BOUND, Env, text, wait_child_for};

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

#[test]
fn mount_in_the_background_is_unavailable_before_anything_is_opened_or_registered() {
    let env = Env::new();
    let image = env.dir().join("absent.chonk");
    let mountpoint = env.dir().join("absent-mp");
    let o = env.chonkfs(&[Path::new("mount"), image.as_path(), mountpoint.as_path()]);
    let (out, err) = (text(&o.stdout), text(&o.stderr));
    assert_eq!(o.status.code(), Some(2), "stdout:\n{out}\nstderr:\n{err}");
    assert!(
        err.contains("no Windows mount layer"),
        "an unavailable mount layer is what is reported, not a missing image: {err}"
    );
    assert!(env.registry_entries().is_empty(), "nothing is registered");
    assert!(!image.exists(), "the image was never opened or created");
    assert!(!mountpoint.exists(), "the mount point was never created");
    assert!(
        env.log("absent").contains("no Windows mount layer"),
        "the background child logged why: {:?}",
        env.log("absent")
    );
}

#[test]
fn mount_in_the_foreground_is_unavailable_the_same_way() {
    let env = Env::new();
    let image = env.dir().join("absent.chonk");
    let mountpoint = env.dir().join("absent-mp");
    let o = env.chonkfs(&[
        Path::new("mount"),
        Path::new("--foreground"),
        image.as_path(),
        mountpoint.as_path(),
    ]);
    let err = text(&o.stderr);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(err.contains("no Windows mount layer"), "{err}");
    assert!(env.registry_entries().is_empty(), "nothing is registered");
    assert!(!image.exists() && !mountpoint.exists());
}

/// The background start resolves both paths before it spawns the child, so a
/// missing parent folder (or a drive that doesn't exist) is reported as such,
/// not as the missing mount layer (README, Windows; DESIGN §3).
#[test]
fn mount_with_a_missing_parent_folder_says_it_cannot_resolve_it() {
    let env = Env::new();
    let present = env.dir().join("present.chonk");
    let missing_dir = env.dir().join("no-such-dir");
    let cases = [
        // The image's parent is missing.
        (missing_dir.join("a.chonk"), env.dir().join("mp")),
        // The mount point's parent is missing.
        (present, missing_dir.join("mp")),
    ];
    for (image, mountpoint) in &cases {
        let o = env.chonkfs(&[Path::new("mount"), image.as_path(), mountpoint.as_path()]);
        let err = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{o:?}");
        assert!(err.contains("can't resolve"), "{err}");
        assert!(
            err.contains(missing_dir.to_str().unwrap()),
            "names the missing folder: {err}"
        );
        assert!(
            !err.contains("no Windows mount layer"),
            "the backend is not asked first: {err}"
        );
        assert!(env.registry_entries().is_empty(), "nothing is registered");
        assert!(!missing_dir.exists(), "nothing was created");
    }
}

/// The Windows twin of `cli.rs`'s line-break test: Windows can't create files
/// with a line break in the name, so the paths are ones that don't exist, and
/// the refusal still comes first (before the backend, which would say "no
/// mount layer").
#[test]
fn mount_refuses_a_path_with_a_line_break_before_starting_anything() {
    let env = Env::new();
    let plain = env.dir().join("plain.chonk");
    let broken = env.dir().join("a\nb.chonk");
    let mountpoint = env.dir().join("mp");
    let broken_mountpoint = env.dir().join("mp\rx");
    for (image, mp) in [(&broken, &mountpoint), (&plain, &broken_mountpoint)] {
        let o = env.chonkfs(&[
            Path::new("mount"),
            Path::new("--"),
            image.as_path(),
            mp.as_path(),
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
        err.contains("can't eject ") && !err.contains("umount"),
        "no umount happens on Windows, so none is named: {err}"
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
