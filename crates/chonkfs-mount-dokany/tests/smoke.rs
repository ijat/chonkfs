//! In-process mount tests: a real chonkfs image served by [`DokanyBackend`] on a thread of this
//! test process, on a free drive letter, driven through `std::fs`.
//!
//! Gated: `#[ignore]` and `CHONKFS_MOUNT_TESTS=1`, run with `--ignored --test-threads=1` (one
//! mount per process). Every wait is bounded; a stop is the stop event or Dokany's own
//! `DokanRemoveMountPoint`, never a kill. Free letters are found with `GetLogicalDrives`, which
//! never touches a volume.

// only-on: windows: Dokany
#![cfg(windows)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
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
    MountOptions, OpenFlags, RenameFlags, Result, ServingBackend, SetAttr, StatFs, UnmountOutcome,
    XattrMode,
};
use chonkfs_win32::drive_letter_in_use;
use tempfile::TempDir;

/// Longest wait for a mount to appear, a stop to finish or a letter to be released.
const BOUND: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(50);
const MIB: usize = 1 << 20;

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
/// with what was still held when `destroy` came.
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
        volume_name: "chonkfs-smoke".into(),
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

/// 1 MiB of a fixed pseudo-random stream (xorshift64).
fn random_mib() -> Vec<u8> {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..MIB)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect()
}

/// FNV-1a, 64 bits.
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3)
    })
}

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1 and Dokany 2.x"]
fn check_available_with_the_real_dll_is_ok() {
    if !enabled() {
        return;
    }
    assert_eq!(DokanyBackend.check_available(), Ok(()));
    assert_eq!(DokanyBackend.name(), "dokany");
}

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1 and Dokany 2.x"]
fn one_mib_written_reads_back_and_request_unmount_ends_serve() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let m = mount(&image);
    let data = random_mib();
    {
        let mut f = File::create(m.path("big.bin")).unwrap();
        f.write_all(&data).unwrap();
        f.sync_all().unwrap();
    }
    let mut back = Vec::new();
    File::open(m.path("big.bin"))
        .unwrap()
        .read_to_end(&mut back)
        .unwrap();
    assert_eq!(back.len(), MIB);
    assert_eq!(fnv1a(&back), fnv1a(&data), "hash of what was read back");
    assert!(back == data);
    let names: Vec<String> = fs::read_dir(&m.root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["big.bin"]);

    assert!(DokanyBackend.request_unmount(), "the stop event is there");
    m.assert_clean_end(&image);
}

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1 and Dokany 2.x"]
fn unmount_from_another_thread_ends_serve_as_removed_from_outside() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let m = mount(&image);
    fs::write(m.path("a.txt"), b"hello").unwrap();
    let root = m.root.clone();
    let outcome = thread::spawn(move || DokanyBackend.unmount(&root, false))
        .join()
        .unwrap();
    assert_eq!(outcome, UnmountOutcome::Done);
    m.assert_clean_end(&image);
}

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1 and Dokany 2.x"]
fn a_handle_left_open_at_the_stop_is_released_before_destroy() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let m = mount(&image);
    fs::create_dir(m.path("dir")).unwrap();
    let mut held = File::create(m.path("dir\\held.txt")).unwrap();
    held.write_all(b"still open at the stop").unwrap();
    held.sync_all().unwrap();
    assert!(DokanyBackend.request_unmount(), "the stop event is there");
    m.assert_clean_end(&image);
    // The handle outlived the volume; closing it now reaches nothing.
    drop(held);
}

#[test]
#[ignore = "mounts a volume; needs CHONKFS_MOUNT_TESTS=1 and Dokany 2.x"]
fn a_second_serve_in_one_process_is_refused_and_a_directory_is_not_a_mount_point() {
    if !enabled() {
        return;
    }
    let image = new_image();
    let m = mount(&image);
    let other = new_image();
    let fs: Arc<dyn Filesystem> = Arc::new(open_volume(&other.path));
    let opts = MountOptions {
        mountpoint: format!("{}:", char::from(free_letter())).into(),
        volume_name: "second".into(),
        read_only: false,
        attr_timeout: Duration::from_secs(1),
        entry_timeout: Duration::from_secs(1),
    };
    assert!(matches!(
        DokanyBackend.serve(fs.clone(), &opts),
        Err(MountError::Mount { .. })
    ));
    let dir_opts = MountOptions {
        mountpoint: other.path.parent().unwrap().to_path_buf(),
        ..opts
    };
    assert!(matches!(
        DokanyBackend.serve(fs, &dir_opts),
        Err(MountError::Mount { .. })
    ));
    assert!(DokanyBackend.request_unmount());
    m.assert_clean_end(&image);
}
