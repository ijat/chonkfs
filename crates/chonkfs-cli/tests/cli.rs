//! End-to-end: the real binary against real files.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::Path;
use std::process::{Command, Output};

use chonkfs_store::{FileBacking, OpenOptions, Store};

fn chonkfs(args: &[&str], path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_chonkfs"))
        .args(args)
        .arg(path)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn create_then_check_is_clean() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    let o = chonkfs(&["create", "--level", "max", "--case-sensitive"], &img);
    assert!(o.status.success(), "{o:?}");
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
    assert!(stdout(&o).contains("level max, case-sensitive"));
    assert!(stdout(&o).ends_with("OK\n"));

    // Refuses to overwrite.
    assert_eq!(chonkfs(&["create"], &img).status.code(), Some(2));
}

#[test]
fn damaged_header_copy_is_reported_but_readable() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    assert!(chonkfs(&["create"], &img).status.success());
    let mut bytes = std::fs::read(&img).unwrap();
    bytes[100] ^= 0xff; // inside header slot A
    std::fs::write(&img, bytes).unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    assert!(stdout(&o).contains("PROBLEM   header copy A"));
    assert!(stdout(&o).contains("opened from B"));
}

#[test]
fn not_an_image_fails_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("junk.chonk");
    std::fs::write(&img, vec![7u8; 64 * 1024]).unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("no valid chonkfs header"));
}

#[test]
fn check_refuses_an_image_open_for_writing() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    assert!(chonkfs(&["create"], &img).status.success());
    let (writer, _) = Store::open(
        FileBacking::open(&img, true).unwrap(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stderr).contains("in use by another process"));
    writer.close().unwrap();
    assert_eq!(chonkfs(&["check"], &img).status.code(), Some(0));
}

#[test]
fn rollback_checks_older_roots() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    assert!(chonkfs(&["create"], &img).status.success());
    let o = chonkfs(&["check", "--rollback", "1"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
    assert!(stdout(&o).contains("rolled back 1"));
    assert_eq!(
        chonkfs(&["check", "--rollback", "8"], &img).status.code(),
        Some(2)
    );
}

#[test]
fn create_formats_an_empty_file_system_owned_by_the_caller() {
    use std::sync::Arc;

    use chonkfs_core::Volume;
    use chonkfs_meta::Meta;
    use chonkfs_vfs::{Filesystem, Ino};

    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    assert!(chonkfs(&["create"], &img).status.success());
    let (store, _) = Store::open(
        FileBacking::open(&img, false).unwrap(),
        OpenOptions::default(),
    )
    .unwrap();
    let volume = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    let root = volume.getattr(Ino::ROOT, None).unwrap();
    assert_eq!(root.uid, rustix::process::getuid().as_raw());
    assert_eq!(root.gid, rustix::process::getgid().as_raw());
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
        FileBacking::open(img, true).unwrap(),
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
    assert!(chonkfs(&["create"], &img).status.success());
    write_a_file(&img);
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(0), "{}", stdout(&o));
    let out = stdout(&o);
    assert!(
        out.contains("files     1 files, 2 directories, 0 symlinks, 0 other"),
        "{out}"
    );
    assert!(out.contains("data      20000 bytes in 1 extents"), "{out}");
    assert!(out.ends_with("OK\n"));
}

#[test]
fn check_reports_damaged_file_data() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    assert!(chonkfs(&["create"], &img).status.success());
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
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    assert!(
        stdout(&o).contains("PROBLEM   file data: "),
        "{}",
        stdout(&o)
    );
    assert!(stdout(&o).contains("checksum mismatch"));
}

#[test]
fn an_image_without_a_file_system_is_a_problem() {
    use std::sync::Arc;

    use chonkfs_meta::Meta;
    use chonkfs_store::CreateOptions;

    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("old.chonk");
    // What an image looked like before the file system existed: metadata only.
    let store =
        Store::create(FileBacking::create(&img).unwrap(), CreateOptions::default()).unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
    let o = chonkfs(&["check"], &img);
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    assert!(stdout(&o).contains("PROBLEM   image has no file system"));
    assert!(!stdout(&o).contains("\nfiles "));
}

/// The FSKit backend is listed but refuses before touching the image or
/// mounting anything; an unknown backend is refused the same way.
#[test]
fn unavailable_and_unknown_backends_are_refused_before_mounting() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("a.chonk");
    assert!(chonkfs(&["create"], &img).status.success());
    let stderr = |o: &Output| String::from_utf8_lossy(&o.stderr).into_owned();

    let o = chonkfs(&["mount", "--backend", "fskit"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("paid Apple Developer Program"),
        "{}",
        stderr(&o)
    );

    let o = chonkfs(&["mount", "--backend", "nfs"], &img);
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("unknown mount backend 'nfs'"),
        "{}",
        stderr(&o)
    );
}
