//! In-process mount tests: a real chonkfs image served by [`FuseBackend`] on
//! a thread of this test process, driven through `std::fs`.
//!
//! Gated: `#[ignore]` and `CHONKFS_MOUNT_TESTS=1`, run with
//! `--ignored --test-threads=1` (signal handling is process-wide).
//!
//! Safety rules (plan D21): mount points are unique temp dirs
//! (`$TMPDIR/chonkfs-t-<pid>-<n>`); unmounting is `/sbin/umount` with a
//! bounded wait, forced only while our daemon thread is verifiably alive;
//! nothing here kills a process, runs `diskutil` or lists the mount table.
//! The daemon is in-process, so a crash here would wedge its mount: the
//! guard unmounts on panic, and SIGTERM is raised only after checking that
//! chonkfs's handler (not the default, fatal one) is installed.

// macFUSE only; the errno and xattr constants below are Darwin's.
#![cfg(target_vendor = "apple")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chonkfs_core::{Owner, SystemClock, Volume, VolumeOptions, fsck};
use chonkfs_format::{CREATE_FEATURES, Settings};
use chonkfs_meta::Meta;
use chonkfs_mount_fuse::{FuseBackend, signal_handlers_active};
use chonkfs_store::{CreateOptions, FileBacking, OpenOptions, Store};
use chonkfs_vfs::{Filesystem, MountError, MountOptions, ServingBackend};
use rustix::fs::XattrFlags;
use rustix::io::Errno;
use rustix::process::{Signal, getpid, kill_process};
use tempfile::TempDir;

/// Longest wait for a mount to appear, an unmount to finish or a command.
const BOUND: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);
const MIB: usize = 1 << 20;

static NEXT_MOUNT: AtomicUsize = AtomicUsize::new(0);

fn enabled() -> bool {
    // Daemon logs (RUST_LOG=info shows FUSE init and unmounts).
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    if std::env::var("CHONKFS_MOUNT_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set CHONKFS_MOUNT_TESTS=1 to run mount tests");
        return false;
    }
    FuseBackend
        .check_available()
        .expect("CHONKFS_MOUNT_TESTS=1 needs a build with libfuse3");
    true
}

/// A fresh image with an empty file system, in its own temp dir.
struct Image {
    _dir: TempDir,
    path: PathBuf,
}

fn new_image() -> Image {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("smoke.chonk");
    let store = Store::create(
        FileBacking::create(&path).unwrap(),
        CreateOptions {
            settings: Settings::default(),
            features: CREATE_FEATURES,
            image_uuid: None,
        },
    )
    .unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    let owner = Owner {
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    };
    Volume::format(&meta, owner, &SystemClock).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    Image { _dir: dir, path }
}

fn open_volume(path: &Path) -> Volume {
    let (store, _) = Store::open(
        FileBacking::open(path, true).unwrap(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    Volume::open(
        meta,
        VolumeOptions {
            settle: Duration::from_millis(50),
            commit_interval: Duration::from_millis(200),
            ..VolumeOptions::default()
        },
    )
    .unwrap()
}

fn assert_fsck_clean(path: &Path) {
    let (store, _) = Store::open(
        FileBacking::open(path, false).unwrap(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    let report = fsck(&mut meta).unwrap();
    assert!(report.is_ok(), "fsck: {:?}", report.problems);
}

/// Runs a command with a bounded wait; panics (unwinding through the mount
/// guard) if it doesn't finish.
fn run_bounded(cmd: &mut Command) -> Output {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).map(|_| out)
    });
    let deadline = Instant::now() + BOUND;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "command {cmd:?} (pid {}) didn't finish within {BOUND:?}",
            child.id()
        );
        thread::sleep(POLL);
    };
    let mut stderr = Vec::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    Output {
        status,
        stdout: reader.join().unwrap().unwrap(),
        stderr,
    }
}

/// `/sbin/umount [-f] <mnt>`, bounded; whether it succeeded. Never panics
/// (used from `Drop`).
fn umount(mnt: &Path, force: bool) -> bool {
    let mut cmd = Command::new("/sbin/umount");
    if force {
        cmd.arg("-f");
    }
    let Ok(mut child) = cmd
        .arg(mnt)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + BOUND;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => {
                eprintln!(
                    "WEDGED? umount of {} (pid {}) didn't return; stop and report",
                    mnt.display(),
                    child.id()
                );
                return false;
            }
        }
    }
}

/// A volume mounted by an in-process daemon thread; unmounts on drop.
struct Mounted {
    mnt: PathBuf,
    daemon: Option<JoinHandle<Result<(), MountError>>>,
    volume: Option<Arc<Volume>>,
}

fn mount(image: &Image) -> Mounted {
    let n = NEXT_MOUNT.fetch_add(1, Ordering::Relaxed);
    let mnt = std::env::temp_dir().join(format!("chonkfs-t-{}-{n}", std::process::id()));
    fs::create_dir(&mnt).unwrap();
    let volume = Arc::new(open_volume(&image.path));
    let fs: Arc<dyn Filesystem> = volume.clone();
    let opts = MountOptions {
        mountpoint: mnt.clone(),
        volume_name: "chonkfs-smoke".into(),
        read_only: false,
        local: false,
        attr_timeout: Duration::from_secs(1),
        entry_timeout: Duration::from_secs(1),
    };
    let daemon = thread::spawn(move || FuseBackend.serve(fs, &opts));
    let mut m = Mounted {
        mnt,
        daemon: Some(daemon),
        volume: Some(volume),
    };
    m.wait_mounted();
    m
}

impl Mounted {
    fn path(&self, rel: &str) -> PathBuf {
        self.mnt.join(rel)
    }

    fn daemon_running(&self) -> bool {
        self.daemon.as_ref().is_some_and(|d| !d.is_finished())
    }

    /// Waits until the mount point is on another device than its parent.
    fn wait_mounted(&mut self) {
        let parent_dev = fs::metadata(self.mnt.parent().unwrap()).unwrap().dev();
        let deadline = Instant::now() + BOUND;
        loop {
            if !self.daemon_running() {
                let result = self.daemon.take().unwrap().join().unwrap();
                panic!("daemon ended before the mount appeared: {result:?}");
            }
            if fs::metadata(&self.mnt).is_ok_and(|m| m.dev() != parent_dev) {
                return;
            }
            assert!(Instant::now() < deadline, "mount didn't appear");
            thread::sleep(POLL);
        }
    }

    /// Waits for the daemon thread to return (after an unmount).
    fn wait_daemon(&mut self) -> Result<(), MountError> {
        let deadline = Instant::now() + BOUND;
        while self.daemon_running() {
            assert!(
                Instant::now() < deadline,
                "daemon still serving after unmount"
            );
            thread::sleep(POLL);
        }
        self.daemon.take().unwrap().join().unwrap()
    }

    /// Unmounts with `umount`, then closes the volume: the clean path.
    fn unmount_and_close(mut self) {
        assert!(umount(&self.mnt, false), "umount failed");
        self.daemon_returned_ok();
    }

    /// After the daemon was told to stop: it returns Ok, the volume closes.
    fn daemon_returned_ok(&mut self) {
        assert_eq!(self.wait_daemon(), Ok(()));
        assert!(!signal_handlers_active(), "signal handlers restored");
        let volume = Arc::try_unwrap(self.volume.take().unwrap()).expect("volume still shared");
        volume.close().unwrap();
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if self.daemon_running() {
            // Panic path: our daemon is alive (its thread hasn't returned),
            // so umount, and force only while that stays true.
            if !umount(&self.mnt, false) && self.daemon_running() {
                umount(&self.mnt, true);
            }
            let deadline = Instant::now() + BOUND;
            while self.daemon_running() && Instant::now() < deadline {
                thread::sleep(POLL);
            }
            if self.daemon_running() {
                eprintln!(
                    "WEDGED? daemon for {} still serving; stop and report",
                    self.mnt.display()
                );
                return;
            }
        }
        let _ = fs::remove_dir(&self.mnt);
    }
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

fn raise_sigterm() {
    // Without chonkfs's handler, SIGTERM would kill this process and leave
    // its mount wedged (P18).
    assert!(
        signal_handlers_active(),
        "chonkfs's SIGTERM handler isn't installed; refusing to raise SIGTERM"
    );
    kill_process(getpid(), Signal::TERM).unwrap();
}

/// The first mount of a session: mount, list, unmount, nothing else.
#[test]
#[ignore = "mounts a volume: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn a_minimal_mount_lists_and_unmounts() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let m = mount(&image);
    assert!(names(&m.mnt).is_empty());
    m.unmount_and_close();
    assert_fsck_clean(&image.path);
}

#[test]
#[ignore = "mounts a volume: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn files_directories_and_xattrs_round_trip() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let big = pattern(3 * MIB);

    let m = mount(&image);
    fs::write(m.path("hello.txt"), b"hello world").unwrap();
    assert_eq!(fs::read(m.path("hello.txt")).unwrap(), b"hello world");
    fs::create_dir(m.path("dir")).unwrap();
    fs::rename(m.path("hello.txt"), m.path("dir/greeting.txt")).unwrap();
    assert_eq!(names(&m.mnt), ["dir"]);
    assert_eq!(names(&m.path("dir")), ["greeting.txt"]);
    // Default images are case-insensitive.
    assert!(fs::metadata(m.path("DIR/Greeting.TXT")).is_ok());
    fs::write(m.path("big.bin"), &big).unwrap();
    fs::write(m.path("doomed.txt"), b"bye").unwrap();
    fs::remove_file(m.path("doomed.txt")).unwrap();

    let f = m.path("dir/greeting.txt");
    rustix::fs::setxattr(&f, "user.k", b"v", XattrFlags::empty()).unwrap();
    let mut buf = [0u8; 16];
    let n = rustix::fs::getxattr(&f, "user.k", &mut buf[..]).unwrap();
    assert_eq!(&buf[..n], b"v");
    let mut list = [0u8; 256];
    let n = rustix::fs::listxattr(&f, &mut list[..]).unwrap();
    assert!(list[..n].split(|b| *b == 0).any(|name| name == b"user.k"));
    // `xattr -d` removes (D18: it arrives as an empty, flag-less SETXATTR).
    let out = run_bounded(
        Command::new("/usr/bin/xattr")
            .arg("-d")
            .arg("user.k")
            .arg(&f),
    );
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(
        rustix::fs::getxattr(&f, "user.k", &mut buf[..]),
        Err(Errno::NOATTR)
    );
    // Removing a missing name succeeds (D18).
    rustix::fs::removexattr(&f, "user.missing").unwrap();
    // An empty, flag-less set on a missing name creates nothing (D18)...
    rustix::fs::setxattr(&f, "user.empty", b"", XattrFlags::empty()).unwrap();
    assert_eq!(
        rustix::fs::getxattr(&f, "user.empty", &mut buf[..]),
        Err(Errno::NOATTR)
    );
    // ...but an empty value with XATTR_CREATE is stored.
    rustix::fs::setxattr(&f, "user.empty", b"", XattrFlags::CREATE).unwrap();
    assert_eq!(rustix::fs::getxattr(&f, "user.empty", &mut buf[..]), Ok(0));
    m.unmount_and_close();
    assert_fsck_clean(&image.path);

    // A second mount reads through FUSE, not the first mount's page cache.
    let m = mount(&image);
    let mut file = File::open(m.path("big.bin")).unwrap();
    let mut first = vec![0u8; MIB];
    file.read_exact(&mut first).unwrap();
    assert!(first == big[..MIB], "1 MiB read differs");
    drop(file);
    let out = run_bounded(
        Command::new("/bin/dd")
            .arg(format!("if={}", m.path("big.bin").display()))
            .arg("bs=1m"),
    );
    assert!(out.status.success(), "dd: {:?}", out.stderr);
    assert!(out.stdout == big, "dd bs=1m read differs");
    assert_eq!(
        fs::read(m.path("DIR/greeting.txt")).unwrap(),
        b"hello world"
    );
    assert_eq!(names(&m.mnt), ["big.bin", "dir"]);
    fs::remove_file(m.path("dir/greeting.txt")).unwrap();
    fs::remove_dir(m.path("dir")).unwrap();
    assert_eq!(names(&m.mnt), ["big.bin"]);
    m.unmount_and_close();
    assert_fsck_clean(&image.path);
}

#[test]
#[ignore = "mounts a volume: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn sigterm_unmounts_an_idle_volume() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let mut m = mount(&image);
    fs::write(m.path("kept.txt"), b"kept").unwrap();
    raise_sigterm();
    m.daemon_returned_ok();
    drop(m);
    assert_fsck_clean(&image.path);

    let m = mount(&image);
    assert_eq!(fs::read(m.path("kept.txt")).unwrap(), b"kept");
    m.unmount_and_close();
}

#[test]
#[ignore = "mounts a volume: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn sigterm_with_an_open_file_forces_the_unmount() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let mut m = mount(&image);
    let mut held = File::create(m.path("open.txt")).unwrap();
    held.write_all(b"still open").unwrap();
    fs::write(m.path("unlinked-open.txt"), b"x").unwrap();
    let held_unlinked = File::open(m.path("unlinked-open.txt")).unwrap();
    fs::remove_file(m.path("unlinked-open.txt")).unwrap();
    raise_sigterm();
    // `umount` is busy, so the watcher forces it; FSKit sends no RELEASE.
    m.daemon_returned_ok();
    drop(held);
    drop(held_unlinked);
    drop(m);
    assert_fsck_clean(&image.path);

    let m = mount(&image);
    assert_eq!(fs::read(m.path("open.txt")).unwrap(), b"still open");
    assert_eq!(names(&m.mnt), ["open.txt"]);
    m.unmount_and_close();
}
