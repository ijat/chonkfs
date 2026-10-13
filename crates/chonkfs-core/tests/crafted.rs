//! Crafted (hostile) images through the `Filesystem` trait: the work and
//! memory one call costs stay bounded by what it asked for, whatever the
//! image claims (security review S1), and values the kernel can't take never
//! reach it (S3).
//!
//! Work is counted, not timed: the simulated disk counts the bytes each call
//! asks it for. Every extent a read loads is read (into a buffer of that
//! size) and hashed in full, so those bytes are the read's I/O, hashing and
//! buffer memory alike.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;

use chonkfs_core::testing::{START, fixture, reopen};
use chonkfs_core::{ManualClock, Volume};
use chonkfs_format::{
    DATA_START, DIRENT_TABLE, DirentRecord, EXTMAP_TABLE, ExtentMapping, ExtentRef, FileKind,
    INODE_TABLE, InodeRecord, MAX_INO, ROOT_INO, dirent_key, extmap_key, inode_key, name_key,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags, VfsError};
use redb::{ReadableTable, TableDefinition};

/// Runs `f` and returns its result with the bytes it asked `disk` for.
fn read_during<T>(disk: &SimDisk, f: impl FnOnce() -> T) -> (T, u64) {
    let before = disk.read_bytes();
    let out = f();
    (out, disk.read_bytes() - before)
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

const CTX: Ctx = Ctx {
    uid: 501,
    gid: 20,
    pid: 0,
};

type Raw = TableDefinition<'static, &'static [u8], &'static [u8]>;
const INODE: Raw = TableDefinition::new(INODE_TABLE);
const DIRENT: Raw = TableDefinition::new(DIRENT_TABLE);
const EXTMAP: Raw = TableDefinition::new(EXTMAP_TABLE);

/// An image with one 64 KiB file (one mapping), and that file's inode.
struct Base {
    image: Vec<u8>,
    ino: u64,
    mapping: ExtentMapping,
}

fn base() -> Base {
    let f = fixture(true);
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let (e, fh) = f
        .vol
        .create(&CTX, Ino::ROOT, b"f", 0o644, flags, false)
        .unwrap();
    let ino = e.attr.ino;
    f.vol.write(ino, Some(fh), 0, &vec![0xab; 65536]).unwrap();
    f.vol.release(ino, fh);
    let mapping = chonkfs_core::testing::mappings(&f.vol, ino.0)[0].1;
    f.vol.close().unwrap();
    Base {
        image: f.disk.image(),
        ino: ino.0,
        mapping,
    }
}

/// Applies `f` to a write transaction on `image` and returns the result.
fn edit(image: &[u8], f: impl FnOnce(&redb::WriteTransaction)) -> Vec<u8> {
    let disk = SimDisk::from_image(image.to_vec());
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let txn = meta.begin_write().unwrap();
    f(&txn);
    txn.commit().unwrap();
    meta.commit().unwrap();
    disk.image()
}

fn open(image: Vec<u8>) -> (Arc<SimDisk>, Volume) {
    reopen(image, &Arc::new(ManualClock::new(START)))
}

fn set_inode(t: &redb::WriteTransaction, ino: u64, f: impl FnOnce(&mut InodeRecord)) {
    let mut table = t.open_table(INODE).unwrap();
    let mut rec = InodeRecord::decode(
        table
            .get(inode_key(ino).as_slice())
            .unwrap()
            .unwrap()
            .value(),
    )
    .unwrap();
    f(&mut rec);
    table
        .insert(inode_key(ino).as_slice(), rec.encode().as_slice())
        .unwrap();
}

fn is_io<T>(r: &Result<T, VfsError>) -> bool {
    matches!(r, Err(VfsError::Io(_)))
}

/// The instrument on a known answer: reading one extent costs exactly its
/// length.
#[test]
fn the_instrument_counts_the_bytes_read() {
    let b = base();
    let disk = SimDisk::from_image(b.image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let (r, n) = read_during(&disk, || store.read_extent(&b.mapping.extent));
    assert_eq!(r.unwrap(), vec![0xab; 65536]);
    assert_eq!(n, 65536);
    let (_, n) = read_during(&disk, || ());
    assert_eq!(n, 0);
}

#[test]
fn a_normal_read_is_the_baseline() {
    let b = base();
    let (disk, vol) = open(b.image);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, 4096));
    assert_eq!(r.unwrap(), vec![0xab; 4096]);
    // One 64 KiB extent plus a few metadata pages.
    assert!((64 * KIB..MIB).contains(&n), "{n}");
}

/// The security reviewer's case A: 4096 one-byte mappings that all point at
/// one 64 KiB extent. Before the fix a 4 KiB read loaded and hashed that
/// extent 4096 times (256 MiB).
#[test]
fn many_mappings_in_a_small_read_fail_without_loading_them() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut x = t.open_table(EXTMAP).unwrap();
        for off in 0..4096u64 {
            let m = ExtentMapping {
                logical_len: 1,
                ..b.mapping
            };
            x.insert(extmap_key(b.ino, off).as_slice(), m.encode().as_slice())
                .unwrap();
        }
    });
    let (disk, vol) = open(img);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, 4096));
    assert!(is_io(&r), "{r:?}");
    // Refused on the mapping count, before loading even one extent (without
    // that check the stored-bytes budget would still allow four).
    assert!(n < 64 * KIB, "a 4 KiB read read {n} bytes");
}

/// Mappings far enough apart, but each pointing at a whole 64 KiB extent for
/// one byte: the stored-bytes budget stops the read.
#[test]
fn a_read_that_needs_far_more_stored_bytes_than_it_returns_fails() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut x = t.open_table(EXTMAP).unwrap();
        for i in 0..256u64 {
            let m = ExtentMapping {
                logical_len: 1,
                ..b.mapping
            };
            x.insert(
                extmap_key(b.ino, i * 4096).as_slice(),
                m.encode().as_slice(),
            )
            .unwrap();
        }
        drop(x);
        set_inode(t, b.ino, |r| r.size = MIB);
    });
    let (disk, vol) = open(img);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, MIB as u32));
    assert!(is_io(&r), "{r:?}");
    // Unbounded: 256 × 64 KiB = 16 MiB loaded. Bounded: at most
    // 2 MiB + 272 KiB of extents, plus metadata pages.
    assert!(n < 3 * MIB, "a 1 MiB read read {n} bytes");
}

#[test]
fn an_oversized_extent_pointer_fails_before_allocating() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut x = t.open_table(EXTMAP).unwrap();
        let mut m = b.mapping;
        m.extent.len = u32::MAX;
        x.insert(extmap_key(b.ino, 0).as_slice(), m.encode().as_slice())
            .unwrap();
    });
    let (disk, vol) = open(img);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, 4096));
    assert!(is_io(&r), "{r:?}");
    assert!(n < MIB, "{n}");
}

/// The store checks an extent pointer against the image's end before it
/// allocates the buffer (pointers to metadata aren't capped by the mapping
/// decoder).
#[test]
fn the_store_checks_the_image_end_before_allocating() {
    let b = base();
    let disk = SimDisk::from_image(b.image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let past_end = ExtentRef {
        offset: DATA_START,
        len: u32::MAX,
        ..b.mapping.extent
    };
    let (r, n) = read_during(&disk, || store.read_extent(&past_end));
    assert!(
        matches!(&r, Err(chonkfs_store::StoreError::CorruptExtent { problem, .. }) if problem.contains("end of the image")),
        "{r:?}"
    );
    assert_eq!(
        n, 0,
        "nothing read (or allocated) for a pointer past the end"
    );
}

/// The security reviewer's case B: directory entries naming inodes the FUSE
/// adapter's `+ 2` mapping would overflow.
#[test]
fn an_entry_naming_an_inode_above_the_maximum_is_an_io_error() {
    let b = base();
    for big in [u64::MAX, MAX_INO + 1] {
        let img = edit(&b.image, |t| {
            let mut d = t.open_table(DIRENT).unwrap();
            let rec = DirentRecord {
                ino: big,
                kind: FileKind::File,
                name: "big".into(),
            };
            d.insert(
                dirent_key(ROOT_INO, &name_key("big", true)).as_slice(),
                rec.encode().as_slice(),
            )
            .unwrap();
        });
        let (_disk, vol) = open(img);
        assert!(is_io(&vol.lookup(Ino::ROOT, b"big")), "lookup of {big:#x}");
        let fh = vol.opendir(&CTX, Ino::ROOT).unwrap();
        let mut listed = Vec::new();
        let r = vol.readdir(Ino::ROOT, Some(fh), 0, &mut |e| {
            listed.push(e.ino.0);
            true
        });
        assert!(is_io(&r), "readdir with {big:#x}");
        assert!(!listed.contains(&big), "{listed:x?}");
    }
}

/// The security reviewer's case C, and a directory whose parent is out of
/// range: nothing above the limits reaches `getattr`.
#[test]
fn sizes_and_parents_above_the_maximum_are_io_errors() {
    let b = base();
    let img = edit(&b.image, |t| set_inode(t, b.ino, |r| r.size = u64::MAX));
    let (_disk, vol) = open(img);
    assert!(is_io(&vol.getattr(Ino(b.ino), None)));
    assert!(is_io(&vol.read(Ino(b.ino), None, 0, 10)));

    let img = edit(&b.image, |t| {
        set_inode(t, ROOT_INO, |r| r.parent = MAX_INO + 1);
    });
    let (_disk, vol) = open(img);
    assert!(is_io(&vol.getattr(Ino::ROOT, None)));
}
