//! In-memory volumes for tests (enabled by the `testing` feature).

use std::sync::Arc;

use chonkfs_format::{
    ExtentMapping, InodeRecord, Settings, decode_extmap_key, extmap_key, inode_key, inode_range,
};
use chonkfs_meta::{Meta, VerifyReport};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use chonkfs_vfs::Timestamp;
use redb::{ReadableDatabase, ReadableTable};

use crate::clock::ManualClock;
use crate::schema::{EXTMAP, INODE, ORPHAN, SUPER, bounds, list_orphans};
use crate::volume::{Owner, Volume, VolumeOptions};

/// The owner of the root directory in test volumes.
pub const OWNER: Owner = Owner { uid: 501, gid: 20 };

/// Where test clocks start; arbitrary, since tests only compare against
/// [`ManualClock`] readings.
pub const START: Timestamp = Timestamp {
    secs: 1_000_000,
    nanos: 0,
};

/// A formatted, opened volume on a simulated disk.
pub struct Fixture {
    /// The disk under the volume.
    pub disk: Arc<SimDisk>,
    /// The volume's clock.
    pub clock: Arc<ManualClock>,
    /// The volume.
    pub vol: Volume,
}

/// Formats a fresh volume with the given name sensitivity.
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
#[allow(clippy::expect_used)]
pub fn fixture(case_sensitive: bool) -> Fixture {
    let disk = SimDisk::new();
    let clock = Arc::new(ManualClock::new(START));
    let store = Store::create(
        disk.clone(),
        CreateOptions {
            settings: Settings {
                case_sensitive,
                ..Settings::default()
            },
            image_uuid: Some([7; 16]),
        },
    )
    .expect("create store");
    let meta = Meta::create(Arc::new(store)).expect("create meta");
    Volume::format(&meta, OWNER, clock.as_ref()).expect("format");
    let vol = open_meta(meta, &clock);
    Fixture { disk, clock, vol }
}

fn options(clock: &Arc<ManualClock>) -> VolumeOptions {
    VolumeOptions {
        clock: clock.clone(),
        ..VolumeOptions::default()
    }
}

#[allow(clippy::expect_used)]
fn open_meta(meta: Meta, clock: &Arc<ManualClock>) -> Volume {
    Volume::open(meta, options(clock)).expect("open volume")
}

/// Opens the image bytes `image` writable, as after a crash or a copy.
///
/// # Panics
///
/// On any failure to open.
#[allow(clippy::expect_used)]
pub fn reopen(image: Vec<u8>, clock: &Arc<ManualClock>) -> (Arc<SimDisk>, Volume) {
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .expect("open store");
    let meta = Meta::open(Arc::new(store)).expect("open meta");
    (disk, open_meta(meta, clock))
}

/// Reads the stored record of `ino`, bypassing the VFS.
///
/// # Panics
///
/// If the database can't be read.
#[allow(clippy::expect_used)]
pub fn stored_inode(vol: &Volume, ino: u64) -> Option<InodeRecord> {
    let txn = vol.shared.meta.db().begin_read().expect("read txn");
    let t = txn.open_table(INODE).expect("inode table");
    let row = t.get(inode_key(ino).as_slice()).expect("get");
    row.map(|v| InodeRecord::decode(v.value()).expect("decode"))
}

/// Rewrites the stored record of `ino`, bypassing the VFS (to build states
/// that would take too long to reach, such as a full link count).
///
/// # Panics
///
/// If the inode doesn't exist or the database can't be written.
#[allow(clippy::expect_used)]
pub fn edit_inode(vol: &Volume, ino: u64, f: impl FnOnce(&mut InodeRecord)) {
    let mut rec = stored_inode(vol, ino).expect("inode exists");
    f(&mut rec);
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(INODE).expect("inode table");
        t.insert(inode_key(ino).as_slice(), rec.encode().as_slice())
            .expect("insert");
    }
    txn.commit().expect("commit");
}

/// Sets the next inode number to hand out, bypassing the VFS.
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn set_next_ino(vol: &Volume, next: u64) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(SUPER).expect("super table");
        t.insert(chonkfs_format::NEXT_INO_KEY, next)
            .expect("insert");
    }
    txn.commit().expect("commit");
}

/// The inodes listed in `fs.orphan`.
///
/// # Panics
///
/// If the database can't be read.
#[allow(clippy::expect_used)]
pub fn orphans(vol: &Volume) -> Vec<u64> {
    let txn = vol.shared.meta.db().begin_read().expect("read txn");
    let t = txn.open_table(ORPHAN).expect("orphan table");
    list_orphans(&t).expect("list")
}

/// The sequence number of the newest committed store header.
///
/// # Panics
///
/// If the header can't be read.
#[allow(clippy::expect_used)]
pub fn committed_sequence(vol: &Volume) -> u64 {
    vol.shared.meta.store().header().expect("header").sequence
}

/// Whether the volume still holds a directory listing for `fh`.
pub fn has_listing(vol: &Volume, fh: chonkfs_vfs::Fh) -> bool {
    vol.shared.handles.snapshot(fh).is_some()
}

/// The mappings of `ino` as `(file offset, mapping)`, in offset order.
///
/// # Panics
///
/// If the database can't be read or a row doesn't decode.
#[allow(clippy::expect_used)]
pub fn mappings(vol: &Volume, ino: u64) -> Vec<(u64, ExtentMapping)> {
    let txn = vol.shared.meta.db().begin_read().expect("read txn");
    let t = txn.open_table(EXTMAP).expect("extmap table");
    let range = inode_range(ino);
    t.range::<&[u8]>(bounds(&range))
        .expect("range")
        .map(|row| {
            let (k, v) = row.expect("row");
            let (_, offset) = decode_extmap_key(k.value()).expect("key");
            (offset, ExtentMapping::decode(v.value()).expect("mapping"))
        })
        .collect()
}

/// The raw bytes of the mapping row `(ino, offset)`, bypassing the VFS.
///
/// # Panics
///
/// If the database can't be read.
#[allow(clippy::expect_used)]
pub fn extmap_row(vol: &Volume, ino: u64, offset: u64) -> Option<Vec<u8>> {
    let txn = vol.shared.meta.db().begin_read().expect("read txn");
    let t = txn.open_table(EXTMAP).expect("extmap table");
    let row = t.get(extmap_key(ino, offset).as_slice()).expect("get");
    row.map(|v| v.value().to_vec())
}

/// Replaces the mapping row `(ino, offset)` with `bytes`, bypassing the VFS
/// (to plant a row that fails to decode, say).
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn set_extmap_row(vol: &Volume, ino: u64, offset: u64, bytes: &[u8]) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(EXTMAP).expect("extmap table");
        t.insert(extmap_key(ino, offset).as_slice(), bytes)
            .expect("insert");
    }
    txn.commit().expect("commit");
}

/// Commits even if nothing changed, so the allocator state of a volume whose
/// last operation failed reaches the image.
///
/// # Panics
///
/// If the commit fails.
#[allow(clippy::expect_used)]
pub fn force_commit(vol: &Volume) {
    vol.shared.meta.commit().expect("commit");
}

/// Opens the image bytes read-only and runs the full metadata check with every
/// file data extent counted as live: checksums, overlaps between live,
/// free and pending ranges, and leaked space.
///
/// # Panics
///
/// If the image doesn't open or a mapping row doesn't decode.
#[allow(clippy::expect_used)]
pub fn verify_image(image: Vec<u8>) -> VerifyReport {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .expect("open store");
    let mut meta = Meta::open(Arc::new(store)).expect("open meta");
    let extents: Vec<(&'static str, _)> = {
        let txn = meta.db().begin_read().expect("read txn");
        let t = txn.open_table(EXTMAP).expect("extmap table");
        t.iter()
            .expect("iter")
            .map(|row| {
                let (_, v) = row.expect("row");
                (
                    "file data",
                    ExtentMapping::decode(v.value()).expect("mapping").extent,
                )
            })
            .collect()
    };
    meta.verify_with(&extents).expect("verify")
}
