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

// ---- whole-tree snapshots and the golden tree (fsck, crash and golden tests) ----

use std::collections::BTreeMap;
use std::sync::Arc;

use chonkfs_core::VolumeOptions;
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::{FileKind, XattrMode};

/// What a test compares about one file-system object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub ino: u64,
    pub kind: FileKind,
    pub perm: u16,
    pub nlink: u32,
    pub size: u64,
    /// File bytes, or a symlink's target; empty for everything else.
    pub content: Vec<u8>,
    pub xattrs: BTreeMap<Vec<u8>, Vec<u8>>,
}

/// Every object of a volume by absolute path (the root is `/`).
pub type Tree = BTreeMap<String, Node>;

/// Opens an image read-only, as `chonkfs check` and a recovery would.
pub fn open_read_only(image: Vec<u8>) -> Volume {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    Volume::open(meta, VolumeOptions::default()).unwrap()
}

/// All bytes of a regular file.
pub fn read_all(v: &Volume, ino: Ino, size: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while (out.len() as u64) < size {
        let chunk = v
            .read(ino, None, out.len() as u64, chonkfs_core::MAX_IO as u32)
            .unwrap();
        assert!(!chunk.is_empty(), "short read at {}", out.len());
        out.extend_from_slice(&chunk);
    }
    out.truncate(size as usize);
    out
}

/// Walks the whole volume through the `Filesystem` API.
pub fn snapshot(v: &Volume) -> Tree {
    let mut tree = Tree::new();
    let root = v.getattr(ROOT, None).unwrap();
    tree.insert("/".into(), node(v, &root));
    walk(v, ROOT, "", &mut tree);
    tree
}

fn node(v: &Volume, a: &Attr) -> Node {
    let content = match a.kind {
        FileKind::File => read_all(v, a.ino, a.size),
        FileKind::Symlink => v.readlink(a.ino).unwrap(),
        _ => Vec::new(),
    };
    let xattrs = v
        .listxattr(a.ino)
        .unwrap()
        .into_iter()
        .map(|n| {
            let value = v.getxattr(a.ino, &n).unwrap();
            (n, value)
        })
        .collect();
    Node {
        ino: a.ino.0,
        kind: a.kind,
        perm: a.perm,
        nlink: a.nlink,
        size: a.size,
        content,
        xattrs,
    }
}

fn walk(v: &Volume, dir: Ino, prefix: &str, tree: &mut Tree) {
    let mut entries = Vec::new();
    v.readdir(dir, None, 0, &mut |e| {
        if e.name != b"." && e.name != b".." {
            entries.push((e.ino, String::from_utf8(e.name.clone()).unwrap()));
        }
        true
    })
    .unwrap();
    for (ino, name) in entries {
        let path = format!("{prefix}/{name}");
        let attr = v.getattr(ino, None).unwrap();
        tree.insert(path.clone(), node(v, &attr));
        if attr.kind == FileKind::Dir {
            walk(v, ino, &path, tree);
        }
    }
}

/// Writes `data` at `offset` through a fresh handle-less call.
pub fn put(v: &Volume, ino: Ino, offset: u64, data: &[u8]) {
    assert_eq!(
        v.write(ino, None, offset, data).unwrap() as usize,
        data.len()
    );
}

/// Creates `name` in `parent` with `data` and returns its inode (the
/// lookup reference is dropped).
pub fn file_with(v: &Volume, parent: Ino, name: &str, data: &[u8]) -> Ino {
    let ino = touch(v, parent, name);
    if !data.is_empty() {
        put(v, ino, 0, data);
    }
    ino
}

pub fn set_xattr(v: &Volume, ino: Ino, name: &str, value: &[u8]) {
    v.setxattr(&CTX, ino, name.as_bytes(), value, XattrMode::Upsert)
        .unwrap();
}

/// The inodes of the objects in [`golden_tree`] that tests want to find again.
#[derive(Debug, Clone, Copy)]
pub struct Golden {
    pub docs: Ino,
    pub guide: Ino,
    pub data: Ino,
    pub one_byte: Ino,
    pub sparse: Ino,
    pub sym: Ino,
    pub fifo: Ino,
}

pub const SPARSE_TAIL: u64 = 1 << 20;

/// Fills a fresh volume with the tree of the golden fixture: nested
/// directories, files of every interesting size (empty, 1 byte, one block,
/// one block + 1, 200 KiB), a sparse file, a symlink, a hard link, extended
/// attributes (one empty), a FIFO, `Readme.md` and an NFC `café`.
pub fn golden_tree(v: &Volume) -> Golden {
    let docs = mkdir(v, ROOT, "docs");
    let guide = mkdir(v, docs, "guide");
    let data = mkdir(v, ROOT, "data");
    let links = mkdir(v, ROOT, "links");
    file_with(
        v,
        docs,
        "Readme.md",
        b"# chonkfs\n\nA compressing volume.\n",
    );
    file_with(
        v,
        guide,
        "caf\u{e9}",
        "coffee, d\u{e9}j\u{e0} vu\n".as_bytes(),
    );
    file_with(v, data, "empty", b"");
    let one_byte = file_with(v, data, "one-byte", b"x");
    file_with(v, data, "block-64k", &pattern(1, 65536));
    file_with(v, data, "block-64k-plus-1", &pattern(2, 65537));
    file_with(v, data, "file-200k", &pattern(3, 200 * 1024));
    let sparse = file_with(v, data, "sparse", &pattern(4, 100));
    put(v, sparse, SPARSE_TAIL, &pattern(5, 100));
    let sym = {
        let e = v.symlink(&CTX, links, b"sym", b"../data/one-byte").unwrap();
        v.forget(e.attr.ino, 1);
        e.attr.ino
    };
    let e = v.link(&CTX, one_byte, links, b"hard").unwrap();
    v.forget(e.attr.ino, 1);
    let fifo = {
        let e = v
            .mknod(&CTX, ROOT, b"pipe", FileKind::Fifo, 0o600, 0)
            .unwrap();
        v.forget(e.attr.ino, 1);
        e.attr.ino
    };
    set_xattr(v, one_byte, "user.note", b"hello");
    set_xattr(v, one_byte, "user.empty", b"");
    set_xattr(v, docs, "user.kind", b"directory");
    Golden {
        docs,
        guide,
        data,
        one_byte,
        sparse,
        sym,
        fifo,
    }
}

// ---- data and attribute helpers (squeeze and compaction tests) ----

/// Bytes that don't repeat (and don't compress).
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = (seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Text that compresses well and differs by `seed`.
pub fn text(seed: u64, len: usize) -> Vec<u8> {
    format!("line {seed}: the quick brown fox jumps over the lazy dog\n")
        .bytes()
        .cycle()
        .take(len)
        .collect()
}

/// Every object's attributes by inode, as `stat` sees them.
pub fn attrs(v: &Volume) -> BTreeMap<u64, Attr> {
    fn walk(v: &Volume, dir: Ino, out: &mut BTreeMap<u64, Attr>) {
        let mut inos = Vec::new();
        v.readdir(dir, None, 0, &mut |e| {
            if e.name != b"." && e.name != b".." {
                inos.push(e.ino);
            }
            true
        })
        .unwrap();
        for ino in inos {
            let a = v.getattr(ino, None).unwrap();
            out.insert(ino.0, a);
            if a.kind == FileKind::Dir {
                walk(v, ino, out);
            }
        }
    }
    let mut out = BTreeMap::new();
    out.insert(1, v.getattr(ROOT, None).unwrap());
    walk(v, ROOT, &mut out);
    out
}

// ---- the root ring (crash tests) ----

use chonkfs_core::fsck;
use chonkfs_core::testing::ref_problems;
use chonkfs_format::ROOT_RING_LEN;
use chonkfs_store::StoreError;

/// What [`check_ring`] saw: the ring's length, and which of the allowed
/// trees the newest root showed.
#[derive(Debug)]
pub struct Seen {
    pub ring: usize,
    pub newest: usize,
}

/// Every root of an image's ring opens, passes fsck with exact refcounts and
/// reads back: the newest shows one of `allowed`, an older one any of
/// `known` (a state the image has been in). `open(k)` opens root `k`
/// read-only (`OpenOptions::rollback`). The roots of `Store::create`'s and the
/// format's own commits, which have no volume yet, are skipped.
///
/// # Panics
///
/// On the first thing that is wrong, saying which root.
pub fn check_ring(
    open: &dyn Fn(usize) -> Result<Store, StoreError>,
    allowed: &[&Tree],
    known: &[&Tree],
) -> Seen {
    let mut ring = 1;
    let mut newest = 0;
    let mut k = 0;
    while k < ring {
        let store = open(k).unwrap_or_else(|e| panic!("root {k} of {ring} doesn't open: {e}"));
        if k == 0 {
            ring = store.header().unwrap().roots.len();
            assert!((1..=ROOT_RING_LEN).contains(&ring), "ring of {ring}");
        }
        if store.meta_root().unwrap().is_none() {
            assert!(k > 0, "the newest root has no metadata");
            k += 1;
            continue;
        }
        let mut meta = Meta::open(Arc::new(store))
            .unwrap_or_else(|e| panic!("root {k} of {ring}: metadata doesn't open: {e}"));
        assert!(!meta.repaired_on_open(), "root {k}: redb needed repair");
        let report = fsck(&mut meta).unwrap();
        if !report.stats.has_file_system {
            assert!(k > 0, "the newest root has no file system");
            k += 1;
            continue;
        }
        assert!(
            report.is_ok(),
            "root {k} of {ring}: fsck: {:#?}",
            report.problems
        );
        let vol = Volume::open(meta, VolumeOptions::default()).unwrap();
        let tree = snapshot(&vol);
        let set = if k == 0 { allowed } else { known };
        let Some(which) = set.iter().position(|t| **t == tree) else {
            panic!("root {k} of {ring} shows a tree the image never had");
        };
        if k == 0 {
            newest = which;
        }
        let problems = ref_problems(&vol);
        assert!(problems.is_empty(), "root {k}: refcounts: {problems:#?}");
        k += 1;
    }
    Seen { ring, newest }
}

// ---- encrypted volumes (encrypted tests) ----

use chonkfs_core::testing::{OWNER, START};
use chonkfs_core::{FsckReport, ManualClock};
use chonkfs_crypt::{Label, NewKeys, SlotKind, Unlock};
use chonkfs_format::Settings;
use chonkfs_store::CreateOptions;

/// The key file of every encrypted test volume.
pub fn way() -> Unlock {
    Unlock::from_secret(SlotKind::KEY_FILE, &[1; 32]).unwrap()
}

fn test_options(clock: &Arc<ManualClock>) -> VolumeOptions {
    VolumeOptions {
        clock: clock.clone(),
        ..VolumeOptions::default()
    }
}

/// Formats an encrypted image on `disk`; the clock stays the caller's.
pub fn format_encrypted(
    disk: &Arc<SimDisk>,
    settings: Settings,
    features: chonkfs_format::FeatureSet,
    clock: &Arc<ManualClock>,
) -> chonkfs_core::Result<Volume> {
    let mut keys = NewKeys::generate().unwrap();
    keys.add(way(), Label::new("test key", 0).unwrap());
    let options = CreateOptions {
        settings,
        features,
        image_uuid: Some([7; 16]),
    };
    let meta = Meta::create(Arc::new(Store::create_encrypted(
        disk.clone(),
        options,
        keys,
    )?))?;
    Volume::format(&meta, OWNER, clock.as_ref())?;
    Volume::open(meta, test_options(clock))
}

/// Like `testing::fixture_configured`, but encrypted with [`way`].
pub fn encrypted_fixture(settings: Settings, features: chonkfs_format::FeatureSet) -> Fixture {
    let disk = SimDisk::new();
    let clock = Arc::new(ManualClock::new(START));
    let vol = format_encrypted(&disk, settings, features, &clock).unwrap();
    Fixture { disk, clock, vol }
}

/// The store of the encrypted image `image`, at ring entry `rollback`.
pub fn open_encrypted_store(
    disk: &Arc<SimDisk>,
    writable: bool,
    rollback: usize,
) -> Result<Store, chonkfs_store::StoreError> {
    Store::open_with(disk.clone(), OpenOptions { writable, rollback }, &way()).map(|(s, _)| s)
}

/// Opens the encrypted image bytes `image` writable.
pub fn reopen_encrypted(image: Vec<u8>) -> (Arc<SimDisk>, Volume) {
    let disk = SimDisk::from_image(image);
    let store = open_encrypted_store(&disk, true, 0).unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let clock = Arc::new(ManualClock::new(START));
    let vol = Volume::open(meta, test_options(&clock)).unwrap();
    (disk, vol)
}

/// [`open_read_only`] of an encrypted image at ring entry `rollback`.
pub fn read_encrypted(image: Vec<u8>, rollback: usize) -> Volume {
    let store = open_encrypted_store(&SimDisk::from_image(image), false, rollback).unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    Volume::open(meta, VolumeOptions::default()).unwrap()
}

/// `chonkfs check` of an encrypted image.
pub fn verify_encrypted(image: Vec<u8>) -> FsckReport {
    let store = open_encrypted_store(&SimDisk::from_image(image), false, 0).unwrap();
    let mut meta = Meta::open(Arc::new(store)).unwrap();
    fsck(&mut meta).unwrap()
}
