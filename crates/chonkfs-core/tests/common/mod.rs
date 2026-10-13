//! Shared helpers for the integration tests: terse wrappers over `Filesystem`.

#![allow(dead_code, clippy::unwrap_used, clippy::panic)]

use std::fmt::Debug;

use chonkfs_core::Volume;
use chonkfs_vfs::{Attr, Ctx, Entry, Filesystem, Ino, OpenFlags, RenameFlags, VfsError};

#[allow(unused_imports)]
pub use chonkfs_core::testing::{Fixture, fixture};

pub const CTX: Ctx = Ctx {
    uid: 501,
    gid: 20,
    pid: 0,
};

pub const ROOT: Ino = Ino::ROOT;

pub fn rw() -> OpenFlags {
    OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    }
}

/// Creates an empty file and drops the references the call took.
pub fn touch(v: &Volume, parent: Ino, name: &str) -> Ino {
    let (e, fh) = v
        .create(&CTX, parent, name.as_bytes(), 0o644, rw(), true)
        .unwrap();
    v.release(e.attr.ino, fh);
    v.forget(e.attr.ino, 1);
    e.attr.ino
}

/// Creates a directory and drops the reference the call took.
pub fn mkdir(v: &Volume, parent: Ino, name: &str) -> Ino {
    let e = v.mkdir(&CTX, parent, name.as_bytes(), 0o755).unwrap();
    v.forget(e.attr.ino, 1);
    e.attr.ino
}

/// Looks a name up and drops the reference the lookup took.
pub fn find(v: &Volume, parent: Ino, name: &str) -> Result<Attr, VfsError> {
    let e = v.lookup(parent, name.as_bytes())?;
    v.forget(e.attr.ino, 1);
    Ok(e.attr)
}

pub fn attr(v: &Volume, ino: Ino) -> Attr {
    v.getattr(ino, None).unwrap()
}

/// Names in a directory, in listing order, without `.` and `..`.
pub fn names(v: &Volume, dir: Ino) -> Vec<String> {
    let mut out = Vec::new();
    v.readdir(dir, None, 0, &mut |e| {
        out.push(String::from_utf8(e.name.clone()).unwrap());
        true
    })
    .unwrap();
    assert_eq!(&out[..2], [".", ".."]);
    out.split_off(2)
}

pub fn rename(v: &Volume, p: Ino, n: &str, np: Ino, nn: &str) -> Result<(), VfsError> {
    v.rename(
        &CTX,
        p,
        n.as_bytes(),
        np,
        nn.as_bytes(),
        RenameFlags::default(),
    )
}

pub fn rename_with(
    v: &Volume,
    p: Ino,
    n: &str,
    np: Ino,
    nn: &str,
    flags: RenameFlags,
) -> Result<(), VfsError> {
    v.rename(&CTX, p, n.as_bytes(), np, nn.as_bytes(), flags)
}

/// The error of a call that must fail.
pub fn err<T: Debug>(r: Result<T, VfsError>) -> VfsError {
    match r {
        Err(e) => e,
        Ok(v) => panic!("the call should have failed, got {v:?}"),
    }
}

pub fn entry_ino(e: &Entry) -> Ino {
    e.attr.ino
}

/// Creates an empty file and keeps its handle.
pub fn create_file(v: &Volume, parent: Ino, name: &str) -> (Ino, chonkfs_vfs::Fh) {
    let (e, fh) = v
        .create(&CTX, parent, name.as_bytes(), 0o644, rw(), true)
        .unwrap();
    (e.attr.ino, fh)
}

/// Bytes that differ from position to position and from seed to seed.
pub fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

/// Commits, then checks the committed image: every checksum, no overlaps, no
/// leaked space, with the file data counted. `what` names the call site.
pub fn assert_image_clean(f: &Fixture, what: &str) {
    chonkfs_core::testing::force_commit(&f.vol);
    let report = chonkfs_core::testing::verify_image(f.disk.image());
    assert!(report.is_ok(), "{what}: {:?}", report.problems);
}
