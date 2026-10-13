//! The namespace rules of plan step 4, one test per rule.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::time::Duration;

use chonkfs_core::testing::{OWNER, START, edit_inode, orphans, set_next_ino, stored_inode};
use chonkfs_core::{CoreError, Volume};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, Store};
use chonkfs_vfs::{
    FileKind, Filesystem, Ino, OpenFlags, RenameFlags, SetAttr, TimeSet, Timestamp, VfsError,
    XattrMode,
};
use common::*;
use std::sync::Arc;

fn later(f: &Fixture) -> Timestamp {
    f.clock.advance(Duration::from_secs(10));
    use chonkfs_core::Clock;
    f.clock.now()
}

// ---- format and open -------------------------------------------------------

#[test]
fn format_creates_the_root_directory() {
    let f = fixture(false);
    let root = attr(&f.vol, ROOT);
    assert_eq!(root.kind, FileKind::Dir);
    assert_eq!(root.perm, 0o755);
    assert_eq!((root.uid, root.gid), (OWNER.uid, OWNER.gid));
    assert_eq!(root.nlink, 2);
    assert_eq!(root.size, 0);
    assert_eq!([root.atime, root.mtime, root.ctime, root.btime], [START; 4]);
    assert_eq!(f.vol.lookup(ROOT, b"..").unwrap().attr.ino, ROOT);
    assert!(names(&f.vol, ROOT).is_empty());
}

fn bare_meta() -> Meta {
    let store = Store::create(SimDisk::new(), CreateOptions::default()).unwrap();
    Meta::create(Arc::new(store)).unwrap()
}

#[test]
fn formatting_twice_is_refused() {
    let meta = bare_meta();
    let clock = chonkfs_core::ManualClock::new(START);
    Volume::format(&meta, OWNER, &clock).unwrap();
    assert!(matches!(
        Volume::format(&meta, OWNER, &clock),
        Err(CoreError::AlreadyFormatted)
    ));
}

#[test]
fn opening_an_unformatted_image_says_to_recreate_it() {
    let err = Volume::open(bare_meta(), Default::default()).unwrap_err();
    assert!(matches!(err, CoreError::NoFileSystem));
    assert!(err.to_string().contains("recreate"));
}

#[test]
fn read_only_volumes_refuse_every_mutation() {
    let f = fixture(false);
    let dir = mkdir(&f.vol, ROOT, "d");
    let file = touch(&f.vol, ROOT, "f");
    f.vol.commit_now().unwrap();
    f.vol.close().unwrap();
    let (store, _) = Store::open(
        SimDisk::from_image(f.disk.image()),
        chonkfs_store::OpenOptions::default(),
    )
    .unwrap();
    let ro = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    assert!(ro.properties().read_only);
    assert_eq!(names(&ro, ROOT), ["d", "f"]);
    let cases = [
        err(ro.mkdir(&CTX, ROOT, b"x", 0o755)),
        err(ro.create(&CTX, ROOT, b"x", 0o644, rw(), true).map(|_| ())),
        err(ro.unlink(&CTX, ROOT, b"f")),
        err(ro.rmdir(&CTX, ROOT, b"d")),
        err(ro.symlink(&CTX, ROOT, b"s", b"t").map(|_| ())),
        err(ro.link(&CTX, file, ROOT, b"l").map(|_| ())),
        err(rename(&ro, ROOT, "f", ROOT, "g")),
        err(ro.setxattr(&CTX, dir, b"a", b"b", XattrMode::Upsert)),
        err(ro
            .setattr(
                &CTX,
                dir,
                None,
                &SetAttr {
                    perm: Some(1),
                    ..Default::default()
                },
            )
            .map(|_| ())),
        err(ro.open(&CTX, file, rw()).map(|_| ())),
    ];
    assert!(cases.iter().all(|e| *e == VfsError::ReadOnly), "{cases:?}");
    // Reading still works, and nothing changed.
    assert!(
        ro.open(
            &CTX,
            file,
            OpenFlags {
                read: true,
                ..Default::default()
            }
        )
        .is_ok()
    );
    assert_eq!(names(&ro, ROOT), ["d", "f"]);
}

// ---- handles on symlinks (`open(O_SYMLINK)`) -------------------------------

fn flags(read: bool, write: bool, truncate: bool) -> OpenFlags {
    OpenFlags {
        read,
        write,
        truncate,
        ..Default::default()
    }
}

/// macOS opens a symlink itself with `O_SYMLINK` (`cp -R` does, to copy its
/// extended attributes). Every operation such a handle can reach must work
/// as on APFS: metadata yes, data no, and truncation is a no-op.
#[test]
fn a_symlink_can_be_opened_and_used_for_metadata() {
    let f = fixture(false);
    let v = &f.vol;
    let ino = v
        .symlink(&CTX, ROOT, b"l", b"some/target")
        .unwrap()
        .attr
        .ino;
    let before = attr(v, ino);

    // Any access mode, with or without O_TRUNC, hands out a handle.
    let handles: Vec<_> = [
        flags(true, false, false),
        flags(false, true, false),
        flags(true, true, false),
        flags(false, true, true),
    ]
    .into_iter()
    .map(|fl| v.open(&CTX, ino, fl).unwrap())
    .collect();
    let fh = handles[0];

    // getattr and fgetattr agree; O_TRUNC changed nothing.
    assert_eq!(v.getattr(ino, Some(fh)).unwrap(), before);
    assert_eq!(v.readlink(ino).unwrap(), b"some/target");

    // xattrs: set, get, list, replace, remove.
    v.setxattr(&CTX, ino, b"user.a", b"1", XattrMode::CreateOnly)
        .unwrap();
    v.setxattr(&CTX, ino, b"com.apple.x", b"", XattrMode::CreateOnly)
        .unwrap();
    assert_eq!(v.getxattr(ino, b"user.a").unwrap(), b"1");
    let mut names = v.listxattr(ino).unwrap();
    names.sort();
    assert_eq!(names, [b"com.apple.x".to_vec(), b"user.a".to_vec()]);
    v.setxattr(&CTX, ino, b"user.a", b"2", XattrMode::ReplaceOnly)
        .unwrap();
    v.removexattr(&CTX, ino, b"com.apple.x").unwrap();
    assert_eq!(v.listxattr(ino).unwrap(), [b"user.a".to_vec()]);

    // fchmod / fchown / futimes through the handle.
    let t = later(&f);
    let after = v
        .setattr(
            &CTX,
            ino,
            Some(fh),
            &SetAttr {
                perm: Some(0o700),
                uid: Some(7),
                mtime: Some(TimeSet::At(t)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        (after.kind, after.perm, after.uid, after.mtime),
        (FileKind::Symlink, 0o700, 7, t)
    );
    v.fsync(ino, Some(fh), false).unwrap();

    // Data is not reachable: nothing read, nothing written, no truncate.
    assert_eq!(err(v.read(ino, Some(fh), 0, 10)), VfsError::InvalidArgument);
    assert_eq!(
        err(v.write(ino, Some(fh), 0, b"x")),
        VfsError::InvalidArgument
    );
    let truncate = SetAttr {
        size: Some(0),
        ..Default::default()
    };
    assert_eq!(
        err(v.setattr(&CTX, ino, Some(fh), &truncate)),
        VfsError::InvalidArgument
    );
    assert_eq!(v.readlink(ino).unwrap(), b"some/target");
    assert_eq!(attr(v, ino).size, "some/target".len() as u64);

    for fh in handles {
        v.release(ino, fh);
    }
    v.forget(ino, 1);
    assert_image_clean(&f, "symlink handles");
}

#[test]
fn an_unlinked_symlink_lives_until_its_handle_is_released() {
    let f = fixture(false);
    let v = &f.vol;
    let e = v.symlink(&CTX, ROOT, b"l", b"t").unwrap();
    let ino = e.attr.ino;
    let fh = v.open(&CTX, ino, flags(true, false, false)).unwrap();
    v.forget(ino, 1);
    v.unlink(&CTX, ROOT, b"l").unwrap();
    // Still there for the handle: attributes (nlink 0), xattrs.
    assert_eq!(v.getattr(ino, Some(fh)).unwrap().nlink, 0);
    v.setxattr(&CTX, ino, b"user.a", b"1", XattrMode::Upsert)
        .unwrap();
    assert_eq!(v.getxattr(ino, b"user.a").unwrap(), b"1");
    assert_eq!(orphans(v), [ino.0]);
    v.release(ino, fh);
    // The last handle is gone: the next commit purges the inode and its rows.
    f.vol.commit_now().unwrap();
    assert!(orphans(v).is_empty());
    assert!(stored_inode(v, ino.0).is_none());
    assert_image_clean(&f, "unlinked symlink");
}

#[test]
fn creating_over_a_symlink_opens_it_without_truncating() {
    let f = fixture(false);
    let v = &f.vol;
    let ino = v
        .symlink(&CTX, ROOT, b"l", b"some/target")
        .unwrap()
        .attr
        .ino;
    v.forget(ino, 1);
    let (e, fh) = v
        .create(&CTX, ROOT, b"l", 0o644, flags(false, true, true), false)
        .unwrap();
    assert_eq!((e.attr.ino, e.attr.kind), (ino, FileKind::Symlink));
    assert_eq!(v.readlink(ino).unwrap(), b"some/target");
    v.release(ino, fh);
    v.forget(ino, 1);
    assert_image_clean(&f, "create over symlink");
}

#[test]
fn only_files_and_symlinks_are_opened_as_files() {
    let f = fixture(false);
    let v = &f.vol;
    let dir = mkdir(v, ROOT, "d");
    let fifo = v
        .mknod(&CTX, ROOT, b"p", FileKind::Fifo, 0o600, 0)
        .unwrap()
        .attr
        .ino;
    assert_eq!(
        err(v.open(&CTX, dir, flags(true, false, false))),
        VfsError::IsDir
    );
    assert_eq!(
        err(v.open(&CTX, fifo, flags(true, false, false))),
        VfsError::Unsupported
    );
    v.forget(fifo, 1);
}

#[test]
fn a_read_only_volume_opens_symlinks_for_reading_only() {
    let f = fixture(false);
    let ino = f.vol.symlink(&CTX, ROOT, b"l", b"t").unwrap().attr.ino;
    f.vol.forget(ino, 1);
    f.vol.commit_now().unwrap();
    f.vol.close().unwrap();
    let (store, _) = Store::open(
        SimDisk::from_image(f.disk.image()),
        chonkfs_store::OpenOptions::default(),
    )
    .unwrap();
    let ro = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    let ino = find(&ro, ROOT, "l").unwrap().ino;
    let fh = ro.open(&CTX, ino, flags(true, false, false)).unwrap();
    assert_eq!(ro.getattr(ino, Some(fh)).unwrap().kind, FileKind::Symlink);
    assert_eq!(
        err(ro.open(&CTX, ino, flags(false, true, false))),
        VfsError::ReadOnly
    );
    assert_eq!(
        err(ro.setxattr(&CTX, ino, b"user.a", b"1", XattrMode::Upsert)),
        VfsError::ReadOnly
    );
}

// ---- names -----------------------------------------------------------------

#[test]
fn invalid_names_are_rejected_by_every_call() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "file");
    let long = "x".repeat(256);
    let bad: Vec<(Vec<u8>, VfsError)> = vec![
        (b"".to_vec(), VfsError::InvalidArgument),
        (b"a/b".to_vec(), VfsError::InvalidArgument),
        (b"a\0b".to_vec(), VfsError::InvalidArgument),
        (b".".to_vec(), VfsError::InvalidArgument),
        (b"..".to_vec(), VfsError::InvalidArgument),
        (long.into_bytes(), VfsError::NameTooLong),
        (vec![b'a', 0xff, 0xfe], VfsError::InvalidName),
    ];
    for (name, want) in bad {
        let label = format!("{name:?}");
        let calls = [
            err(v.create(&CTX, ROOT, &name, 0o644, rw(), true).map(|_| ())),
            err(v.mkdir(&CTX, ROOT, &name, 0o755).map(|_| ())),
            err(v.symlink(&CTX, ROOT, &name, b"t").map(|_| ())),
            err(v
                .mknod(&CTX, ROOT, &name, FileKind::Fifo, 0o644, 0)
                .map(|_| ())),
            err(v.link(&CTX, file, ROOT, &name).map(|_| ())),
            err(v.unlink(&CTX, ROOT, &name)),
            err(v.rmdir(&CTX, ROOT, &name)),
            err(v.rename(&CTX, ROOT, &name, ROOT, b"z", RenameFlags::default())),
            err(v.rename(&CTX, ROOT, b"file", ROOT, &name, RenameFlags::default())),
        ];
        for (i, got) in calls.iter().enumerate() {
            assert_eq!(*got, want, "call {i} with name {label}");
        }
    }
    // Lookup accepts `.` and `..` but nothing else invalid.
    assert_eq!(err(v.lookup(ROOT, b"a/b")), VfsError::InvalidArgument);
    assert_eq!(err(v.lookup(ROOT, b"")), VfsError::InvalidArgument);
    assert_eq!(names(v, ROOT), ["file"]);
}

#[test]
fn lookup_resolves_dot_dotdot_and_rejects_non_directories() {
    let f = fixture(false);
    let v = &f.vol;
    let a = mkdir(v, ROOT, "a");
    let b = mkdir(v, a, "b");
    let file = touch(v, ROOT, "file");
    assert_eq!(find(v, b, ".").unwrap().ino, b);
    assert_eq!(find(v, b, "..").unwrap().ino, a);
    assert_eq!(find(v, a, "..").unwrap().ino, ROOT);
    assert_eq!(find(v, ROOT, "..").unwrap().ino, ROOT);
    assert_eq!(find(v, ROOT, "file").unwrap().ino, file);
    assert_eq!(err(v.lookup(file, b"x")), VfsError::NotDir);
    assert_eq!(err(v.lookup(file, b".")), VfsError::NotDir);
    assert_eq!(err(v.lookup(Ino(999), b"x")), VfsError::NotFound);
    assert_eq!(err(v.lookup(ROOT, b"missing")), VfsError::NotFound);
}

#[test]
fn case_insensitive_volumes_fold_case_and_keep_the_spelling() {
    let f = fixture(false);
    let v = &f.vol;
    let ino = touch(v, ROOT, "Readme.TXT");
    assert_eq!(find(v, ROOT, "readme.txt").unwrap().ino, ino);
    assert_eq!(
        err(v.mkdir(&CTX, ROOT, b"README.txt", 0o755)),
        VfsError::Exists
    );
    assert_eq!(names(v, ROOT), ["Readme.TXT"]);
    assert!(!v.properties().case_sensitive);
}

#[test]
fn case_sensitive_volumes_keep_case_apart_but_not_normalization() {
    let f = fixture(true);
    let v = &f.vol;
    let a = touch(v, ROOT, "a");
    let upper = touch(v, ROOT, "A");
    assert_ne!(a, upper);
    // NFC and NFD spellings of "é" are one file.
    let nfc = touch(v, ROOT, "\u{e9}");
    assert_eq!(find(v, ROOT, "e\u{301}").unwrap().ino, nfc);
    assert_eq!(
        err(v.mkdir(&CTX, ROOT, "e\u{301}".as_bytes(), 0o755)),
        VfsError::Exists
    );
    assert!(v.properties().case_sensitive);
}

// ---- create / mkdir / mknod / symlink --------------------------------------

#[test]
fn new_inodes_get_owner_group_times_and_update_the_parent() {
    let f = fixture(false);
    let v = &f.vol;
    v.setattr(
        &CTX,
        ROOT,
        None,
        &SetAttr {
            gid: Some(77),
            ..Default::default()
        },
    )
    .unwrap();
    let now = later(&f);
    let ctx = chonkfs_vfs::Ctx {
        uid: 1234,
        gid: 55,
        pid: 0,
    };
    let (e, _fh) = v.create(&ctx, ROOT, b"f", 0o640, rw(), true).unwrap();
    let a = e.attr;
    assert_eq!(a.kind, FileKind::File);
    assert_eq!(a.perm, 0o640);
    assert_eq!(
        (a.uid, a.gid),
        (1234, 77),
        "uid from the caller, gid from the parent"
    );
    assert_eq!((a.nlink, a.size), (1, 0));
    assert_eq!([a.atime, a.mtime, a.ctime, a.btime], [now; 4]);
    assert_eq!(e.generation, 0);
    let root = attr(v, ROOT);
    assert_eq!((root.mtime, root.ctime), (now, now));
    assert_eq!(root.size, 1);
    assert_eq!(root.nlink, 2, "files don't add to the parent's link count");
}

#[test]
fn mkdir_counts_links_and_records_the_parent() {
    let f = fixture(false);
    let v = &f.vol;
    let d = mkdir(v, ROOT, "d");
    assert_eq!(attr(v, d).nlink, 2);
    assert_eq!(attr(v, ROOT).nlink, 3);
    let sub = mkdir(v, d, "sub");
    assert_eq!(attr(v, d).nlink, 3);
    assert_eq!(attr(v, d).size, 1);
    assert_eq!(find(v, sub, "..").unwrap().ino, d);
    assert_eq!(err(v.mkdir(&CTX, ROOT, b"d", 0o755)), VfsError::Exists);
    assert_eq!(
        err(v.create(&CTX, ROOT, b"d", 0o644, rw(), true).map(|_| ())),
        VfsError::Exists
    );
}

#[test]
fn mkdir_stops_at_the_link_limit() {
    let f = fixture(false);
    let d = mkdir(&f.vol, ROOT, "d");
    edit_inode(&f.vol, d.0, |r| r.nlink = 32767);
    assert_eq!(
        err(f.vol.mkdir(&CTX, d, b"one-too-many", 0o755)),
        VfsError::TooManyLinks
    );
    // Files are not subdirectories.
    touch(&f.vol, d, "file");
}

#[test]
fn creating_in_a_removed_directory_is_not_found() {
    let f = fixture(false);
    let v = &f.vol;
    let d = v.mkdir(&CTX, ROOT, b"d", 0o755).unwrap().attr.ino; // keeps the reference
    v.rmdir(&CTX, ROOT, b"d").unwrap();
    for e in [
        err(v.create(&CTX, d, b"x", 0o644, rw(), true).map(|_| ())),
        err(v.mkdir(&CTX, d, b"x", 0o755).map(|_| ())),
        err(v.symlink(&CTX, d, b"x", b"t").map(|_| ())),
        err(v.lookup(d, b"x")),
    ] {
        assert_eq!(e, VfsError::NotFound);
    }
}

#[test]
fn create_without_exclusive_opens_the_existing_file() {
    let f = fixture(false);
    let v = &f.vol;
    let ino = touch(v, ROOT, "f");
    let before = attr(v, ROOT);
    f.clock.advance(Duration::from_secs(5));
    let (e, fh) = v
        .create(
            &CTX,
            ROOT,
            b"F",
            0o600,
            OpenFlags {
                truncate: true,
                ..rw()
            },
            false,
        )
        .unwrap();
    assert_eq!(e.attr.ino, ino);
    assert_eq!(e.attr.perm, 0o644, "an existing file keeps its mode");
    assert_eq!(attr(v, ROOT), before, "the parent is untouched");
    assert_eq!(names(v, ROOT), ["f"]);
    v.release(ino, fh);
    // A directory can't be opened as a file; exclusive create still refuses.
    mkdir(v, ROOT, "d");
    assert_eq!(
        err(v.create(&CTX, ROOT, b"d", 0o644, rw(), false).map(|_| ())),
        VfsError::IsDir
    );
    assert_eq!(
        err(v.create(&CTX, ROOT, b"f", 0o644, rw(), true).map(|_| ())),
        VfsError::Exists
    );
}

#[test]
fn mknod_makes_special_files() {
    let f = fixture(false);
    let v = &f.vol;
    for (name, kind, rdev, stored_rdev) in [
        ("file", FileKind::File, 0, 0),
        ("fifo", FileKind::Fifo, 5, 0),
        ("sock", FileKind::Socket, 5, 0),
        ("chr", FileKind::CharDevice, 0x0102, 0x0102),
        ("blk", FileKind::BlockDevice, 0x0304, 0x0304),
    ] {
        let e = v
            .mknod(&CTX, ROOT, name.as_bytes(), kind, 0o600, rdev)
            .unwrap();
        assert_eq!(e.attr.kind, kind, "{name}");
        assert_eq!(e.attr.rdev, stored_rdev, "{name}");
        assert_eq!(e.attr.nlink, 1);
        let listed = {
            let mut found = None;
            v.readdir(ROOT, None, 0, &mut |d| {
                if d.name == name.as_bytes() {
                    found = Some(d.kind);
                }
                true
            })
            .unwrap();
            found
        };
        assert_eq!(listed, Some(kind), "the listing carries the kind");
    }
    for kind in [FileKind::Dir, FileKind::Symlink] {
        assert_eq!(
            err(v.mknod(&CTX, ROOT, b"x", kind, 0o644, 0)),
            VfsError::InvalidArgument
        );
    }
}

#[test]
fn symlinks_store_their_target() {
    let f = fixture(false);
    let v = &f.vol;
    let e = v.symlink(&CTX, ROOT, b"l", b"../some/target").unwrap();
    assert_eq!(e.attr.kind, FileKind::Symlink);
    assert_eq!(e.attr.size, 14);
    assert_eq!(v.readlink(e.attr.ino).unwrap(), b"../some/target");
    let longest = vec![b'x'; 1023];
    let e2 = v.symlink(&CTX, ROOT, b"long", &longest).unwrap();
    assert_eq!(v.readlink(e2.attr.ino).unwrap(), longest);
    assert_eq!(
        err(v.symlink(&CTX, ROOT, b"empty", b"")),
        VfsError::InvalidArgument
    );
    assert_eq!(
        err(v.symlink(&CTX, ROOT, b"toolong", &vec![b'x'; 1024])),
        VfsError::NameTooLong
    );
    let file = touch(v, ROOT, "f");
    assert_eq!(err(v.readlink(file)), VfsError::InvalidArgument);
    assert_eq!(err(v.readlink(Ino(999))), VfsError::NotFound);
}

// ---- link / unlink / rmdir --------------------------------------------------

#[test]
fn hard_links_share_an_inode() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "a");
    let sub = mkdir(v, ROOT, "sub");
    let now = later(&f);
    let e = v.link(&CTX, file, sub, b"b").unwrap();
    assert_eq!(e.attr.ino, file);
    assert_eq!(e.attr.nlink, 2);
    assert_eq!(e.attr.ctime, now);
    assert_eq!(attr(v, sub).mtime, now);
    assert_eq!(attr(v, sub).size, 1);
    assert_eq!(find(v, sub, "b").unwrap().ino, file);
    assert_eq!(
        err(v.link(&CTX, file, sub, b"B").map(|_| ())),
        VfsError::Exists
    );
    assert_eq!(
        err(v.link(&CTX, sub, ROOT, b"dirlink").map(|_| ())),
        VfsError::NotPermitted
    );
    assert_eq!(
        err(v.link(&CTX, Ino(999), ROOT, b"x").map(|_| ())),
        VfsError::NotFound
    );
}

#[test]
fn links_stop_at_the_limit_and_dead_files_cannot_be_linked() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "a");
    edit_inode(v, file.0, |r| r.nlink = 32767);
    assert_eq!(
        err(v.link(&CTX, file, ROOT, b"b").map(|_| ())),
        VfsError::TooManyLinks
    );
    edit_inode(v, file.0, |r| r.nlink = 1);

    let kept = v
        .create(&CTX, ROOT, b"gone", 0o644, rw(), true)
        .unwrap()
        .0
        .attr
        .ino;
    v.unlink(&CTX, ROOT, b"gone").unwrap();
    assert_eq!(
        err(v.link(&CTX, kept, ROOT, b"back").map(|_| ())),
        VfsError::NotFound
    );
}

#[test]
fn unlink_drops_a_link_and_orphans_the_last_one() {
    let f = fixture(false);
    let v = &f.vol;
    let held = v
        .create(&CTX, ROOT, b"a", 0o644, rw(), true)
        .unwrap()
        .0
        .attr
        .ino;
    v.link(&CTX, held, ROOT, b"b").unwrap();
    let now = later(&f);
    v.unlink(&CTX, ROOT, b"a").unwrap();
    assert_eq!(err(v.lookup(ROOT, b"a")), VfsError::NotFound);
    let a = attr(v, held);
    assert_eq!((a.nlink, a.ctime), (1, now));
    let root = attr(v, ROOT);
    assert_eq!((root.mtime, root.ctime, root.size), (now, now, 1));
    assert!(orphans(v).is_empty());
    v.unlink(&CTX, ROOT, b"b").unwrap();
    assert_eq!(
        attr(v, held).nlink,
        0,
        "still reachable through the held reference"
    );
    assert_eq!(orphans(v), [held.0]);
    assert_eq!(attr(v, ROOT).size, 0);
}

#[test]
fn unlink_refuses_directories_and_missing_names() {
    let f = fixture(false);
    let v = &f.vol;
    mkdir(v, ROOT, "d");
    assert_eq!(err(v.unlink(&CTX, ROOT, b"d")), VfsError::IsDir);
    assert_eq!(err(v.unlink(&CTX, ROOT, b"nope")), VfsError::NotFound);
    assert_eq!(err(v.unlink(&CTX, Ino(999), b"x")), VfsError::NotFound);
    let file = touch(v, ROOT, "f");
    assert_eq!(err(v.unlink(&CTX, file, b"x")), VfsError::NotDir);
}

#[test]
fn rmdir_removes_only_empty_directories() {
    let f = fixture(false);
    let v = &f.vol;
    let d = v.mkdir(&CTX, ROOT, b"d", 0o755).unwrap().attr.ino;
    mkdir(v, d, "inner");
    touch(v, ROOT, "file");
    assert_eq!(err(v.rmdir(&CTX, ROOT, b"d")), VfsError::NotEmpty);
    assert_eq!(err(v.rmdir(&CTX, ROOT, b"file")), VfsError::NotDir);
    assert_eq!(err(v.rmdir(&CTX, ROOT, b"nope")), VfsError::NotFound);
    v.rmdir(&CTX, d, b"inner").unwrap();
    assert_eq!(attr(v, d).nlink, 2);
    let now = later(&f);
    v.rmdir(&CTX, ROOT, b"d").unwrap();
    let root = attr(v, ROOT);
    assert_eq!(
        (root.nlink, root.size, root.mtime, root.ctime),
        (2, 1, now, now)
    );
    assert_eq!(attr(v, d).nlink, 0);
    // `inner` was removed earlier and nothing purges before commit or close.
    assert_eq!(orphans(v).len(), 2);
    assert!(orphans(v).contains(&d.0));
}

// ---- rename ----------------------------------------------------------------

#[test]
fn rename_moves_a_file_and_updates_times() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "a");
    let d = mkdir(v, ROOT, "d");
    let now = later(&f);
    rename(v, ROOT, "a", d, "b").unwrap();
    assert_eq!(err(v.lookup(ROOT, b"a")), VfsError::NotFound);
    assert_eq!(find(v, d, "b").unwrap().ino, file);
    assert_eq!(attr(v, file).ctime, now);
    for dir in [ROOT, d] {
        let a = attr(v, dir);
        assert_eq!((a.mtime, a.ctime), (now, now));
    }
    assert_eq!((attr(v, ROOT).size, attr(v, d).size), (1, 1));
    assert_eq!(err(rename(v, ROOT, "missing", d, "x")), VfsError::NotFound);
}

#[test]
fn rename_replaces_files_and_orphans_the_victim() {
    let f = fixture(false);
    let v = &f.vol;
    touch(v, ROOT, "src");
    let victim = v
        .create(&CTX, ROOT, b"dst", 0o644, rw(), true)
        .unwrap()
        .0
        .attr
        .ino;
    rename(v, ROOT, "src", ROOT, "dst").unwrap();
    assert_eq!(names(v, ROOT), ["dst"]);
    assert_eq!(attr(v, ROOT).size, 1);
    assert_eq!(attr(v, victim).nlink, 0);
    assert_eq!(orphans(v), [victim.0]);
    assert_ne!(find(v, ROOT, "dst").unwrap().ino, victim);
}

#[test]
fn rename_flags_no_replace_and_exchange() {
    let f = fixture(false);
    let v = &f.vol;
    let a = touch(v, ROOT, "a");
    let b = touch(v, ROOT, "b");
    let no_replace = RenameFlags {
        no_replace: true,
        ..Default::default()
    };
    let exchange = RenameFlags {
        exchange: true,
        ..Default::default()
    };
    assert_eq!(
        err(rename_with(v, ROOT, "a", ROOT, "b", no_replace)),
        VfsError::Exists
    );
    rename_with(v, ROOT, "a", ROOT, "fresh", no_replace).unwrap();
    assert_eq!(find(v, ROOT, "fresh").unwrap().ino, a);
    assert_eq!(
        err(rename_with(v, ROOT, "fresh", ROOT, "none", exchange)),
        VfsError::NotFound
    );
    rename_with(v, ROOT, "fresh", ROOT, "b", exchange).unwrap();
    assert_eq!(find(v, ROOT, "fresh").unwrap().ino, b);
    assert_eq!(find(v, ROOT, "b").unwrap().ino, a);
    assert_eq!(attr(v, ROOT).size, 2);
    let both = RenameFlags {
        no_replace: true,
        exchange: true,
    };
    assert_eq!(
        err(rename_with(v, ROOT, "b", ROOT, "fresh", both)),
        VfsError::InvalidArgument
    );
    assert!(orphans(v).is_empty());
}

#[test]
fn rename_directory_rules() {
    let f = fixture(false);
    let v = &f.vol;
    touch(v, ROOT, "file");
    let a = mkdir(v, ROOT, "a");
    let b = mkdir(v, ROOT, "b");
    let full = mkdir(v, ROOT, "full");
    touch(v, full, "x");
    assert_eq!(err(rename(v, ROOT, "a", ROOT, "file")), VfsError::NotDir);
    assert_eq!(err(rename(v, ROOT, "file", ROOT, "a")), VfsError::IsDir);
    assert_eq!(err(rename(v, ROOT, "a", ROOT, "full")), VfsError::NotEmpty);
    // A directory over an empty directory replaces it.
    rename(v, ROOT, "a", ROOT, "b").unwrap();
    assert_eq!(find(v, ROOT, "b").unwrap().ino, a);
    assert_eq!(
        attr(v, ROOT).nlink,
        4,
        "two subdirectories are left: b (was a) and full"
    );
    assert_eq!(attr(v, b).nlink, 0);
}

#[test]
fn moving_a_directory_between_parents_moves_the_link() {
    let f = fixture(false);
    let v = &f.vol;
    let src = mkdir(v, ROOT, "src");
    let dst = mkdir(v, ROOT, "dst");
    let moved = mkdir(v, src, "moved");
    assert_eq!((attr(v, src).nlink, attr(v, dst).nlink), (3, 2));
    rename(v, src, "moved", dst, "moved2").unwrap();
    assert_eq!((attr(v, src).nlink, attr(v, dst).nlink), (2, 3));
    assert_eq!(find(v, moved, "..").unwrap().ino, dst);
    assert_eq!((attr(v, src).size, attr(v, dst).size), (0, 1));
}

#[test]
fn a_directory_cannot_move_into_itself_or_a_descendant() {
    let f = fixture(false);
    let v = &f.vol;
    let a = mkdir(v, ROOT, "a");
    let b = mkdir(v, a, "b");
    let c = mkdir(v, b, "c");
    assert_eq!(err(rename(v, ROOT, "a", a, "x")), VfsError::InvalidArgument);
    assert_eq!(err(rename(v, ROOT, "a", c, "x")), VfsError::InvalidArgument);
    let exchange = RenameFlags {
        exchange: true,
        ..Default::default()
    };
    touch(v, c, "leaf");
    assert_eq!(
        err(rename_with(v, ROOT, "a", c, "leaf", exchange)),
        VfsError::InvalidArgument
    );
    // Moving up is fine.
    rename(v, b, "c", ROOT, "c").unwrap();
    assert_eq!(find(v, c, "..").unwrap().ino, ROOT);
}

#[test]
fn exchange_fixes_parents_and_link_counts() {
    let f = fixture(false);
    let v = &f.vol;
    let p = mkdir(v, ROOT, "p");
    let q = mkdir(v, ROOT, "q");
    let dir_in_p = mkdir(v, p, "d");
    let file_in_q = touch(v, q, "f");
    let exchange = RenameFlags {
        exchange: true,
        ..Default::default()
    };
    rename_with(v, p, "d", q, "f", exchange).unwrap();
    assert_eq!(find(v, p, "d").unwrap().ino, file_in_q);
    assert_eq!(find(v, q, "f").unwrap().ino, dir_in_p);
    assert_eq!(find(v, dir_in_p, "..").unwrap().ino, q);
    assert_eq!((attr(v, p).nlink, attr(v, q).nlink), (2, 3));
    assert_eq!((attr(v, p).size, attr(v, q).size), (1, 1));
    // Two directories swap parents: counts stay, parents cross.
    let d2 = mkdir(v, p, "d2");
    rename_with(v, p, "d2", q, "f", exchange).unwrap();
    assert_eq!(find(v, d2, "..").unwrap().ino, q);
    assert_eq!(find(v, dir_in_p, "..").unwrap().ino, p);
    assert_eq!((attr(v, p).nlink, attr(v, q).nlink), (3, 3));
}

#[test]
fn renaming_to_the_same_inode_is_a_no_op_unless_only_the_spelling_changes() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "a");
    v.link(&CTX, file, ROOT, b"b").unwrap();
    let before = (attr(v, file), attr(v, ROOT));
    // Two links to one file: nothing happens, both names remain.
    rename(v, ROOT, "a", ROOT, "b").unwrap();
    assert_eq!(names(v, ROOT), ["a", "b"]);
    assert_eq!((attr(v, file), attr(v, ROOT)), before);
    // Same name: nothing.
    rename(v, ROOT, "a", ROOT, "a").unwrap();
    assert_eq!((attr(v, file), attr(v, ROOT)), before);
    // Case-only rename changes the stored spelling.
    let now = later(&f);
    rename(v, ROOT, "a", ROOT, "A").unwrap();
    assert_eq!(names(v, ROOT), ["A", "b"]);
    assert_eq!(find(v, ROOT, "a").unwrap().ino, file);
    assert_eq!(attr(v, ROOT).mtime, now);
    // So does a normalization-only rename.
    rename(v, ROOT, "b", ROOT, "\u{e9}").unwrap();
    rename(v, ROOT, "\u{e9}", ROOT, "e\u{301}").unwrap();
    assert_eq!(names(v, ROOT), ["A", "e\u{301}"]);
}

#[test]
fn rename_stops_at_the_link_limit() {
    let f = fixture(false);
    let v = &f.vol;
    let full = mkdir(v, ROOT, "full");
    let other = mkdir(v, ROOT, "other");
    mkdir(v, other, "sub");
    edit_inode(v, full.0, |r| r.nlink = 32767);
    assert_eq!(
        err(rename(v, other, "sub", full, "sub")),
        VfsError::TooManyLinks
    );
    assert_eq!(names(v, other), ["sub"], "nothing moved");
}

// ---- setattr -----------------------------------------------------------------

#[test]
fn setattr_changes_fields_and_ctime() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "f");
    let now = later(&f);
    let t = |s| Timestamp { secs: s, nanos: 5 };
    let a = v
        .setattr(
            &CTX,
            file,
            None,
            &SetAttr {
                perm: Some(0o4755),
                uid: Some(7),
                gid: Some(8),
                flags: Some(0x20),
                atime: Some(TimeSet::At(t(100))),
                mtime: Some(TimeSet::Now),
                btime: Some(t(50)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((a.perm, a.uid, a.gid, a.flags), (0o4755, 7, 8, 0x20));
    assert_eq!(
        (a.atime, a.mtime, a.btime, a.ctime),
        (t(100), now, t(50), now)
    );
    assert_eq!(attr(v, file), a);
    // An explicit ctime wins over "now".
    let a = v
        .setattr(
            &CTX,
            file,
            None,
            &SetAttr {
                ctime: Some(t(9)),
                perm: Some(0o600),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!((a.perm, a.ctime), (0o600, t(9)));
}

#[test]
fn an_empty_setattr_changes_nothing() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "f");
    let before = attr(v, file);
    later(&f);
    assert_eq!(
        v.setattr(&CTX, file, None, &SetAttr::default()).unwrap(),
        before
    );
    assert_eq!(attr(v, file), before);
}

#[test]
fn setattr_rejects_unrepresentable_times_and_missing_inodes() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "f");
    let bad = Timestamp {
        secs: 1,
        nanos: 1_000_000_000,
    };
    for set in [
        SetAttr {
            atime: Some(TimeSet::At(bad)),
            ..Default::default()
        },
        SetAttr {
            mtime: Some(TimeSet::At(bad)),
            ..Default::default()
        },
        SetAttr {
            ctime: Some(bad),
            ..Default::default()
        },
        SetAttr {
            btime: Some(bad),
            ..Default::default()
        },
    ] {
        assert_eq!(
            err(v.setattr(&CTX, file, None, &set)),
            VfsError::InvalidArgument
        );
    }
    assert_eq!(
        err(v.setattr(
            &CTX,
            Ino(999),
            None,
            &SetAttr {
                perm: Some(1),
                ..Default::default()
            }
        )),
        VfsError::NotFound
    );
}

// ---- extended attributes ---------------------------------------------------------

#[test]
fn xattrs_set_get_list_remove() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "f");
    let dir = mkdir(v, ROOT, "d");
    assert!(v.listxattr(file).unwrap().is_empty());
    assert_eq!(err(v.getxattr(file, b"user.a")), VfsError::NoAttribute);
    let now = later(&f);
    v.setxattr(&CTX, file, b"user.b", b"two", XattrMode::Upsert)
        .unwrap();
    v.setxattr(&CTX, file, b"user.a", b"", XattrMode::Upsert)
        .unwrap();
    v.setxattr(&CTX, dir, b"user.dir", b"x", XattrMode::Upsert)
        .unwrap();
    assert_eq!(attr(v, file).ctime, now, "changes set ctime");
    assert_eq!(v.getxattr(file, b"user.b").unwrap(), b"two");
    assert_eq!(
        v.getxattr(file, b"user.a").unwrap(),
        b"",
        "empty values are legal"
    );
    assert_eq!(
        v.listxattr(file).unwrap(),
        [b"user.a".to_vec(), b"user.b".to_vec()]
    );
    assert_eq!(v.listxattr(dir).unwrap(), [b"user.dir".to_vec()]);
    v.setxattr(&CTX, file, b"user.b", b"three", XattrMode::Upsert)
        .unwrap();
    assert_eq!(v.getxattr(file, b"user.b").unwrap(), b"three");
    let later_now = later(&f);
    v.removexattr(&CTX, file, b"user.b").unwrap();
    assert_eq!(attr(v, file).ctime, later_now);
    assert_eq!(err(v.getxattr(file, b"user.b")), VfsError::NoAttribute);
    assert_eq!(
        err(v.removexattr(&CTX, file, b"user.b")),
        VfsError::NoAttribute
    );
    assert_eq!(v.listxattr(file).unwrap(), [b"user.a".to_vec()]);
}

#[test]
fn xattr_modes_and_limits() {
    let f = fixture(false);
    let v = &f.vol;
    let file = touch(v, ROOT, "f");
    assert_eq!(
        err(v.setxattr(&CTX, file, b"n", b"v", XattrMode::ReplaceOnly)),
        VfsError::NoAttribute
    );
    v.setxattr(&CTX, file, b"n", b"v", XattrMode::CreateOnly)
        .unwrap();
    assert_eq!(
        err(v.setxattr(&CTX, file, b"n", b"w", XattrMode::CreateOnly)),
        VfsError::Exists
    );
    v.setxattr(&CTX, file, b"n", b"w", XattrMode::ReplaceOnly)
        .unwrap();
    assert_eq!(v.getxattr(file, b"n").unwrap(), b"w");

    let max = vec![7u8; 64 * 1024];
    v.setxattr(&CTX, file, b"big", &max, XattrMode::Upsert)
        .unwrap();
    assert_eq!(v.getxattr(file, b"big").unwrap(), max);
    assert_eq!(
        err(v.setxattr(
            &CTX,
            file,
            b"big",
            &vec![0u8; 64 * 1024 + 1],
            XattrMode::Upsert
        )),
        VfsError::AttributeTooLarge
    );
    assert_eq!(
        v.getxattr(file, b"big").unwrap(),
        max,
        "a refused set changes nothing"
    );
    let long = vec![b'n'; 256];
    assert_eq!(
        err(v.setxattr(&CTX, file, &long, b"", XattrMode::Upsert)),
        VfsError::NameTooLong
    );
    v.setxattr(&CTX, file, &long[..255], b"", XattrMode::Upsert)
        .unwrap();
    assert_eq!(
        err(v.setxattr(&CTX, file, b"", b"x", XattrMode::Upsert)),
        VfsError::InvalidArgument
    );
    assert_eq!(
        err(v.setxattr(&CTX, Ino(999), b"n", b"v", XattrMode::ReplaceOnly)),
        VfsError::NotFound
    );
    assert_eq!(err(v.getxattr(Ino(999), b"n")), VfsError::NotFound);
    assert_eq!(err(v.listxattr(Ino(999))), VfsError::NotFound);
}

#[test]
fn xattrs_of_neighbouring_inodes_do_not_mix() {
    let f = fixture(false);
    let v = &f.vol;
    let a = touch(v, ROOT, "a");
    let b = touch(v, ROOT, "b");
    v.setxattr(&CTX, a, b"n", b"1", XattrMode::Upsert).unwrap();
    v.setxattr(&CTX, b, b"m", b"2", XattrMode::Upsert).unwrap();
    assert_eq!(v.listxattr(a).unwrap(), [b"n".to_vec()]);
    assert_eq!(v.listxattr(b).unwrap(), [b"m".to_vec()]);
}

// ---- sizes, statfs, access ----------------------------------------------------------

#[test]
fn directory_size_is_the_entry_count() {
    let f = fixture(false);
    let v = &f.vol;
    let d = mkdir(v, ROOT, "d");
    assert_eq!(attr(v, d).size, 0);
    touch(v, d, "a");
    mkdir(v, d, "b");
    v.symlink(&CTX, d, b"c", b"t").unwrap();
    assert_eq!(attr(v, d).size, 3);
    v.unlink(&CTX, d, b"a").unwrap();
    v.rmdir(&CTX, d, b"b").unwrap();
    assert_eq!(attr(v, d).size, 1);
    assert_eq!(
        attr(v, d).blocks,
        8,
        "size rounded up to 4 KiB, in 512-byte units"
    );
    assert_eq!(attr(v, ROOT).blocks, 8);
    assert_eq!(attr(v, touch(v, d, "empty")).blocks, 0);
}

#[test]
fn statfs_reports_block_size_and_limits() {
    let f = fixture(false);
    let s = f.vol.statfs().unwrap();
    assert_eq!((s.block_size, s.name_max, s.read_only), (4096, 255, false));
    assert!(s.blocks >= s.blocks_free && s.blocks_free >= s.blocks_avail);
    assert!(s.files_free > 1 << 20 && s.files > s.files_free);
}

#[test]
fn access_needs_no_io_and_always_succeeds() {
    let f = fixture(false);
    assert!(f.vol.access(&CTX, ROOT, 7).is_ok());
    assert!(f.vol.access(&CTX, Ino(12345), 7).is_ok());
}

#[test]
fn owner_comes_from_the_request_not_the_mounting_user() {
    let f = fixture(false);
    let v = &f.vol;
    let root_owned = chonkfs_vfs::Ctx {
        uid: 0,
        gid: 0,
        pid: 0,
    };
    let e = v.mkdir(&root_owned, ROOT, b"d", 0o755).unwrap();
    assert_eq!(e.attr.uid, 0, "a root caller's 0 is stored as is");
    assert_eq!(e.attr.gid, OWNER.gid, "the group follows the parent");
    assert!(stored_inode(v, e.attr.ino.0).is_some());
}

#[test]
fn inode_numbers_stop_at_two_to_the_63() {
    let f = fixture(false);
    let v = &f.vol;
    set_next_ino(v, 1 << 63);
    let last = v.mkdir(&CTX, ROOT, b"last", 0o755).unwrap();
    assert_eq!(last.attr.ino, Ino(1 << 63));
    assert_eq!(err(v.mkdir(&CTX, ROOT, b"over", 0o755)), VfsError::NoSpace);
    assert_eq!(names(v, ROOT), ["last"], "the refused call changed nothing");
}
