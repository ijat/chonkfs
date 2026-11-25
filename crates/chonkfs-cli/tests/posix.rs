//! POSIX conformance of a mounted volume (plan step 10, checklist 1-15).
//!
//! Gated: `#[ignore]` and `CHONKFS_MOUNT_TESTS=1`; run with
//! `cargo test -p chonkfs-cli --test posix -- --ignored --test-threads=1`.
//! Every test mounts its own fresh volume, runs its file-system calls on a
//! guarded thread (a stuck call is reported, not waited on), then ejects and
//! requires `chonkfs check` to be clean. Safety rules are in `common/mod.rs`.
//!
//! Two backend facts shape the assertions (plan D24, spike r3): FSKit shows
//! `st_ino` = ino + 2, so tests only compare `st_ino` between paths; and FSKit
//! caches attributes except right after its own mutations (I-COHERENT), so
//! assertions read attributes after the operation that changes them.

//! On Windows (M6 step 7, D14) the tests that read and write ordinary files
//! run through the Dokany mount; each test that needs a Unix-only call (errno
//! values, link counts, inode numbers, hard links, symlinks, xattrs, modes,
//! `flock`, `mmap`, `statvfs`) carries its own `cfg` and an `only-on:` line.
//! An errno assertion is an `ErrorKind` assertion where std maps that errno to
//! that kind one-to-one (`ENOENT`, `EEXIST`, `ENOTEMPTY`, `EISDIR`,
//! `ENOTDIR`, `EROFS`); every other errno stays an errno assertion on Unix.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::ffi::OsString;
use std::fmt::Debug;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[cfg(any(target_os = "linux", windows))]
use common::commit_marker;
#[cfg(windows)]
use common::os::FileExt;
#[cfg(unix)]
use common::python;
use common::{Env, enabled, guarded, os, text};
#[cfg(unix)]
use rustix::fs::FlockOperation;
#[cfg(unix)]
use rustix::fs::XattrFlags;
#[cfg(unix)]
use rustix::io::Errno;

/// Bound for a test body made of ordinary file-system calls.
const SHORT: Duration = Duration::from_secs(120);
/// Bound for the bulk tests (10,000 entries, 100 MiB, 8 threads).
const LONG: Duration = Duration::from_secs(600);

/// One mounted fresh volume.
struct Vol {
    env: Env,
    img: PathBuf,
    mp: PathBuf,
}

impl Vol {
    fn new() -> Option<Self> {
        Self::with(&[], &[])
    }

    fn with(create: &[&str], mount: &[&str]) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let env = Env::new();
        let img = env.image_with("posix", create);
        let mp = env.mountpoint();
        env.mount_bg(&img, &mp, mount);
        Some(Self { env, img, mp })
    }

    /// Ejects, requires a clean `check`, and mounts the image again at the
    /// same mount point (every file must be closed). FSKit's attribute cache
    /// starts empty, so attributes read afterwards are the volume's own.
    #[cfg(unix)]
    fn remount(&self) {
        let o = self.env.eject(&self.mp);
        assert_eq!(o.status.code(), Some(0), "eject: {o:?}");
        self.env.assert_check_clean(&self.img);
        self.env.mount_bg(&self.img, &self.mp, &[]);
    }

    /// Ejects (all files must be closed) and requires a clean `check`.
    /// Returns the `check` output.
    fn finish(self) -> String {
        let o = self.env.eject(&self.mp);
        assert_eq!(o.status.code(), Some(0), "eject: {o:?}");
        self.env.assert_check_clean(&self.img);
        text(&self.env.check(&self.img).stdout)
    }
}

fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + seed) % 251) as u8).collect()
}

/// Deterministic 1 MiB-chunk content for the big-file test (xorshift).
fn chunk(index: u64, len: usize) -> Vec<u8> {
    let mut x = index.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    v
}

/// The error `r` failed with must be of kind `want`: for the errnos std maps
/// to one `ErrorKind` and back (D14), on every OS.
#[track_caller]
fn kind<T: Debug>(r: io::Result<T>, want: ErrorKind) {
    match r {
        Err(e) => assert_eq!(e.kind(), want, "wanted {want}, got {e}"),
        Ok(v) => panic!("wanted {want}, got Ok({v:?})"),
    }
}

#[cfg(unix)]
#[track_caller]
fn errno<T: Debug>(r: io::Result<T>, want: Errno) {
    match r {
        Err(e) => assert_eq!(
            e.raw_os_error(),
            Some(want.raw_os_error()),
            "wanted {want}, got {e}"
        ),
        Ok(v) => panic!("wanted {want}, got Ok({v:?})"),
    }
}

#[cfg(unix)]
#[track_caller]
fn rx<T: Debug>(r: rustix::io::Result<T>, want: Errno) {
    match r {
        Err(e) => assert_eq!(e, want, "wanted {want}, got {e}"),
        Ok(v) => panic!("wanted {want}, got Ok({v:?})"),
    }
}

#[cfg(unix)]
fn mtime(p: &Path) -> (i64, i64) {
    let m = fs::symlink_metadata(p).unwrap();
    (m.mtime(), m.mtime_nsec())
}

#[cfg(windows)]
fn mtime(p: &Path) -> (i64, i64) {
    let since = fs::symlink_metadata(p)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    (since.as_secs() as i64, i64::from(since.subsec_nanos()))
}

#[cfg(unix)]
fn ctime(p: &Path) -> (i64, i64) {
    let m = fs::symlink_metadata(p).unwrap();
    (m.ctime(), m.ctime_nsec())
}

fn pause() {
    thread::sleep(Duration::from_millis(30));
}

fn names(dir: &Path) -> Vec<OsString> {
    let mut v: Vec<OsString> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    v.sort();
    v
}

fn read_all(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap()
}

// ---------------------------------------------------------------- (1) files

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn open_flags_and_positioned_io() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("open flags", SHORT, move || {
        let f = mp.join("f");
        // O_CREAT | O_EXCL.
        File::options()
            .write(true)
            .create_new(true)
            .open(&f)
            .unwrap();
        kind(
            File::options().write(true).create_new(true).open(&f),
            ErrorKind::AlreadyExists,
        );
        // Plain O_CREAT on an existing file opens it, content intact.
        fs::write(&f, pattern(1000, 1)).unwrap();
        let again = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&f)
            .unwrap();
        assert_eq!(again.metadata().unwrap().len(), 1000);
        drop(again);
        // O_TRUNC.
        File::options().write(true).truncate(true).open(&f).unwrap();
        assert_eq!(fs::metadata(&f).unwrap().len(), 0);
        // Opening a missing file without O_CREAT.
        kind(File::open(mp.join("nope")), ErrorKind::NotFound);
        // pread / pwrite, a sparse tail, reads past EOF.
        let rw = File::options().read(true).write(true).open(&f).unwrap();
        rw.write_all_at(b"hello", 100_000).unwrap();
        assert_eq!(rw.metadata().unwrap().len(), 100_005);
        let mut head = vec![0xFFu8; 4096];
        rw.read_exact_at(&mut head, 0).unwrap();
        assert!(head.iter().all(|&b| b == 0), "hole must read as zeros");
        let mut tail = [0u8; 5];
        rw.read_exact_at(&mut tail, 100_000).unwrap();
        assert_eq!(&tail, b"hello");
        let mut past = [0u8; 8];
        assert_eq!(rw.read_at(&mut past, 200_000).unwrap(), 0);
        // Overwrite in the middle keeps both sides.
        rw.write_all_at(b"WORLD", 100_002).unwrap();
        let mut mid = [0u8; 7];
        rw.read_exact_at(&mut mid, 100_000).unwrap();
        assert_eq!(&mid, b"heWORLD");
        // A far sparse write.
        rw.write_all_at(b"X", 5 << 20).unwrap();
        assert_eq!(rw.metadata().unwrap().len(), (5 << 20) + 1);
        let mut hole = vec![0xFFu8; 64 << 10];
        rw.read_exact_at(&mut hole, 1 << 20).unwrap();
        assert!(hole.iter().all(|&b| b == 0));
        drop(rw);
        // Data survives close and reopen.
        let all = read_all(&f);
        assert_eq!(all.len(), (5 << 20) + 1);
        assert_eq!(&all[100_000..100_007], b"heWORLD");
        assert_eq!(all[5 << 20], b'X');
        // Sequential seek-based I/O.
        let mut s = File::options().read(true).write(true).open(&f).unwrap();
        s.seek(SeekFrom::End(0)).unwrap();
        s.write_all(b"end").unwrap();
        s.seek(SeekFrom::Start(100_000)).unwrap();
        let mut two = [0u8; 2];
        s.read_exact(&mut two).unwrap();
        assert_eq!(&two, b"he");
    });
    v.finish();
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn append_with_two_descriptors_keeps_both_writes() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("append", SHORT, move || {
        let f = mp.join("log");
        fs::write(&f, b"").unwrap();
        let mut a = File::options().append(true).open(&f).unwrap();
        let mut b = File::options().append(true).open(&f).unwrap();
        for i in 0..20 {
            a.write_all(format!("a{i:02};").as_bytes()).unwrap();
            b.write_all(format!("b{i:02};").as_bytes()).unwrap();
        }
        drop((a, b));
        let got = String::from_utf8(read_all(&f)).unwrap();
        for i in 0..20 {
            assert!(got.contains(&format!("a{i:02};")), "lost a{i:02}: {got}");
            assert!(got.contains(&format!("b{i:02};")), "lost b{i:02}: {got}");
        }
        assert_eq!(got.len(), 20 * 4 * 2, "{got}");
        // The kernel orders each descriptor's own appends.
        let a_order: Vec<_> = got.split(';').filter(|s| s.starts_with('a')).collect();
        assert!(a_order.is_sorted(), "{got}");
        // Append after a plain write, via `>>`-style open.
        fs::write(mp.join("g"), b"base").unwrap();
        let mut g = File::options().append(true).open(mp.join("g")).unwrap();
        g.write_all(b"+tail").unwrap();
        drop(g);
        assert_eq!(read_all(&mp.join("g")), b"base+tail");
    });
    v.finish();
}

// only-on: macos, linux: a path truncate through Python's os.truncate and reads and writes through a descriptor after its name is unlinked (POSIX unlink-while-open); not run on Windows in M6
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn truncate_leaves_no_stale_bytes_and_unlinked_fds_work() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("truncate", SHORT, move || {
        let f = mp.join("t");
        fs::write(&f, vec![0xAAu8; 200_000]).unwrap();
        // Down to the middle of a 64 KiB block, then up.
        let h = File::options().read(true).write(true).open(&f).unwrap();
        h.set_len(70_000).unwrap();
        assert_eq!(h.metadata().unwrap().len(), 70_000);
        h.set_len(200_000).unwrap();
        let mut all = vec![0u8; 200_000];
        h.read_exact_at(&mut all, 0).unwrap();
        assert!(all[..70_000].iter().all(|&b| b == 0xAA));
        assert!(
            all[70_000..].iter().all(|&b| b == 0),
            "stale bytes after truncate down then up"
        );
        // Down to 10, up again, through a path truncate.
        h.set_len(10).unwrap();
        drop(h);
        let o = python(
            "import os,sys; os.truncate(sys.argv[1], 150000)",
            &[f.as_os_str()],
        );
        assert!(o.status.success(), "{o:?}");
        let all = read_all(&f);
        assert_eq!(all.len(), 150_000);
        assert!(all[..10].iter().all(|&b| b == 0xAA));
        assert!(all[10..].iter().all(|&b| b == 0), "stale bytes (path)");
        // Truncate to a block boundary and write after it.
        fs::write(&f, vec![0xBBu8; 130_000]).unwrap();
        let h = File::options().write(true).open(&f).unwrap();
        h.set_len(65_536).unwrap();
        h.write_all_at(b"Z", 65_540).unwrap();
        drop(h);
        let all = read_all(&f);
        assert_eq!(all.len(), 65_541);
        assert!(all[65_536..65_540].iter().all(|&b| b == 0));
        assert_eq!(all[65_540], b'Z');
        // Truncate to zero and back.
        File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_len(0)
            .unwrap();
        assert_eq!(fs::metadata(&f).unwrap().len(), 0);

        // Read and write through a descriptor after the name is unlinked.
        let u = mp.join("u");
        fs::write(&u, b"abcdef").unwrap();
        let h = File::options().read(true).write(true).open(&u).unwrap();
        fs::remove_file(&u).unwrap();
        errno(fs::metadata(&u), Errno::NOENT);
        assert!(!names(&mp).contains(&OsString::from("u")));
        h.write_all_at(b"XY", 3).unwrap();
        h.write_all_at(&pattern(300_000, 3), 10).unwrap();
        let mut got = vec![0u8; 300_010];
        h.read_exact_at(&mut got, 0).unwrap();
        assert_eq!(&got[..5], b"abcXY");
        assert_eq!(&got[10..], &pattern(300_000, 3)[..]);
        let meta = h.metadata().unwrap();
        assert_eq!(meta.len(), 300_010);
        // The name can be reused while the old inode lives on.
        fs::write(&u, b"new").unwrap();
        assert_eq!(read_all(&u), b"new");
        let mut again = vec![0u8; 5];
        h.read_exact_at(&mut again, 0).unwrap();
        assert_eq!(&again, b"abcXY");
        drop(h);
    });
    let check = v.finish();
    assert!(check.contains("files"), "{check}");
}

// ----------------------------------------------------------- (2) directories

// only-on: macos, linux: asserts Unix errnos (EPERM/ISDIR of unlinking a directory), directory link counts (nlink) and inode numbers (ino)
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn directory_errors_nesting_and_nlink() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("directories", SHORT, move || {
        let d = mp.join("d");
        fs::create_dir(&d).unwrap();
        errno(fs::create_dir(&d), Errno::EXIST);
        errno(fs::create_dir(mp.join("missing/child")), Errno::NOENT);
        fs::write(mp.join("file"), b"x").unwrap();
        errno(fs::create_dir(mp.join("file/child")), Errno::NOTDIR);
        errno(fs::create_dir(mp.join("file")), Errno::EXIST);
        // rmdir errors.
        fs::write(d.join("inside"), b"x").unwrap();
        errno(fs::remove_dir(&d), Errno::NOTEMPTY);
        errno(fs::remove_dir(mp.join("file")), Errno::NOTDIR);
        errno(fs::remove_dir(mp.join("missing")), Errno::NOENT);
        // unlink of a directory: EPERM on macOS (EISDIR on Linux).
        let e = fs::remove_file(&d).unwrap_err();
        assert!(
            [Errno::PERM, Errno::ISDIR]
                .contains(&Errno::from_raw_os_error(e.raw_os_error().unwrap())),
            "unlink(dir): {e}"
        );
        fs::remove_file(d.join("inside")).unwrap();
        fs::remove_dir(&d).unwrap();
        errno(fs::metadata(&d), Errno::NOENT);

        // 50-level nesting, a file at the bottom, and removal bottom-up.
        let mut deep = mp.join("n0");
        fs::create_dir(&deep).unwrap();
        for i in 1..50 {
            deep = deep.join(format!("n{i}"));
            fs::create_dir(&deep).unwrap();
        }
        fs::write(deep.join("leaf"), b"deep").unwrap();
        assert_eq!(read_all(&deep.join("leaf")), b"deep");
        assert_eq!(
            fs::canonicalize(&deep).unwrap(),
            fs::canonicalize(mp.join("n0"))
                .unwrap()
                .join((1..50).map(|i| format!("n{i}")).collect::<PathBuf>())
        );
        fs::remove_file(deep.join("leaf")).unwrap();
        while deep != mp {
            fs::remove_dir(&deep).unwrap();
            deep.pop();
        }
        assert!(!names(&mp).contains(&OsString::from("n0")));

        // Directory link counts: 2 + number of subdirectories.
        let p = mp.join("p");
        fs::create_dir(&p).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().nlink(), 2);
        for i in 0..3 {
            fs::create_dir(p.join(format!("s{i}"))).unwrap();
        }
        fs::write(p.join("plain"), b"x").unwrap();
        assert_eq!(fs::metadata(&p).unwrap().nlink(), 5);
        fs::remove_dir(p.join("s1")).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().nlink(), 4);
        // `.` and `..` resolve.
        assert_eq!(
            fs::metadata(p.join(".")).unwrap().ino(),
            fs::metadata(&p).unwrap().ino()
        );
        assert_eq!(
            fs::metadata(p.join("s0/..")).unwrap().ino(),
            fs::metadata(&p).unwrap().ino()
        );
        // A directory's mtime moves when entries are added and removed.
        let before = mtime(&p);
        pause();
        fs::write(p.join("another"), b"y").unwrap();
        let after_create = mtime(&p);
        assert!(after_create > before, "{before:?} {after_create:?}");
        pause();
        fs::remove_file(p.join("another")).unwrap();
        assert!(mtime(&p) > after_create, "parent mtime on unlink");
    });
    v.finish();
}

// ------------------------------------------------------------- (3) renames

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn rename_matrix() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("rename", SHORT, move || {
        let w = |name: &str, data: &[u8]| fs::write(mp.join(name), data).unwrap();
        let d = |name: &str| fs::create_dir(mp.join(name)).unwrap();
        let rn = |a: &str, b: &str| fs::rename(mp.join(a), mp.join(b));
        let ls = |dir: &str| -> Vec<String> {
            names(&mp.join(dir))
                .into_iter()
                .map(|n| n.to_string_lossy().into_owned())
                .collect()
        };

        // file -> new name; the source is gone.
        w("a", b"A");
        rn("a", "b").unwrap();
        kind(fs::metadata(mp.join("a")), ErrorKind::NotFound);
        assert_eq!(read_all(&mp.join("b")), b"A");
        // Missing source.
        kind(rn("nothing", "x"), ErrorKind::NotFound);
        // file -> existing file replaces it.
        w("c", b"C");
        rn("b", "c").unwrap();
        assert_eq!(read_all(&mp.join("c")), b"A");
        assert!(!ls(".").contains(&"b".to_owned()));
        // file -> existing directory, directory -> existing file.
        d("dir1");
        w("f1", b"1");
        // directory -> non-empty directory; -> empty directory replaces.
        d("dir2");
        w("dir2/x", b"x");
        d("dir3");
        // Windows' rename never replaces a directory (the mapping's P40, as
        // NTFS): "access denied", or "not a directory" for a directory onto
        // a file; the source stays.
        // only-on: windows: the rename-over-a-directory answers of Windows; macOS and Linux have the ones below
        #[cfg(windows)]
        for (from, to, want) in [
            ("f1", "dir1", ErrorKind::PermissionDenied),
            ("dir1", "f1", ErrorKind::NotADirectory),
            ("dir1", "dir2", ErrorKind::PermissionDenied),
            ("dir1", "dir3", ErrorKind::PermissionDenied),
        ] {
            kind(rn(from, to), want);
            assert!(ls(".").contains(&from.to_owned()), "{from} after refusal");
        }
        // only-on: macos, linux: ISDIR, NOTDIR and NOTEMPTY of renames over a directory, and replacing an empty one, with its link counts
        #[cfg(unix)]
        {
            kind(rn("f1", "dir1"), ErrorKind::IsADirectory);
            kind(rn("dir1", "f1"), ErrorKind::NotADirectory);
            kind(rn("dir1", "dir2"), ErrorKind::DirectoryNotEmpty);
            let parent_links = fs::metadata(&mp).unwrap().nlink();
            rn("dir1", "dir3").unwrap();
            assert!(ls(".").contains(&"dir3".to_owned()) && !ls(".").contains(&"dir1".to_owned()));
            assert_eq!(fs::metadata(&mp).unwrap().nlink(), parent_links - 1);
        }
        // directory into its own subtree.
        d("top");
        d("top/mid");
        // only-on: macos, linux: EINVAL has no `ErrorKind` of its own (D14); Windows' answer is not pinned here
        #[cfg(unix)]
        {
            errno(rn("top", "top/mid/inner"), Errno::INVAL);
            errno(rn("top", "top/self"), Errno::INVAL);
        }
        // A directory moves to another parent: link counts follow.
        d("dst");
        // only-on: macos, linux: directory link counts (nlink) and inode numbers (ino) have no Windows counterpart in std
        #[cfg(unix)]
        let (src_links, dst_links) = (
            fs::metadata(mp.join("top")).unwrap().nlink(),
            fs::metadata(mp.join("dst")).unwrap().nlink(),
        );
        rn("top/mid", "dst/mid").unwrap();
        assert!(ls("dst").contains(&"mid".to_owned()) && ls("top").is_empty());
        // only-on: macos, linux: directory link counts (nlink) and inode numbers (ino) have no Windows counterpart in std
        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(mp.join("top")).unwrap().nlink(), src_links - 1);
            assert_eq!(fs::metadata(mp.join("dst")).unwrap().nlink(), dst_links + 1);
            assert_eq!(
                fs::metadata(mp.join("dst/mid/..")).unwrap().ino(),
                fs::metadata(mp.join("dst")).unwrap().ino()
            );
        }
        // The same name: a no-op.
        w("same", b"s");
        rn("same", "same").unwrap();
        assert_eq!(read_all(&mp.join("same")), b"s");
        // Two names of one inode: renaming one onto the other changes nothing.
        // only-on: macos, linux: hard links; Dokany's mapping has no hard-link operation (r6 DK-X1)
        #[cfg(unix)]
        {
            w("h1", b"h");
            fs::hard_link(mp.join("h1"), mp.join("h2")).unwrap();
            rn("h1", "h2").unwrap();
            assert!(ls(".").contains(&"h1".to_owned()) && ls(".").contains(&"h2".to_owned()));
        }
        // Case-only rename: macOS stores the new spelling; on Linux the kernel
        // skips it (D12), so the old one stays. Either way one entry remains.
        w("lower", b"l");
        rn("lower", "LOWER").unwrap();
        let kept = os::case_only_rename_result("lower", "LOWER").to_owned();
        let spellings: Vec<String> = ls(".")
            .into_iter()
            .filter(|n| n.eq_ignore_ascii_case("lower"))
            .collect();
        assert_eq!(spellings, [kept], "case-only rename");
        assert_eq!(read_all(&mp.join("lower")), b"l", "case-insensitive lookup");
        // Normalization-only rename (NFC -> NFD): the same per OS.
        let nfc = "caf\u{e9}";
        let nfd = "cafe\u{301}";
        w(nfc, b"n");
        rn(nfc, nfd).unwrap();
        let kept = os::case_only_rename_result(nfc, nfd);
        assert!(ls(".").contains(&kept.to_owned()), "{:?}", ls("."));
        // Renaming an open file: the descriptor follows the inode.
        w("open", b"o");
        let h = File::options()
            .read(true)
            .write(true)
            .open(mp.join("open"))
            .unwrap();
        rn("open", "renamed").unwrap();
        h.write_all_at(b"OO", 0).unwrap();
        drop(h);
        assert_eq!(read_all(&mp.join("renamed")), b"OO");
        // Renaming over an open file orphans it; the open handle still reads.
        // only-on: macos, linux: POSIX replace-while-open; Windows refuses to replace a file that is open
        #[cfg(unix)]
        {
            w("victim", b"victim-data");
            w("winner", b"w");
            let h = File::open(mp.join("victim")).unwrap();
            rn("winner", "victim").unwrap();
            let mut got = [0u8; 11];
            h.read_exact_at(&mut got, 0).unwrap();
            assert_eq!(&got, b"victim-data");
            assert_eq!(read_all(&mp.join("victim")), b"w");
            drop(h);
        }
        // Rename updates both parents' mtime.
        d("p1");
        d("p2");
        w("p1/f", b"f");
        let (m1, m2) = (mtime(&mp.join("p1")), mtime(&mp.join("p2")));
        pause();
        rn("p1/f", "p2/f").unwrap();
        assert!(mtime(&mp.join("p1")) > m1 && mtime(&mp.join("p2")) > m2);
    });
    v.finish();
}

// Script of the macOS-only renamex test.
#[cfg(target_vendor = "apple")]
const RENAMEX: &str = r#"
import ctypes, os, sys
libc = ctypes.CDLL(None, use_errno=True)
d = sys.argv[1]
def rn(a, b, flags):
    if libc.renamex_np(os.path.join(d, a).encode(), os.path.join(d, b).encode(), flags) == 0:
        return 0
    return ctypes.get_errno()
def put(n, data):
    with open(os.path.join(d, n), "wb") as f: f.write(data)
def get(n):
    try:
        with open(os.path.join(d, n), "rb") as f: return f.read().decode()
    except OSError as e:
        return "ERR%d" % e.errno
RENAME_SWAP, RENAME_EXCL = 2, 4
put("x", b"X"); put("y", b"Y")
print("excl_existing", rn("x", "y", RENAME_EXCL), get("x"), get("y"))
print("excl_missing", rn("x", "z", RENAME_EXCL), get("x"), get("z"))
put("a", b"A"); put("b", b"B")
print("swap", rn("a", "b", RENAME_SWAP), get("a"), get("b"))
"#;

// Script of the macOS-only renamex test.
#[cfg(target_vendor = "apple")]
const VOLCAPS: &str = r#"
import ctypes, struct, sys
libc = ctypes.CDLL(None, use_errno=True)
class AL(ctypes.Structure):
    _fields_ = [("bitmapcount", ctypes.c_ushort), ("reserved", ctypes.c_ushort),
                ("commonattr", ctypes.c_uint), ("volattr", ctypes.c_uint),
                ("dirattr", ctypes.c_uint), ("fileattr", ctypes.c_uint),
                ("forkattr", ctypes.c_uint)]
al = AL(5, 0, 0, 0x80000000 | 0x00020000, 0, 0, 0)
buf = ctypes.create_string_buffer(256)
if libc.getattrlist(sys.argv[1].encode(), ctypes.byref(al), buf, 256, 0) != 0:
    print("getattrlist errno", ctypes.get_errno()); sys.exit(1)
caps = struct.unpack_from("4I", buf, 4)
valid = struct.unpack_from("4I", buf, 20)
fmt, itf = caps[0], caps[1]
print("format_caps=0x%08x valid=0x%08x" % (fmt, valid[0]))
print("interface_caps=0x%08x valid=0x%08x" % (itf, valid[1]))
print("rename_swap", bool(itf & 0x40000), "valid", bool(valid[1] & 0x40000))
print("rename_excl", bool(itf & 0x80000), "valid", bool(valid[1] & 0x80000))
print("exchangedata", bool(itf & 0x10), "valid", bool(valid[1] & 0x10))
"#;

// only-on: macos: renamex_np (RENAME_EXCL/SWAP, D19) exists only on macOS
#[cfg(target_vendor = "apple")]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn renamex_excl_and_swap_follow_decision_d19() {
    let Some(v) = Vol::new() else { return };
    let dir = v.mp.join("rx");
    fs::create_dir(&dir).unwrap();
    let mp = v.mp.clone();
    let (out, caps) = guarded("renamex", SHORT, move || {
        (
            python(RENAMEX, &[dir.as_os_str()]),
            python(VOLCAPS, &[mp.as_os_str()]),
        )
    });
    let out_text = text(&out.stdout);
    eprintln!("renamex_np results:\n{out_text}{}", text(&out.stderr));
    eprintln!(
        "volume capabilities:\n{}{}",
        text(&caps.stdout),
        text(&caps.stderr)
    );
    assert!(out.status.success(), "{out:?}");
    assert!(caps.status.success(), "{caps:?}");
    let line = |key: &str| -> Vec<String> {
        out_text
            .lines()
            .find(|l| l.split(' ').next() == Some(key))
            .unwrap_or_else(|| panic!("no {key} line in {out_text}"))
            .split(' ')
            .skip(1)
            .map(str::to_owned)
            .collect()
    };
    let eexist = Errno::EXIST.raw_os_error().to_string();
    let enotsup = Errno::NOTSUP.raw_os_error().to_string();
    // RENAME_EXCL onto an existing name fails, leaves both.
    assert_eq!(line("excl_existing"), [eexist.as_str(), "X", "Y"]);
    // Onto a missing name: succeeds (macOS 27.0), or macOS 27.2 refuses it
    // with ENOTSUP before chonkfs sees it (the volume doesn't advertise
    // VOL_CAP_INT_RENAME_EXCL) and leaves both names as they were.
    let excl = line("excl_missing");
    let excl_done = excl == ["0", "ERR2", "X"];
    let excl_refused = excl == [enotsup.as_str(), "X", "ERR2"];
    assert!(excl_done || excl_refused, "excl_missing result {excl:?}");
    // RENAME_SWAP: swapped (fixed upstream), replaced (D19, macFUSE 5.4 on
    // macOS 27.0), or refused with ENOTSUP and nothing changed (macOS 27.2).
    let swap = line("swap");
    let swapped = swap == ["0", "B", "A"];
    let replaced = swap == ["0", "ERR2", "A"];
    let refused = swap == [enotsup.as_str(), "A", "B"];
    assert!(swapped || replaced || refused, "swap result {swap:?}");
    eprintln!(
        "on this backend: RENAME_EXCL onto a missing name {}, RENAME_SWAP {}",
        if excl_done {
            "renames"
        } else {
            "is refused (ENOTSUP)"
        },
        if swapped {
            "swaps"
        } else if replaced {
            "replaces (D19)"
        } else {
            "is refused (ENOTSUP)"
        }
    );
    v.finish();
}

// Linux twin of the macOS `renamex_np` test: `renameat2` NOREPLACE and
// EXCHANGE reach the volume and follow the kernel's rules.
// only-on: linux: renameat2 is a Linux system call; macOS has the renamex_np test above
#[cfg(target_os = "linux")]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn renameat2_noreplace_and_exchange_follow_the_kernel_rules() {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("renameat2", SHORT, move || {
        let put = |n: &str, data: &[u8]| fs::write(mp.join(n), data).unwrap();
        let get = |n: &str| fs::read(mp.join(n)).map_err(|e| e.raw_os_error().unwrap());
        let rn = |a: &str, b: &str, flags| {
            renameat_with(CWD, mp.join(a), CWD, mp.join(b), flags).map_err(Errno::raw_os_error)
        };
        // NOREPLACE onto an existing name fails and leaves both.
        put("x", b"X");
        put("y", b"Y");
        assert_eq!(
            rn("x", "y", RenameFlags::NOREPLACE),
            Err(Errno::EXIST.raw_os_error())
        );
        assert_eq!((get("x"), get("y")), (Ok(b"X".to_vec()), Ok(b"Y".to_vec())));
        // NOREPLACE onto a missing name renames.
        assert_eq!(rn("x", "z", RenameFlags::NOREPLACE), Ok(()));
        assert_eq!(
            (get("x"), get("z")),
            (Err(Errno::NOENT.raw_os_error()), Ok(b"X".to_vec()))
        );
        // EXCHANGE swaps two existing names.
        put("a", b"A");
        put("b", b"B");
        assert_eq!(rn("a", "b", RenameFlags::EXCHANGE), Ok(()));
        assert_eq!((get("a"), get("b")), (Ok(b"B".to_vec()), Ok(b"A".to_vec())));
        // EXCHANGE needs both names.
        assert_eq!(
            rn("a", "missing", RenameFlags::EXCHANGE),
            Err(Errno::NOENT.raw_os_error())
        );
        assert_eq!(get("a"), Ok(b"B".to_vec()));
    });
    v.finish();
}

// ---------------------------------------------------- (4) links and symlinks

// only-on: macos, linux: hard links: Dokany's mapping has no hard-link operation (r6 DK-X1)
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn hard_links() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("links", SHORT, move || {
        let a = mp.join("a");
        let b = mp.join("b");
        fs::write(&a, b"shared").unwrap();
        fs::hard_link(&a, &b).unwrap();
        let (ma, mb) = (fs::metadata(&a).unwrap(), fs::metadata(&b).unwrap());
        assert_eq!(ma.ino(), mb.ino());
        assert_eq!(ma.nlink(), 2);
        assert_eq!(mb.nlink(), 2);
        // A write through one name is visible through the other.
        fs::write(&b, b"changed").unwrap();
        assert_eq!(read_all(&a), b"changed");
        // Link across directories, then unlink one name only.
        fs::create_dir(mp.join("d")).unwrap();
        let c = mp.join("d/c");
        fs::hard_link(&a, &c).unwrap();
        assert_eq!(fs::metadata(&c).unwrap().nlink(), 3);
        let ctime_before = ctime(&b);
        pause();
        fs::remove_file(&a).unwrap();
        assert_eq!(read_all(&b), b"changed");
        // The surviving names see the new link count (measured: FSKit
        // re-fetches them; a stale value here would be an I-COHERENT
        // limitation to record).
        let nlink_b = fs::metadata(&b).unwrap().nlink();
        assert_eq!(nlink_b, 2, "nlink of a surviving link after an unlink");
        assert!(ctime(&b) >= ctime_before);
        fs::remove_file(&b).unwrap();
        assert_eq!(fs::metadata(&c).unwrap().nlink(), 1);
        assert_eq!(read_all(&c), b"changed");
        // Errors: link to a directory, existing name, missing source.
        errno(fs::hard_link(mp.join("d"), mp.join("dlink")), Errno::PERM);
        fs::write(mp.join("e"), b"e").unwrap();
        errno(fs::hard_link(&c, mp.join("e")), Errno::EXIST);
        errno(
            fs::hard_link(mp.join("nothing"), mp.join("z")),
            Errno::NOENT,
        );
        // The last link going away while a descriptor is open keeps the data.
        let open = File::open(&c).unwrap();
        fs::remove_file(&c).unwrap();
        let mut got = [0u8; 7];
        open.read_exact_at(&mut got, 0).unwrap();
        assert_eq!(&got, b"changed");
        drop(open);
    });
    v.finish();
}

// only-on: macos, linux: symlinks: Dokany's mapping has no symlink operation (r6 DK-X1)
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn symlinks() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("symlinks", SHORT, move || {
        fs::write(mp.join("target"), b"payload").unwrap();
        let l = mp.join("l");
        symlink("target", &l).unwrap();
        assert_eq!(fs::read_link(&l).unwrap(), Path::new("target"));
        let m = fs::symlink_metadata(&l).unwrap();
        assert!(m.file_type().is_symlink());
        assert_eq!(m.len(), "target".len() as u64);
        assert_eq!(read_all(&l), b"payload", "read through the link");
        // Dangling: lstat works, stat does not.
        let dangling = mp.join("dangling");
        symlink("gone/away", &dangling).unwrap();
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        errno(fs::metadata(&dangling), Errno::NOENT);
        assert_eq!(fs::read_link(&dangling).unwrap(), Path::new("gone/away"));
        // Existing name, empty target.
        errno(symlink("x", &l), Errno::EXIST);
        // A link to a directory is walked through.
        fs::create_dir(mp.join("dir")).unwrap();
        fs::write(mp.join("dir/inner"), b"in").unwrap();
        symlink("dir", mp.join("dl")).unwrap();
        assert_eq!(read_all(&mp.join("dl/inner")), b"in");
        // An absolute target.
        symlink(mp.join("target"), mp.join("abs")).unwrap();
        assert_eq!(read_all(&mp.join("abs")), b"payload");
        // Longest target: 1023 bytes works, 1024 is rejected.
        let long = "a".repeat(1023);
        symlink(&long, mp.join("long")).unwrap();
        assert_eq!(fs::read_link(mp.join("long")).unwrap(), Path::new(&long));
        assert_eq!(fs::symlink_metadata(mp.join("long")).unwrap().len(), 1023);
        errno(
            symlink("b".repeat(1024), mp.join("toolong")),
            Errno::NAMETOOLONG,
        );
        // Unlinking the link leaves the target.
        fs::remove_file(&l).unwrap();
        assert_eq!(read_all(&mp.join("target")), b"payload");
        // Renaming a symlink keeps its target.
        fs::rename(mp.join("abs"), mp.join("abs2")).unwrap();
        assert_eq!(read_all(&mp.join("abs2")), b"payload");
        // Parent mtime moves on symlink creation.
        let before = mtime(&mp.join("dir"));
        pause();
        symlink("inner", mp.join("dir/sl")).unwrap();
        assert!(mtime(&mp.join("dir")) > before);
    });
    v.finish();
}

// Script of the macOS-only O_SYMLINK test.
#[cfg(target_vendor = "apple")]
/// What a descriptor from `open(link, O_SYMLINK)` can do, one line per
/// operation: `name result`. The test runs it on APFS and on the volume and
/// requires identical output, so APFS is the oracle for every errno.
const SYMLINK_FD: &str = r#"
import ctypes, ctypes.util, errno, os, sys
libc = ctypes.CDLL(ctypes.util.find_library("c"), use_errno=True)
O_SYMLINK = 0x200000
d = sys.argv[1]
p = os.path.join(d, "ln")
os.symlink("some/target", p)
def show(label, f):
    try:
        print(label, repr(f()))
    except OSError as e:
        print(label, "errno", errno.errorcode.get(e.errno, e.errno))
def c(rc):
    if rc < 0:
        raise OSError(ctypes.get_errno(), "x")
    return rc
def getx(fd):
    b = ctypes.create_string_buffer(16)
    return c(libc.fgetxattr(fd, b"user.x", b, 16, 0, 0)), b.raw[:3]
def listx(fd):
    b = ctypes.create_string_buffer(64)
    return c(libc.flistxattr(fd, b, 64, 0)), b.raw[:6]
for name, flags in (("RDONLY", os.O_RDONLY), ("WRONLY", os.O_WRONLY), ("RDWR", os.O_RDWR)):
    fd = os.open(p, flags | O_SYMLINK)
    print("==", name)
    st = os.fstat(fd)
    print("fstat", oct(st.st_mode & 0o170000), st.st_size, st.st_nlink)
    show("read", lambda: os.read(fd, 100))
    show("write", lambda: os.write(fd, b"x"))
    show("ftruncate", lambda: os.ftruncate(fd, 0))
    show("fsetxattr", lambda: c(libc.fsetxattr(fd, b"user.x", b"val", 3, 0, 0)))
    show("fgetxattr", lambda: getx(fd))
    show("flistxattr", lambda: listx(fd))
    show("fremovexattr", lambda: c(libc.fremovexattr(fd, b"user.x", 0)))
    show("fgetxattr after remove", lambda: getx(fd))
    show("fchmod", lambda: os.fchmod(fd, 0o700))
    show("fchown", lambda: os.fchown(fd, os.getuid(), os.getgid()))
    show("futimes", lambda: os.utime(fd, (1, 2)))
    show("fsync", lambda: os.fsync(fd))
    os.close(fd)
    print("lstat after", oct(os.lstat(p).st_mode & 0o170000), os.lstat(p).st_mtime)
fd = os.open(p, os.O_WRONLY | O_SYMLINK | os.O_TRUNC)
os.close(fd)
print("target after O_TRUNC", os.readlink(p), os.lstat(p).st_size)
fd = os.open(p, os.O_RDONLY | O_SYMLINK)
os.unlink(p)
st = os.fstat(fd)
print("unlinked fstat", oct(st.st_mode & 0o170000), st.st_nlink)
show("unlinked fsetxattr", lambda: c(libc.fsetxattr(fd, b"user.y", b"v", 1, 0, 0)))
show("unlinked fgetxattr", lambda: c(libc.fgetxattr(fd, b"user.y", ctypes.create_string_buffer(8), 8, 0, 0)))
os.close(fd)
show("open dangling without O_SYMLINK", lambda: os.close(os.open(p, os.O_RDONLY)))
"#;

// only-on: macos: O_SYMLINK exists only on macOS
#[cfg(target_vendor = "apple")]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn open_o_symlink_gives_a_metadata_only_descriptor_like_apfs() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    let apfs = v.env.dir().join("apfs");
    fs::create_dir(&apfs).unwrap();
    let (want, got) = guarded("O_SYMLINK", SHORT, move || {
        let want = python(SYMLINK_FD, &[apfs.as_os_str()]);
        let got = python(SYMLINK_FD, &[mp.as_os_str()]);
        (want, got)
    });
    assert!(want.status.success(), "APFS run: {want:?}");
    assert!(got.status.success(), "volume run: {got:?}");
    let (want, got) = (text(&want.stdout), text(&got.stdout));
    assert!(want.contains("fgetxattr (3, b'val')"), "oracle ran: {want}");
    assert_eq!(got, want, "volume differs from APFS");
    v.finish();
}

// only-on: macos: BSD cp -R with O_SYMLINK and com.apple.test
#[cfg(target_vendor = "apple")]
/// `cp -R` opens every symlink with `O_SYMLINK` to copy its extended
/// attributes; it used to fail with ENOTSUP and exit 1 for each one.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn cp_r_of_a_tree_with_symlinks_copies_targets_and_xattrs() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    let src = v.env.dir().join("src");
    guarded("cp -R", SHORT, move || {
        fs::create_dir_all(src.join("d/sub")).unwrap();
        fs::write(src.join("d/f"), b"payload").unwrap();
        symlink("d/f", src.join("rel")).unwrap();
        symlink("nowhere/at/all", src.join("dangling")).unwrap();
        symlink("sub", src.join("d/to-dir")).unwrap();
        symlink("../d/f", src.join("d/sub/up")).unwrap();
        symlink(src.join("d/f"), src.join("abs")).unwrap();
        rustix::fs::setxattr(
            src.join("d/f"),
            "user.file",
            b"on-file",
            XattrFlags::empty(),
        )
        .unwrap();
        rustix::fs::lsetxattr(
            src.join("rel"),
            "user.link",
            b"on-link",
            XattrFlags::empty(),
        )
        .unwrap();
        rustix::fs::lsetxattr(
            src.join("dangling"),
            "com.apple.test",
            b"dangling",
            XattrFlags::empty(),
        )
        .unwrap();
        let links = ["rel", "dangling", "d/to-dir", "d/sub/up", "abs"];

        for (i, flags) in ["-R", "-Rp"].into_iter().enumerate() {
            let dst = mp.join(format!("copy{i}"));
            let o = common::run_for(
                std::process::Command::new("/bin/cp")
                    .arg(flags)
                    .arg(&src)
                    .arg(&dst),
                Duration::from_secs(60),
            );
            assert_eq!(o.status.code(), Some(0), "cp {flags}: {o:?}");
            assert_eq!(text(&o.stderr), "", "cp {flags} printed errors");
            for l in links {
                assert_eq!(
                    fs::read_link(dst.join(l)).unwrap(),
                    fs::read_link(src.join(l)).unwrap(),
                    "target of {l} ({flags})"
                );
            }
            assert_eq!(read_all(&dst.join("d/f")), b"payload");
            assert_eq!(xget(&dst.join("d/f"), "user.file").unwrap(), b"on-file");
            assert_eq!(xlist(&dst.join("rel"), false), ["user.link"]);
            let mut buf = [0u8; 16];
            let n = rustix::fs::lgetxattr(dst.join("rel"), "user.link", &mut buf[..]).unwrap();
            assert_eq!(&buf[..n], b"on-link");
            assert_eq!(xlist(&dst.join("dangling"), false), ["com.apple.test"]);
            assert!(
                xlist(&dst.join("abs"), false).is_empty(),
                "no attributes appear from nowhere"
            );
            // The target of a link never gained the link's attributes.
            rx(xget(&dst.join("d/f"), "user.link"), Errno::NOATTR);
        }
    });
    v.finish();
}

/// Linux twin of the macOS `cp -R` test: GNU `cp -a` copies links as links
/// and attributes of files and directories.
// only-on: linux: GNU `cp -a` is the Linux tool; macOS has the `cp -R` test above
#[cfg(target_os = "linux")]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn cp_a_of_a_tree_with_symlinks_copies_links_and_xattrs() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    let src = v.env.dir().join("src");
    guarded("cp -a", SHORT, move || {
        fs::create_dir_all(src.join("d/sub")).unwrap();
        fs::write(src.join("d/f"), b"payload").unwrap();
        symlink("d/f", src.join("rel")).unwrap();
        symlink("nowhere/at/all", src.join("dangling")).unwrap();
        symlink("sub", src.join("d/to-dir")).unwrap();
        symlink("../d/f", src.join("d/sub/up")).unwrap();
        symlink(src.join("d/f"), src.join("abs")).unwrap();
        rustix::fs::setxattr(
            src.join("d/f"),
            "user.file",
            b"on-file",
            XattrFlags::empty(),
        )
        .unwrap();
        rustix::fs::setxattr(src.join("d"), "user.dir", b"on-dir", XattrFlags::empty()).unwrap();
        let links = ["rel", "dangling", "d/to-dir", "d/sub/up", "abs"];

        let dst = mp.join("copy");
        let o = common::run_for(
            std::process::Command::new("/bin/cp")
                .arg("-a")
                .arg(&src)
                .arg(&dst),
            Duration::from_secs(60),
        );
        assert_eq!(o.status.code(), Some(0), "cp -a: {o:?}");
        assert_eq!(text(&o.stderr), "", "cp -a printed errors");
        for l in links {
            assert_eq!(
                fs::read_link(dst.join(l)).unwrap(),
                fs::read_link(src.join(l)).unwrap(),
                "target of {l}"
            );
        }
        assert_eq!(read_all(&dst.join("d/f")), b"payload");
        assert_eq!(xget(&dst.join("d/f"), "user.file").unwrap(), b"on-file");
        assert_eq!(xget(&dst.join("d"), "user.dir").unwrap(), b"on-dir");
        // The attributes stayed with their own items.
        rx(xget(&dst.join("d"), "user.file"), os::NO_ATTRIBUTE);
    });
    v.finish();
}

// ---------------------------------------------- (6) attributes and timestamps

// only-on: macos, linux: modes, owners and ctime: Windows has no chmod/chown, and Dokany's mapping has no mode operation
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn chmod_chown_and_times() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("attrs", SHORT, move || {
        let f = mp.join("f");
        fs::write(&f, b"data").unwrap();
        // chmod, and ctime moves with it.
        let c0 = ctime(&f);
        pause();
        fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        assert_eq!(fs::metadata(&f).unwrap().mode() & 0o7777, 0o600);
        assert!(ctime(&f) > c0, "ctime must advance on chmod");
        fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(fs::metadata(&f).unwrap().mode() & 0o7777, 0o755);
        // chmod on a directory and through a descriptor.
        fs::create_dir(mp.join("d")).unwrap();
        fs::set_permissions(
            mp.join("d"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        assert_eq!(fs::metadata(mp.join("d")).unwrap().mode() & 0o7777, 0o700);
        let h = File::options().write(true).open(&f).unwrap();
        h.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o640))
            .unwrap();
        assert_eq!(fs::metadata(&f).unwrap().mode() & 0o7777, 0o640);
        // chown to self (uid/gid as stat reports them) succeeds.
        let m = fs::metadata(&f).unwrap();
        let (uid, gid) = (m.uid(), m.gid());
        rustix::fs::chown(
            &f,
            Some(rustix::fs::Uid::from_raw(uid)),
            Some(rustix::fs::Gid::from_raw(gid)),
        )
        .unwrap();
        rustix::fs::fchown(
            &h,
            Some(rustix::fs::Uid::from_raw(uid)),
            Some(rustix::fs::Gid::from_raw(gid)),
        )
        .unwrap();
        // utimes: explicit atime/mtime round-trip exactly.
        let ts = rustix::fs::Timestamps {
            last_access: rustix::fs::Timespec {
                tv_sec: 1_000_000_000,
                tv_nsec: 123_456_789,
            },
            last_modification: rustix::fs::Timespec {
                tv_sec: 1_100_000_000,
                tv_nsec: 987_654_321,
            },
        };
        rustix::fs::utimensat(rustix::fs::CWD, &f, &ts, rustix::fs::AtFlags::empty()).unwrap();
        let m = fs::metadata(&f).unwrap();
        assert_eq!((m.mtime(), m.mtime_nsec()), (1_100_000_000, 987_654_321));
        eprintln!(
            "atime after utimes: {} {} (mount is noatime)",
            m.atime(),
            m.atime_nsec()
        );
        // futimes.
        let when = std::time::UNIX_EPOCH + Duration::new(1_200_000_000, 5);
        h.set_modified(when).unwrap();
        assert_eq!(fs::metadata(&f).unwrap().modified().unwrap(), when);
        // A write sets mtime to now (well after 2008).
        pause();
        h.write_all_at(b"more", 0).unwrap();
        drop(h);
        let m = fs::metadata(&f).unwrap();
        assert!(
            m.mtime() > 1_600_000_000,
            "mtime after write: {}",
            m.mtime()
        );
        // Reads don't move mtime or ctime.
        let (m1, c1) = (mtime(&f), ctime(&f));
        pause();
        let _ = read_all(&f);
        assert_eq!((mtime(&f), ctime(&f)), (m1, c1));
        // Directory times: parent mtime on create, rename and unlink are in
        // the directory and rename tests; here the file's own birth time
        // (the kernel's FUSE has no field for it, so Linux has none).
        assert_eq!(
            fs::metadata(&f).unwrap().created().is_ok(),
            os::HAS_BIRTH_TIME
        );
        // Setting times on a symlink without following it.
        symlink("f", mp.join("sl")).unwrap();
        rustix::fs::utimensat(
            rustix::fs::CWD,
            mp.join("sl"),
            &ts,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
        assert_eq!(
            fs::symlink_metadata(mp.join("sl")).unwrap().mtime(),
            1_100_000_000
        );
    });
    v.finish();
}

// ---------------------------------------------------------------- (7) xattrs

#[cfg(unix)]
fn xlist(p: &Path, follow: bool) -> Vec<String> {
    let mut buf = vec![0u8; 8192];
    let n = if follow {
        rustix::fs::listxattr(p, &mut buf[..]).unwrap()
    } else {
        rustix::fs::llistxattr(p, &mut buf[..]).unwrap()
    };
    let bytes = &buf[..n];
    let mut v: Vec<String> = bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8(s.to_vec()).unwrap())
        .collect();
    v.sort();
    v
}

#[cfg(unix)]
fn xget(p: &Path, name: &str) -> rustix::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 70_000];
    let n = rustix::fs::getxattr(p, name, &mut buf[..])?;
    buf.truncate(n);
    Ok(buf)
}

// only-on: macos, linux: extended attributes: Dokany's mapping has no xattr operation (r6 DK-X1)
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn xattrs() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    let c0 = guarded("xattrs", SHORT, move || {
        let f = mp.join("f");
        fs::write(&f, b"x").unwrap();
        // set / get / list / remove.
        rustix::fs::setxattr(&f, "user.one", b"first", XattrFlags::empty()).unwrap();
        rustix::fs::setxattr(&f, "user.two", b"2", XattrFlags::empty()).unwrap();
        assert_eq!(xget(&f, "user.one").unwrap(), b"first");
        assert_eq!(xlist(&f, true), ["user.one", "user.two"]);
        // Replace through flags 0 overwrites.
        rustix::fs::setxattr(&f, "user.one", b"changed!", XattrFlags::empty()).unwrap();
        assert_eq!(xget(&f, "user.one").unwrap(), b"changed!");
        // XATTR_CREATE on an existing name, XATTR_REPLACE on a missing one.
        rx(
            rustix::fs::setxattr(&f, "user.one", b"z", XattrFlags::CREATE),
            Errno::EXIST,
        );
        rx(
            rustix::fs::setxattr(&f, "user.nope", b"z", XattrFlags::REPLACE),
            os::NO_ATTRIBUTE,
        );
        rustix::fs::setxattr(&f, "user.one", b"replaced", XattrFlags::REPLACE).unwrap();
        assert_eq!(xget(&f, "user.one").unwrap(), b"replaced");
        // Removal (macOS: a size-0 SETXATTR on 5.4, D18; Linux: REMOVEXATTR).
        rustix::fs::removexattr(&f, "user.two").unwrap();
        rx(xget(&f, "user.two"), os::NO_ATTRIBUTE);
        assert_eq!(xlist(&f, true), ["user.one"]);
        // Removing a missing name is "no such attribute" (macFUSE 5.5.0 and
        // Linux; Q7 narrows D18, which had it succeed on 5.4).
        rx(
            rustix::fs::removexattr(&f, "user.never-existed"),
            os::NO_ATTRIBUTE,
        );
        // A25-style empty values (A12): CREATE with no bytes stores an empty
        // attribute; plain flags 0 with no bytes creates nothing.
        rustix::fs::setxattr(&f, "user.empty", b"", XattrFlags::CREATE).unwrap();
        assert_eq!(
            xget(&f, "user.empty").unwrap(),
            b"",
            "empty value via CREATE"
        );
        assert!(xlist(&f, true).contains(&"user.empty".to_owned()));
        rustix::fs::setxattr(&f, "user.zero", b"", XattrFlags::empty()).unwrap();
        if os::EMPTY_PLAIN_SETXATTR_STORES {
            // Linux (D7): an empty value is a value; REMOVEXATTR removes it.
            assert_eq!(xget(&f, "user.zero").unwrap(), b"", "empty value, no flags");
            rustix::fs::removexattr(&f, "user.zero").unwrap();
        }
        // macOS (D18): an empty flag-less set means "remove", so on a missing
        // name it creates nothing.
        rx(xget(&f, "user.zero"), os::NO_ATTRIBUTE);
        // The empty attribute is removable.
        rustix::fs::removexattr(&f, "user.empty").unwrap();
        rx(xget(&f, "user.empty"), os::NO_ATTRIBUTE);
        // Size probes: size 0 returns the length.
        let n = rustix::fs::getxattr(&f, "user.one", &mut [0u8; 0][..]).unwrap();
        assert_eq!(n, "replaced".len());
        // 64 KiB values round trip; one byte more is refused.
        let big = pattern(65_536, 9);
        rustix::fs::setxattr(&f, "user.big", &big, XattrFlags::empty()).unwrap();
        assert_eq!(xget(&f, "user.big").unwrap(), big);
        let too_big = pattern(65_537, 9);
        let r = rustix::fs::setxattr(&f, "user.huge", &too_big, XattrFlags::empty());
        assert!(r.is_err(), "65,537-byte xattr must be refused");
        eprintln!("65,537-byte xattr: {r:?}");
        rx(xget(&f, "user.huge"), os::NO_ATTRIBUTE);
        fs::create_dir(mp.join("d")).unwrap();
        rustix::fs::setxattr(mp.join("d"), "user.dir", b"on-dir", XattrFlags::empty()).unwrap();
        assert_eq!(xget(&mp.join("d"), "user.dir").unwrap(), b"on-dir");
        // only-on: macos: FinderInfo is a macOS attribute (32 bytes), set on a file and a directory
        #[cfg(target_vendor = "apple")]
        {
            let finder = pattern(32, 4);
            rustix::fs::setxattr(&f, "com.apple.FinderInfo", &finder, XattrFlags::empty()).unwrap();
            assert_eq!(xget(&f, "com.apple.FinderInfo").unwrap(), finder);
            rustix::fs::setxattr(
                mp.join("d"),
                "com.apple.FinderInfo",
                &finder,
                XattrFlags::empty(),
            )
            .unwrap();
            assert_eq!(xget(&mp.join("d"), "com.apple.FinderInfo").unwrap(), finder);
        }
        // A symlink carries its own attributes, not the target's. (Linux
        // refuses `user.*` on a symlink in the VFS, so the name is per OS.)
        let l = mp.join("l");
        symlink("f", &l).unwrap();
        rustix::fs::lsetxattr(&l, os::LINK_XATTR, b"on-link", XattrFlags::empty()).unwrap();
        let mut buf = [0u8; 16];
        let n = rustix::fs::lgetxattr(&l, os::LINK_XATTR, &mut buf[..]).unwrap();
        assert_eq!(&buf[..n], b"on-link");
        // Not visible on the target (no-follow semantics).
        rx(xget(&f, os::LINK_XATTR), os::NO_ATTRIBUTE);
        assert_eq!(xlist(&l, false), [os::LINK_XATTR]);
        rustix::fs::lremovexattr(&l, os::LINK_XATTR).unwrap();
        assert!(xlist(&l, false).is_empty());
        // Attributes survive a rename.
        fs::rename(&f, mp.join("g")).unwrap();
        assert_eq!(xget(&mp.join("g"), "user.big").unwrap(), big);
        // An attribute set changes ctime. FSKit doesn't re-fetch an item's
        // attributes after SETXATTR (F-R3 lists only create/mkdir/rename/
        // write...), so the live value can be stale: recorded, and the
        // volume's own value is checked after a remount.
        let g = mp.join("g");
        let c0 = ctime(&g);
        pause();
        rustix::fs::setxattr(&g, "user.t", b"t", XattrFlags::empty()).unwrap();
        let live = ctime(&g);
        eprintln!("ctime after setxattr: before {c0:?}, live {live:?}");
        c0
    });
    v.remount();
    let g = v.mp.join("g");
    guarded("xattr ctime", SHORT, move || {
        let now = ctime(&g);
        assert!(
            now > c0,
            "ctime after setxattr (volume's own): {c0:?} -> {now:?}"
        );
    });
    v.finish();
}

// ----------------------------------------------------------------- (8) names

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn names_case_unicode_and_lengths() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("names", SHORT, move || {
        // FSKit's negative cache: a failed lookup of `Foo` must not hide `foo`.
        kind(fs::metadata(mp.join("Foo")), ErrorKind::NotFound);
        fs::write(mp.join("foo"), b"1").unwrap();
        assert_eq!(read_all(&mp.join("Foo")), b"1");
        assert_eq!(read_all(&mp.join("FOO")), b"1");
        // Case-insensitive and case-preserving.
        fs::write(mp.join("MixedCase"), b"m").unwrap();
        assert!(names(&mp).contains(&OsString::from("MixedCase")));
        assert_eq!(read_all(&mp.join("mixedcase")), b"m");
        kind(
            File::options()
                .write(true)
                .create_new(true)
                .open(mp.join("MIXEDCASE")),
            ErrorKind::AlreadyExists,
        );
        // NFC and NFD spellings are one name.
        let nfc = "caf\u{e9}.txt";
        let nfd = "cafe\u{301}.txt";
        fs::write(mp.join(nfc), b"c").unwrap();
        assert_eq!(read_all(&mp.join(nfd)), b"c");
        kind(
            File::options()
                .write(true)
                .create_new(true)
                .open(mp.join(nfd)),
            ErrorKind::AlreadyExists,
        );
        // The listing returns the original bytes.
        assert!(names(&mp).contains(&OsString::from(nfc)));
        // Non-ASCII case folding.
        fs::write(mp.join("\u{c9}COLE"), b"e").unwrap();
        assert_eq!(read_all(&mp.join("\u{e9}cole")), b"e");
        // Lengths: 255 bytes (Windows: 255 UTF-16 units, D10) fine, 256 refused.
        let n255 = "n".repeat(255);
        fs::write(mp.join(&n255), b"long").unwrap();
        assert_eq!(read_all(&mp.join(&n255)), b"long");
        let too_long = fs::write(mp.join("n".repeat(256)), b"x");
        #[cfg(unix)]
        errno(too_long, Errno::NAMETOOLONG);
        #[cfg(windows)]
        assert_eq!(
            too_long.unwrap_err().raw_os_error(),
            Some(os::NAME_TOO_LONG_CODE),
            "a 256-unit name"
        );
        // 255 bytes of multi-byte characters (63 x 4 bytes = 252).
        let emoji = "\u{1F600}".repeat(63);
        assert_eq!(emoji.len(), 252);
        fs::write(mp.join(&emoji), b"smile").unwrap();
        assert_eq!(read_all(&mp.join(&emoji)), b"smile");
        // Spaces, dots, leading dot, punctuation.
        #[cfg_attr(windows, allow(unused_mut))]
        let mut plain = vec![
            "with space",
            " leading",
            ".hidden",
            "a.b.c",
            "semi;colon",
            "quo'te",
            "\u{1F4C1} folder \u{1F4C2}",
        ];
        // only-on: macos, linux: Windows drops a trailing space or dot and refuses a control character in a name
        #[cfg(unix)]
        plain.extend(["trailing ", "...", "tab\tname"]);
        for name in plain {
            fs::write(mp.join(name), name.as_bytes()).unwrap();
            assert_eq!(read_all(&mp.join(name)), name.as_bytes(), "{name:?}");
            assert!(
                names(&mp).contains(&OsString::from(name)),
                "{name:?} not listed"
            );
        }
        // only-on: macos, linux: a name that is not UTF-8 (APFS answers EILSEQ) can't be built from Windows' UTF-16 names
        #[cfg(unix)]
        {
            let bad = OsString::from_vec(vec![b'b', b'a', b'd', 0xFF, 0xFE]);
            let r = File::create(mp.join(&bad));
            eprintln!("invalid UTF-8 name: {r:?}");
            errno(r, Errno::ILSEQ);
            // Name validation: '/' and NUL can't be expressed through std; empty
            // and over-long final components are kernel-checked.
            errno(File::create(mp.join("")), Errno::ISDIR);
        }
        // Deleting by a different case works.
        fs::remove_file(mp.join("FOO")).unwrap();
        kind(fs::metadata(mp.join("foo")), ErrorKind::NotFound);
        // A name that was looked up and missing, then created in another case.
        kind(fs::metadata(mp.join("Later")), ErrorKind::NotFound);
        fs::write(mp.join("later"), b"l").unwrap();
        assert_eq!(read_all(&mp.join("Later")), b"l");
        // Names with a ._ prefix (AppleDouble) are ordinary names.
        fs::write(mp.join("._shadow"), b"ad").unwrap();
        assert_eq!(read_all(&mp.join("._shadow")), b"ad");
    });
    v.finish();
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn case_sensitive_image_keeps_case_distinct_but_unicode_equivalent() {
    let Some(v) = Vol::with(&["--case-sensitive"], &[]) else {
        return;
    };
    let mp = v.mp.clone();
    guarded("case-sensitive", SHORT, move || {
        fs::write(mp.join("Foo"), b"upper").unwrap();
        fs::write(mp.join("foo"), b"lower").unwrap();
        assert_eq!(read_all(&mp.join("Foo")), b"upper");
        assert_eq!(read_all(&mp.join("foo")), b"lower");
        assert_eq!(names(&mp).len(), 2);
        // Still normalization-insensitive (D6).
        fs::write(mp.join("caf\u{e9}"), b"c").unwrap();
        assert_eq!(read_all(&mp.join("cafe\u{301}")), b"c");
    });
    v.finish();
}

// ------------------------------------------------- (8b) spellings and caching

/// The entries of `dir` as strings.
fn listing(dir: &Path) -> Vec<String> {
    names(dir)
        .into_iter()
        .map(|n| n.to_string_lossy().into_owned())
        .collect()
}

/// A name looked up and missing, then created in another spelling, is found
/// at once, whatever the kernel caches about the failed lookup (plan R2).
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn spelling_created_after_a_missed_lookup_is_found_at_once() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("spelling 1", SHORT, move || {
        kind(fs::metadata(mp.join("Foo")), ErrorKind::NotFound);
        fs::write(mp.join("foo"), b"1").unwrap();
        assert!(
            fs::metadata(mp.join("Foo")).is_ok(),
            "Foo after creating foo"
        );
        // NFD missed, NFC created, then the reverse.
        let nfc = "caf\u{e9}";
        let nfd = "cafe\u{301}";
        kind(fs::metadata(mp.join(nfd)), ErrorKind::NotFound);
        fs::write(mp.join(nfc), b"2").unwrap();
        assert!(fs::metadata(mp.join(nfd)).is_ok(), "NFD after creating NFC");
        let nfc = "na\u{ef}ve";
        let nfd = "nai\u{308}ve";
        kind(fs::metadata(mp.join(nfc)), ErrorKind::NotFound);
        fs::write(mp.join(nfd), b"3").unwrap();
        assert!(fs::metadata(mp.join(nfc)).is_ok(), "NFC after creating NFD");
    });
    v.finish();
}

/// A name looked up and found, then deleted under another spelling, is gone
/// at once for every spelling (plan R2).
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn spelling_deleted_under_another_case_is_gone_at_once() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("spelling 2", SHORT, move || {
        fs::write(mp.join("foo"), b"1").unwrap();
        assert!(fs::metadata(mp.join("foo")).is_ok());
        fs::remove_file(mp.join("FOO")).unwrap();
        kind(fs::metadata(mp.join("foo")), ErrorKind::NotFound);
        kind(fs::metadata(mp.join("FOO")), ErrorKind::NotFound);
        assert!(listing(&mp).is_empty(), "{:?}", listing(&mp));
    });
    v.finish();
}

/// A case-only or normalization-only rename: macOS stores the new spelling,
/// on Linux the kernel skips it and the old one stays (D12). Either way
/// every spelling still finds the one entry.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn spelling_case_only_and_normalization_only_renames_follow_the_os() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("spelling 3", SHORT, move || {
        for (from, to) in [("foo", "Foo"), ("caf\u{e9}", "cafe\u{301}")] {
            fs::write(mp.join(from), b"1").unwrap();
            assert!(fs::metadata(mp.join(from)).is_ok());
            fs::rename(mp.join(from), mp.join(to)).unwrap();
            assert!(fs::metadata(mp.join(from)).is_ok(), "{from:?} after rename");
            assert!(fs::metadata(mp.join(to)).is_ok(), "{to:?} after rename");
            assert_eq!(
                listing(&mp),
                [os::case_only_rename_result(from, to)],
                "{from:?} -> {to:?}"
            );
            fs::remove_file(mp.join(from)).unwrap();
            assert!(listing(&mp).is_empty());
        }
    });
    v.finish();
}

/// Renaming through a temporary name changes the spelling on both OSes: the
/// documented way to do it on Linux (D12).
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn spelling_changes_through_a_temporary_name() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("spelling 4", SHORT, move || {
        fs::write(mp.join("foo"), b"1").unwrap();
        assert!(fs::metadata(mp.join("foo")).is_ok());
        fs::rename(mp.join("foo"), mp.join("tmp-x")).unwrap();
        fs::rename(mp.join("tmp-x"), mp.join("Foo")).unwrap();
        assert_eq!(listing(&mp), ["Foo"]);
        assert_eq!(read_all(&mp.join("foo")), b"1");
    });
    v.finish();
}

/// On a case-sensitive image two spellings of a name are two files, and both
/// are found and listed at once.
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn spelling_case_sensitive_image_keeps_two_files() {
    let Some(v) = Vol::with(&["--case-sensitive"], &[]) else {
        return;
    };
    let mp = v.mp.clone();
    guarded("spelling 5", SHORT, move || {
        kind(fs::metadata(mp.join("Foo")), ErrorKind::NotFound);
        fs::write(mp.join("foo"), b"lower").unwrap();
        kind(fs::metadata(mp.join("Foo")), ErrorKind::NotFound);
        fs::write(mp.join("Foo"), b"upper").unwrap();
        assert_eq!(read_all(&mp.join("foo")), b"lower");
        assert_eq!(read_all(&mp.join("Foo")), b"upper");
        let mut got = listing(&mp);
        got.sort();
        assert_eq!(got, ["Foo", "foo"]);
    });
    v.finish();
}

/// A `--case-sensitive` image still folds Unicode normalization (D6), so a
/// file created and looked up as NFC and deleted as NFD is gone at once for
/// both spellings, and the NFD spelling can create a new file straight away
/// (plan D9: no volume keeps a name cache).
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn spelling_case_sensitive_image_deleted_under_another_normalization_is_gone_at_once() {
    let Some(v) = Vol::with(&["--case-sensitive"], &[]) else {
        return;
    };
    let mp = v.mp.clone();
    guarded("spelling 6", SHORT, move || {
        let (nfc, nfd) = ("caf\u{e9}", "cafe\u{301}");
        fs::write(mp.join(nfc), b"1").unwrap();
        assert!(fs::metadata(mp.join(nfc)).is_ok());
        fs::remove_file(mp.join(nfd)).unwrap();
        kind(fs::metadata(mp.join(nfc)), ErrorKind::NotFound);
        kind(fs::metadata(mp.join(nfd)), ErrorKind::NotFound);
        assert!(listing(&mp).is_empty(), "{:?}", listing(&mp));
        // A new file under the other spelling is a new file, not the deleted one.
        fs::write(mp.join(nfd), b"22").unwrap();
        assert_eq!(read_all(&mp.join(nfc)), b"22");
    });
    v.finish();
}

// ------------------------------------------------------- (9) bulk directories

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn ten_thousand_entries_are_listed_exactly_once_and_deleting_while_listing() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("big directory", LONG, move || {
        let big = mp.join("big");
        fs::create_dir(&big).unwrap();
        let start = std::time::Instant::now();
        for i in 0..10_000 {
            File::create(big.join(format!("entry-{i:05}"))).unwrap();
        }
        eprintln!("created 10,000 files in {:?}", start.elapsed());
        let listed: Vec<String> = fs::read_dir(&big)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(listed.len(), 10_000);
        let unique: std::collections::BTreeSet<_> = listed.iter().cloned().collect();
        assert_eq!(unique.len(), 10_000, "duplicates in the listing");
        assert!(unique.contains("entry-00000") && unique.contains("entry-09999"));
        // only-on: macos, linux: directory link counts (nlink) have no Windows counterpart in std
        #[cfg(unix)]
        assert_eq!(fs::metadata(&big).unwrap().nlink(), 2);

        // Deleting every entry while the listing is in progress: no entry
        // twice, none skipped (the listing is a snapshot per enumeration, D23).
        let mut seen = std::collections::BTreeSet::new();
        for e in fs::read_dir(&big).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            assert!(seen.insert(name), "entry listed twice while deleting");
            fs::remove_file(e.path()).unwrap();
        }
        let skipped: Vec<_> = unique.difference(&seen).take(5).collect();
        assert!(
            seen == unique,
            "{} of 10,000 entries skipped while deleting during the listing, first {skipped:?}",
            unique.len() - seen.len()
        );
        assert!(names(&big).is_empty());
        fs::remove_dir(&big).unwrap();
    });
    v.finish();
}

// -------------------------------------------------- (10) big sequential file

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn hundred_mebibytes_round_trip() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("100 MiB", LONG, move || {
        const MIB: usize = 1 << 20;
        let f = mp.join("big.bin");
        let t = std::time::Instant::now();
        let mut h = File::create(&f).unwrap();
        for i in 0..100 {
            h.write_all(&chunk(i, MIB)).unwrap();
        }
        h.sync_all().unwrap();
        drop(h);
        eprintln!("wrote 100 MiB in {:?}", t.elapsed());
        assert_eq!(fs::metadata(&f).unwrap().len(), 100 * MIB as u64);
        let t = std::time::Instant::now();
        let mut h = File::open(&f).unwrap();
        let mut buf = vec![0u8; MIB];
        for i in 0..100 {
            h.read_exact(&mut buf).unwrap();
            assert!(buf == chunk(i, MIB), "chunk {i} differs");
        }
        assert_eq!(h.read(&mut buf).unwrap(), 0);
        eprintln!("read 100 MiB in {:?}", t.elapsed());
        // Odd-sized, unaligned reads over the same file.
        let h = File::open(&f).unwrap();
        let mut odd = vec![0u8; 777_777];
        h.read_exact_at(&mut odd, 12_345_678).unwrap();
        let mut expect = Vec::new();
        for c in 11..14 {
            expect.extend(chunk(c, MIB));
        }
        let off = 12_345_678 - 11 * MIB;
        assert_eq!(odd, expect[off..off + 777_777]);
        drop(h);
        fs::remove_file(&f).unwrap();
    });
    v.finish();
}

// --------------------------------------------- (11) fsync, (13) statfs, locks

// only-on: macos: F_FULLFSYNC exists only on macOS
#[cfg(target_vendor = "apple")]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn fsync_and_fullfsync_return_success() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    guarded("fsync", SHORT, move || {
        let f = mp.join("f");
        let mut h = File::create(&f).unwrap();
        h.write_all(b"durable?").unwrap();
        h.sync_all().unwrap();
        h.sync_data().unwrap();
        rustix::fs::fcntl_fullfsync(&h).unwrap();
        drop(h);
        // Directory fsync.
        File::open(&mp).unwrap().sync_all().unwrap();
        rustix::fs::fcntl_fullfsync(File::open(&mp).unwrap()).unwrap();
        // D17: success and nothing more; the data is there.
        assert_eq!(read_all(&f), b"durable?");
    });
    v.finish();
}

// Linux: `fsync` commits before it returns (D6), so a program that syncs
// gets the durability it asked for. The volume is mounted with a settle time
// and a commit interval no test outlives, so only `fsync` can explain a
// commit.
// Windows: `FlushFileBuffers` is delivered to the daemon and commits too (r6 DK-F1).
// only-on: linux, windows: only Linux and Windows deliver fsync to the daemon; macOS FSKit never does (D17), see the F_FULLFSYNC test
#[cfg(any(target_os = "linux", windows))]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn fsync_commits_before_it_returns() {
    let Some(v) = Vol::with(&[], &["--settle-ms=600000", "--commit-interval-ms=600000"]) else {
        return;
    };
    let (mp, img) = (v.mp.clone(), v.img.clone());
    guarded("fsync commit", SHORT, move || {
        let mut seq = commit_marker(&img);
        let mut committed = |what: &str| {
            let now = commit_marker(&img);
            assert!(
                now > seq,
                "{what} returned without a commit ({seq} -> {now})"
            );
            seq = now;
        };
        let f = mp.join("f");
        let mut h = File::create(&f).unwrap();
        h.write_all(b"durable").unwrap();
        h.sync_all().unwrap();
        committed("fsync");
        h.write_all(b" more").unwrap();
        h.sync_data().unwrap();
        committed("fdatasync");
        drop(h);
        // A directory fsync commits the changes of the directory too.
        // only-on: linux: std can't open a directory on Windows (no FILE_FLAG_BACKUP_SEMANTICS), so there is no directory fsync to call
        #[cfg(target_os = "linux")]
        {
            fs::write(mp.join("g"), b"g").unwrap();
            File::open(&mp).unwrap().sync_all().unwrap();
            committed("directory fsync");
        }
        assert_eq!(read_all(&f), b"durable more");
    });
    v.finish();
}

// only-on: macos, linux: statvfs; Windows answers free space through GetDiskFreeSpaceEx, which this test does not call
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn statfs_matches_the_host_volume() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    let host = v.img.parent().unwrap().to_owned();
    guarded("statfs", SHORT, move || {
        let avail = |p: &Path| {
            let s = rustix::fs::statvfs(p).unwrap();
            (s.f_bavail as u128) * (s.f_frsize as u128)
        };
        let (a, h) = (avail(&mp), avail(&host));
        let diff = a.abs_diff(h);
        eprintln!("avail: mount {a} host {h} diff {diff}");
        assert!(
            diff * 100 <= h,
            "statfs available space {a} differs from the host's {h} by more than 1%"
        );
        let s = rustix::fs::statvfs(&mp).unwrap();
        assert!(s.f_blocks >= s.f_bfree && s.f_bfree >= s.f_bavail.min(s.f_bfree));
        assert!(s.f_namemax >= 255, "name_max {}", s.f_namemax);
        // Writing 8 MiB moves the figures by no more than the amount written
        // plus the host's own activity.
        fs::write(mp.join("fill"), vec![7u8; 8 << 20]).unwrap();
        let after = avail(&mp);
        eprintln!("avail after writing 8 MiB: {after}");
    });
    v.finish();
}

// only-on: macos, linux: flock and fcntl record locks
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn flock_and_fcntl_locks_are_kernel_local() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    let out = guarded("locks", SHORT, move || {
        let f = mp.join("lock");
        fs::write(&f, b"l").unwrap();
        let one = File::options().read(true).write(true).open(&f).unwrap();
        let two = File::open(&f).unwrap();
        rustix::fs::flock(&one, FlockOperation::NonBlockingLockExclusive).unwrap();
        rx(
            rustix::fs::flock(&two, FlockOperation::NonBlockingLockExclusive),
            Errno::WOULDBLOCK,
        );
        rustix::fs::flock(&one, FlockOperation::Unlock).unwrap();
        rustix::fs::flock(&two, FlockOperation::NonBlockingLockExclusive).unwrap();
        rustix::fs::flock(&two, FlockOperation::Unlock).unwrap();
        // POSIX record locks exclude another process.
        rustix::fs::fcntl_lock(&one, FlockOperation::NonBlockingLockExclusive).unwrap();
        let o = python(
            "import fcntl,sys\nf=open(sys.argv[1],'r+')\n\
             try:\n fcntl.lockf(f, fcntl.LOCK_EX|fcntl.LOCK_NB); print('acquired')\n\
             except OSError as e: print('refused', e.errno)\n",
            &[f.as_os_str()],
        );
        rustix::fs::fcntl_lock(&one, FlockOperation::Unlock).unwrap();
        text(&o.stdout)
    });
    // Recorded behaviour (P12, D9): locks are enforced by the kernel, not by
    // the file system.
    eprintln!("fcntl lock from another process: {out}");
    assert!(out.starts_with("refused"), "{out}");
    v.finish();
}

// ------------------------------------------------------------------ (12) mmap

#[cfg(unix)]
const MMAP: &str = r#"
import mmap, os, sys
p = sys.argv[1]
size = 3 * 16384 + 100
fd = os.open(p, os.O_RDWR | os.O_CREAT, 0o644)
os.ftruncate(fd, size)
m = mmap.mmap(fd, size)
m[0:5] = b"MMAP!"
m[20000:20004] = b"WXYZ"
m[size - 4:size] = b"TAIL"
m.flush()
m.close()
os.close(fd)
data = open(p, "rb").read()
assert len(data) == size, len(data)
assert data[:5] == b"MMAP!" and data[20000:20004] == b"WXYZ" and data[-4:] == b"TAIL", "mmap write lost"
assert data[5:20000] == bytes(19995), "untouched bytes changed"
# mmap read of data written with write(2).
q = p + ".w"
with open(q, "wb") as f:
    f.write(bytes(range(256)) * 400)
with open(q, "rb") as f:
    r = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
    assert r[:256] == bytes(range(256)) and r[100000:100003] == bytes([(100000 + i) % 256 for i in range(3)])
    r.close()
# write(2) then mmap write then pread coherence in one process.
with open(q, "r+b") as f:
    m = mmap.mmap(f.fileno(), 0)
    m[10:14] = b"ABCD"
    m.flush()
    f.seek(10)
    assert f.read(4) == b"ABCD", "pread after msync"
    m.close()
print("ok")
"#;

// only-on: macos, linux: mmap and os.ftruncate through Python on the volume; not run on Windows in M6
#[cfg(unix)]
#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn mmap_write_msync_and_read() {
    let Some(v) = Vol::new() else { return };
    let mp = v.mp.clone();
    let f = mp.join("mapped");
    let o = guarded("mmap", SHORT, move || python(MMAP, &[f.as_os_str()]));
    assert_eq!(text(&o.stdout).trim(), "ok", "{o:?}");
    let mp = v.mp.clone();
    guarded("mmap verify", SHORT, move || {
        let data = read_all(&mp.join("mapped"));
        assert_eq!(&data[..5], b"MMAP!");
        assert_eq!(&data[data.len() - 4..], b"TAIL");
        assert_eq!(&read_all(&mp.join("mapped.w"))[10..14], b"ABCD");
    });
    v.finish();
}

// ------------------------------------------------ (15) concurrent workloads

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn eight_workers_and_a_renamer_match_a_model() {
    let Some(v) = Vol::new() else { return };
    let mp = Arc::new(v.mp.clone());
    guarded("concurrency", LONG, {
        let mp = mp.clone();
        move || {
            const WORKERS: usize = 8;
            const FILES: usize = 60;
            const SHARED: usize = 40;
            fs::create_dir(mp.join("shared")).unwrap();
            for k in 0..SHARED {
                fs::write(mp.join(format!("shared/s{k:02}")), pattern(2000 + k, k)).unwrap();
            }
            for w in 0..WORKERS {
                fs::create_dir(mp.join(format!("w{w}"))).unwrap();
            }
            let mut handles = Vec::new();
            for w in 0..WORKERS {
                let mp = mp.clone();
                handles.push(thread::spawn(move || {
                    // Each worker's model: name -> (len, seed).
                    let dir = mp.join(format!("w{w}"));
                    let mut model = std::collections::BTreeMap::new();
                    for j in 0..FILES {
                        let name = format!("f{j:03}");
                        let len = 1 + (j * 7919 + w * 131) % 150_000;
                        fs::write(dir.join(&name), pattern(len, w * 1000 + j)).unwrap();
                        model.insert(name, (len, w * 1000 + j, false));
                        if j % 3 == 2 {
                            let from = format!("f{:03}", j - 1);
                            let to = format!("g{j:03}");
                            fs::rename(dir.join(&from), dir.join(&to)).unwrap();
                            let e = model.remove(&from).unwrap();
                            model.insert(to, e);
                        }
                        if j % 5 == 4 {
                            let gone = format!("f{:03}", j - 4);
                            if let Some(_e) = model.remove(&gone) {
                                fs::remove_file(dir.join(&gone)).unwrap();
                            }
                        }
                        if j % 10 == 9 {
                            // Grow an earlier file in place.
                            let name = format!("f{:03}", j);
                            let h = File::options().write(true).open(dir.join(&name)).unwrap();
                            let (len, seed, _) = model[&name];
                            h.write_all_at(b"+tail", len as u64).unwrap();
                            model.insert(name, (len, seed, true));
                        }
                    }
                    (w, model)
                }));
            }
            let renamer = {
                let mp = mp.clone();
                thread::spawn(move || {
                    // Three rounds of renaming every shared file; ends renamed.
                    for round in 0..3 {
                        for k in 0..SHARED {
                            let from = if round == 0 {
                                format!("s{k:02}")
                            } else {
                                format!("r{}{k:02}", round - 1)
                            };
                            let to = format!("r{round}{k:02}");
                            fs::rename(mp.join("shared").join(&from), mp.join("shared").join(&to))
                                .unwrap();
                        }
                    }
                })
            };
            renamer.join().unwrap();
            let models: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

            for (w, model) in models {
                let dir = mp.join(format!("w{w}"));
                let listed: Vec<String> = names(&dir)
                    .into_iter()
                    .map(|n| n.into_string().unwrap())
                    .collect();
                let expect: Vec<String> = model.keys().cloned().collect();
                assert_eq!(listed, expect, "worker {w} tree differs");
                for (name, (len, seed, tailed)) in &model {
                    let got = read_all(&dir.join(name));
                    let mut want = pattern(*len, *seed);
                    if *tailed {
                        want.extend_from_slice(b"+tail");
                    }
                    assert_eq!(got, want, "worker {w} file {name}");
                }
            }
            let shared: Vec<String> = names(&mp.join("shared"))
                .into_iter()
                .map(|n| n.into_string().unwrap())
                .collect();
            let expect: Vec<String> = (0..SHARED).map(|k| format!("r2{k:02}")).collect();
            assert_eq!(shared, expect);
            for k in 0..SHARED {
                assert_eq!(
                    read_all(&mp.join(format!("shared/r2{k:02}"))),
                    pattern(2000 + k, k)
                );
            }
        }
    });
    v.finish();
}
