//! In-memory volumes for tests (enabled by the `testing` feature).

use std::sync::Arc;

use chonkfs_format::{InodeRecord, Settings, inode_key};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use chonkfs_vfs::Timestamp;
use redb::ReadableDatabase;

use crate::clock::ManualClock;
use crate::schema::{INODE, ORPHAN, SUPER, list_orphans};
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
