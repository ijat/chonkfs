//! `chonkfs mount` / `chonkfs eject` against real mounts (macFUSE, FSKit,
//! libfuse3, Dokany).
//!
//! Gated: `#[ignore]` and `CHONKFS_MOUNT_TESTS=1`; run with
//! `cargo test -p chonkfs-cli --test mount -- --ignored --test-threads=1`.
//! Safety rules are in `common/mod.rs`. On Windows (M6 step 7) a mount point
//! is a drive letter, `eject` never reports busy (D7), and the image's
//! headers can't be read while a daemon serves it (the lock is mandatory),
//! so `common::commit_marker` stands in; the tests that need a Unix call carry
//! their own `cfg` and an `only-on:` line.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::time::{Duration, Instant};

use chonkfs_store::FileBacking;
#[cfg(target_vendor = "apple")]
use common::unique_name;
#[cfg(target_os = "linux")]
use common::wait_child;
use common::{BOUND, Env, POLL, commit_marker, enabled, os, text, try_commit_marker, within};
use common::{run_bounded, run_input};
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process};

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + seed) % 251) as u8).collect()
}

fn write_file(path: PathBuf, data: Vec<u8>) {
    within("write", move || fs::write(&path, data)).unwrap();
}

fn read_file(path: PathBuf) -> Vec<u8> {
    within("read", move || fs::read(&path)).unwrap()
}

#[cfg(unix)]
fn sigterm(pid: u32) {
    kill_process(Pid::from_raw(pid as i32).unwrap(), Signal::TERM).unwrap();
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn background_mount_round_trip_survives_remount() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("bg");
    let mp = env.mountpoint();

    // The parent has exited once `chonkfs mount` returned; the volume keeps
    // working (A9).
    let o = env.mount_bg(&img, &mp, &[]);
    assert!(text(&o.stdout).contains(" at "), "{o:?}");
    assert_eq!(env.registry_entries().len(), 1);
    write_file(mp.join("a.txt"), b"hello".to_vec());
    let d = mp.join("d");
    within("mkdir", move || fs::create_dir(d)).unwrap();
    write_file(mp.join("d/b.bin"), pattern(300_000, 1));
    assert_eq!(read_file(mp.join("a.txt")), b"hello");
    // Uncommitted data right before eject makes the daemon's closing commit
    // take a while, which eject must wait out.
    write_file(mp.join("big.bin"), pattern(32 << 20, 5));
    let big = mp.join("big.bin");
    within("unlink", move || fs::remove_file(big)).unwrap();
    write_file(mp.join("big2.bin"), pattern(32 << 20, 6));
    let big = mp.join("big2.bin");
    within("unlink", move || fs::remove_file(big)).unwrap();

    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(text(&o.stdout).starts_with("ejected "), "{o:?}");
    // Once eject returned, the image is free and marked closed cleanly.
    let (_, report) = chonkfs_store::Store::open(
        FileBacking::open(&img, true).expect("image still locked after eject"),
        chonkfs_store::OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    assert!(report.was_clean, "image not closed cleanly after eject");
    assert!(env.registry_entries().is_empty());
    env.assert_check_clean(&img);
    // The data went into the image, not into the directory underneath.
    let check = text(&env.check(&img).stdout);
    assert!(check.contains("2 files, 2 directories"), "{check}");
    os::assert_unmounted(&mp);

    env.mount_bg(&img, &mp, &[]);
    assert_eq!(read_file(mp.join("a.txt")), b"hello");
    assert_eq!(read_file(mp.join("d/b.bin")), pattern(300_000, 1));
    // Eject by image path works too.
    let o = env.eject(&img);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn foreground_mount_serves_until_ejected() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("fg");
    let mp = env.mountpoint();
    let (pid, line) = env.mount_fg(&img, &mp);
    assert!(line.contains(" at "), "{line}");
    assert_eq!(
        env.registry_entries().len(),
        1,
        "foreground mounts register too"
    );
    write_file(mp.join("f.txt"), pattern(70_000, 2));
    assert_eq!(read_file(mp.join("f.txt")), pattern(70_000, 2));

    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(env.wait_exit(pid).success());
    assert!(env.registry_entries().is_empty());
    env.assert_check_clean(&img);
}

// only-on: macos, linux: SIGTERM; a Windows daemon ends through its stop event (windows.rs), and a foreground one also on Ctrl-C
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn sigterm_to_a_foreground_daemon_closes_cleanly() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("term");
    let mp = env.mountpoint();

    // Idle. `mounted …` is printed after the mount is live, and the
    // backend's handlers are installed before mounting, so SIGTERM unmounts.
    let (pid, _) = env.mount_fg(&img, &mp);
    write_file(mp.join("kept.txt"), b"kept".to_vec());
    sigterm(pid);
    assert!(env.wait_exit(pid).success());
    assert!(env.registry_entries().is_empty());
    env.assert_check_clean(&img);

    // With a file held open: the plain unmount is busy, the daemon forces it.
    let (pid, _) = env.mount_fg(&img, &mp);
    assert_eq!(read_file(mp.join("kept.txt")), b"kept");
    let path = mp.join("open.txt");
    let held = within("open", move || {
        let mut f = File::create(path)?;
        f.write_all(b"open")?;
        std::io::Result::Ok(f)
    })
    .unwrap();
    sigterm(pid);
    if os::FORCED_UNMOUNT_ENDS_OPEN_FILES {
        assert!(env.wait_exit(pid).success());
        within("close", move || drop(held));
    } else {
        // Linux (D6): the forced unmount is a lazy detach. The mount point is
        // released at once, the open file is still served, and the daemon
        // exits only after it is closed.
        let unique = mp.file_name().unwrap().to_string_lossy().into_owned();
        let deadline = Instant::now() + BOUND;
        while os::mount_table_mentions(&unique) {
            assert!(Instant::now() < deadline, "the mount point wasn't released");
            std::thread::sleep(POLL);
        }
        within("close", move || drop(held));
        assert!(env.wait_exit(pid).success());
    }
    assert!(env.registry_entries().is_empty());
    env.assert_check_clean(&img);
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn a_locked_image_fails_cleanly_and_leaves_no_process() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("locked");
    let mp = env.mountpoint();
    let before = fs::read(&img).unwrap();
    let lock = FileBacking::open(&img, true).unwrap();

    let o = env.chonkfs(&[Path::new("mount"), &img, &mp]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        text(&o.stderr).contains("in use by another process"),
        "error on the terminal: {o:?}"
    );
    assert!(text(&o.stdout).is_empty(), "{o:?}");
    assert!(
        !os::process_mentions(&mp),
        "no mount process may be left behind"
    );

    let o = env.chonkfs(&[Path::new("mount"), Path::new("--foreground"), &img, &mp]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        text(&o.stderr).contains("in use by another process"),
        "{o:?}"
    );

    assert!(env.registry_entries().is_empty());
    drop(lock);
    assert_eq!(fs::read(&img).unwrap(), before, "image untouched");
}

/// M1 preflight: an image that crashes redb is refused before any FUSE
/// session starts, background or foreground, and the command exits
/// normally. The three repros are one that redb's integrity check rejects,
/// the abort chain that only ends in `SIGABRT` through a poisoned lock
/// (`abort-extractif-poison`), and a chain that aborts in a release build
/// (`abort-table-drop`; a debug build panics earlier, which this build
/// sees). The rehearsal is what a writable mount runs, so the mounts are
/// writable. Nothing is ever mounted, so there is nothing to eject.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn a_crafted_image_is_refused_before_any_mount_session() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    for name in [
        "bitmap-182-39",
        "abort-extractif-poison",
        "abort-table-drop",
    ] {
        let (img, bytes) = env.parked_image(name);
        let mp = env.mountpoint();
        let unique = os::mount_needle(&mp);
        for foreground in [false, true] {
            let mut args = vec![Path::new("mount")];
            if foreground {
                args.push(Path::new("--foreground"));
            }
            args.extend([img.as_path(), mp.as_path()]);
            let o = env.chonkfs(&args);
            let shown = format!("{name} foreground={foreground}: {o:?}");
            assert_eq!(o.status.code(), Some(2), "{shown}");
            let err = text(&o.stderr);
            assert!(
                err.contains("damaged") && !err.contains("panicked"),
                "{shown}"
            );
            assert!(text(&o.stdout).is_empty(), "{shown}");
            assert!(!os::process_mentions(&mp), "no mount process left: {shown}");
            assert!(
                !os::mount_table_mentions(&unique),
                "mounted anyway: {shown}"
            );
            assert!(env.registry_entries().is_empty(), "{shown}");
            // only-on: macos, linux: a mount point is a directory there; a Windows one is a drive letter, which the mount table check above covers
            #[cfg(unix)]
            assert_eq!(
                fs::read_dir(&mp).unwrap().count(),
                0,
                "the mount point stays an empty directory: {shown}"
            );
            assert!(fs::read(&img).unwrap() == bytes, "image changed: {shown}");
        }
    }
}

/// M1 preflight (plan R1-D4): an image whose integrity check fails still
/// mounts read-only, and a background mount tells its user so on its own
/// stderr (the serving process's stderr is the log file), before `mounted …`.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn a_read_only_mount_of_a_damaged_image_warns_the_user_of_a_background_mount() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let (img, bytes) = env.parked_image("bitmap-182-39");
    let mp = env.mountpoint();
    let o = env.mount_bg(&img, &mp, &["--readonly"]);
    let err = text(&o.stderr);
    assert!(
        err.contains("warning: ") && err.contains("integrity check failed"),
        "{o:?}"
    );
    assert!(
        env.log(&common::stem(&img))
            .contains("integrity check failed"),
        "the log keeps it too"
    );
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(fs::read(&img).unwrap() == bytes, "image changed");
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn eject_with_an_open_file_is_busy_until_it_is_closed() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("busy");
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &[]);
    let path = mp.join("held.txt");
    let held = within("open", move || {
        let mut f = File::create(path)?;
        f.write_all(b"held")?;
        std::io::Result::Ok(f)
    })
    .unwrap();

    if os::EJECT_REFUSES_BUSY {
        let o = env.eject(&mp);
        assert_eq!(o.status.code(), Some(1), "{o:?}");
        assert!(text(&o.stderr).contains("busy"), "{o:?}");
        assert!(!text(&o.stderr).contains("diskutil"), "{o:?}");
        assert_eq!(env.registry_entries().len(), 1, "still mounted");

        within("close", move || drop(held));
        let o = env.eject(&mp);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        env.assert_check_clean(&img);
    } else {
        // Windows never reports busy (D7): the stop ends the volume at once
        // (r6 K5), the holder's next call fails, and what it wrote before
        // the eject is in the image.
        let mut held = held;
        let o = env.eject(&mp);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        assert!(env.registry_entries().is_empty());
        let after = within("write after the eject", move || {
            let r = held.write_all(b"more");
            drop(held);
            r
        });
        assert!(after.is_err(), "the holder's next write still worked");
        env.assert_check_clean(&img);
        env.mount_bg(&img, &mp, &["--readonly"]);
        assert_eq!(read_file(mp.join("held.txt")), b"held");
        assert_eq!(env.eject(&mp).status.code(), Some(0));
    }
}

// only-on: linux: the busy grace is Linux eject's (F7: a desktop's gvfsd-trash walks new mounts); macOS reports busy at once
#[cfg(target_os = "linux")]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn eject_waits_out_a_use_that_ends_within_the_busy_grace() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("grace");
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &[]);
    // A process whose working directory is the volume holds the mount
    // briefly, as gvfsd-trash's walk of a new mount does; `spawn` returns
    // once it runs there.
    let mut user = Command::new("/bin/sleep")
        .arg("0.5")
        .current_dir(&mp)
        .spawn()
        .unwrap();
    let started = Instant::now();
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "eject returned before the use ended ({:?}): nothing was busy",
        started.elapsed()
    );
    assert!(wait_child(&mut user).is_some_and(|s| s.success()));
    env.assert_check_clean(&img);
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn read_only_mount_rejects_writes_and_leaves_the_image_identical() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("ro");
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &[]);
    write_file(mp.join("r.txt"), b"read me".to_vec());
    assert_eq!(env.eject(&mp).status.code(), Some(0));

    let before = fs::read(&img).unwrap();
    env.mount_bg(&img, &mp, &["--readonly"]);
    assert_eq!(read_file(mp.join("r.txt")), b"read me");
    let target = mp.join("new.txt");
    let err = within("write", move || fs::write(target, b"no")).unwrap_err();
    os::assert_read_only_error(&err);
    let target = mp.join("r.txt");
    let err = within("append", move || {
        fs::OpenOptions::new().append(true).open(target).map(drop)
    })
    .unwrap_err();
    os::assert_read_only_error(&err);

    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(
        fs::read(&img).unwrap(),
        before,
        "read-only mount changed the image"
    );
    env.assert_check_clean(&img);
}

// only-on: macos: macOS mounts a volume under /Volumes by default; Linux has no default mount point (cli.rs mount_without_a_mount_point_is_refused)
#[cfg(target_vendor = "apple")]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn default_mount_point_is_under_volumes() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    // A unique stem, so /Volumes/<stem> can't be anyone else's.
    let stem = unique_name();
    let img = env.image(&stem);
    let mp = Path::new("/Volumes").join(&stem);
    assert!(
        !within("stat", {
            let mp = mp.clone();
            move || mp.exists()
        }),
        "{} exists already",
        mp.display()
    );
    env.track(&mp);

    let o = env.chonkfs(&[Path::new("mount"), &img]);
    assert_eq!(o.status.code(), Some(0), "{o:?}\n{}", env.log(&stem));
    assert!(
        text(&o.stdout).contains(&format!(" at {}", mp.display())),
        "{o:?}"
    );
    write_file(mp.join("v.txt"), b"volumes".to_vec());
    assert_eq!(read_file(mp.join("v.txt")), b"volumes");

    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
    // macFUSE removes the directory it created.
    let deadline = Instant::now() + BOUND;
    while within("stat", {
        let mp = mp.clone();
        move || mp.exists()
    }) {
        assert!(Instant::now() < deadline, "{} left behind", mp.display());
        std::thread::sleep(POLL);
    }
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn a_write_is_committed_within_the_settle_window() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("window");
    let mp = env.mountpoint();
    // Default schedule: settle 1 s, interval 5 s.
    env.mount_bg(&img, &mp, &[]);
    let base = commit_marker(&img);
    write_file(mp.join("w.txt"), pattern(10_000, 3));
    let written = Instant::now();
    let limit = Duration::from_secs(1) + Duration::from_secs(2);
    while commit_marker(&img) <= base {
        assert!(
            written.elapsed() <= limit,
            "no commit within {limit:?} of the last write"
        );
        std::thread::sleep(POLL);
    }
    assert_eq!(env.eject(&mp).status.code(), Some(0));
    env.assert_check_clean(&img);
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn sync_mount_commits_before_the_write_returns() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("sync");
    let mp = env.mountpoint();
    // A long settle and interval: only `--sync` can explain a commit.
    env.mount_bg(
        &img,
        &mp,
        &[
            "--sync",
            "--settle-ms=600000",
            "--commit-interval-ms=600000",
        ],
    );
    let base = commit_marker(&img);
    write_file(mp.join("s.txt"), pattern(5_000, 4));
    assert!(
        commit_marker(&img) > base,
        "--sync write returned before a commit"
    );
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
}

// Helper of the macOS-only quarantine tests.
#[cfg(target_vendor = "apple")]
const QUARANTINE: &str = "com.apple.quarantine";

// Helper of the macOS-only quarantine tests.
#[cfg(target_vendor = "apple")]
/// An item's `com.apple.quarantine`, read through the mount (bounded).
fn quarantine(path: PathBuf) -> Option<Vec<u8>> {
    within("getxattr", move || {
        let mut v = Vec::with_capacity(4096);
        rustix::fs::getxattr(&path, QUARANTINE, rustix::buffer::spare_capacity(&mut v))
            .ok()
            .map(|_| v)
    })
}

// Helper of the macOS-only quarantine tests.
#[cfg(target_vendor = "apple")]
fn xattr_names(path: PathBuf) -> Vec<u8> {
    within("listxattr", move || {
        let mut v = Vec::with_capacity(4096);
        rustix::fs::listxattr(&path, rustix::buffer::spare_capacity(&mut v)).unwrap();
        v
    })
}

// Helper of the macOS-only quarantine tests.
#[cfg(target_vendor = "apple")]
/// `setxattr` of the quarantine through the mount (bounded).
fn set_quarantine(
    path: PathBuf,
    value: &'static [u8],
    flags: rustix::fs::XattrFlags,
) -> rustix::io::Result<()> {
    within("setxattr", move || {
        rustix::fs::setxattr(&path, QUARANTINE, value, flags)
    })
}

// Helper of the macOS-only quarantine tests.
#[cfg(target_vendor = "apple")]
/// `removexattr` of the quarantine through the mount (bounded).
fn remove_quarantine(path: PathBuf) -> rustix::io::Result<()> {
    within("removexattr", move || {
        rustix::fs::removexattr(&path, QUARANTINE)
    })
}

// only-on: macos: the quarantine xattr (com.apple.quarantine, Gatekeeper) is a macOS concept
#[cfg(target_vendor = "apple")]
/// S2 + S4 + S6: a quarantined image's contents report its quarantine (so
/// Gatekeeper checks them, as for a quarantined disk image), whatever the
/// image stores under that name; values set through the mount are what that
/// mount reports, and are also stored in the image, where only a mount of
/// the trusted (un-quarantined) image sees them; removals stay in the mount.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn a_quarantined_images_contents_report_its_quarantine() {
    use rustix::fs::XattrFlags;
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("quarantined");
    let mp = env.mountpoint();
    // The attacker's image: an item that stores a "user approved" quarantine.
    let evil: &[u8] = b"00c1;6acdef41;Safari;";
    env.mount_bg(&img, &mp, &[]);
    write_file(mp.join("a.txt"), b"a".to_vec());
    write_file(mp.join("evil.txt"), b"e".to_vec());
    let d = mp.join("d");
    within("mkdir", move || fs::create_dir(d)).unwrap();
    set_quarantine(mp.join("evil.txt"), evil, XattrFlags::empty()).unwrap();
    assert_eq!(quarantine(mp.join("evil.txt")), Some(evil.to_vec()));
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");

    let value = b"0081;6acdef41;chonkfs-test;".to_vec();
    rustix::fs::setxattr(&img, QUARANTINE, &value, XattrFlags::empty()).unwrap();
    env.mount_bg(&img, &mp, &[]);
    for item in ["", "a.txt", "d", "evil.txt"] {
        let item = mp.join(item);
        assert_eq!(quarantine(item.clone()), Some(value.clone()), "{item:?}");
    }
    let names = xattr_names(mp.join("evil.txt"));
    let listed = names
        .split(|b| *b == 0)
        .filter(|n| *n == QUARANTINE.as_bytes());
    assert_eq!(listed.count(), 1, "{names:?}");
    // Gatekeeper-style update: REPLACE on an item that only inherits.
    set_quarantine(mp.join("a.txt"), b"00c1;1;gk;", XattrFlags::REPLACE).unwrap();
    assert_eq!(quarantine(mp.join("a.txt")), Some(b"00c1;1;gk;".to_vec()));
    assert_eq!(quarantine(mp.join("d")), Some(value.clone()));
    assert_eq!(
        set_quarantine(mp.join("d"), b"x", XattrFlags::CREATE),
        Err(rustix::io::Errno::EXIST)
    );
    // Removing drops this mount's value; the inherited one can't be removed.
    // macFUSE 5.5.0 sends a real REMOVEXATTR, so removing a value the mount
    // only inherits fails with ENOATTR and records nothing (Q8: the error
    // stays, fail closed; D18 narrowed). The quarantine is still reported.
    remove_quarantine(mp.join("a.txt")).unwrap();
    assert_eq!(quarantine(mp.join("a.txt")), Some(value.clone()));
    assert_eq!(
        remove_quarantine(mp.join("evil.txt")),
        Err(rustix::io::Errno::NOATTR)
    );
    assert_eq!(quarantine(mp.join("evil.txt")), Some(value.clone()));
    set_quarantine(mp.join("evil.txt"), b"own", XattrFlags::empty()).unwrap();
    assert_eq!(quarantine(mp.join("evil.txt")), Some(b"own".to_vec()));
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");

    // A quarantined remount reports only the inherited value.
    env.mount_bg(&img, &mp, &[]);
    assert_eq!(quarantine(mp.join("evil.txt")), Some(value.clone()));
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");

    // Without the image's quarantine the stored values are left: what the
    // quarantined mounts set (a removal there didn't reach the image), and
    // nothing on items they didn't set.
    rustix::fs::removexattr(&img, QUARANTINE).unwrap();
    env.mount_bg(&img, &mp, &[]);
    assert_eq!(quarantine(mp.join("a.txt")), Some(b"00c1;1;gk;".to_vec()));
    assert_eq!(quarantine(mp.join("evil.txt")), Some(b"own".to_vec()));
    assert_eq!(quarantine(mp.join("d")), None);
    assert_eq!(quarantine(mp.clone()), None);
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
}

/// Opens a closed image's metadata for writing.
fn open_meta(img: &Path) -> chonkfs_meta::Meta {
    use chonkfs_store::{OpenOptions, Store};

    let (store, _) = Store::open(
        FileBacking::open(img, true).unwrap(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    chonkfs_meta::Meta::open(std::sync::Arc::new(store)).unwrap()
}

/// Creates empty files `names` in the root of a closed image (through the
/// volume, not a mount); their inode numbers.
fn create_files(img: &Path, names: &[&str]) -> Vec<u64> {
    let files: Vec<(&str, &[u8])> = names.iter().map(|n| (*n, &[][..])).collect();
    create_files_with(img, &files)
}

/// Creates files `(name, content)` in the root of a closed image (through
/// the volume, not a mount); their inode numbers.
fn create_files_with(img: &Path, files: &[(&str, &[u8])]) -> Vec<u64> {
    use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};

    let vol = chonkfs_core::Volume::open(open_meta(img), Default::default()).unwrap();
    let (uid, gid) = os::expected_owner();
    let ctx = Ctx { uid, gid, pid: 0 };
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let inos = files
        .iter()
        .map(|(name, data)| {
            let (e, fh) = vol
                .create(&ctx, Ino::ROOT, name.as_bytes(), 0o644, flags, false)
                .unwrap();
            if !data.is_empty() {
                assert_eq!(
                    vol.write(e.attr.ino, Some(fh), 0, data).unwrap() as usize,
                    data.len()
                );
            }
            vol.release(e.attr.ino, fh);
            e.attr.ino.0
        })
        .collect();
    vol.close().unwrap();
    inos
}

// Helper of the macOS-only quarantine tests.
#[cfg(target_vendor = "apple")]
/// Writes raw `fs.xattr` rows into a closed image, bypassing the VFS (rows
/// that fail to decode, as a crafted image would carry).
fn plant_xattr_rows(img: &Path, rows: &[(Vec<u8>, Vec<u8>)]) {
    use redb::TableDefinition;

    let meta = open_meta(img);
    let txn = meta.begin_write().unwrap();
    {
        let def: TableDefinition<&[u8], &[u8]> = TableDefinition::new(chonkfs_format::XATTR_TABLE);
        let mut t = txn.open_table(def).unwrap();
        for (k, v) in rows {
            t.insert(k.as_slice(), v.as_slice()).unwrap();
        }
    }
    txn.commit().unwrap();
    std::sync::Arc::into_inner(meta.close().unwrap())
        .unwrap()
        .close()
        .unwrap();
}

// Helper of the macOS-only quarantine tests.
#[cfg(target_vendor = "apple")]
/// The raw answers of getxattr(quarantine) and listxattr through the mount
/// (bounded): `Err(errno)` instead of a panic, for damaged items.
fn raw_xattrs(path: PathBuf) -> (rustix::io::Result<Vec<u8>>, rustix::io::Result<Vec<u8>>) {
    within("xattrs", move || {
        let mut v = Vec::with_capacity(4096);
        let value = rustix::fs::getxattr(&path, QUARANTINE, rustix::buffer::spare_capacity(&mut v))
            .map(|_| v);
        let mut n = Vec::with_capacity(4096);
        let names = rustix::fs::listxattr(&path, rustix::buffer::spare_capacity(&mut n)).map(|_| n);
        (value, names)
    })
}

// only-on: macos: the quarantine xattr (com.apple.quarantine, Gatekeeper) is a macOS concept
#[cfg(target_vendor = "apple")]
/// S5: rows a crafted image stores for an item (a quarantine value that
/// doesn't decode, an attribute key with no name) can't turn the image's
/// quarantine into an error on a quarantined image.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn damaged_xattr_rows_still_report_the_inherited_quarantine() {
    use chonkfs_format::{XattrValue, xattr_key};
    use rustix::fs::XattrFlags;
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("crafted");
    let mp = env.mountpoint();
    let inos = create_files(&img, &["g.txt", "l.txt"]);
    plant_xattr_rows(
        &img,
        &[
            (xattr_key(inos[0], QUARANTINE.as_bytes()), vec![2, b'x']),
            (
                inos[1].to_be_bytes().to_vec(),
                XattrValue::Inline(b"v".to_vec()).encode(),
            ),
        ],
    );

    // Control: without the image's quarantine the damage shows (so the rows
    // landed on these items).
    env.mount_bg(&img, &mp, &[]);
    let (value, names) = raw_xattrs(mp.join("g.txt"));
    assert_eq!(value, Err(rustix::io::Errno::IO), "g value");
    assert!(names.is_ok(), "g names: {names:?}");
    let (_, names) = raw_xattrs(mp.join("l.txt"));
    assert_eq!(names, Err(rustix::io::Errno::IO), "l names");
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");

    let value = b"0081;6acdef41;chonkfs-test;".to_vec();
    rustix::fs::setxattr(&img, QUARANTINE, &value, XattrFlags::empty()).unwrap();
    env.mount_bg(&img, &mp, &[]);
    for item in ["g.txt", "l.txt"] {
        let (v, names) = raw_xattrs(mp.join(item));
        assert_eq!(v, Ok(value.clone()), "{item}");
        let names = names.unwrap();
        let listed = names
            .split(|b| *b == 0)
            .filter(|n| *n == QUARANTINE.as_bytes());
        assert_eq!(listed.count(), 1, "{item}: {names:?}");
    }
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
}

/// F1: neither liveness nor eject's close check needs the image at its
/// registered path. Moving or deleting the image while mounted still ejects
/// by mount point, cleanly, and leaves no entry behind.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn eject_by_mount_point_works_after_the_image_moved_or_was_deleted() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("moving");
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &[]);
    write_file(mp.join("a.txt"), b"moved".to_vec());
    let moved = env.dir().join("moved.chonk");
    fs::rename(&img, &moved).unwrap();
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(env.registry_entries().is_empty());
    env.assert_check_clean(&moved);

    // Read-only, and the image deleted outright.
    env.mount_bg(&moved, &mp, &["--readonly"]);
    assert_eq!(read_file(mp.join("a.txt")), b"moved");
    fs::remove_file(&moved).unwrap();
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(env.registry_entries().is_empty());
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn a_stale_entry_is_reported_and_blocks_its_mount_point() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("stale");
    let mp = env.mountpoint();
    let dead_pid = os::exited_pid();
    let canon = |p: &Path| chonkfs_registry::entry::normalize(p).unwrap();
    let entry = env.registry_dir().join("stale-1.mount");
    let write_entry_for = |pid: u32| {
        fs::create_dir_all(env.registry_dir()).unwrap();
        fs::write(
            &entry,
            format!(
                "pid={pid}\nimage={}\nmountpoint={}\nuuid=00\nreadonly=0\n",
                canon(&img).display(),
                canon(&mp).display()
            ),
        )
        .unwrap();
    };
    let write_entry = || write_entry_for(dead_pid);

    // Alive needs both a live pid and a held entry lock (D22, F1): a live
    // pid (this test) with a free lock is gone, and so is a dead pid while
    // something else holds the lock.
    #[cfg_attr(windows, allow(unused_mut))]
    let mut cases = vec![(std::process::id(), false)];
    // only-on: macos, linux: Windows reads liveness from the held sidecar lock alone (registry D2), which only a live process can hold; a dead pid with a held lock can't be told apart from a live daemon there
    #[cfg(unix)]
    cases.push((dead_pid, true));
    for (pid, hold_lock) in cases {
        write_entry_for(pid);
        let lock = hold_lock.then(|| os::hold_alive(&entry));
        let o = env.eject(&mp);
        drop(lock);
        assert_eq!(
            o.status.code(),
            Some(2),
            "pid {pid}, lock {hold_lock}: {o:?}"
        );
        assert!(
            text(&o.stderr).contains(&format!("is gone (pid {pid})")),
            "{o:?}"
        );
        assert!(!entry.exists());
    }

    write_entry();
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        text(&o.stderr).contains(&format!("is gone (pid {dead_pid})")),
        "{o:?}"
    );
    assert!(!entry.exists(), "eject removes the stale entry");

    write_entry();
    let o = env.chonkfs(&[Path::new("mount"), &img, &mp]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(text(&o.stderr).contains("ended abnormally"), "{o:?}");
    assert!(entry.exists(), "stale entries aren't cleaned silently");
    assert!(!os::process_mentions(&mp));
    env.assert_check_clean(&img);

    // No entry at all.
    fs::remove_file(&entry).unwrap();
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(
        text(&o.stderr).contains("no chonkfs mount registered"),
        "{o:?}"
    );
}

/// `mount --rollback N` (plan D12): the image as it was N commits ago,
/// read-only, and the image's bytes never change.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn mount_rollback_serves_the_older_tree_read_only() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("rb");
    // One session per file, so root 1 is the image without `new.txt`.
    create_files_with(&img, &[("old.txt", b"old")]);
    create_files_with(&img, &[("new.txt", b"new")]);
    let before = fs::read(&img).unwrap();
    let mp = env.mountpoint();

    let o = env.mount_bg(&img, &mp, &["--rollback", "1"]);
    assert!(
        text(&o.stdout).contains("read-only view of the root 1 commit back"),
        "{o:?}"
    );
    assert_eq!(read_file(mp.join("old.txt")), b"old");
    let newer = mp.join("new.txt");
    let err = within("lookup", move || fs::metadata(newer)).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
    let target = mp.join("created.txt");
    let err = within("write", move || fs::write(target, b"no")).unwrap_err();
    os::assert_read_only_error(&err);

    let o = env.chonkfs(&[Path::new("status"), &mp]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(
        text(&o.stdout).contains(", read-only, rolled back 1, pid "),
        "{o:?}"
    );
    // The daemon counts the volume on its own thread, so the line shows up a
    // tick or two after the mount: root 1 holds `old.txt` (3 bytes) only.
    let mut counted = false;
    for _ in 0..20 {
        let o = env.chonkfs(&[Path::new("status"), &mp]);
        counted = text(&o.stdout).contains("contents  3 B in 1 file, image ");
        if counted {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(counted, "no totals line in `chonkfs status` within 10 s");

    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert_eq!(
        fs::read(&img).unwrap(),
        before,
        "a rolled-back mount changed the image"
    );
    env.assert_check_clean(&img);
    // The newest root is untouched by it: both files are still there.
    env.mount_bg(&img, &mp, &["--readonly"]);
    assert_eq!(read_file(mp.join("new.txt")), b"new");
    assert_eq!(env.eject(&mp).status.code(), Some(0));
}

/// `--rollback` and `--sync` contradict each other: refused while parsing,
/// before any process is started or mount point touched.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn mount_rollback_with_sync_exits_2_and_mounts_nothing() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("rbsync");
    create_files(&img, &["a.txt"]);
    let before = fs::read(&img).unwrap();
    let mp = env.mountpoint();
    let unique = os::mount_needle(&mp);
    let o = env.chonkfs(&[
        Path::new("mount"),
        Path::new("--rollback=1"),
        Path::new("--sync"),
        &img,
        &mp,
    ]);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    assert!(text(&o.stderr).contains("cannot be used with"), "{o:?}");
    assert!(text(&o.stdout).is_empty(), "{o:?}");
    assert!(!os::process_mentions(&mp), "no mount process may be left");
    assert!(!os::mount_table_mentions(&unique), "mounted anyway");
    assert!(env.registry_entries().is_empty());
    assert_eq!(fs::read(&img).unwrap(), before, "image untouched");
}

/// A small tree to copy in: `(relative path, content)`; text, duplicates,
/// a file of more than one squeeze unit and one of incompressible bytes.
fn small_tree() -> Vec<(String, Vec<u8>)> {
    let words = |seed: usize, len: usize| -> Vec<u8> {
        let w = [
            "chonk ", "squeeze ", "pack ", "volume ", "extent ", "commit ",
        ];
        (0..)
            .flat_map(|i: usize| w[(i * 7 + seed) % w.len()].bytes())
            .take(len)
            .collect()
    };
    let noise = |seed: u64, len: usize| -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    };
    vec![
        ("a.txt".into(), words(1, 20_000)),
        ("dup1.txt".into(), words(2, 30_000)),
        ("d/dup2.txt".into(), words(2, 30_000)),
        ("d/e/big.txt".into(), words(3, 1_500_000)),
        ("d/e/noise.bin".into(), noise(4, 70_000)),
    ]
}

fn copy_in(mp: &Path, tree: &[(String, Vec<u8>)]) {
    for (rel, data) in tree {
        let path = mp.join(rel);
        let dir = path.parent().unwrap().to_owned();
        within("mkdir -p", move || fs::create_dir_all(dir)).unwrap();
        write_file(path, data.clone());
    }
}

/// `chonkfs check`'s pack count (its `packed` line).
fn packs_of(env: &Env, img: &Path) -> u64 {
    let out = text(&env.check(img).stdout);
    out.lines()
        .find_map(|l| {
            l.strip_prefix("packed")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no packed line in check output: {out}"))
}

/// Polls the image's header sequence (read from the host file, never the
/// mount) until it passes `above`; false if it doesn't within `limit`.
fn sequence_passes(img: &Path, above: u64, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        // A torn read (a slot being rewritten) just means "look again".
        if try_commit_marker(img).is_some_and(|s| s > above) {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn background_squeeze_packs_an_idle_volume_and_keeps_every_byte() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("squeeze");
    let mp = env.mountpoint();
    // Commits: the copy's own (settle 200 ms; no interval commit during
    // it), then the squeeze pass's (2 s after the last request).
    env.mount_bg(
        &img,
        &mp,
        &[
            "--squeeze-idle-ms=2000",
            "--squeeze-cold-ms=0",
            "--settle-ms=200",
            "--commit-interval-ms=60000",
        ],
    );
    let tree = small_tree();
    copy_in(&mp, &tree);
    // Between the copy's commit and the earliest pass; no request from here.
    let copied = Instant::now();
    while copied.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(POLL);
    }
    let after_copy = commit_marker(&img);
    assert!(
        sequence_passes(&img, after_copy, Duration::from_secs(60)),
        "no squeeze commit within 60 s of idling (sequence stayed {after_copy})"
    );
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
    let packs = packs_of(&env, &img);
    assert!(packs > 0, "background squeeze made no pack");

    env.mount_bg(&img, &mp, &["--no-squeeze"]);
    for (rel, data) in &tree {
        assert!(
            read_file(mp.join(rel)) == *data,
            "{rel} differs after squeeze"
        );
    }
    assert_eq!(env.eject(&mp).status.code(), Some(0));
    env.assert_check_clean(&img);
    assert_eq!(packs_of(&env, &img), packs);
}

/// A1: does an idle FSKit mount get quiet enough for squeeze to start with
/// the default 30 s idle time? Mounts an image holding one file, touches
/// nothing for 60 s, and prints the requests macOS sent by op.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn an_untouched_mount_goes_idle_enough_for_background_squeeze() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("idle");
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 7) as u8 + b'a').collect();
    create_files_with(&img, &[("cold.txt", &data)]);
    let mp = env.mountpoint();
    let profile = env.dir().join("idle.profile");
    let profile_arg = format!("--profile={}", profile.display());
    env.mount_bg(&img, &mp, &["--squeeze-cold-ms=0", &profile_arg]);
    let mounted = Instant::now();
    let base = commit_marker(&img);
    let window = Duration::from_secs(60);
    let squeezed = sequence_passes(&img, base, window);
    let at = mounted.elapsed();
    while mounted.elapsed() < window {
        std::thread::sleep(POLL);
    }
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    // The daemon writes its profile after it closed the image, which is
    // when eject returns.
    let written = Instant::now();
    let report = loop {
        match fs::read_to_string(&profile) {
            Ok(r) if r.ends_with('\n') => break r,
            _ => {
                assert!(written.elapsed() < BOUND, "no profile written");
                std::thread::sleep(POLL);
            }
        }
    };
    let ops: Vec<&str> = report.lines().filter(|l| l.starts_with("fuse ")).collect();
    eprintln!(
        "A1: {} s untouched; squeeze commit {}; requests by op:\n{}",
        window.as_secs(),
        if squeezed {
            format!("{:.1} s after mounting", at.as_secs_f64())
        } else {
            "never".into()
        },
        ops.join("\n")
    );
    env.assert_check_clean(&img);
    assert!(
        squeezed && packs_of(&env, &img) > 0,
        "A1: squeeze never started on an untouched mount; requests: {ops:#?}"
    );
}

/// `chonkfs info` of a mounted image reads the daemon's status file: it says
/// where the image is mounted and, once the daemon has counted, shows the
/// contents line with its age. It never opens the image or the mount point.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn info_of_a_mounted_image_says_where_and_shows_the_counted_size() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.image("info");
    create_files_with(&img, &[("a.txt", b"abc"), ("b.txt", b"defgh")]);
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &["--readonly"]);

    let mut shown = String::new();
    let mut counted = false;
    for _ in 0..20 {
        let o = env.chonkfs(&[Path::new("info"), Path::new("--"), &img]);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        shown = text(&o.stdout);
        assert!(shown.contains("state     mounted at "), "{shown}");
        counted = shown.contains("contents  8 B in 2 files, image ") && shown.contains(" ago");
        if counted {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    assert!(counted, "no counted size line within 10 s:\n{shown}");
    assert!(
        !shown.contains("uuid"),
        "a mounted image isn't opened: {shown}"
    );

    assert_eq!(env.eject(&mp).status.code(), Some(0));
    // Unmounted again: read from the image.
    let o = env.chonkfs(&[Path::new("info"), Path::new("--"), &img]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let after = text(&o.stdout);
    assert!(after.contains("uuid      "), "{after}");
    assert!(
        after.contains("contents  8 B in 2 files, image "),
        "{after}"
    );
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn an_encrypted_image_mounts_with_its_key_and_the_serving_process_shows_none_of_it() {
    if !enabled() {
        return;
    }
    let env = Env::new();
    let img = env.dir().join("enc.chonk");
    let key = env.dir().join("enc.key");
    let o = env.chonkfs(&[
        Path::new("create"),
        Path::new("--encrypt"),
        Path::new("--new-key-file"),
        &key,
        &img,
    ]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    let out = text(&o.stdout);
    let code = out
        .lines()
        .skip_while(|l| !l.starts_with("recovery code, shown only now"))
        .nth(1)
        .unwrap()
        .trim()
        .to_owned();
    let secrets = secrets_of(&key, &code);
    let mp = env.mountpoint();

    // No key, or a wrong one: its own exit code, and nothing is started.
    let mount = |typed: Option<&str>, key_file: Option<&Path>| {
        let mut cmd = env.command();
        // The probe shows the instrument below sees a child's environment.
        cmd.env("CHONKFS_PROBE", "visible")
            .args(["-vvv", "mount"])
            .arg(&img)
            .arg(&mp);
        if let Some(path) = key_file {
            cmd.arg("--key-file").arg(path);
        }
        match typed {
            Some(typed) => run_input(cmd.arg("--recovery-code"), typed.as_bytes()),
            None => run_bounded(&mut cmd),
        }
    };
    let o = mount(None, None);
    assert_eq!(o.status.code(), Some(20), "{o:?}");
    let o = mount(Some("00000000"), None);
    assert_eq!(o.status.code(), Some(21), "{o:?}");
    assert!(env.registry_entries().is_empty());
    os::assert_unmounted(&mp);

    for (round, typed, key_file) in [
        (1, None, Some(key.as_path())),
        (2, Some(code.as_str()), None),
    ] {
        let o = mount(typed, key_file);
        assert_eq!(o.status.code(), Some(0), "{o:?}\nlog:\n{}", env.log("enc"));
        assert!(text(&o.stdout).starts_with("mounted "), "{o:?}");
        let name = format!("round{round}.bin");
        write_file(mp.join(&name), pattern(300_000, round));
        assert_eq!(read_file(mp.join(&name)), pattern(300_000, round));
        if round == 2 {
            assert_eq!(read_file(mp.join("round1.bin")), pattern(300_000, 1));
        }

        let entries = chonkfs_registry::entry::list_in(&env.registry_dir()).unwrap();
        let [(entry, _)] = entries.as_slice() else {
            panic!("one mount: {entries:?}");
        };
        let shown = os::shown_process(entry.pid);
        assert!(shown.contains("--unlock-stdin"), "{shown}");
        // only-on: macos, linux: Windows shows another process's arguments, not its environment
        #[cfg(unix)]
        assert!(shown.contains("CHONKFS_PROBE=visible"), "{shown}");
        assert_holds_no_secret("the serving process", shown.as_bytes(), &secrets);

        // What the mount has written about itself so far: the log, the
        // registry entry and the status file.
        let kept = [
            chonkfs_registry::entry::logs_dir_in(env.home()),
            env.registry_dir(),
        ];
        let mut read = 0;
        for dir in kept {
            for file in fs::read_dir(dir).unwrap() {
                let file = file.unwrap().path();
                // An empty file holds nothing, and Windows refuses to read
                // the entry's lock file while the daemon holds it.
                if fs::metadata(&file).unwrap().len() == 0 {
                    continue;
                }
                let bytes = fs::read(&file).unwrap();
                read += bytes.len();
                assert_holds_no_secret(&file.display().to_string(), &bytes, &secrets);
            }
        }
        assert!(read > 1000, "the log is in there: {read} B");

        let o = env.eject(&mp);
        assert_eq!(o.status.code(), Some(0), "{o:?}");
        os::assert_unmounted(&mp);
    }
    assert_holds_no_secret("the image", &fs::read(&img).unwrap(), &secrets);
    let o = env.chonkfs(&[Path::new("check"), Path::new("--key-file"), &key, &img]);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    assert!(
        text(&o.stdout).contains("state     closed cleanly"),
        "{o:?}"
    );
}

/// The key file's and the code's secrets, as text and as bytes.
fn secrets_of(key: &Path, code: &str) -> Vec<Vec<u8>> {
    use chonkfs_crypt::{KeyFile, RecoveryCode, Unlock};

    let line = fs::read_to_string(key).unwrap();
    let hex = line.split(':').nth(1).unwrap();
    assert_eq!(hex.len(), 64);
    let file = Unlock::KeyFile(KeyFile::read(key).unwrap());
    let typed = Unlock::RecoveryCode(RecoveryCode::parse(code.as_bytes()).unwrap());
    vec![
        hex.as_bytes().to_vec(),
        code.as_bytes().to_vec(),
        code.replace('-', "").into_bytes(),
        file.expose_secret().to_vec(),
        typed.expose_secret().to_vec(),
    ]
}

fn assert_holds_no_secret(what: &str, bytes: &[u8], secrets: &[Vec<u8>]) {
    for (i, secret) in secrets.iter().enumerate() {
        assert!(
            !bytes.windows(secret.len()).any(|w| w == secret),
            "{what} holds secret {i}"
        );
    }
}
