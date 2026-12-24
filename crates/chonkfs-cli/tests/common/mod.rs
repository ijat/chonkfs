//! Harness for tests that mount real volumes through the `chonkfs` binary.
//!
//! Safety rules (plan D21): mount points are unique temp dirs
//! (`$TMPDIR/chonkfs-t-<pid>-<n>`, plus one `/Volumes/<stem>` case), on
//! Windows a free drive letter from `Z:` down; every command and every
//! file-system access that could reach a mount runs with a bounded wait;
//! cleanup is `chonkfs eject` (which unmounts only a verifiably live daemon)
//! with `--force` as the fallback. Nothing here kills a serving process, runs
//! `diskutil` or lists the mount table. Each [`Env`] has its own `HOME` (on
//! Windows `LOCALAPPDATA`), so registry entries and logs stay inside the
//! test's temp dir.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code)]

pub mod os;

use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_format::{HEADER_SIZE, Header};
use tempfile::TempDir;

/// Longest wait for a command, a file-system call or a process exit.
pub const BOUND: Duration = Duration::from_secs(20);
pub const POLL: Duration = Duration::from_millis(50);

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Whether mount tests are enabled (`CHONKFS_MOUNT_TESTS=1`); with the
/// variable set, a build without FUSE support is a failure, not a skip.
pub fn enabled() -> bool {
    if std::env::var("CHONKFS_MOUNT_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set CHONKFS_MOUNT_TESTS=1 to run mount tests");
        return false;
    }
    os::mount_layer().expect("CHONKFS_MOUNT_TESTS=1 needs a build with a mount layer (libfuse3)");
    true
}

/// A unique name for this process: `chonkfs-t-<pid>-<n>`.
pub fn unique_name() -> String {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("chonkfs-t-{}-{n}", std::process::id())
}

/// Runs `f` on its own thread and panics if it doesn't finish within
/// [`BOUND`]: a file-system call into a mount whose daemon died can block
/// forever (plan F-R8), and the test must report that instead of hanging.
pub fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    match try_within(f) {
        Some(v) => v,
        None => panic!("WEDGED? {what} didn't return within {BOUND:?}; stop and report"),
    }
}

/// Runs `f` on its own thread with a bounded wait of `limit`, for a whole
/// test body made of many file-system calls: a panic inside `f` is re-raised
/// as itself (so its assertion message survives); no result within `limit`
/// means a call is stuck, which is reported as such and never waited on.
pub fn guarded<T: Send + 'static>(
    what: &str,
    limit: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> T {
    let handle = thread::spawn(f);
    let deadline = Instant::now() + limit;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            panic!("WEDGED? {what} didn't finish within {limit:?}; stop and report");
        }
        thread::sleep(POLL);
    }
    match handle.join() {
        Ok(v) => v,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// [`within`] without the panic (for `Drop`): `None` on timeout.
pub fn try_within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(BOUND).ok()
}

/// Waits (bounded, polling) for a child to exit.
pub fn wait_child(child: &mut Child) -> Option<ExitStatus> {
    wait_child_for(child, BOUND)
}

/// [`wait_child`] with a caller-chosen bound.
pub fn wait_child_for(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            _ => return None,
        }
    }
}

/// Runs a command to completion with a bounded wait ([`BOUND`]).
pub fn run_bounded(cmd: &mut Command) -> Output {
    run_for(cmd, BOUND)
}

/// Runs a command to completion, waiting at most `limit`; on timeout this
/// panics and leaves the process alone (it may be stuck in the kernel on a
/// wedged mount, where a kill can't help and must not be attempted blindly).
pub fn run_for(cmd: &mut Command, limit: Duration) -> Output {
    run_with(cmd, None, limit)
}

/// [`run_bounded`] with `input` as the command's standard input.
pub fn run_input(cmd: &mut Command, input: &[u8]) -> Output {
    run_with(cmd, Some(input), BOUND)
}

fn run_with(cmd: &mut Command, input: Option<&[u8]>, limit: Duration) -> Output {
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        // A command that ends without reading it is for the test to see.
        let _ = std::io::Write::write_all(&mut pipe, input);
    }
    let out = drain(child.stdout.take().unwrap());
    let err = drain(child.stderr.take().unwrap());
    let Some(status) = wait_child_for(&mut child, limit) else {
        panic!(
            "command {cmd:?} (pid {}) didn't finish within {limit:?}",
            child.id()
        );
    };
    // The pipes end when every holder of their write ends is gone. A command
    // that started a daemon (a background mount) must not leave it holding
    // them: its caller would wait for the daemon's end, not the command's.
    // Bounded, so such a leak is a failure and not a hang.
    let (out, err) = (finished(out, cmd, limit), finished(err, cmd, limit));
    Output {
        status,
        stdout: out,
        stderr: err,
    }
}

/// The bytes a [`drain`] thread read, once its pipe ended: panics if a process
/// the command started still holds the pipe `limit` after the command exited.
fn finished(reader: thread::JoinHandle<Vec<u8>>, cmd: &Command, limit: Duration) -> Vec<u8> {
    let deadline = Instant::now() + limit;
    while !reader.is_finished() {
        assert!(
            Instant::now() < deadline,
            "command {cmd:?} exited, but a process it started still holds its output pipe \
             open ({limit:?} later): its caller would hang until that process ends"
        );
        thread::sleep(POLL);
    }
    reader.join().unwrap()
}

fn drain(mut r: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut v = Vec::new();
        let _ = r.read_to_end(&mut v);
        v
    })
}

/// Runs a Python 3 snippet (`python -I -c`, arguments as `sys.argv[1..]`)
/// with a bounded wait. Used for the few syscalls Rust's std and `rustix`
/// reach only through `unsafe` (mmap, `renamex_np`, `getattrlist`), which the
/// workspace forbids.
pub fn python(script: &str, args: &[&std::ffi::OsStr]) -> Output {
    run_bounded(
        Command::new(os::PYTHON)
            .arg("-I")
            .arg("-c")
            .arg(script)
            .args(args),
    )
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Highest commit sequence among the image's two start header slots, read
/// raw without taking the image lock (the daemon holds it).
pub fn header_sequence(image: &Path) -> u64 {
    try_header_sequence(image).expect("no valid header slot")
}

/// [`header_sequence`], or `None` if neither slot decodes (both torn by
/// writes racing the read; read again).
pub fn try_header_sequence(image: &Path) -> Option<u64> {
    let bytes = fs::read(image).ok()?;
    [0, HEADER_SIZE]
        .iter()
        .filter_map(|&at| bytes.get(at..at + HEADER_SIZE))
        .filter_map(|slot| Header::decode(slot).ok())
        .map(|h| h.sequence)
        .max()
}

/// A number that never goes down and goes up when the image is committed,
/// read without taking the image lock (the daemon holds it): the commit
/// sequence of the newest start header on macOS and Linux, the image's
/// last-write time on Windows (see [`os::try_commit_marker`]).
pub fn commit_marker(image: &Path) -> u64 {
    try_commit_marker(image).expect("no commit marker")
}

/// [`commit_marker`], or `None` if it can't be read just now (a header slot
/// torn by a write racing the read: read again).
pub fn try_commit_marker(image: &Path) -> Option<u64> {
    os::try_commit_marker(image)
}

/// The parked `volume` repros: one file per redb finding, never replayed
/// in-process (a repro may hang or abort the process that opens it).
pub fn parked_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../chonkfs-fuzz/parked/volume")
}

/// One test's world: its own `HOME`, images and mount points. Dropping it
/// ejects everything it mounted.
pub struct Env {
    dir: TempDir,
    home: PathBuf,
    mountpoints: RefCell<Vec<PathBuf>>,
    children: RefCell<Vec<Child>>,
}

impl Env {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        Self {
            dir,
            home,
            mountpoints: RefCell::new(Vec::new()),
            children: RefCell::new(Vec::new()),
        }
    }

    /// The env's `HOME` (and, on Windows, `LOCALAPPDATA`): the root the
    /// registry and the logs live under.
    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn registry_dir(&self) -> PathBuf {
        chonkfs_registry::entry::dir_in(&self.home)
    }

    pub fn registry_entries(&self) -> Vec<PathBuf> {
        match fs::read_dir(self.registry_dir()) {
            Ok(rd) => rd
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|e| e == "mount"))
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn log(&self, stem: &str) -> String {
        fs::read_to_string(
            chonkfs_registry::entry::logs_dir_in(&self.home).join(format!("{stem}.log")),
        )
        .unwrap_or_default()
    }

    /// The binary with this env's `HOME` and `LOCALAPPDATA` (Windows keeps its
    /// registry under the latter). Its saved keys go to a folder of this env,
    /// never to the computer's store (debug builds).
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_chonkfs"));
        // `XDG_STATE_HOME` would move the registry out of the temp HOME on Linux.
        cmd.env("HOME", &self.home)
            .env("LOCALAPPDATA", &self.home)
            .env("CHONKFS_TEST_KEYSTORE", self.dir().join("keystore"))
            .env_remove("CHONKFS_LOG")
            .env_remove("XDG_STATE_HOME");
        cmd
    }

    pub fn chonkfs<S: AsRef<std::ffi::OsStr>>(&self, args: &[S]) -> Output {
        run_bounded(self.command().args(args))
    }

    /// [`chonkfs`](Self::chonkfs) with a longer bound, for volumes holding
    /// gigabytes (the closing commit and the checks take a while).
    pub fn chonkfs_for<S: AsRef<std::ffi::OsStr>>(&self, args: &[S], limit: Duration) -> Output {
        run_for(self.command().args(args), limit)
    }

    /// A new image `<stem>.chonk` in the temp dir.
    pub fn image(&self, stem: &str) -> PathBuf {
        self.image_with(stem, &[])
    }

    /// [`image`](Self::image) with extra `chonkfs create` options.
    pub fn image_with(&self, stem: &str, extra: &[&str]) -> PathBuf {
        let path = self.dir.path().join(format!("{stem}.chonk"));
        let mut args: Vec<&std::ffi::OsStr> = vec!["create".as_ref(), path.as_ref()];
        args.extend(extra.iter().map(std::ffi::OsStr::new));
        let o = self.chonkfs(&args);
        assert!(o.status.success(), "create: {o:?}");
        path
    }

    /// The parked redb repro `volume/<name>` (see `chonkfs-fuzz/parked/`)
    /// sealed into an image in the temp dir; its bytes are returned too.
    /// The repro is never opened in this process.
    pub fn parked_image(&self, name: &str) -> (PathBuf, Vec<u8>) {
        let repro = parked_dir().join(name);
        let data = fs::read(&repro).unwrap_or_else(|e| panic!("{}: {e}", repro.display()));
        let [flags, features, logical @ ..] = data.as_slice() else {
            panic!("{name}: shorter than its two header bytes");
        };
        let bytes = chonkfs_fuzz::targets::seal_volume_image(*flags, *features, logical)
            .unwrap_or_else(|| panic!("{name}: could not be sealed into an image"));
        let img = self.dir.path().join(format!("{name}.chonk"));
        fs::write(&img, &bytes).unwrap();
        (img, bytes)
    }

    /// The env's scratch directory (images, clones, helper output).
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// A new, unique, empty mount point: a directory under `$TMPDIR`, on
    /// Windows a free drive letter (`Z:\`, from `Z:` down).
    pub fn mountpoint(&self) -> PathBuf {
        let mp = os::new_mountpoint(&self.mountpoints.borrow());
        self.track(&mp);
        mp
    }

    /// Remembers a mount point so drop ejects it.
    pub fn track(&self, mp: &Path) {
        self.mountpoints.borrow_mut().push(mp.to_owned());
    }

    /// `chonkfs mount <image> <mp> [extra…]` in the background; asserts
    /// success.
    pub fn mount_bg(&self, image: &Path, mp: &Path, extra: &[&str]) -> Output {
        let mut args: Vec<&std::ffi::OsStr> = vec!["mount".as_ref(), image.as_ref(), mp.as_ref()];
        args.extend(extra.iter().map(std::ffi::OsStr::new));
        let o = self.chonkfs(&args);
        assert_eq!(
            o.status.code(),
            Some(0),
            "mount failed: {o:?}\nlog:\n{}",
            self.log(&stem(image))
        );
        assert!(text(&o.stdout).starts_with("mounted "), "{o:?}");
        o
    }

    /// `chonkfs mount --foreground <image> <mp>`; returns its pid and the
    /// first line it printed, once it printed `mounted …` (panics if it
    /// doesn't within [`BOUND`]). The env keeps the child; see
    /// [`wait_exit`](Self::wait_exit).
    pub fn mount_fg(&self, image: &Path, mp: &Path) -> (u32, String) {
        let mut child = self
            .command()
            .args([Path::new("mount"), Path::new("--foreground"), image, mp])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        // Unread, the stderr pipe could fill up and block the daemon's logging.
        let _stderr = drain(child.stderr.take().unwrap());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send(line);
        });
        let first_line = rx.recv_timeout(BOUND).unwrap_or_default();
        let pid = child.id();
        self.children.borrow_mut().push(child);
        assert!(
            first_line.starts_with("mounted "),
            "foreground mount (pid {pid}) printed {first_line:?}"
        );
        (pid, first_line.trim_end().to_owned())
    }

    /// Waits (bounded) for a foreground child to exit.
    pub fn wait_exit(&self, pid: u32) -> ExitStatus {
        let mut children = self.children.borrow_mut();
        let i = children.iter().position(|c| c.id() == pid).unwrap();
        let status = wait_child(&mut children[i])
            .unwrap_or_else(|| panic!("foreground daemon pid {pid} didn't exit within {BOUND:?}"));
        // Reaped by `wait_child` above.
        #[allow(clippy::zombie_processes)]
        children.remove(i);
        status
    }

    pub fn eject(&self, target: &Path) -> Output {
        self.chonkfs(&[Path::new("eject"), target])
    }

    pub fn check(&self, image: &Path) -> Output {
        self.chonkfs(&[Path::new("check"), image])
    }

    pub fn assert_check_clean(&self, image: &Path) {
        let o = self.check(image);
        let out = text(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "check: {out}{}", text(&o.stderr));
        assert!(out.contains("state     closed cleanly"), "{out}");
        assert!(out.ends_with("OK\n"), "{out}");
    }
}

pub fn stem(image: &Path) -> String {
    image.file_stem().unwrap().to_string_lossy().into_owned()
}

impl Drop for Env {
    fn drop(&mut self) {
        let mut left: Vec<String> = Vec::new();
        for mp in self.mountpoints.borrow().iter() {
            left.extend(os::release_mount(self, mp));
        }
        for child in self.children.borrow_mut().iter_mut() {
            if wait_child(child).is_none() {
                eprintln!(
                    "WEDGED? foreground daemon pid {} still running after eject; stop and report",
                    child.id()
                );
                left.push(format!("foreground daemon pid {}", child.id()));
            }
        }
        if thread::panicking() {
            for entry in fs::read_dir(chonkfs_registry::entry::logs_dir_in(&self.home))
                .into_iter()
                .flatten()
                .flatten()
            {
                eprintln!(
                    "--- {}\n{}",
                    entry.path().display(),
                    fs::read_to_string(entry.path()).unwrap_or_default()
                );
            }
        }
        for mp in self.mountpoints.borrow().iter() {
            if mp.starts_with(std::env::temp_dir()) {
                let mp = mp.clone();
                let _ = try_within(move || fs::remove_dir(mp));
            }
        }
        // A test that leaves a mount or a daemon behind fails, naming it
        // (never while another panic is unwinding: that would abort).
        if !left.is_empty() {
            if thread::panicking() {
                eprintln!("left behind by the test, stop and report: {left:?}");
            } else {
                panic!("left behind by the test, stop and report: {left:?}");
            }
        }
    }
}
