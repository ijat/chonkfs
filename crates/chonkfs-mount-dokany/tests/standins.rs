//! M6 step 3, the hard stop: the r6 spike's stand-ins and the security probes, run against the
//! product adapter (`DokanyBackend`) with a real chonkfs image mounted in-process on a free
//! drive letter.
//!
//! Stand-ins (the roadmap's step-0 acceptance, `spikes/r6-dokany/README.md`):
//! - (a) `winfsp-tests --external --resilient`, one process per test, the root emptied before
//!   each, each bounded; every name in `winfsp-tests-pass.txt` (the 41 r6 Dokany passes) must pass.
//! - (b) `fsx.exe`: four seeds of 10,000 operations and `-N 5000 test xxxxxx`. The stream
//!   invocation (`-f foo`) is left out: streams are not supported.
//! - (c) C7's P4 loop: a 1 MiB file rewritten in place with 64 KiB writes for 45 s, no flush; the
//!   image stays at or under 14,680,064 B.
//!
//! After each run the image is closed and `chonkfs check` (the CLI of this tree) must exit 0.
//!
//! Probes: a decoy `dokan2.dll` beside the exe, in the current directory and on `PATH` is not
//! loaded; the requester check lets the user and LocalSystem read the volume and keeps
//! LocalService out.
//!
//! Gated like the smoke tests: `#[ignore]` and `CHONKFS_MOUNT_TESTS=1`, `--ignored
//! --test-threads=1`. The tools come from `CHONKFS_WINFSP_TESTS` (winfsp-tests-x64.exe) and
//! `CHONKFS_FSX` (fsx.exe); `CHONKFS_CLI` names `chonkfs.exe` (default
//! `<workspace>/target/debug/chonkfs.exe`); `CHONKFS_ROUND` numbers the round (default 1, it
//! seeds fsx); `CHONKFS_KEEP_IMAGES=<dir>` copies each closed image there. Every command that
//! touches the mount is bounded and a command that outlives its bound is left alone, never killed
//! (a process stuck on a mount ignores signals, and a process that serves one is never killed).
//! No `mountvol`, `format`, `diskpart`, `fsutil` or `chkdsk` is ever run on a mount.

// only-on: windows: Dokany
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chonkfs_core::{Owner, SystemClock, Volume, VolumeOptions, fsck};
use chonkfs_format::{CREATE_FEATURES, Settings};
use chonkfs_meta::Meta;
use chonkfs_mount_dokany::DokanyBackend;
use chonkfs_store::{CreateOptions, FileBacking, OpenOptions, Store};
use chonkfs_vfs::{
    Attr, Ctx, DirEntry, Entry, Fh, FileKind, Filesystem, FsProperties, Ino, MountError,
    MountOptions, OpenFlags, RenameFlags, Result, ServingBackend, SetAttr, StatFs, XattrMode,
};
use chonkfs_win32::drive_letter_in_use;
use tempfile::TempDir;

/// Longest wait for a mount to appear, a stop to finish or a letter to be released.
const BOUND: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(50);
const MIB: usize = 1 << 20;
/// One winfsp-tests process.
const PER_TEST_BOUND: Duration = Duration::from_secs(120);
/// One fsx.exe run.
const FSX_BOUND: Duration = Duration::from_secs(600);
/// The P4 loop's length.
const P4_SECONDS: u64 = 45;
/// C7's image limit for L = 1 MiB.
const C7_LIMIT: u64 = 14_680_064;
/// What empties a mount's root between two winfsp-tests runs (r6's `clean.cmd`): a test that
/// aborts leaves files behind and the tests assume an empty root. Prints what is left.
const CLEAN_CMD: &str = "@echo off\r\n\
    del /f /q /a %1\\* >nul 2>&1\r\n\
    for /d %%d in (%1\\*) do rd /s /q \"%%d\" >nul 2>&1\r\n\
    dir /b /a %1\\ 2>nul\r\n\
    exit /b 0\r\n";
/// The names r6's Dokany rounds passed.
const PASS_LIST: &str = include_str!("winfsp-tests-pass.txt");

fn enabled() -> bool {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    if std::env::var("CHONKFS_MOUNT_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set CHONKFS_MOUNT_TESTS=1 to run mount tests");
        return false;
    }
    DokanyBackend
        .check_available()
        .expect("CHONKFS_MOUNT_TESTS=1 needs a build with Dokany and Dokany 2.x installed");
    true
}

fn tool(var: &str) -> PathBuf {
    let p = PathBuf::from(
        std::env::var_os(var).unwrap_or_else(|| panic!("CHONKFS_MOUNT_TESTS=1 needs {var}")),
    );
    assert!(p.is_file(), "{var}={} is not a file", p.display());
    p
}

fn round() -> u32 {
    std::env::var("CHONKFS_ROUND")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(1)
}

/// The highest free letter from Z down to D.
fn free_letter() -> u8 {
    (b'D'..=b'Z')
        .rev()
        .find(|&l| !drive_letter_in_use(l))
        .expect("no free drive letter")
}

/// A fresh image with an empty file system, in its own temp dir.
struct Image {
    _dir: TempDir,
    path: PathBuf,
}

fn new_image() -> Image {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("standin.chonk");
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
    // No per-user ownership on Windows (D89).
    Volume::format(&meta, Owner { uid: 0, gid: 0 }, &SystemClock).unwrap();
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

/// Forwards every call and keeps the books the adapter must balance: lookup references
/// (`lookup` and every call that returns an entry, minus `forget` counts), open handles
/// (`open`, `create`, `opendir` minus `release`, `releasedir`), and `init`/`destroy` calls,
/// with what was still held when `destroy` came. (Same as the smoke test's: the step's commit
/// adds only the two stand-in files, so the harness is repeated, not shared.)
struct Counting {
    inner: Arc<dyn Filesystem>,
    refs: AtomicI64,
    opens: AtomicI64,
    inits: AtomicUsize,
    destroys: AtomicUsize,
    refs_at_destroy: AtomicI64,
    opens_at_destroy: AtomicI64,
}

impl Counting {
    fn new(inner: Arc<dyn Filesystem>) -> Self {
        Self {
            inner,
            refs: AtomicI64::new(0),
            opens: AtomicI64::new(0),
            inits: AtomicUsize::new(0),
            destroys: AtomicUsize::new(0),
            refs_at_destroy: AtomicI64::new(i64::MIN),
            opens_at_destroy: AtomicI64::new(i64::MIN),
        }
    }

    fn entry(&self, r: Result<Entry>) -> Result<Entry> {
        if r.is_ok() {
            self.refs.fetch_add(1, SeqCst);
        }
        r
    }

    fn opened(&self, r: Result<Fh>) -> Result<Fh> {
        if r.is_ok() {
            self.opens.fetch_add(1, SeqCst);
        }
        r
    }

    /// `init` and `destroy` once each, and nothing held when `destroy` came.
    fn assert_balanced(&self) {
        assert_eq!(self.inits.load(SeqCst), 1, "init calls");
        assert_eq!(self.destroys.load(SeqCst), 1, "destroy calls");
        assert_eq!(
            self.refs_at_destroy.load(SeqCst),
            0,
            "lookup references held at destroy"
        );
        assert_eq!(
            self.opens_at_destroy.load(SeqCst),
            0,
            "open handles at destroy"
        );
    }
}

impl Filesystem for Counting {
    fn properties(&self) -> FsProperties {
        self.inner.properties()
    }
    fn init(&self) -> Result<()> {
        self.inits.fetch_add(1, SeqCst);
        self.inner.init()
    }
    fn destroy(&self) {
        self.refs_at_destroy.store(self.refs.load(SeqCst), SeqCst);
        self.opens_at_destroy.store(self.opens.load(SeqCst), SeqCst);
        self.destroys.fetch_add(1, SeqCst);
        self.inner.destroy();
    }
    fn statfs(&self) -> Result<StatFs> {
        self.inner.statfs()
    }
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Entry> {
        self.entry(self.inner.lookup(parent, name))
    }
    fn forget(&self, ino: Ino, count: u64) {
        self.refs
            .fetch_sub(i64::try_from(count).unwrap_or(i64::MAX), SeqCst);
        self.inner.forget(ino, count);
    }
    fn getattr(&self, ino: Ino, fh: Option<Fh>) -> Result<Attr> {
        self.inner.getattr(ino, fh)
    }
    fn setattr(&self, ctx: &Ctx, ino: Ino, fh: Option<Fh>, set: &SetAttr) -> Result<Attr> {
        self.inner.setattr(ctx, ino, fh, set)
    }
    fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        self.inner.readlink(ino)
    }
    fn mknod(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        kind: FileKind,
        perm: u16,
        rdev: u64,
    ) -> Result<Entry> {
        self.entry(self.inner.mknod(ctx, parent, name, kind, perm, rdev))
    }
    fn mkdir(&self, ctx: &Ctx, parent: Ino, name: &[u8], perm: u16) -> Result<Entry> {
        self.entry(self.inner.mkdir(ctx, parent, name, perm))
    }
    fn symlink(&self, ctx: &Ctx, parent: Ino, name: &[u8], target: &[u8]) -> Result<Entry> {
        self.entry(self.inner.symlink(ctx, parent, name, target))
    }
    fn link(&self, ctx: &Ctx, ino: Ino, new_parent: Ino, new_name: &[u8]) -> Result<Entry> {
        self.entry(self.inner.link(ctx, ino, new_parent, new_name))
    }
    fn unlink(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.inner.unlink(ctx, parent, name)
    }
    fn rmdir(&self, ctx: &Ctx, parent: Ino, name: &[u8]) -> Result<()> {
        self.inner.rmdir(ctx, parent, name)
    }
    fn rename(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        flags: RenameFlags,
    ) -> Result<()> {
        self.inner
            .rename(ctx, parent, name, new_parent, new_name, flags)
    }
    fn open(&self, ctx: &Ctx, ino: Ino, flags: OpenFlags) -> Result<Fh> {
        self.opened(self.inner.open(ctx, ino, flags))
    }
    fn create(
        &self,
        ctx: &Ctx,
        parent: Ino,
        name: &[u8],
        perm: u16,
        flags: OpenFlags,
        exclusive: bool,
    ) -> Result<(Entry, Fh)> {
        let r = self.inner.create(ctx, parent, name, perm, flags, exclusive);
        if r.is_ok() {
            self.refs.fetch_add(1, SeqCst);
            self.opens.fetch_add(1, SeqCst);
        }
        r
    }
    fn read(&self, ino: Ino, fh: Option<Fh>, offset: u64, size: u32) -> Result<Vec<u8>> {
        self.inner.read(ino, fh, offset, size)
    }
    fn write(&self, ino: Ino, fh: Option<Fh>, offset: u64, data: &[u8]) -> Result<u32> {
        self.inner.write(ino, fh, offset, data)
    }
    fn flush(&self, ino: Ino, fh: Option<Fh>) -> Result<()> {
        self.inner.flush(ino, fh)
    }
    fn release(&self, ino: Ino, fh: Fh) {
        self.opens.fetch_sub(1, SeqCst);
        self.inner.release(ino, fh);
    }
    fn fsync(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()> {
        self.inner.fsync(ino, fh, datasync)
    }
    fn opendir(&self, ctx: &Ctx, ino: Ino) -> Result<Fh> {
        self.opened(self.inner.opendir(ctx, ino))
    }
    fn readdir(
        &self,
        ino: Ino,
        fh: Option<Fh>,
        offset: u64,
        sink: &mut dyn FnMut(&DirEntry) -> bool,
    ) -> Result<()> {
        self.inner.readdir(ino, fh, offset, sink)
    }
    fn releasedir(&self, ino: Ino, fh: Fh) {
        self.opens.fetch_sub(1, SeqCst);
        self.inner.releasedir(ino, fh);
    }
    fn fsyncdir(&self, ino: Ino, fh: Option<Fh>, datasync: bool) -> Result<()> {
        self.inner.fsyncdir(ino, fh, datasync)
    }
    fn setxattr(
        &self,
        ctx: &Ctx,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        mode: XattrMode,
    ) -> Result<()> {
        self.inner.setxattr(ctx, ino, name, value, mode)
    }
    fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        self.inner.getxattr(ino, name)
    }
    fn listxattr(&self, ino: Ino) -> Result<Vec<Vec<u8>>> {
        self.inner.listxattr(ino)
    }
    fn removexattr(&self, ctx: &Ctx, ino: Ino, name: &[u8]) -> Result<()> {
        self.inner.removexattr(ctx, ino, name)
    }
    fn access(&self, ctx: &Ctx, ino: Ino, mask: u32) -> Result<()> {
        self.inner.access(ctx, ino, mask)
    }
}

/// A volume served by an in-process daemon thread on a drive letter.
struct Mounted {
    letter: u8,
    root: PathBuf,
    volume: Option<Arc<Volume>>,
    counting: Arc<Counting>,
    done: mpsc::Receiver<std::result::Result<(), MountError>>,
    daemon: Option<JoinHandle<()>>,
    result: Option<std::result::Result<(), MountError>>,
}

fn mount(image: &Image) -> Mounted {
    let letter = free_letter();
    let volume = Arc::new(open_volume(&image.path));
    let counting = Arc::new(Counting::new(volume.clone()));
    let fs: Arc<dyn Filesystem> = counting.clone();
    let opts = MountOptions {
        mountpoint: format!("{}:", char::from(letter)).into(),
        volume_name: "chonkfs-standin".into(),
        read_only: false,
        attr_timeout: Duration::from_secs(1),
        entry_timeout: Duration::from_secs(1),
    };
    let (tx, done) = mpsc::channel();
    let daemon = thread::spawn(move || {
        let _ = tx.send(DokanyBackend.serve(fs, &opts));
    });
    let mut m = Mounted {
        letter,
        root: PathBuf::from(format!("{}:\\", char::from(letter))),
        volume: Some(volume),
        counting,
        done,
        daemon: Some(daemon),
        result: None,
    };
    let deadline = Instant::now() + BOUND;
    loop {
        if let Ok(r) = m.done.try_recv() {
            m.result = Some(r.clone());
            panic!("serve returned before the volume appeared: {r:?}");
        }
        // The letter first (no file-system call), then the root through the live daemon.
        if drive_letter_in_use(letter) && fs::metadata(&m.root).is_ok_and(|md| md.is_dir()) {
            return m;
        }
        assert!(
            Instant::now() < deadline,
            "{}: did not appear within {BOUND:?}",
            char::from(letter)
        );
        thread::sleep(POLL);
    }
}

impl Mounted {
    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// The mount point as Windows tools take it: `X:`.
    fn drive(&self) -> String {
        format!("{}:", char::from(self.letter))
    }

    /// Dokany's 60 s request `Timeout` (D12) unmounts a volume whose request outlives it; the
    /// daemon would then have returned by itself. Still serving here means it never fired.
    fn assert_still_serving(&self) {
        assert!(
            matches!(self.done.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "serve returned before the stop: the volume was removed or its request Timeout fired"
        );
    }

    /// Waits for `serve` to return, bounded.
    fn wait_daemon(&mut self) -> std::result::Result<(), MountError> {
        if let Some(r) = &self.result {
            return r.clone();
        }
        let r = self
            .done
            .recv_timeout(BOUND)
            .unwrap_or_else(|_| panic!("serve did not return within {BOUND:?} of the stop"));
        self.daemon.take().unwrap().join().unwrap();
        self.result = Some(r.clone());
        r
    }

    /// After a stop: `serve` returned Ok, the letter is free, the books balance, the volume
    /// closes and the image is clean.
    fn assert_clean_end(mut self, image: &Image) {
        assert_eq!(self.wait_daemon(), Ok(()));
        let deadline = Instant::now() + BOUND;
        while drive_letter_in_use(self.letter) {
            assert!(
                Instant::now() < deadline,
                "{}: still in use after serve returned",
                char::from(self.letter)
            );
            thread::sleep(POLL);
        }
        self.counting.assert_balanced();
        let volume = self.volume.take().unwrap();
        drop(self);
        let Ok(volume) = Arc::try_unwrap(volume) else {
            panic!("volume still shared");
        };
        volume.close().unwrap();
        assert_fsck_clean(&image.path);
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if self.result.is_some() || self.daemon.is_none() {
            return;
        }
        // Panic path: ask our own daemon to stop, then Dokany, each bounded; never a kill.
        if !DokanyBackend.request_unmount() {
            let _ = DokanyBackend.unmount(&self.root, false);
        }
        match self.done.recv_timeout(BOUND) {
            Ok(r) => self.result = Some(r),
            Err(_) => eprintln!(
                "STUCK? the daemon for {}: did not return; stop and report",
                char::from(self.letter)
            ),
        }
    }
}

// ---- bounded commands ----

/// How a bounded command ended.
enum Ran {
    /// Exit code and the output lines (stderr lines prefixed `[stderr]`).
    Exit(i32, Vec<String>),
    /// Still running when the bound ran out; left alone (never killed).
    Stuck(Child),
}

impl Ran {
    fn lines(&self) -> &[String] {
        match self {
            Ran::Exit(_, lines) => lines,
            Ran::Stuck(_) => &[],
        }
    }

    fn verdict(&self) -> String {
        match self {
            Ran::Exit(code, _) => format!("EXIT {code}"),
            Ran::Stuck(c) => format!("STUCK {}", c.id()),
        }
    }
}

fn read_lines(path: &Path, prefix: &str) -> Vec<String> {
    let mut bytes = Vec::new();
    if let Ok(mut f) = File::open(path) {
        let _ = f.read_to_end(&mut bytes);
    }
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(|l| format!("{prefix}{l}"))
        .collect()
}

/// Runs one command as its own process and waits a bounded time (r6's `bounded.ps1`): stdout and
/// stderr go to files in `scratch`, and a command still running at the bound is returned as
/// [`Ran::Stuck`], not killed.
fn run_bounded(
    scratch: &Path,
    tag: &str,
    exe: &Path,
    args: &[&str],
    cwd: &Path,
    env: &[(&str, OsString)],
    bound: Duration,
) -> Ran {
    let out = scratch.join(format!("{tag}.out"));
    let err = scratch.join(format!("{tag}.err"));
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(File::create(&out).unwrap())
        .stderr(File::create(&err).unwrap());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", exe.display()));
    let deadline = Instant::now() + bound;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            let mut lines = read_lines(&out, "");
            lines.extend(read_lines(&err, "[stderr] "));
            return Ran::Exit(status.code().unwrap_or(-1), lines);
        }
        if Instant::now() >= deadline {
            return Ran::Stuck(child);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// `PATH` with WinFsp's `bin` in front: winfsp-tests imports `winfsp-x64.dll` statically.
fn winfsp_path() -> OsString {
    let pf86 =
        std::env::var("ProgramFiles(x86)").unwrap_or_else(|_| r"C:\Program Files (x86)".into());
    let mut p = OsString::from(format!(r"{pf86}\WinFsp\bin;"));
    p.push(std::env::var_os("PATH").unwrap_or_default());
    p
}

/// A scratch dir holding `clean.cmd`, and the bounded runner's output files.
struct Scratch {
    dir: TempDir,
    clean: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let clean = dir.path().join("clean.cmd");
        fs::write(&clean, CLEAN_CMD).unwrap();
        Self { dir, clean }
    }

    fn run(&self, tag: &str, exe: &Path, args: &[&str], cwd: &Path, bound: Duration) -> Ran {
        run_bounded(self.dir.path(), tag, exe, args, cwd, &[], bound)
    }

    /// Empties the mount's root; panics (stop and report) when the cleaner is stuck.
    fn clean_root(&self, m: &Mounted, tag: &str) {
        let ran = self.run(
            &format!("clean-{tag}"),
            Path::new("cmd.exe"),
            &["/c", &self.clean.to_string_lossy(), &m.drive()],
            &m.root,
            Duration::from_secs(60),
        );
        assert!(
            !matches!(ran, Ran::Stuck(_)),
            "STUCK cleaning {} ({}): stop and report",
            m.drive(),
            ran.verdict()
        );
        let left: Vec<&String> = ran.lines().iter().filter(|l| !l.is_empty()).collect();
        if ran.verdict() != "EXIT 0" || !left.is_empty() {
            eprintln!("  clean before {tag}: {}; left: {left:?}", ran.verdict());
        }
    }
}

/// `chonkfs check` on a closed image must exit 0.
fn chonkfs_check(scratch: &Scratch, image: &Path, tag: &str) {
    let cli = std::env::var_os("CHONKFS_CLI").map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("..")
                .join("target")
                .join("debug")
                .join("chonkfs.exe")
        },
        PathBuf::from,
    );
    assert!(
        cli.is_file(),
        "{} is missing: build the CLI first (cargo build -p chonkfs-cli) or set CHONKFS_CLI",
        cli.display()
    );
    let ran = scratch.run(
        &format!("check-{tag}"),
        &cli,
        &["check", &image.to_string_lossy()],
        image.parent().unwrap(),
        Duration::from_secs(120),
    );
    for l in ran.lines() {
        eprintln!("  check| {l}");
    }
    assert_eq!(ran.verdict(), "EXIT 0", "chonkfs check {}", image.display());
    eprintln!(
        "STANDIN check {tag}: EXIT 0, image {} B",
        fs::metadata(image).unwrap().len()
    );
}

/// The end of every stand-in: stop through the stop event, the books and the image, `chonkfs
/// check`, and a copy of the image when `CHONKFS_KEEP_IMAGES` names a directory. Returns the
/// image length after the close.
fn finish(m: Mounted, image: &Image, scratch: &Scratch, tag: &str) -> u64 {
    m.assert_still_serving();
    assert!(DokanyBackend.request_unmount(), "the stop event is there");
    m.assert_clean_end(image);
    chonkfs_check(scratch, &image.path, tag);
    if let Some(dir) = std::env::var_os("CHONKFS_KEEP_IMAGES") {
        let dir = PathBuf::from(dir);
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(format!("round{}-{tag}.chonk", round()));
        fs::copy(&image.path, &dest).unwrap();
        eprintln!("STANDIN kept image {}", dest.display());
    }
    fs::metadata(&image.path).unwrap().len()
}

// ---- (a) winfsp-tests ----

fn pass_list() -> Vec<&'static str> {
    PASS_LIST
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

/// A winfsp-tests process passes when it exits 0 and printed an `OK <seconds>` line.
fn winfsp_passed(ran: &Ran) -> bool {
    matches!(ran, Ran::Exit(0, lines) if lines.iter().any(|l| {
        l.find(" OK ").is_some_and(|i| l[i + 4..].starts_with(|c: char| c.is_ascii_digit()))
    }))
}

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1, Dokany 2.x and CHONKFS_WINFSP_TESTS"]
fn winfsp_tests_listed_pass_one_process_per_test() {
    if !enabled() {
        return;
    }
    let wt = tool("CHONKFS_WINFSP_TESTS");
    let listed = pass_list();
    assert_eq!(listed.len(), 41, "the r6 pass list");
    let scratch = Scratch::new();
    let image = new_image();
    let m = mount(&image);
    let path = [("PATH", winfsp_path())];
    let list = run_bounded(
        scratch.dir.path(),
        "list",
        &wt,
        &["--external", "--resilient", "--list"],
        &m.root,
        &path,
        Duration::from_secs(60),
    );
    let tests: Vec<String> = list
        .lines()
        .iter()
        .filter(|l| {
            !l.is_empty()
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
        .cloned()
        .collect();
    eprintln!(
        "STANDIN winfsp-tests --list: {}, {} tests",
        list.verdict(),
        tests.len()
    );
    for name in &listed {
        assert!(
            tests.iter().any(|t| t == name),
            "pass-list name {name} is not in winfsp-tests --list"
        );
    }

    let mut passed = Vec::new();
    let mut failed = Vec::new();
    let mut newly = Vec::new();
    let mut hung: Vec<(String, Child)> = Vec::new();
    for name in &tests {
        scratch.clean_root(&m, name);
        let started = Instant::now();
        let ran = run_bounded(
            scratch.dir.path(),
            &format!("wt-{name}"),
            &wt,
            &["--external", "--resilient", name],
            &m.root,
            &path,
            PER_TEST_BOUND,
        );
        let secs = started.elapsed().as_secs_f32();
        let ok = winfsp_passed(&ran);
        if ok {
            eprintln!("PT PASS {name} ({secs:.1} s)");
            passed.push(name.clone());
            if !listed.contains(&name.as_str()) {
                eprintln!("NEWLY PASSING {name}");
                newly.push(name.clone());
            }
        } else {
            match &ran {
                Ran::Stuck(_) => eprintln!(
                    "PT TIMEOUT {name} after {PER_TEST_BOUND:?} ({})",
                    ran.verdict()
                ),
                Ran::Exit(..) => eprintln!("PT FAIL {name} {} ({secs:.1} s)", ran.verdict()),
            }
            for l in ran
                .lines()
                .iter()
                .filter(|l| l.contains("ASSERT") || l.contains("assert") || l.contains("Assert"))
                .take(3)
            {
                eprintln!("    assert| {l}");
            }
            for l in ran.lines().iter().rev().take(4).rev() {
                eprintln!("    | {l}");
            }
            failed.push(name.clone());
            if let Ran::Stuck(child) = ran {
                hung.push((name.clone(), child));
            }
        }
    }

    let image_len = {
        m.assert_still_serving();
        finish(m, &image, &scratch, "winfsp-tests")
    };
    // A hung client is left alone; it ends with the mount.
    for (name, child) in &mut hung {
        let t = Instant::now();
        let gone = loop {
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if t.elapsed() > PER_TEST_BOUND {
                break false;
            }
            thread::sleep(POLL);
        };
        eprintln!(
            "hung winfsp-tests {name} pid {}: exited after the stop: {gone} ({:.1} s)",
            child.id(),
            t.elapsed().as_secs_f32()
        );
    }
    let regressions: Vec<&str> = listed
        .iter()
        .copied()
        .filter(|n| failed.iter().any(|f| f == n))
        .collect();
    eprintln!(
        "STANDIN round={} winfsp-tests: tests={} pass={} fail={} newly-passing={} regressions={} image={image_len} B\n  PASS [{}]\n  FAIL [{}]\n  NEWLY [{}]",
        round(),
        tests.len(),
        passed.len(),
        failed.len(),
        newly.len(),
        regressions.len(),
        passed.join(","),
        failed.join(","),
        newly.join(",")
    );
    assert!(
        regressions.is_empty(),
        "listed tests failed: {regressions:?}"
    );
}

// ---- (b) fsx ----

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1, Dokany 2.x and CHONKFS_FSX"]
fn fsx_four_seeds_and_the_winfsp_invocation_pass() {
    if !enabled() {
        return;
    }
    let fsx = tool("CHONKFS_FSX");
    let scratch = Scratch::new();
    let image = new_image();
    let m = mount(&image);
    let round = round();
    let mut rows = Vec::new();
    let mut runs: Vec<(String, Vec<String>)> = (1..=4)
        .map(|i| {
            let seed = round * 1000 + i;
            (
                format!("seed{seed}"),
                vec![
                    "-S".into(),
                    seed.to_string(),
                    "-N".into(),
                    "10000".into(),
                    "test".into(),
                    "xxxxxx".into(),
                ],
            )
        })
        .collect();
    // The stream invocation (`-f foo -N 5000 test xxxxxx`) is left out: streams are not supported.
    runs.push((
        "winfsp-1".into(),
        ["-N", "5000", "test", "xxxxxx"].map(String::from).to_vec(),
    ));
    for (label, args) in &runs {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let started = Instant::now();
        let ran = scratch.run(&format!("fsx-{label}"), &fsx, &args, &m.root, FSX_BOUND);
        assert!(
            !matches!(ran, Ran::Stuck(_)),
            "STUCK in fsx {label} ({}): stop and report",
            ran.verdict()
        );
        let last = ran
            .lines()
            .iter()
            .rev()
            .find(|l| l.contains("completed A-OK") || l.contains("mismatch") || l.contains("BAD"))
            .cloned()
            .unwrap_or_default();
        let pass =
            ran.verdict() == "EXIT 0" && ran.lines().iter().any(|l| l.contains("completed A-OK"));
        eprintln!(
            "fsx {label}: args {args:?} -> {} in {:.1} s; {}; {last}",
            ran.verdict(),
            started.elapsed().as_secs_f32(),
            if pass { "PASS" } else { "FAIL" }
        );
        if !pass {
            for l in ran.lines().iter().rev().take(8).rev() {
                eprintln!("    | {l}");
            }
        }
        rows.push((label.clone(), pass));
        // Each run starts from an empty root: the files `test` and `xxxxxx` are the run's own.
        scratch.clean_root(&m, label);
    }
    let image_len = finish(m, &image, &scratch, "fsx");
    eprintln!(
        "STANDIN round={round} fsx: {} image={image_len} B",
        rows.iter()
            .map(|(l, p)| format!("{l}={}", if *p { "PASS" } else { "FAIL" }))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let bad: Vec<&str> = rows
        .iter()
        .filter(|(_, p)| !p)
        .map(|(l, _)| l.as_str())
        .collect();
    assert!(bad.is_empty(), "fsx runs failed: {bad:?}");
}

// ---- (c) the P4 loop ----

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1 and Dokany 2.x; runs 45 s"]
fn p4_loop_keeps_the_image_under_c7s_limit() {
    if !enabled() {
        return;
    }
    let scratch = Scratch::new();
    let image = new_image();
    let m = mount(&image);
    let file = m.path("p4.bin");
    let image_path = image.path.clone();
    let source = {
        // 1 MiB of a fixed pseudo-random stream (xorshift64), as the spike's seeded buffer.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..MIB)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect::<Vec<u8>>()
    };
    // The loop runs on its own thread so a call stuck on the mount is reported, not waited on.
    let (tx, rx) = mpsc::channel();
    let worker = {
        let file = file.clone();
        let source = source.clone();
        thread::spawn(move || {
            let r = (|| -> std::io::Result<(u64, bool)> {
                fs::write(&file, &source)?;
                eprintln!(
                    "P4 created {} {} B; image {} B",
                    file.display(),
                    fs::metadata(&file)?.len(),
                    fs::metadata(&image_path)?.len()
                );
                let started = Instant::now();
                let mut next = 5;
                let mut rewrites = 0u64;
                while started.elapsed() < Duration::from_secs(P4_SECONDS) {
                    // Open, 16 writes of 64 KiB from the same buffer, close; no flush.
                    let mut f = fs::OpenOptions::new().write(true).open(&file)?;
                    for chunk in source.chunks(64 * 1024) {
                        f.write_all(chunk)?;
                    }
                    drop(f);
                    rewrites += 1;
                    if started.elapsed().as_secs() >= next {
                        eprintln!(
                            "P4 t={:.1}s rewrites={rewrites} image={} B",
                            started.elapsed().as_secs_f32(),
                            fs::metadata(&image_path)?.len()
                        );
                        next += 5;
                    }
                }
                let secs = started.elapsed().as_secs_f32();
                eprintln!(
                    "P4 rewrites={rewrites} in {secs:.1} s ({:.1}/s); written {} B; image {} B",
                    rewrites as f32 / secs,
                    rewrites * MIB as u64,
                    fs::metadata(&image_path)?.len()
                );
                let back = fs::read(&file)?;
                Ok((rewrites, back == source))
            })();
            let _ = tx.send(r);
        })
    };
    let result = rx
        .recv_timeout(Duration::from_secs(P4_SECONDS + 120))
        .unwrap_or_else(|_| panic!("STUCK: the P4 loop did not finish; stop and report"));
    worker.join().unwrap();
    let (rewrites, equal) = result.expect("P4 loop I/O");
    eprintln!("P4 final content equals source: {equal}");
    let image_len = finish(m, &image, &scratch, "p4");
    eprintln!(
        "STANDIN round={} p4: rewrites={rewrites} content-equal={equal} image={image_len} B limit={C7_LIMIT} within={}",
        round(),
        image_len <= C7_LIMIT
    );
    assert!(equal, "the file's final content differs from the source");
    assert!(
        image_len <= C7_LIMIT,
        "image {image_len} B is over C7's limit {C7_LIMIT} B"
    );
}

// ---- probe: a decoy dokan2.dll ----

const CHILD_ENV: &str = "CHONKFS_DECOY_CHILD";

/// The child half of the decoy probe: mounts, prints every `dokan2*` module this process has
/// loaded as `DECOYMOD <path>`, and stops. Runs only when the parent sets `CHONKFS_DECOY_CHILD`.
#[test]
#[ignore = "child of the decoy probe; run only by decoy_dll_is_not_loaded"]
fn decoy_child() {
    if std::env::var_os(CHILD_ENV).is_none() || !enabled() {
        return;
    }
    let scratch = Scratch::new();
    let image = new_image();
    let m = mount(&image);
    fs::write(m.path("a.txt"), b"hello").unwrap();
    assert_eq!(fs::read(m.path("a.txt")).unwrap(), b"hello");
    let script = format!(
        "(Get-Process -Id {}).Modules | Where-Object {{ $_.ModuleName -like 'dokan2*' }} | ForEach-Object {{ 'DECOYMOD ' + $_.FileName }}",
        std::process::id()
    );
    let ran = scratch.run(
        "modules",
        Path::new("powershell.exe"),
        &["-NoProfile", "-Command", &script],
        scratch.dir.path(),
        Duration::from_secs(60),
    );
    for l in ran.lines() {
        println!("{l}");
    }
    println!("DECOYEXIT {}", ran.verdict());
    m.assert_still_serving();
    assert!(DokanyBackend.request_unmount());
    m.assert_clean_end(&image);
}

/// Copies a benign System32 DLL to `dir\dokan2.dll`: if the loader ever picked it, the exports
/// would be missing and the load would fail closed, and the module list would show its path.
fn plant_decoy(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let system32 = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let decoy = dir.join("dokan2.dll");
    fs::copy(system32.join("version.dll"), &decoy).unwrap();
    decoy
}

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1 and Dokany 2.x; run it alone (the DLL load is once per process)"]
fn decoy_dll_is_not_loaded() {
    if std::env::var("CHONKFS_MOUNT_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped: set CHONKFS_MOUNT_TESTS=1 to run mount tests");
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let me = std::env::current_exe().unwrap();
    let want = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32")
        .join("dokan2.dll");
    for variant in ["beside-exe", "current-dir", "on-path"] {
        let base = work.path().join(variant);
        let exe_dir = base.join("exe");
        let cwd = base.join("cwd");
        let path_dir = base.join("pathdir");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&path_dir).unwrap();
        let exe = exe_dir.join("standins-copy.exe");
        fs::copy(&me, &exe).unwrap();
        let mut path = OsString::new();
        let decoy = match variant {
            "beside-exe" => plant_decoy(&exe_dir),
            "current-dir" => plant_decoy(&cwd),
            _ => {
                path.push(&path_dir);
                path.push(";");
                plant_decoy(&path_dir)
            }
        };
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let ran = run_bounded(
            &base,
            "child",
            &exe,
            &[
                "--ignored",
                "--exact",
                "decoy_child",
                "--nocapture",
                "--test-threads=1",
            ],
            &cwd,
            &[
                ("PATH", path),
                (CHILD_ENV, "1".into()),
                ("CHONKFS_MOUNT_TESTS", "1".into()),
            ],
            Duration::from_secs(180),
        );
        assert!(
            !matches!(ran, Ran::Stuck(_)),
            "STUCK child ({}): stop and report",
            ran.verdict()
        );
        for l in ran.lines() {
            eprintln!("  decoy[{variant}]| {l}");
        }
        let mods: Vec<&str> = ran
            .lines()
            .iter()
            // The child's `println!` can land on libtest's own `test decoy_child ... ` line.
            .filter_map(|l| l.split_once("DECOYMOD ").map(|(_, path)| path))
            .collect();
        eprintln!(
            "PROBE decoy {variant}: decoy {} ; child {}; dokan2* modules {mods:?}",
            decoy.display(),
            ran.verdict()
        );
        assert_eq!(ran.verdict(), "EXIT 0", "the child run ({variant})");
        assert_eq!(
            mods.len(),
            1,
            "exactly one dokan2 module ({variant}): {mods:?}"
        );
        assert!(
            mods[0].eq_ignore_ascii_case(&want.to_string_lossy()),
            "loaded {} but only {} may load ({variant})",
            mods[0],
            want.display()
        );
    }
}

// ---- probe: who may open files on the volume (D5) ----

/// What one principal's `cmd` script printed.
struct Seen {
    who: &'static str,
    lines: Vec<String>,
}

const SECRET: &str = "chonkfs-requester-probe-secret";

/// A script that tries what a local principal would: the volume label, the listing, the file.
fn probe_script(out: &Path, drive: &str) -> String {
    format!(
        "@echo off\r\n(\r\necho PROBE-BEGIN\r\nwhoami /user /fo csv /nh\r\n\
         echo -- vol\r\nvol {drive}\r\necho -- dir\r\ndir {drive}\\\r\n\
         echo -- type\r\ntype {drive}\\secret.txt\r\necho.\r\necho PROBE-END\r\n) > \"{}\" 2>&1\r\n",
        out.display()
    )
}

/// Deletes a scheduled task when dropped (also on a panic).
struct Task(String);

impl Drop for Task {
    fn drop(&mut self) {
        let _ = Command::new("schtasks.exe")
            .args(["/Delete", "/TN", &self.0, "/F"])
            .output();
    }
}

fn schtasks(args: &[&str]) -> String {
    let o = Command::new("schtasks.exe").args(args).output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(o.status.success(), "schtasks {args:?}: {text}");
    text
}

/// The user's own view, with the same script, through a bounded `cmd.exe`.
fn probe_as_user(scratch: &Scratch, dir: &Path, drive: &str) -> Seen {
    let out = dir.join("out-user.txt");
    let script = dir.join("probe-user.cmd");
    fs::write(&script, probe_script(&out, drive)).unwrap();
    let ran = scratch.run(
        "probe-user",
        Path::new("cmd.exe"),
        &["/c", &script.to_string_lossy()],
        dir,
        Duration::from_secs(60),
    );
    assert!(
        !matches!(ran, Ran::Stuck(_)),
        "STUCK user probe: stop and report"
    );
    Seen {
        who: "user",
        lines: read_lines(&out, ""),
    }
}

/// A scheduled task that runs the script as `account` (`SYSTEM`, `NT AUTHORITY\LOCAL SERVICE`).
fn probe_as_task(who: &'static str, account: &str, dir: &Path, drive: &str) -> Seen {
    let name = format!("chonkfs-s3-probe-{who}");
    let out = dir.join(format!("out-{who}.txt"));
    let script = dir.join(format!("probe-{who}.cmd"));
    let _ = fs::remove_file(&out);
    fs::write(&script, probe_script(&out, drive)).unwrap();
    let _guard = Task(name.clone());
    schtasks(&[
        "/Create",
        "/TN",
        &name,
        "/TR",
        &script.to_string_lossy(),
        "/SC",
        "ONCE",
        "/ST",
        "00:00",
        "/RU",
        account,
        "/RL",
        "LIMITED",
        "/F",
    ]);
    schtasks(&["/Run", "/TN", &name]);
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let lines = read_lines(&out, "");
        if lines.iter().any(|l| l.trim() == "PROBE-END") {
            return Seen { who, lines };
        }
        assert!(
            Instant::now() < deadline,
            "STUCK: the {who} task did not finish within 90 s; stop and report. output so far: {lines:?}"
        );
        thread::sleep(Duration::from_millis(500));
    }
}

#[test]
#[ignore = "mounts a volume and runs two scheduled tasks; needs CHONKFS_MOUNT_TESTS=1, Dokany 2.x and admin rights"]
fn requester_check_lets_the_user_and_system_in_and_keeps_local_service_out() {
    if !enabled() {
        return;
    }
    let scratch = Scratch::new();
    let image = new_image();
    let m = mount(&image);
    fs::write(m.path("secret.txt"), SECRET).unwrap();
    // A directory the service accounts may write their output to (a normal host directory).
    let dir = std::env::var_os("CHONKFS_PROBE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch.dir.path().join("probe"));
    fs::create_dir_all(&dir).unwrap();
    let o = Command::new("icacls.exe")
        .arg(&dir)
        .args(["/grant", "*S-1-5-19:(OI)(CI)M", "*S-1-5-18:(OI)(CI)M"])
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "icacls: {}",
        String::from_utf8_lossy(&o.stdout)
    );

    let drive = m.drive();
    let seen = [
        probe_as_user(&scratch, &dir, &drive),
        probe_as_task("system", "SYSTEM", &dir, &drive),
        probe_as_task("local-service", r"NT AUTHORITY\LOCAL SERVICE", &dir, &drive),
    ];
    for s in &seen {
        for l in &s.lines {
            eprintln!("  probe[{}]| {l}", s.who);
        }
        let reads = s.lines.iter().any(|l| l.contains(SECRET));
        let listed = s.lines.iter().any(|l| l.contains("secret.txt"));
        let label = s.lines.iter().any(|l| l.contains("chonkfs"));
        eprintln!(
            "PROBE requester {}: reads-file-data={reads} sees-name-in-listing={listed} sees-volume-label={label}",
            s.who
        );
    }
    let reads = |who: &str| {
        seen.iter()
            .find(|s| s.who == who)
            .unwrap()
            .lines
            .iter()
            .any(|l| l.contains(SECRET))
    };
    // Stop first, so a failed assertion leaves nothing mounted.
    let image_len = finish(m, &image, &scratch, "requester");
    eprintln!("STANDIN requester image={image_len} B");
    assert!(reads("user"), "the mounting user must read the file");
    assert!(reads("system"), "LocalSystem must read the file (D5)");
    assert!(
        !reads("local-service"),
        "LocalService read file data through the volume: D5 does not hold"
    );
}
