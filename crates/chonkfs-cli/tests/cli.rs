//! End-to-end: the real binary against real files.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread::ThreadId;

use chonkfs_store::{Backing, FileBacking, HostSpace, OpenOptions, Store};

/// `chonkfs create` on `img`, which must succeed.
fn created(img: &Path) {
    let o = chonkfs(&["create"], img);
    assert!(o.status.success(), "{}", both(&o));
}

/// Keeps every image this process opens apart from every child it spawns.
/// Tests run in parallel threads, and a spawned child holds copies of every
/// descriptor open at that moment, flock included, until it execs: a sibling
/// test that closes its image and reopens it then gets `Locked`. Holding a
/// lock only around the spawn and the open is not enough on Linux, where the
/// child's copies can outlive `spawn()`'s return (the vfork parent resumes
/// before close-on-exec runs, as `chonkfs-core/tests/process_crash.rs` notes;
/// its children print a first line to wait for, these may print nothing).
/// A scratch probe (six spawning threads, an image held 300 µs between opens)
/// saw 2 of 30,000 reopens under that lock fail on Linux, 0 of 20,000 on
/// macOS. So a thread holds [`EXCL`]
/// for as long as an image it opened stays open, and every spawn takes it
/// too: no child of another thread ever inherits an open image. The lock is
/// reentrant per thread, as the in-use tests spawn while holding an image.
static EXCL: Excl = Excl {
    owner: Mutex::new((None, 0)),
    free: Condvar::new(),
};

/// A lock one thread may take many times (its owner and depth), which another
/// thread waits for until the owner's depth is back to 0.
struct Excl {
    owner: Mutex<(Option<ThreadId>, usize)>,
    free: Condvar,
}

/// One level of [`EXCL`], released on drop (on whichever thread drops it: a
/// store may drop its backing anywhere).
struct Hold;

impl Excl {
    fn hold(&'static self) -> Hold {
        let me = std::thread::current().id();
        let mut st = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        while st.0.is_some_and(|t| t != me) {
            st = self.free.wait(st).unwrap_or_else(PoisonError::into_inner);
        }
        *st = (Some(me), st.1 + 1);
        Hold
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut st = EXCL.owner.lock().unwrap_or_else(PoisonError::into_inner);
        st.1 -= 1;
        if st.1 == 0 {
            st.0 = None;
            EXCL.free.notify_all();
        }
    }
}

/// A [`FileBacking`] that keeps its thread's [`EXCL`] level while it lives.
/// Field order matters: the file (and its lock) closes before the level goes.
#[derive(Debug)]
struct Guarded {
    file: FileBacking,
    _hold: Hold,
}

impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hold")
    }
}

impl Backing for Guarded {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.file.read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        self.file.write_at(offset, data)
    }
    fn len(&self) -> std::io::Result<u64> {
        self.file.len()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.file.set_len(len)
    }
    fn sync(&self) -> std::io::Result<()> {
        self.file.sync()
    }
    fn host_space(&self) -> std::io::Result<Option<HostSpace>> {
        self.file.host_space()
    }
}

/// Runs `cmd` to completion, capturing its output.
fn run(cmd: &mut Command) -> Output {
    let child = {
        let _hold = EXCL.hold();
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    child.wait_with_output().unwrap()
}

fn open_backing(path: &Path, writable: bool) -> Guarded {
    let hold = EXCL.hold();
    Guarded {
        file: FileBacking::open(path, writable).unwrap(),
        _hold: hold,
    }
}

/// The whole image, read through the backing that holds it. A second handle
/// can't read an image this one has locked on Windows (the lock is mandatory),
/// so a test that looks at the bytes while a store is open reads them this
/// way: it keeps a clone of the `Arc` it handed to the store.
fn bytes_through(holder: &Guarded) -> Vec<u8> {
    let mut bytes = vec![0; usize::try_from(holder.len().unwrap()).unwrap()];
    holder.read_at(0, &mut bytes).unwrap();
    bytes
}

fn create_backing(path: &Path) -> Guarded {
    let hold = EXCL.hold();
    Guarded {
        file: FileBacking::create(path).unwrap(),
        _hold: hold,
    }
}

fn chonkfs(args: &[&str], path: &Path) -> Output {
    run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .args(args)
        .arg(path))
}

/// Points a command's registry and logs into `home`, so none of the user's is
/// read or written: `HOME` on macOS and Linux (`XDG_STATE_HOME` would move
/// them out again on Linux), `LOCALAPPDATA` on Windows. The variable of
/// another system is ignored there.
trait Isolated {
    fn isolated(&mut self, home: &Path) -> &mut Self;
}

impl Isolated for Command {
    fn isolated(&mut self, home: &Path) -> &mut Self {
        self.env("HOME", home)
            .env("LOCALAPPDATA", home)
            .env_remove("XDG_STATE_HOME")
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Both streams, for assertion messages: every CLI error goes to stderr, so a
/// message with stdout alone loses the cause of an unexpected exit.
fn both(o: &Output) -> String {
    format!("stdout:\n{}\nstderr:\n{}", stdout(o), stderr(o))
}

#[test]
fn create_then_check_is_clean() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    let o = chonkfs(&["create", "--level", "max", "--case-sensitive"], &img);
    assert!(o.status.success(), "{}", both(&o));
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("level max, case-sensitive"),
        "{}",
        both(&o)
    );
    assert!(stdout(&o).ends_with("OK\n"), "{}", both(&o));

    // Refuses to overwrite.
    let o = chonkfs(&["create"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
}

#[test]
fn damaged_header_copy_is_reported_but_readable() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let mut bytes = std::fs::read(&img).unwrap();
    bytes[100] ^= 0xff; // inside header slot A
    std::fs::write(&img, bytes).unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(
        stdout(&o).contains("PROBLEM   header copy A"),
        "{}",
        both(&o)
    );
    assert!(stdout(&o).contains("opened from B"), "{}", both(&o));
}

#[test]
fn not_an_image_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("junk.chonk");
    std::fs::write(&img, vec![7u8; 64 * 1024]).unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("no valid chonkfs header"),
        "{}",
        both(&o)
    );
}

#[test]
fn check_refuses_an_image_open_for_writing() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let (writer, _) = Store::open(
        open_backing(&img, true),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("in use by another process"),
        "{}",
        both(&o)
    );
    writer.close().unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
}

#[test]
fn rollback_checks_older_roots() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let o = chonkfs(&["check", "--rollback", "1"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("rolled back 1"), "{}", both(&o));
    let o = chonkfs(&["check", "--rollback", "8"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
}

/// The preflight screens the root the command will open: `--rollback N`
/// reaches the child, which opens root N (a root that doesn't exist is an
/// ordinary refusal, exit 11, not a pass of the newest root), and `check
/// --rollback` reports that the way it did before the preflight existed.
#[test]
fn the_preflight_screens_the_root_that_rollback_asks_for() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let o = chonkfs(&["__preflight", "--rollback", "1"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let o = chonkfs(&["__preflight", "--rollback", "8"], &img);
    assert_eq!(o.status.code(), Some(11), "{}", both(&o));
    assert!(!stdout(&o).is_empty(), "the refusal says why: {}", both(&o));
    let o = chonkfs(&["__preflight", "--rehearse", "--rollback", "1"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
}

#[test]
fn create_formats_an_empty_file_system_owned_by_the_caller() {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_meta::Meta;
    use chonkfs_vfs::{Filesystem, Ino};

    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let (store, _) = Store::open(open_backing(&img, false), OpenOptions::default()).unwrap();
    let volume = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    let root = volume.getattr(Ino::ROOT, None).unwrap();
    let (uid, gid) = common::os::expected_owner();
    assert_eq!(root.uid, uid);
    assert_eq!(root.gid, gid);
    assert_eq!((root.perm, root.nlink, root.size), (0o755, 2, 0));
    assert!(
        volume.properties().read_only,
        "a read-only open serves read-only"
    );
}

/// Writes a distinctive 20 KB file and a directory through the core API, then
/// closes the image cleanly. Returns the file's bytes.
fn write_a_file(img: &Path) -> Vec<u8> {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_meta::Meta;
    use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};

    let (store, _) = Store::open(
        open_backing(img, true),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let volume = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    let ctx = Ctx {
        uid: 0,
        gid: 0,
        pid: 0,
    };
    volume.mkdir(&ctx, Ino::ROOT, b"docs", 0o755).unwrap();
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let (e, fh) = volume
        .create(&ctx, Ino::ROOT, b"data.bin", 0o644, flags, true)
        .unwrap();
    let bytes: Vec<u8> = b"CHONKFS-GOLDEN-MARKER."
        .iter()
        .copied()
        .cycle()
        .take(20_000)
        .collect();
    volume.write(e.attr.ino, Some(fh), 0, &bytes).unwrap();
    volume.release(e.attr.ino, fh);
    volume.close().unwrap();
    bytes
}

#[test]
fn check_reads_the_file_system_and_reports_what_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    write_a_file(&img);
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("files     1 files, 2 directories, 0 symlinks, 0 other"),
        "{}",
        both(&o)
    );
    assert!(
        out.contains("data      20000 bytes in 1 extents"),
        "{}",
        both(&o)
    );
    assert!(out.ends_with("OK\n"));
}

/// Turns `/data.bin` of `img` into kind-2 form (what squeeze will do), with
/// raw packs when `raw`, so the marker stays findable in the image.
fn pack_the_file(img: &Path, raw: bool) {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_core::testing::{force_commit, pack_file_as};
    use chonkfs_format::CodecId;
    use chonkfs_meta::Meta;
    use chonkfs_vfs::{Filesystem, Ino};

    let (store, _) = Store::open(
        open_backing(img, true),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let volume = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    let ino = volume.lookup(Ino::ROOT, b"data.bin").unwrap().attr.ino;
    pack_file_as(&volume, ino.0, raw.then_some(CodecId::RAW));
    force_commit(&volume);
    volume.close().unwrap();
}

#[test]
fn check_prints_the_packed_line_on_packed_images() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let o = chonkfs(&["check"], &img);
    assert!(
        stdout(&o).contains(
            "\npacked    0 packs (0 bytes stored, 0 raw, 0 live), 0 chunks, 0 references, \
             0 bytes saved by sharing\n"
        ),
        "{}",
        both(&o)
    );

    write_a_file(&img);
    pack_the_file(&img, false);
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("\npacked    1 packs (")
            && out.contains(" 20000 raw, 20000 live), 1 chunks, 1 references, 0 bytes saved"),
        "{}",
        both(&o)
    );
    assert!(
        out.contains("data      20000 bytes in 0 extents"),
        "{}",
        both(&o)
    );
    assert!(out.ends_with("OK\n"));
}

#[test]
fn check_reports_a_damaged_pack() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    write_a_file(&img);
    pack_the_file(&img, true);
    let mut bytes = std::fs::read(&img).unwrap();
    let marker = b"CHONKFS-GOLDEN-MARKER.";
    let at = bytes
        .windows(marker.len())
        .rposition(|w| w == marker)
        .expect("a raw pack holds the bytes as they are (the last copy; the freed direct extent is older)");
    bytes[at + 3] ^= 0x01;
    std::fs::write(&img, bytes).unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(stdout(&o).contains("PROBLEM   pack: "), "{}", both(&o));
    assert!(stdout(&o).contains("checksum mismatch"), "{}", both(&o));
}

#[test]
fn check_reports_damaged_file_data() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    write_a_file(&img);
    let mut bytes = std::fs::read(&img).unwrap();
    let marker = b"CHONKFS-GOLDEN-MARKER.";
    let at = bytes
        .windows(marker.len())
        .position(|w| w == marker)
        .expect("the file data is stored raw");
    bytes[at + 3] ^= 0x01;
    std::fs::write(&img, bytes).unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(stdout(&o).contains("PROBLEM   file data: "), "{}", both(&o));
    assert!(stdout(&o).contains("checksum mismatch"), "{}", both(&o));
}

#[test]
fn an_image_without_a_file_system_is_a_problem() {
    use std::sync::Arc;

    use chonkfs_meta::Meta;
    use chonkfs_store::CreateOptions;

    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("old.chonk");
    // What an image looked like before the file system existed: metadata only.
    let store = Store::create(create_backing(&img), CreateOptions::default()).unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(
        stdout(&o).contains("PROBLEM   image has no file system"),
        "{}",
        both(&o)
    );
    assert!(!stdout(&o).contains("\nfiles "), "{}", both(&o));
}

/// The FSKit backend is listed but refuses before touching the image or
/// mounting anything; an unknown backend is refused the same way.
#[test]
fn unavailable_and_unknown_backends_are_refused_before_mounting() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);

    let o = chonkfs(&["mount", "--backend", "fskit"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains(common::os::FSKIT_REFUSAL),
        "{}",
        both(&o)
    );

    let o = chonkfs(&["mount", "--backend", "nfs"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("unknown mount backend 'nfs'"),
        "{}",
        both(&o)
    );
}

/// An image as chonkfs 0.1.0 made it: a formatted file system, no feature bits.
fn make_v1_image(img: &Path) {
    use std::sync::Arc;

    use chonkfs_core::{Owner, SystemClock, Volume};
    use chonkfs_meta::Meta;
    use chonkfs_store::CreateOptions;

    let store = Store::create(create_backing(img), CreateOptions::default()).unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    Volume::format(&meta, Owner { uid: 501, gid: 20 }, &SystemClock).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
}

#[test]
fn check_prints_the_recovery_line_only_with_the_bit() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.chonk");
    let o = chonkfs(&["create", "--recovery", "0"], &plain);
    assert!(o.status.success(), "{}", both(&o));
    write_a_file(&plain);
    pack_the_file(&plain, false);
    let o = chonkfs(&["check"], &plain);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(!stdout(&o).contains("\nrecovery  "), "{}", both(&o));

    let img = dir.path().join("rec.chonk");
    created(&img);
    write_a_file(&img);
    pack_the_file(&img, true);
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    // The packed file is 20000 raw bytes (5 blocks), one parity block, and the
    // row holds 5 + 1 hashes: 88 + 48 = 136 bytes, twice.
    assert!(
        out.contains(
            "\nrecovery  1 of 1 packs protected, 4096 bytes parity (20.5% of stored pack bytes), \
             272 bytes of rows (both copies)\n"
        ),
        "{}",
        both(&o)
    );
    assert!(out.ends_with("OK\n"), "{}", both(&o));
}

fn features_of(img: &Path) -> chonkfs_format::FeatureSet {
    let (store, _) = Store::open(open_backing(img, false), OpenOptions::default()).unwrap();
    store.features().unwrap()
}

#[test]
fn create_sets_every_feature_and_check_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    assert_eq!(features_of(&img), chonkfs_format::CREATE_FEATURES);
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("\nfeatures  packed, compressed-meta, recovery\n"),
        "{}",
        both(&o)
    );
    assert!(
        stdout(&o).contains("\nrecovery  0 of 0 packs protected, "),
        "{}",
        both(&o)
    );
    assert!(stdout(&o).contains(" blocks compressed, "), "{}", both(&o));
    assert!(stdout(&o).ends_with("OK\n"), "{}", both(&o));
}

#[test]
fn check_shows_an_image_without_features() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("v1.chonk");
    make_v1_image(&img);
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("\nfeatures  none\n"), "{}", both(&o));
}

#[test]
fn upgrade_dry_run_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("v1.chonk");
    make_v1_image(&img);
    let before = std::fs::read(&img).unwrap();
    let o = chonkfs(&["upgrade", "--dry-run"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("would enable packed, compressed-meta, recovery"),
        "{}",
        both(&o)
    );
    for line in [
        "packed: chonkfs older than 0.2.0 will no longer open this image",
        "compressed-meta: chonkfs older than 0.3.0 will no longer open this image",
        "recovery: chonkfs older than 0.4.0 can then open this image read-only only",
    ] {
        assert!(stdout(&o).contains(line), "{}", both(&o));
    }
    assert!(std::fs::read(&img).unwrap() == before, "the file changed");
    assert!(features_of(&img).is_empty());
}

#[test]
fn upgrade_sets_the_bit_once() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("v1.chonk");
    make_v1_image(&img);
    let o = chonkfs(&["upgrade"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("enabled packed, compressed-meta, recovery"),
        "{}",
        both(&o)
    );
    assert!(
        stdout(&o).contains("older than 0.2.0 will no longer open")
            && stdout(&o).contains("older than 0.3.0 will no longer open")
            && stdout(&o).contains("older than 0.4.0 can then open this image read-only only")
            && stdout(&o).contains("the next `chonkfs squeeze` adds the recovery data"),
        "{}",
        both(&o)
    );
    assert_eq!(features_of(&img), chonkfs_format::CREATE_FEATURES);
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("\nfeatures  packed, compressed-meta, recovery\n"),
        "{}",
        both(&o)
    );

    // Second run: nothing to do, and nothing written.
    let before = std::fs::read(&img).unwrap();
    for args in [&["upgrade"][..], &["upgrade", "--dry-run"]] {
        let o = chonkfs(args, &img);
        assert_eq!(o.status.code(), Some(0), "{}", both(&o));
        assert!(stdout(&o).contains("nothing to do"), "{}", both(&o));
    }
    assert!(std::fs::read(&img).unwrap() == before, "the file changed");
}

const RECOVERY_STAYS_OFF: &str = "recovery stays off: this image was created with \
                                  `--recovery 0`, so it has nothing to protect, and it stays \
                                  writable by older chonkfs";

/// An image as chonkfs 0.1.0 made it with `--recovery 0`.
fn make_v1_image_without_recovery(img: &Path) {
    use std::sync::Arc;

    use chonkfs_core::{Owner, SystemClock, Volume};
    use chonkfs_format::Settings;
    use chonkfs_meta::Meta;
    use chonkfs_store::CreateOptions;

    let options = CreateOptions {
        settings: Settings {
            recovery_percent: 0,
            ..Settings::default()
        },
        ..CreateOptions::default()
    };
    let store = Store::create(create_backing(img), options).unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    Volume::format(&meta, Owner { uid: 501, gid: 20 }, &SystemClock).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
}

#[test]
fn upgrade_leaves_recovery_off_at_zero_percent_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("v1.chonk");
    make_v1_image_without_recovery(&img);

    let before = std::fs::read(&img).unwrap();
    let o = chonkfs(&["upgrade", "--dry-run"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains(&format!("{RECOVERY_STAYS_OFF}\n")),
        "{}",
        both(&o)
    );
    assert!(
        out.contains("would enable packed, compressed-meta on"),
        "{}",
        both(&o)
    );
    assert!(!out.contains("recovery:"), "{}", both(&o));
    assert!(std::fs::read(&img).unwrap() == before, "the file changed");

    let o = chonkfs(&["upgrade"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("enabled packed, compressed-meta on"),
        "{}",
        both(&o)
    );
    assert!(
        out.contains(&format!("{RECOVERY_STAYS_OFF}\n")),
        "{}",
        both(&o)
    );
    assert_eq!(features_of(&img), chonkfs_format::create_features(0));

    // Nothing else left to do: it still says so, and writes nothing.
    let before = std::fs::read(&img).unwrap();
    for args in [&["upgrade"][..], &["upgrade", "--dry-run"]] {
        let o = chonkfs(args, &img);
        assert_eq!(o.status.code(), Some(0), "{}", both(&o));
        assert!(stdout(&o).contains("nothing to do"), "{}", both(&o));
        assert!(stdout(&o).contains(RECOVERY_STAYS_OFF), "{}", both(&o));
    }
    assert!(std::fs::read(&img).unwrap() == before, "the file changed");
}

#[test]
fn create_with_no_recovery_has_no_bit_and_squeeze_writes_no_parity() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    let o = chonkfs(&["create", "--recovery", "0"], &img);
    assert!(o.status.success(), "{}", both(&o));
    assert!(
        stdout(&o).contains("features packed, compressed-meta\n"),
        "{}",
        both(&o)
    );
    assert_eq!(features_of(&img), chonkfs_format::create_features(0));
    write_a_file(&img);
    let o = chonkfs(&["squeeze"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("commits   1"), "{}", both(&o));
    assert!(!stdout(&o).contains("\nrecovery  "), "{}", both(&o));
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("\npacked    1 packs ("), "{}", both(&o));
    assert!(!stdout(&o).contains("\nrecovery  "), "{}", both(&o));
}

/// `(protected, packs)` from `check`'s recovery line.
fn protection_of(check: &str) -> (u64, u64) {
    let line = check
        .lines()
        .find_map(|l| l.strip_prefix("recovery  "))
        .unwrap_or_else(|| panic!("no recovery line:\n{check}"));
    let words: Vec<&str> = line.split(' ').collect();
    assert_eq!(words[1], "of", "{line}");
    (words[0].parse().unwrap(), words[2].parse().unwrap())
}

/// Older goldens: `upgrade`, then `squeeze`, and every pack has its parity.
#[test]
fn an_upgraded_older_golden_is_fully_protected_after_one_squeeze() {
    let dir = tempfile::tempdir().unwrap();
    for rel in OLDER_GOLDENS {
        let img = golden_copy(dir.path(), rel);
        let before = std::fs::read(&img).unwrap();
        let o = chonkfs(&["upgrade", "--dry-run"], &img);
        assert_eq!(o.status.code(), Some(0), "{rel}: {}", both(&o));
        assert!(
            std::fs::read(&img).unwrap() == before,
            "{rel}: dry run wrote"
        );

        let o = chonkfs(&["upgrade"], &img);
        assert_eq!(o.status.code(), Some(0), "{rel}: {}", both(&o));
        for line in [
            "recovery: chonkfs older than 0.4.0 can then open this image read-only only",
            "the next `chonkfs squeeze` adds the recovery data",
        ] {
            assert!(stdout(&o).contains(line), "{rel}: {}", both(&o));
        }
        assert_eq!(features_of(&img), chonkfs_format::CREATE_FEATURES, "{rel}");

        let o = chonkfs(&["squeeze"], &img);
        assert_eq!(o.status.code(), Some(0), "{rel}: {}", both(&o));
        assert!(stdout(&o).contains("\nrecovery  "), "{rel}: {}", both(&o));
        let o = chonkfs(&["check"], &img);
        assert_eq!(o.status.code(), Some(0), "{rel}: {}", both(&o));
        let (protected, packs) = protection_of(&stdout(&o));
        assert!(packs > 0 && protected == packs, "{rel}: {}", both(&o));

        let o = chonkfs(&["upgrade"], &img);
        assert_eq!(o.status.code(), Some(0), "{rel}: {}", both(&o));
        assert!(stdout(&o).contains("nothing to do"), "{rel}: {}", both(&o));
        assert!(!stdout(&o).contains("recovery"), "{rel}: {}", both(&o));
    }
}

#[test]
fn upgrade_refuses_an_image_in_use_and_things_that_are_not_images() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("v1.chonk");
    make_v1_image(&img);
    let holder = std::sync::Arc::new(open_backing(&img, true));
    let (writer, _) = Store::open(
        std::sync::Arc::clone(&holder),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let before = bytes_through(&holder);
    for args in [&["upgrade"][..], &["upgrade", "--dry-run"]] {
        let o = chonkfs(args, &img);
        assert_eq!(o.status.code(), Some(2), "{}", both(&o));
        assert!(
            stderr(&o).contains("in use by another process"),
            "{}",
            both(&o)
        );
    }
    assert!(bytes_through(&holder) == before);
    writer.close().unwrap();
    drop(holder);
    assert!(features_of(&img).is_empty());

    let junk = dir.path().join("junk.chonk");
    std::fs::write(&junk, vec![7u8; 64 * 1024]).unwrap();
    let o = chonkfs(&["upgrade"], &junk);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("no valid chonkfs header"),
        "{}",
        both(&o)
    );
    let o = chonkfs(&["upgrade"], &dir.path().join("missing"));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
}

#[test]
fn squeeze_packs_the_data_and_the_image_stays_clean() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let bytes = write_a_file(&img);
    let o = chonkfs(&["squeeze", "--threads", "2"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("files     1 looked at, 1 squeezed"),
        "{}",
        both(&o)
    );
    assert!(
        out.contains("data      19.53 KiB in 1 units ->"),
        "{}",
        both(&o)
    );
    assert!(out.contains("commits   1"), "{}", both(&o));
    // One pack of a few blocks: one parity block, written with the pack.
    assert!(
        out.contains(
            "\nrecovery  4.00 KiB of parity written; 0 older packs protected, \
             0 unreadable packs skipped\n"
        ),
        "{}",
        both(&o)
    );
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("\npacked    1 packs ("), "{}", both(&o));
    assert_eq!(protection_of(&stdout(&o)), (1, 1), "{}", both(&o));

    // Nothing left to squeeze: no commit.
    let o = chonkfs(&["squeeze"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("commits   0"), "{}", both(&o));
    assert!(!stdout(&o).contains("\nrecovery  "), "{}", both(&o));
    assert_eq!(read_the_file(&img), bytes);
}

/// The bytes of `/data.bin`, through the core API.
fn read_the_file(img: &Path) -> Vec<u8> {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_meta::Meta;
    use chonkfs_vfs::{Filesystem, Ino};

    let (store, _) = Store::open(open_backing(img, false), OpenOptions::default()).unwrap();
    let volume = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    let attr = volume.lookup(Ino::ROOT, b"data.bin").unwrap().attr;
    volume.read(attr.ino, None, 0, attr.size as u32).unwrap()
}

/// Whether `img` was closed cleanly, read without writing.
fn was_clean(img: &Path) -> bool {
    let (_, report) = Store::open(open_backing(img, false), OpenOptions::default()).unwrap();
    report.was_clean
}

/// A copy of `img` as a crash would leave it: taken while a writable volume
/// has the image open, after a commit, so it is consistent but marked open.
fn crashed_copy(img: &Path) -> std::path::PathBuf {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_core::testing::force_commit;
    use chonkfs_meta::Meta;

    let copy = img.with_extension("crashed");
    let holder = Arc::new(open_backing(img, true));
    let (store, _) = Store::open(
        Arc::clone(&holder),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let volume = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    force_commit(&volume);
    std::fs::write(&copy, bytes_through(&holder)).unwrap();
    volume.close().unwrap();
    drop(holder);
    assert!(!was_clean(&copy), "the copy must look crashed");
    copy
}

/// Overwrites the tail header copy of `img` with data, as extents written
/// after the last commit and never committed do in a crash (the allocator
/// places them at the last root's `data_end`, where the tail copy sits).
fn overwrite_tail_copy(img: &Path) {
    use std::io::{Seek, SeekFrom, Write};

    let (store, _) = Store::open(open_backing(img, false), OpenOptions::default()).unwrap();
    let at = store.header().unwrap().current_root().unwrap().data_end;
    drop(store);
    let mut f = std::fs::OpenOptions::new().write(true).open(img).unwrap();
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(&[0xA5; 4096]).unwrap();
}

/// M4-TAIL: an image not closed cleanly whose tail copy was overwritten by
/// uncommitted extents is sound (A or B opened it), so `check` says so as a
/// note; the same damage on a cleanly closed image stays a problem.
#[test]
fn check_notes_an_overwritten_tail_of_an_unclean_image_but_not_of_a_clean_one() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    write_a_file(&img);

    let crashed = crashed_copy(&img);
    let sound = chonkfs(&["check"], &crashed);
    assert_eq!(sound.status.code(), Some(0), "{}", both(&sound));
    assert!(!stdout(&sound).contains("overwritten"), "{}", both(&sound));
    overwrite_tail_copy(&crashed);
    let o = chonkfs(&["check"], &crashed);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains(
            "header    Tail: overwritten after the last commit (expected: not closed cleanly)"
        ),
        "{}",
        both(&o)
    );
    assert!(!stdout(&o).contains("PROBLEM"), "{}", both(&o));
    assert!(!was_clean(&crashed));

    let closed = dir.path().join("closed.chonk");
    std::fs::copy(&img, &closed).unwrap();
    assert!(was_clean(&closed));
    overwrite_tail_copy(&closed);
    let o = chonkfs(&["check"], &closed);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(
        stdout(&o).contains("PROBLEM   header copy Tail"),
        "{}",
        both(&o)
    );
    assert!(!stdout(&o).contains("overwritten"), "{}", both(&o));
}

/// A refusal must not write: the bytes stay as they were, and an image that
/// was not closed cleanly stays that way (the marker is what `check` reports
/// after a crash).
#[test]
fn squeeze_refuses_an_old_image_without_writing_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("v1.chonk");
    make_v1_image(&img);
    let crashed = crashed_copy(&img);
    assert!(was_clean(&img));
    for (image, clean) in [(&img, true), (&crashed, false)] {
        let before = std::fs::read(image).unwrap();
        for args in [&["squeeze"][..], &["squeeze", "--compact"]] {
            let o = chonkfs(args, image);
            assert_eq!(o.status.code(), Some(2), "{}", both(&o));
            assert!(stderr(&o).contains("chonkfs upgrade"), "{}", both(&o));
            assert!(
                std::fs::read(image).unwrap() == before,
                "{args:?} changed the image it refused"
            );
            assert_eq!(was_clean(image), clean);
        }
        assert!(features_of(image).is_empty());
    }
    let o = chonkfs(&["check"], &crashed);
    assert!(stdout(&o).contains("not closed cleanly"), "{}", both(&o));
}

#[test]
fn squeeze_works_on_an_image_that_was_not_closed_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let bytes = write_a_file(&img);
    let crashed = crashed_copy(&img);
    let o = chonkfs(&["squeeze"], &crashed);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("files     1 looked at, 1 squeezed"),
        "{}",
        both(&o)
    );
    assert!(was_clean(&crashed));
    assert_eq!(read_the_file(&crashed), bytes);
}

/// `mount` reads the image first, so an image it can't serve is refused
/// without a write (here: metadata but no file system, closed or crashed).
/// Nothing is mounted: the refusal comes before any mount point is touched.
/// Skipped in a stub build (no libfuse3, no Dokany headers): `mount` then
/// exits before it opens the image, so the test could not tell a refusal from
/// a missing backend.
#[test]
fn mount_refuses_an_image_without_a_file_system_without_writing_to_it() {
    use std::sync::Arc;

    use chonkfs_meta::Meta;
    use chonkfs_store::CreateOptions;

    if common::os::mount_layer().is_err() {
        eprintln!("skipped: this build has no FUSE backend (stub build)");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let mountpoint = common::os::mountpoint_in(dir.path());
    let img = dir.path().join("nofs.chonk");
    let crashed = img.with_extension("crashed");
    // The copy is read through the backing that holds the image: a second
    // handle can't read it on Windows (the lock is mandatory).
    let holder = Arc::new(create_backing(&img));
    let store = Store::create(Arc::clone(&holder), CreateOptions::default()).unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    meta.commit().unwrap();
    std::fs::write(&crashed, bytes_through(&holder)).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    drop(holder);
    assert!(was_clean(&img));
    assert!(!was_clean(&crashed), "the copy must look crashed");

    for (image, clean) in [(&img, true), (&crashed, false)] {
        let before = std::fs::read(image).unwrap();
        let o = run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
            .isolated(&home)
            .env_remove("CHONKFS_LOG")
            .args(["mount", "--foreground"])
            .arg(image)
            .arg(&mountpoint));
        assert_eq!(o.status.code(), Some(2), "{}", both(&o));
        assert!(
            stderr(&o).contains("has no file system"),
            "mount refused for another reason: {}",
            both(&o)
        );
        assert!(
            std::fs::read(image).unwrap() == before,
            "mount changed the image it refused: {}",
            both(&o)
        );
        assert_eq!(was_clean(image), clean);
    }
}

#[test]
fn squeeze_refuses_an_image_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let (writer, _) = Store::open(
        open_backing(&img, true),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let o = chonkfs(&["squeeze"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("in use by another process"),
        "{}",
        both(&o)
    );
    writer.close().unwrap();
}

#[test]
fn squeeze_compact_shrinks_the_file_and_discards_the_rollback_history() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let bytes = write_a_file(&img);
    let o = chonkfs(&["check", "--rollback", "1"], &img);
    assert_eq!(o.status.code(), Some(0), "history before: {}", both(&o));
    let before = std::fs::metadata(&img).unwrap().len();

    let o = chonkfs(&["squeeze", "--compact"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("files     1 looked at, 1 squeezed"),
        "{}",
        both(&o)
    );
    assert!(out.contains("\ncompacted "), "{}", both(&o));
    assert!(out.contains("\nmetadata  redb file "), "{}", both(&o));
    assert!(out.contains("older roots discarded"), "{}", both(&o));
    let after = std::fs::metadata(&img).unwrap().len();
    assert!(after < before, "{after} >= {before}");
    assert!(out.contains(&format!("({after} bytes, ")), "{}", both(&o));

    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("closed cleanly"), "{}", both(&o));
    // Stored metadata: both copies of every block, compressed (so less than
    // whole 16 KiB blocks), plus the page table.
    let line = stdout(&o)
        .lines()
        .find(|l| l.starts_with("metadata  "))
        .map(str::to_owned)
        .unwrap_or_default();
    let words: Vec<&str> = line.split_whitespace().collect();
    assert!(
        words.len() > 8 && words[5] == "blocks," && words[7] == "bytes" && words[8] == "stored",
        "{line}"
    );
    let blocks: u64 = words[4].parse().unwrap();
    let stored: u64 = words[6].parse().unwrap();
    assert!(stored < 2 * 16_384 * blocks, "{line}");
    let ratio = stdout(&o)
        .lines()
        .find(|l| l.starts_with("metadata  ") && l.contains("blocks compressed"))
        .map(str::to_owned)
        .unwrap_or_default();
    assert!(
        ratio.ends_with("x smaller") && ratio.contains(&format!(" of {blocks} blocks")),
        "{}",
        both(&o)
    );
    assert!(stdout(&o).contains("roots     1 kept"), "{}", both(&o));
    let o = chonkfs(&["check", "--rollback", "1"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(stderr(&o).contains("not available"), "{}", both(&o));
    assert_eq!(read_the_file(&img), bytes);
}

#[test]
fn quiet_prints_only_errors() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    let o = chonkfs(&["-q", "create"], &img);
    assert!(o.status.success(), "{}", both(&o));
    assert!(o.stdout.is_empty() && o.stderr.is_empty(), "{}", both(&o));
    write_a_file(&img);
    for args in [&["squeeze", "-q"][..], &["check", "--quiet"]] {
        let o = chonkfs(args, &img);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", both(&o));
        assert!(
            o.stdout.is_empty() && o.stderr.is_empty(),
            "{args:?}: {}",
            both(&o)
        );
    }
    let o = chonkfs(&["-q", "check"], &dir.path().join("missing"));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(stderr(&o).starts_with("chonkfs: "), "{}", both(&o));
    let o = chonkfs(&["-q", "-v", "check"], &img);
    assert_eq!(o.status.code(), Some(2), "conflicting flags: {}", both(&o));
}

#[test]
fn steps_go_to_stderr_and_results_to_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    let o = chonkfs(&["create"], &img);
    assert!(
        stdout(&o).contains("\nsettings  compression balanced"),
        "{}",
        both(&o)
    );
    assert!(
        stderr(&o).contains("• writes are stored as they come"),
        "{}",
        both(&o)
    );
    write_a_file(&img);

    let o = chonkfs(&["squeeze", "--compact"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let (out, err) = (stdout(&o), stderr(&o));
    assert!(err.contains("• squeezing "), "{}", both(&o));
    assert!(err.contains("• squeeze took "), "{}", both(&o));
    assert!(err.contains("• compact took "), "{}", both(&o));
    assert!(!out.contains('•'), "{}", both(&o));
    assert!(
        out.contains("data      19.53 KiB in 1 units -> "),
        "{}",
        both(&o)
    );

    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("\nsize      19.53 KiB of files in a "),
        "{}",
        both(&o)
    );
    assert!(stderr(&o).contains("• check took "), "{}", both(&o));
}

#[test]
fn status_without_mounts() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let status = |target: Option<&Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_chonkfs"));
        cmd.arg("status").isolated(&home);
        if let Some(t) = target {
            cmd.arg(t);
        }
        run(&mut cmd)
    };
    let o = status(None);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert_eq!(
        stdout(&o),
        "no chonkfs volumes are mounted\n",
        "{}",
        both(&o)
    );
    let o = status(Some(&dir.path().join("mnt")));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("no chonkfs mount is serving"),
        "{}",
        both(&o)
    );
}

#[test]
fn import_copies_a_folder_and_refuses_a_taken_name_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("i.chonk");
    created(&img);
    let src = dir.path().join("tree");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("sub/f.txt"), b"imported").unwrap();
    let import = |dest: Option<&str>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_chonkfs"));
        cmd.arg("import").arg(&img).arg(&src);
        if let Some(d) = dest {
            cmd.arg(d);
        }
        run(&mut cmd)
    };

    let o = import(None);
    assert!(o.status.success(), "{}", both(&o));
    assert!(
        stdout(&o).contains("imported  1 files, 2 folders"),
        "{}",
        both(&o)
    );

    let before = std::fs::read(&img).unwrap();
    let o = import(None);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("/tree already exists in the image"),
        "{}",
        both(&o)
    );
    let o = import(Some("/missing"));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert_eq!(std::fs::read(&img).unwrap(), before, "a refusal wrote");

    // Into a folder of the image: it lands as /tree/sub/tree.
    let o = import(Some("/tree/sub"));
    assert!(o.status.success(), "{}", both(&o));
    let o = chonkfs(&["check"], &img);
    assert!(o.status.success(), "{}", both(&o));
    assert!(stdout(&o).contains("OK"), "{}", both(&o));
}

/// The golden images older than `recovery` that hold a file system, under
/// `tests/fixtures/images`.
const OLDER_GOLDENS: [&str; 3] = [
    "0.1.0/fs-basic.chonk",
    "0.2.0/fs-packed.chonk",
    "0.3.0/fs-meta.chonk",
];

/// Every golden image that holds a file system.
const FS_GOLDENS: [&str; 4] = [
    OLDER_GOLDENS[0],
    OLDER_GOLDENS[1],
    OLDER_GOLDENS[2],
    "0.4.0/fs-recovery.chonk",
];

/// A copy of golden image `rel` in `dir`.
fn golden_copy(dir: &Path, rel: &str) -> std::path::PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/images")
        .join(rel);
    let img = dir.join(rel.replace('/', "-"));
    std::fs::copy(&src, &img).unwrap_or_else(|e| panic!("{}: {e}", src.display()));
    img
}

/// The preflight child passes every golden, with and without the writable
/// rehearsal, and leaves its bytes alone; `check` (now preflight plus a
/// supervised child) prints exactly what the check itself prints, and
/// `squeeze` goes on as before.
#[test]
fn the_preflight_passes_every_golden_without_changing_it() {
    let dir = tempfile::tempdir().unwrap();
    for rel in FS_GOLDENS {
        let img = golden_copy(dir.path(), rel);
        let before = std::fs::read(&img).unwrap();
        for args in [&["__preflight"][..], &["__preflight", "--rehearse"]] {
            let o = chonkfs(args, &img);
            assert_eq!(o.status.code(), Some(0), "{rel} {args:?}: {}", both(&o));
            assert!(o.stdout.is_empty(), "{rel} {args:?}: {}", both(&o));
            assert!(
                std::fs::read(&img).unwrap() == before,
                "{rel} {args:?} changed the image"
            );
        }

        let checked = chonkfs(&["check"], &img);
        assert_eq!(checked.status.code(), Some(0), "{rel}: {}", both(&checked));
        let direct = chonkfs(&["check", "--supervised-child"], &img);
        assert_eq!(stdout(&checked), stdout(&direct), "{rel}");
        assert!(
            stdout(&checked).ends_with("OK\n"),
            "{rel}: {}",
            both(&checked)
        );
        assert!(std::fs::read(&img).unwrap() == before, "{rel}: check wrote");

        let o = chonkfs(&["squeeze"], &img);
        if rel.starts_with("0.1.0/") {
            assert_eq!(o.status.code(), Some(2), "{rel}: {}", both(&o));
            assert!(
                stderr(&o).contains("chonkfs upgrade"),
                "{rel}: {}",
                both(&o)
            );
            assert!(
                std::fs::read(&img).unwrap() == before,
                "{rel}: refusal wrote"
            );
        } else {
            assert_eq!(o.status.code(), Some(0), "{rel}: {}", both(&o));
            let o = chonkfs(&["check"], &img);
            assert_eq!(o.status.code(), Some(0), "{rel} squeezed: {}", both(&o));
        }
    }
}

/// `CHONKFS_PREFLIGHT_TIMEOUT` outside 1–3600 s is an error, not a default.
#[test]
fn a_bad_preflight_timeout_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    for cmd in ["check", "squeeze"] {
        for value in ["0", "abc", "4000"] {
            let o = run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
                .env("CHONKFS_PREFLIGHT_TIMEOUT", value)
                .arg(cmd)
                .arg(&img));
            assert_eq!(o.status.code(), Some(2), "{cmd} {value}: {}", both(&o));
            assert!(
                stderr(&o).contains("CHONKFS_PREFLIGHT_TIMEOUT"),
                "{cmd} {value}: {}",
                both(&o)
            );
        }
    }
    let o = run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .env("CHONKFS_PREFLIGHT_TIMEOUT", "5")
        .arg("check")
        .arg(&img));
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
}

// ---- scrub ----

/// A packed, raw, protected `/data.bin` (5 blocks of data, 1 block of parity,
/// so one bad block per pack is repairable and two are not), then `damage`
/// applied to the image's bytes. The marker run sits at the end of the pack:
/// `at` is the offset of its last copy.
fn damaged_pack_image(dir: &Path, damage: impl FnOnce(&mut [u8], usize)) -> std::path::PathBuf {
    let img = dir.join("a.chonk");
    created(&img);
    write_a_file(&img);
    pack_the_file(&img, true);
    let mut bytes = std::fs::read(&img).unwrap();
    let marker = b"CHONKFS-GOLDEN-MARKER.";
    let at = bytes
        .windows(marker.len())
        .rposition(|w| w == marker)
        .unwrap_or_else(|| panic!("a raw pack holds the bytes as they are"));
    damage(&mut bytes, at);
    std::fs::write(&img, bytes).unwrap();
    img
}

#[test]
fn scrub_leaves_a_clean_image_byte_identical_and_says_ok() {
    let dir = tempfile::tempdir().unwrap();
    for rel in FS_GOLDENS {
        let img = golden_copy(dir.path(), rel);
        let before = std::fs::read(&img).unwrap();
        for args in [&["scrub"][..], &["scrub", "--dry-run"]] {
            let o = chonkfs(args, &img);
            assert_eq!(o.status.code(), Some(0), "{rel} {args:?}: {}", both(&o));
            assert!(stdout(&o).ends_with("OK\n"), "{rel}: {}", both(&o));
            assert!(
                std::fs::read(&img).unwrap() == before,
                "{rel} {args:?}: the image changed"
            );
        }
    }
}

#[test]
fn scrub_repairs_a_pack_within_what_its_recovery_data_covers() {
    let dir = tempfile::tempdir().unwrap();
    let img = damaged_pack_image(dir.path(), |b, at| b[at + 3] ^= 0x01);
    assert_eq!(chonkfs(&["check"], &img).status.code(), Some(1));
    let o = chonkfs(&["scrub"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("repaired  pack 1 at ") && out.contains("from the recovery data"),
        "{}",
        both(&o)
    );
    assert!(
        out.contains("summary   1 repaired, 0 damaged"),
        "{}",
        both(&o)
    );
    assert!(out.ends_with("OK\n"), "{}", both(&o));
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let o = chonkfs(&["scrub"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("summary   0 repaired"), "{}", both(&o));
}

#[test]
fn scrub_names_the_file_when_a_pack_is_past_repair() {
    let dir = tempfile::tempdir().unwrap();
    let img = damaged_pack_image(dir.path(), |b, at| {
        b[at + 3] ^= 0x01;
        b[at - 8192] ^= 0x01;
    });
    let before = std::fs::read(&img).unwrap();
    let o = chonkfs(&["scrub"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    let out = stdout(&o);
    assert!(out.contains("DAMAGE    pack 1 at "), "{}", both(&o));
    assert!(out.contains("file /data.bin"), "{}", both(&o));
    assert!(out.contains("note      damage is left"), "{}", both(&o));
    assert!(!out.contains("OK"), "{}", both(&o));
    assert!(
        std::fs::read(&img).unwrap() == before,
        "an unrepairable pack must leave the image as it was"
    );
    assert_eq!(chonkfs(&["check"], &img).status.code(), Some(1));
}

#[test]
fn scrub_dry_run_reports_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let img = damaged_pack_image(dir.path(), |b, at| b[at + 3] ^= 0x01);
    let before = std::fs::read(&img).unwrap();
    let o = chonkfs(&["scrub", "--dry-run"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("would repair pack 1 at ") && out.contains("nothing written"),
        "{}",
        both(&o)
    );
    assert!(
        std::fs::read(&img).unwrap() == before,
        "a dry run changed the image"
    );
    // The same image, repaired for real afterwards.
    assert_eq!(chonkfs(&["scrub"], &img).status.code(), Some(0));
}

#[test]
fn scrub_keeps_the_not_closed_cleanly_marker_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    write_a_file(&img);
    let crashed = crashed_copy(&img);
    let o = chonkfs(&["scrub"], &crashed);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("note      the image was not closed cleanly"),
        "{}",
        both(&o)
    );
    assert!(!was_clean(&crashed), "scrub cleared the marker");
}

#[test]
fn scrub_refuses_an_image_in_use_and_things_that_are_not_images() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let holder = std::sync::Arc::new(open_backing(&img, true));
    let (writer, _) = Store::open(
        std::sync::Arc::clone(&holder),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let before = bytes_through(&holder);
    for args in [&["scrub"][..], &["scrub", "--dry-run"]] {
        let o = chonkfs(args, &img);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", both(&o));
        assert!(
            stderr(&o).contains("in use by another process"),
            "{args:?}: {}",
            both(&o)
        );
    }
    assert!(
        bytes_through(&holder) == before,
        "a refused scrub changed the image"
    );
    writer.close().unwrap();
    drop(holder);

    let o = chonkfs(&["scrub"], &dir.path().join("missing"));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    let text = dir.path().join("text.chonk");
    std::fs::write(&text, b"not an image").unwrap();
    let o = chonkfs(&["scrub"], &text);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(std::fs::read(&text).unwrap() == b"not an image");
}

#[test]
fn scrub_quiet_still_prints_damage() {
    let dir = tempfile::tempdir().unwrap();
    let img = damaged_pack_image(dir.path(), |b, at| {
        b[at + 3] ^= 0x01;
        b[at - 8192] ^= 0x01;
    });
    let o = chonkfs(&["-q", "scrub"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", both(&o));
    assert!(stdout(&o).contains("DAMAGE    pack 1"), "{}", both(&o));
    assert!(!stdout(&o).contains("image     "), "{}", both(&o));
}

// ---- rollback ----

/// Creates `names` as empty files in the root of `img`, one writable volume
/// session (open, create, close) per name, so each leaves its own commit.
fn add_files_one_session_each(img: &Path, names: &[&str]) {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_meta::Meta;
    use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};

    for name in names {
        let (store, _) = Store::open(
            open_backing(img, true),
            OpenOptions {
                writable: true,
                rollback: 0,
            },
        )
        .unwrap();
        let volume =
            Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
        let ctx = Ctx {
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let flags = OpenFlags {
            read: true,
            write: true,
            ..OpenFlags::default()
        };
        let (e, fh) = volume
            .create(&ctx, Ino::ROOT, name.as_bytes(), 0o644, flags, true)
            .unwrap();
        volume.release(e.attr.ino, fh);
        volume.close().unwrap();
    }
}

/// Which of `names` exist in the root folder of `img` at the root `rollback`
/// commits back, read through a read-only volume.
fn present_at(img: &Path, rollback: usize, names: &[&str]) -> Vec<bool> {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_meta::Meta;
    use chonkfs_vfs::{Filesystem, Ino};

    let (store, _) = Store::open(
        open_backing(img, false),
        OpenOptions {
            writable: false,
            rollback,
        },
    )
    .unwrap();
    let volume = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    assert!(volume.properties().read_only);
    names
        .iter()
        .map(|n| volume.lookup(Ino::ROOT, n.as_bytes()).is_ok())
        .collect()
}

/// The commit numbers of `img`'s root ring, newest first, and the newest
/// root's `data_end`.
fn ring_of(img: &Path) -> (Vec<u64>, u64) {
    let (store, _) = Store::open(open_backing(img, false), OpenOptions::default()).unwrap();
    let roots = store.header().unwrap().roots;
    (roots.iter().map(|r| r.seq).collect(), roots[0].data_end)
}

/// An image with three files, each added by its own session, so the ring's
/// root `n` is the image without the `n` newest of `f1`, `f2`, `f3`.
fn three_commit_image(dir: &Path) -> std::path::PathBuf {
    let img = dir.join("a.chonk");
    created(&img);
    add_files_one_session_each(&img, &["f1", "f2", "f3"]);
    assert_eq!(present_at(&img, 0, &["f1", "f2", "f3"]), [true; 3]);
    assert_eq!(
        present_at(&img, 1, &["f1", "f2", "f3"]),
        [true, true, false]
    );
    img
}

#[test]
fn rollback_without_a_number_lists_the_ring_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let before = std::fs::read(&img).unwrap();
    let (seqs, _) = ring_of(&img);
    let o = chonkfs(&["rollback"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains(&format!("roots     {} kept, newest first", seqs.len())),
        "{}",
        both(&o)
    );
    // Newest first: each commit's line follows the previous one's.
    let mut at = 0;
    for (i, seq) in seqs.iter().enumerate() {
        let line = format!("  {i:>2}  commit {seq}  image ");
        let found = out[at..]
            .find(&line)
            .unwrap_or_else(|| panic!("{line:?} missing or out of order: {}", both(&o)));
        at += found + line.len();
    }
    assert!(std::fs::read(&img).unwrap() == before, "listing wrote");
}

#[test]
fn rollback_dry_run_names_the_commits_and_leaves_the_bytes_alone() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let before = std::fs::read(&img).unwrap();
    let (seqs, _) = ring_of(&img);
    let o = chonkfs(&["rollback", "--dry-run"], &img);
    assert_eq!(o.status.code(), Some(2), "a dry run needs N: {}", both(&o));
    let o = run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .args(["rollback"])
        .arg(&img)
        .args(["2", "--dry-run"]));
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains(&format!(
            "would roll back 2 commits: drops commit {}, commit {}; commit {} becomes the newest",
            seqs[0], seqs[1], seqs[2]
        )),
        "{}",
        both(&o)
    );
    assert!(std::fs::read(&img).unwrap() == before, "a dry run wrote");
}

/// `chonkfs rollback <img> <args…>`.
fn rollback(img: &Path, args: &[&str]) -> Output {
    run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .arg("rollback")
        .arg(img)
        .args(args))
}

#[test]
fn rollback_zero_and_too_far_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let before = std::fs::read(&img).unwrap();
    let (seqs, _) = ring_of(&img);

    let o = rollback(&img, &["0"]);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(stdout(&o).contains("nothing to do"), "{}", both(&o));
    let o = rollback(&img, &["0", "--dry-run"]);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));

    for n in [&seqs.len().to_string()[..], "99"] {
        let o = rollback(&img, &[n]);
        assert_eq!(o.status.code(), Some(2), "{n}: {}", both(&o));
        assert!(
            stderr(&o).contains(&format!(
                "keeps {} roots (0 to {})",
                seqs.len(),
                seqs.len() - 1
            )),
            "{}",
            both(&o)
        );
    }
    assert!(std::fs::read(&img).unwrap() == before, "a no-op wrote");
}

#[test]
fn rollback_makes_the_older_root_the_newest_and_check_is_clean() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let (before, _) = ring_of(&img);

    let o = rollback(&img, &["2"]);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains(&format!(
            "rolled back 2 commits: dropped commit {}, commit {}; commit {} is the newest",
            before[0], before[1], before[2]
        )),
        "{}",
        both(&o)
    );
    assert!(out.contains("can't be got back"), "{}", both(&o));

    // The ring is the old ring from root 2 on, and the file ends with the
    // tail copy of the new newest root, not the dropped commits' data.
    let (after, data_end) = ring_of(&img);
    assert_eq!(after, before[2..], "{before:?} -> {after:?}");
    assert_eq!(std::fs::metadata(&img).unwrap().len(), data_end + 4096);
    // Older content, seen through a read-only volume.
    assert_eq!(
        present_at(&img, 0, &["f1", "f2", "f3"]),
        [true, false, false]
    );

    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(!out.contains("PROBLEM"), "{}", both(&o));
    assert!(out.contains("header    Tail: commit "), "{}", both(&o));
    assert!(out.contains("state     closed cleanly"), "{}", both(&o));
    assert!(
        out.contains(&format!("roots     {} kept", after.len())),
        "{}",
        both(&o)
    );
}

#[test]
fn rollback_keeps_the_not_closed_cleanly_marker() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let crashed = crashed_copy(&img);
    let o = rollback(&crashed, &["1"]);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(!was_clean(&crashed), "rollback hid a crash from `check`");
    let o = chonkfs(&["check"], &crashed);
    assert!(stdout(&o).contains("not closed cleanly"), "{}", both(&o));
}

#[test]
fn rollback_refuses_before_writing_when_it_cannot_screen_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let before = std::fs::read(&img).unwrap();
    let o = run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .env("CHONKFS_PREFLIGHT_TIMEOUT", "abc")
        .arg("rollback")
        .arg(&img)
        .arg("1"));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("CHONKFS_PREFLIGHT_TIMEOUT"),
        "{}",
        both(&o)
    );
    assert!(std::fs::read(&img).unwrap() == before, "a refusal wrote");
}

#[test]
fn rollback_refuses_an_image_in_use_and_things_that_are_not_images() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let (writer, _) = Store::open(
        open_backing(&img, true),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    for args in [&[][..], &["1"], &["1", "--dry-run"]] {
        let o = rollback(&img, args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", both(&o));
        assert!(
            stderr(&o).contains("in use by another process"),
            "{args:?}: {}",
            both(&o)
        );
    }
    writer.close().unwrap();
    let o = rollback(&dir.path().join("missing.chonk"), &["1"]);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    let junk = dir.path().join("junk.chonk");
    std::fs::write(&junk, vec![7u8; 64 * 1024]).unwrap();
    let o = rollback(&junk, &["1"]);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
}

#[test]
fn mount_rollback_refuses_sync_at_parse_time_and_mounts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let img = three_commit_image(dir.path());
    let before = std::fs::read(&img).unwrap();
    let mp = dir.path().join("mp");
    std::fs::create_dir(&mp).unwrap();
    let o = run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .isolated(dir.path())
        .arg("mount")
        .arg(&img)
        .arg(&mp)
        .args(["--rollback", "1", "--sync"]));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(stderr(&o).contains("cannot be used with"), "{}", both(&o));
    assert!(std::fs::read(&img).unwrap() == before);
    assert!(
        !registry_or_logs_exist(dir.path()),
        "no registry or log: nothing started"
    );
}

// only-on: macos, linux: Windows can't create the files with a line break in the name; windows.rs checks the refusal on paths that don't exist
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn mount_refuses_a_path_with_a_line_break_before_starting_anything() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a\nb.chonk");
    created(&img);
    let plain = dir.path().join("plain.chonk");
    created(&plain);
    let mp = dir.path().join("mp");
    std::fs::create_dir(&mp).unwrap();
    let bad_mp = dir.path().join("mp\rx");
    std::fs::create_dir(&bad_mp).unwrap();
    for (image, mountpoint) in [(&img, &mp), (&plain, &bad_mp)] {
        let o = run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
            .isolated(dir.path())
            .arg("mount")
            .arg("--")
            .arg(image)
            .arg(mountpoint));
        assert_eq!(o.status.code(), Some(2), "{}", both(&o));
        assert!(stderr(&o).contains("line break"), "{}", both(&o));
        assert!(
            !registry_or_logs_exist(dir.path()),
            "nothing registered or logged: {}",
            both(&o)
        );
    }
}

// Linux twin of the macOS test of the default mount point under /Volumes
// (`mount.rs`): Linux has no default, so a mount without one is refused
// before anything starts (plan D4).
// only-on: linux: only Linux has no default mount point (D4); macOS mounts under /Volumes
#[cfg(target_os = "linux")]
#[test]
fn mount_without_a_mount_point_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let before = std::fs::read(&img).unwrap();
    let o = chonkfs_in(dir.path(), &["mount".as_ref(), img.as_os_str()]);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o)
            .contains("give a mount point: this system has no default place for chonkfs volumes"),
        "{}",
        both(&o)
    );
    assert!(std::fs::read(&img).unwrap() == before, "image untouched");
    assert!(
        !registry_or_logs_exist(dir.path()),
        "no process, entry or log: nothing started"
    );
}

/// `chonkfs <args>` with HOME set to `home`, so no registry or log of the
/// user's is read or written.
fn chonkfs_in(home: &Path, args: &[&std::ffi::OsStr]) -> Output {
    run(Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .isolated(home)
        .args(args))
}

fn info(home: &Path, image: &Path) -> Output {
    chonkfs_in(home, &["info".as_ref(), "--".as_ref(), image.as_os_str()])
}

#[test]
fn info_of_a_fresh_image_counts_no_files() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(out.contains("image     "), "{}", both(&o));
    assert!(out.contains("uuid      "), "{}", both(&o));
    assert!(out.contains("features  packed"), "{}", both(&o));
    assert!(
        out.contains(&format!("created by {}", env!("CARGO_PKG_VERSION"))),
        "{}",
        both(&o)
    );
    assert!(
        out.contains("contents  0 B in 0 files, image "),
        "{}",
        both(&o)
    );
    assert!(
        !out.contains("counted"),
        "no age without a daemon: {}",
        both(&o)
    );
    assert!(
        !registry_or_logs_exist(dir.path()),
        "info registers nothing"
    );
}

#[test]
fn info_after_an_import_gives_the_exact_count_and_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let src = dir.path().join("tree");
    std::fs::create_dir_all(src.join("sub")).unwrap();
    std::fs::write(src.join("one"), vec![1u8; 1024]).unwrap();
    std::fs::write(src.join("two"), vec![2u8; 2048]).unwrap();
    std::fs::write(src.join("sub/three"), vec![3u8; 1024]).unwrap();
    std::fs::hard_link(src.join("one"), src.join("sub/one-again")).unwrap();
    let o = chonkfs_in(
        dir.path(),
        &[
            "import".as_ref(),
            "--".as_ref(),
            img.as_os_str(),
            src.as_os_str(),
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    // 1024 + 2048 + 1024 bytes in three files: the hard link counts once.
    assert!(
        stdout(&o).contains("contents  4.00 KiB in 3 files, image "),
        "{}",
        both(&o)
    );
}

/// P-DASHDASH: `--` makes a dash-led image name a path, for `info` and `mount`.
#[test]
fn a_dash_led_name_after_double_dash_is_a_path() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("-x.chonk");
    created(&img);
    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("contents  0 B in 0 files"),
        "{}",
        both(&o)
    );
    // A missing mount point named `-mp` is refused by name, not by clap.
    let o = chonkfs_in(
        dir.path(),
        &[
            "mount".as_ref(),
            "--".as_ref(),
            img.as_os_str(),
            dir.path().join("-mp").as_os_str(),
        ],
    );
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    let err = stderr(&o);
    assert!(err.contains("-mp"), "{}", both(&o));
    assert!(!err.contains("unexpected argument"), "{}", both(&o));
}

#[test]
fn info_of_something_that_is_not_an_image_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let o = info(dir.path(), &dir.path().join("missing.chonk"));
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    let junk = dir.path().join("junk.chonk");
    std::fs::write(&junk, vec![7u8; 64 * 1024]).unwrap();
    let o = info(dir.path(), &junk);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("no valid chonkfs header"),
        "{}",
        both(&o)
    );
}

#[test]
fn info_refuses_an_image_open_for_writing_and_reads_it_after() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    created(&img);
    let (writer, _) = Store::open(
        open_backing(&img, true),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(2), "{}", both(&o));
    assert!(
        stderr(&o).contains("in use by another process"),
        "{}",
        both(&o)
    );
    writer.close().unwrap();
    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
}

/// Writes the registry entry of a mount of `image` at `mp` into `home`'s
/// registry (the text the daemon writes) and returns where its status file
/// belongs. A file nobody holds locked is a daemon that is gone.
/// Whether chonkfs created its registry or log directory under `home`.
fn registry_or_logs_exist(home: &Path) -> bool {
    chonkfs_registry::entry::dir_in(home).exists()
        || chonkfs_registry::entry::logs_dir_in(home).exists()
}

fn entry_file(home: &Path, id: &str, image: &Path, mp: &str) -> std::path::PathBuf {
    let dir = chonkfs_registry::entry::dir_in(home);
    std::fs::create_dir_all(&dir).unwrap();
    let pid = std::process::id().to_string();
    let text = chonkfs_registry::kv::encode(&[
        ("pid", &pid),
        ("image", image.to_str().unwrap()),
        ("mountpoint", mp),
        ("uuid", "00"),
        ("readonly", "0"),
        ("rollback", "0"),
    ])
    .unwrap();
    std::fs::write(dir.join(format!("{id}.mount")), text).unwrap();
    dir.join(format!("{id}.status"))
}

#[test]
fn info_of_a_mounted_image_reads_the_status_file_and_never_the_image() {
    let dir = tempfile::tempdir().unwrap();
    // The image doesn't exist: a mounted image is never opened.
    let img = chonkfs_registry::entry::normalize(&dir.path().join("gone.chonk")).unwrap();
    let status = entry_file(dir.path(), "1-1", &img, "/Volumes/gone");
    let entry = status.with_extension("mount");
    // The daemon holds its lock while it lives.
    let lock = common::os::hold_alive(&entry);

    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("mounted at /Volumes/gone (pid "),
        "{}",
        both(&o)
    );
    assert!(
        stdout(&o).contains("contents  size not counted yet"),
        "no status file yet: {}",
        both(&o)
    );

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .to_string();
    let text = chonkfs_registry::kv::encode(&[
        ("updated", &now),
        ("logical_bytes", "3072"),
        ("logical_files", "2"),
        ("image_bytes", "1024"),
        ("totals_at", &now),
    ])
    .unwrap();
    std::fs::write(&status, text).unwrap();
    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    assert!(
        stdout(&o).contains("contents  3.00 KiB in 2 files, image 1.00 KiB (3.0x), counted "),
        "{}",
        both(&o)
    );
    drop(lock);
}

#[test]
fn info_of_an_image_whose_daemon_is_gone_reads_the_image_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let img = chonkfs_registry::entry::normalize(&dir.path().join("a.chonk")).unwrap();
    created(&img);
    entry_file(dir.path(), "2-2", &img, "/Volumes/a");
    let o = info(dir.path(), &img);
    assert_eq!(o.status.code(), Some(0), "{}", both(&o));
    let out = stdout(&o);
    assert!(
        out.contains("the last mount at /Volumes/a ended abnormally"),
        "{}",
        both(&o)
    );
    assert!(out.contains("contents  0 B in 0 files"), "{}", both(&o));
}
