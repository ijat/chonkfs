//! In-memory volumes for tests (enabled by the `testing` feature).

use std::sync::Arc;

use chonkfs_codec::{CodecRegistry, detect};
use chonkfs_format::{
    CREATE_FEATURES, ChunkId, ChunkMapping, ChunkRecord, CodecId, ExtentMapping, ExtentRef,
    FIRST_PACK_ID, FeatureSet, InodeRecord, Level, MAX_PACK_RAW_LEN, Mapping, NEXT_PACK_KEY,
    PackRecord, RecoveryRecord, Settings, TransformId, decode_chunk_key, decode_extmap_key,
    decode_pack_key, extmap_key, inode_key, inode_range, pack_key,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{CreateOptions, OpenOptions, Store};
use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags, Timestamp};
use redb::{ReadableDatabase, ReadableTable};

pub use crate::cache::PackCacheStats;
use crate::clock::ManualClock;
use crate::data::MAX_IO;
use crate::error::Result as CoreResult;
use crate::fsck::{FsckReport, fsck};
use crate::pipeline::Pipeline;
use crate::release::release;
use crate::schema::{
    CHUNK, DIRENT, EXTMAP, INODE, ORPHAN, PACK, PackedTables, RECOVERY, SUPER, SYMLINK, Tables,
    XATTR, bounds, list_orphans, open_optional,
};
use crate::squeeze::{SqueezeOptions, SqueezeReport};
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

/// Formats a fresh volume with the given name sensitivity and the feature
/// bits a new image gets (`chonkfs create`).
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
pub fn fixture(case_sensitive: bool) -> Fixture {
    fixture_with(case_sensitive, |_| {})
}

/// Like [`fixture`], but an image as 0.1.0 made it: no feature bits. For
/// tests of what an old image does and doesn't gain.
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
pub fn fixture_v1(case_sensitive: bool) -> Fixture {
    build(case_sensitive, FeatureSet::default(), |_| {})
}

/// Like [`fixture`], with the given feature bits instead of the ones a new
/// image gets: an image as an older chonkfs made it (0.2.0: `packed` only),
/// for tests of upgrades and of what an old image does and doesn't gain.
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
pub fn fixture_featured(case_sensitive: bool, features: FeatureSet) -> Fixture {
    build(case_sensitive, features, |_| {})
}

/// Like [`fixture`], with explicit `settings` and `features`: a volume with
/// the recovery bit and a chosen parity percentage, say.
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
pub fn fixture_configured(settings: Settings, features: FeatureSet) -> Fixture {
    build_with(settings, features, |_| {})
}

/// Like [`fixture`], with `tune` applied to the volume options (commit
/// timing, `sync`); the clock stays the fixture's.
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
pub fn fixture_with(case_sensitive: bool, tune: impl FnOnce(&mut VolumeOptions)) -> Fixture {
    build(case_sensitive, CREATE_FEATURES, tune)
}

fn build(
    case_sensitive: bool,
    features: FeatureSet,
    tune: impl FnOnce(&mut VolumeOptions),
) -> Fixture {
    let settings = Settings {
        case_sensitive,
        ..Settings::default()
    };
    build_with(settings, features, tune)
}

#[allow(clippy::expect_used)]
fn build_with(
    settings: Settings,
    features: FeatureSet,
    tune: impl FnOnce(&mut VolumeOptions),
) -> Fixture {
    let disk = SimDisk::new();
    let clock = Arc::new(ManualClock::new(START));
    let store = Store::create(
        disk.clone(),
        CreateOptions {
            settings,
            features,
            image_uuid: Some([7; 16]),
        },
    )
    .expect("create store");
    let meta = Meta::create(Arc::new(store)).expect("create meta");
    Volume::format(&meta, OWNER, clock.as_ref()).expect("format");
    let mut opts = options(&clock);
    tune(&mut opts);
    let vol = Volume::open(meta, opts).expect("open volume");
    Fixture { disk, clock, vol }
}

fn options(clock: &Arc<ManualClock>) -> VolumeOptions {
    VolumeOptions {
        clock: clock.clone(),
        ..VolumeOptions::default()
    }
}

/// Opens the image bytes `image` writable, as after a crash or a copy.
///
/// # Panics
///
/// On any failure to open.
pub fn reopen(image: Vec<u8>, clock: &Arc<ManualClock>) -> (Arc<SimDisk>, Volume) {
    reopen_with(image, clock, |_| {})
}

/// Like [`reopen`], with `tune` applied to the volume options (the pack cache
/// size, say).
///
/// # Panics
///
/// On any failure to open.
#[allow(clippy::expect_used)]
pub fn reopen_with(
    image: Vec<u8>,
    clock: &Arc<ManualClock>,
    tune: impl FnOnce(&mut VolumeOptions),
) -> (Arc<SimDisk>, Volume) {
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
    let mut opts = options(clock);
    tune(&mut opts);
    (disk, Volume::open(meta, opts).expect("open volume"))
}

/// Reads the stored record of `ino`, bypassing the VFS.
///
/// # Panics
///
/// If the database can't be read.
#[allow(clippy::expect_used)]
pub fn stored_inode(vol: &Volume, ino: u64) -> Option<InodeRecord> {
    let txn = vol.shared.read_txn().expect("read txn");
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
    let txn = vol.shared.read_txn().expect("read txn");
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
pub fn mappings(vol: &Volume, ino: u64) -> Vec<(u64, Mapping)> {
    let txn = vol.shared.read_txn().expect("read txn");
    let t = txn.open_table(EXTMAP).expect("extmap table");
    let range = inode_range(ino);
    t.range::<&[u8]>(bounds(&range))
        .expect("range")
        .map(|row| {
            let (k, v) = row.expect("row");
            let (_, offset) = decode_extmap_key(k.value()).expect("key");
            (offset, Mapping::decode(v.value()).expect("mapping"))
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
    let txn = vol.shared.read_txn().expect("read txn");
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

/// Writes the raw `fs.xattr` row `key` → `bytes`, bypassing the VFS (to
/// plant a key or value that fails to decode, say).
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn set_xattr_row(vol: &Volume, key: &[u8], bytes: &[u8]) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(XATTR).expect("xattr table");
        t.insert(key, bytes).expect("insert");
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

/// [`force_commit`] that reports a failure instead of panicking: a crash
/// test lets the disk lose power under it.
///
/// # Errors
///
/// As [`chonkfs_meta::Meta::commit`].
pub fn try_force_commit(vol: &Volume) -> chonkfs_meta::Result<u64> {
    vol.shared.meta.commit()
}

/// Opens the image bytes read-only and runs [`fsck`](crate::fsck): every
/// invariant of the namespace and the data mappings, every checksum, no overlaps,
/// no leaked space.
///
/// # Panics
///
/// If the image doesn't open or the check can't run.
#[allow(clippy::expect_used)]
pub fn verify_image(image: Vec<u8>) -> FsckReport {
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .expect("open store");
    let mut meta = Meta::open(Arc::new(store)).expect("open meta");
    fsck(&mut meta).expect("fsck")
}

/// How many waits the volume's committer thread has finished: lets a test
/// wait until the committer has looked at the volume n times, instead of
/// sleeping and hoping.
pub fn committer_wakeups(vol: &Volume) -> u64 {
    vol.committer.wakeups()
}

/// Whether a commit has failed (the volume refuses changes from then on).
pub fn has_failed(vol: &Volume) -> bool {
    vol.shared.failed.get().is_some()
}

/// Whether the volume has changes no commit has captured yet.
pub fn is_dirty(vol: &Volume) -> bool {
    vol.shared.dirty.load(std::sync::atomic::Ordering::Acquire)
}

/// Whether squeeze changed something no commit has captured yet (it never
/// arms the committer; see `is_dirty`).
pub fn is_bg_dirty(vol: &Volume) -> bool {
    vol.shared
        .bg_dirty
        .load(std::sync::atomic::Ordering::Acquire)
}

/// Runs a squeeze pass whose packs are encoded with `codecs` (a deliberately
/// faulty codec, say) instead of the built-in registry.
///
/// # Errors
///
/// As [`Volume::squeeze`].
pub fn squeeze_with_codecs(
    vol: &Volume,
    opts: &SqueezeOptions,
    codecs: &CodecRegistry,
) -> crate::Result<SqueezeReport> {
    vol.shared.squeeze(opts, codecs)
}

/// What a volume's background squeeze service has done
/// ([`background_stats`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundStats {
    /// Passes started.
    pub passes: u64,
    /// Passes that ran to their end.
    pub completed: u64,
    /// Passes a request or shutdown stopped early.
    pub interrupted: u64,
    /// Commits the service made.
    pub commits: u64,
    /// A pass failed and the service ended.
    pub failed: bool,
    /// The service thread exists and hasn't ended.
    pub running: bool,
}

/// What the volume's background squeeze service has done so far.
pub fn background_stats(vol: &Volume) -> BackgroundStats {
    vol.squeezer.stats()
}

/// Makes the background squeeze service encode packs with `codecs` (a slow
/// or faulty test codec). Call before `init`.
pub fn set_background_codecs(vol: &Volume, codecs: CodecRegistry) {
    vol.squeezer.set_codecs(codecs);
}

/// Drops every rollback root but the newest (the store's `drop_history`, the
/// step `compact` takes between its commits) and returns how many went.
/// Call it on an idle volume, right after a commit, as `compact` does.
///
/// # Errors
///
/// As the store call (a crash test lets the disk lose power under it).
pub fn drop_history(vol: &Volume) -> chonkfs_store::Result<usize> {
    vol.shared.meta.store().drop_history()
}

/// How many reads and squeeze unit reads had to retry on a fresh snapshot
/// because the first one mapped an extent that was reused under it.
pub fn stale_read_attempts(vol: &Volume) -> u64 {
    vol.shared
        .stale_reads
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// A read pin on the volume's store: fresh extents freed while it is held
/// wait in limbo, then go to the next commit's pending list.
pub fn read_pin(vol: &Volume) -> chonkfs_store::ReadPin {
    vol.shared.meta.store().pin()
}

/// Holds the volume's squeeze lock while `body` runs, as a running pass
/// would (so a pass started inside sees `Busy`).
pub fn while_squeezing<T>(vol: &Volume, body: impl FnOnce() -> T) -> T {
    let _held = vol
        .shared
        .squeeze_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    body()
}

/// Every row of `fs.inode`, `fs.dirent`, `fs.xattr` and `fs.symlink` as
/// `(table, key, value)` bytes: what squeeze must never change (I-COHERENT).
///
/// # Panics
///
/// If the database can't be read.
#[allow(clippy::expect_used)]
pub fn namespace_rows(vol: &Volume) -> Vec<(&'static str, Vec<u8>, Vec<u8>)> {
    let txn = vol.shared.read_txn().expect("read txn");
    let mut out = Vec::new();
    for (name, def) in [
        ("inode", INODE),
        ("dirent", DIRENT),
        ("xattr", XATTR),
        ("symlink", SYMLINK),
    ] {
        let t = txn.open_table(def).expect("table");
        for row in t.iter().expect("iter") {
            let (k, v) = row.expect("row");
            out.push((name, k.value().to_vec(), v.value().to_vec()));
        }
    }
    out
}

/// Sets a callback the volume calls at named points inside race windows
/// (`"lookup"`, `"open"`: after the read, before the reference is counted;
/// `"commit:finish"`: after a commit, before its tickets are marked done;
/// `"squeeze:planned"`: a unit's bytes and rows are read, nothing held;
/// `"squeeze:before-apply"`: before a unit's apply, nothing held).
/// The callback runs on the calling thread, possibly holding the epoch read
/// lock; it may start other operations on other threads.
pub fn set_race_hook(vol: &Volume, hook: impl Fn(&'static str) + Send + Sync + 'static) {
    *vol.shared
        .race_hook
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(hook));
}

/// How many group-commit tickets have been taken so far.
pub fn tickets_taken(vol: &Volume) -> u64 {
    vol.shared
        .tickets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .begin()
}

/// Turns the whole content of regular file `ino` into kind-2 form on the
/// 1 MiB grid: one chunk and one pack per cell, each pack compressed as the
/// policy picks (zstd, or raw if that doesn't shrink it), chunks shared with
/// identical cells already present (I-REF kept), the old mappings released
/// (`release`). Unlike squeeze ([`Volume::squeeze`]) it takes one file
/// whatever its age or current form (already packed data is packed again,
/// and a small file gets a pack of its own), so tests can build exact
/// layouts; it bypasses the epoch lock, so call it on an idle volume, and
/// commit afterwards (`force_commit`). On an image with recovery at a nonzero
/// percentage each new pack gets its row and parity, as a squeezed one does,
/// so a later squeeze has nothing to backfill.
///
/// # Panics
///
/// If the volume isn't packed, or any database or store call fails.
pub fn pack_file(vol: &Volume, ino: u64) {
    pack_file_as(vol, ino, None);
}

/// Like [`pack_file`], with every pack made by `codec` instead of the policy's
/// choice (raw is the fast one for tests that only need the structure).
///
/// # Panics
///
/// As [`pack_file`], and if `codec` isn't a built-in codec.
#[allow(clippy::expect_used)]
pub fn pack_file_as(vol: &Volume, ino: u64, codec: Option<CodecId>) {
    assert!(vol.shared.packed, "pack_file needs a packed image");
    let size = stored_inode(vol, ino).expect("inode exists").size;
    let mut data = Vec::new();
    while (data.len() as u64) < size {
        let part = vol
            .shared
            .read(Ino(ino), data.len() as u64, MAX_IO as u32)
            .expect("read the file");
        assert!(!part.is_empty(), "short read of inode {ino}");
        data.extend(part);
    }
    let registry = CodecRegistry::builtin();
    let store = vol.shared.meta.store();
    let txn = vol.shared.meta.begin_write().expect("write txn");
    let mut freed = Vec::new();
    {
        let mut t = Tables::open(&txn, true, vol.shared.recovery).expect("tables");
        let dropped = crate::data::drain_mappings(&mut t.extmap, ino, 0, size)
            .expect("drop the old mappings");
        for m in &dropped {
            release(&mut t, m, &mut freed).expect("release an old mapping");
        }
        let PackedTables {
            chunk,
            pack,
            recovery,
        } = t.packed.as_mut().expect("packed tables");
        let percent = vol.shared.recovery_percent;
        let (extmap, sup) = (&mut t.extmap, &mut t.sup);
        let mut next = sup
            .get(NEXT_PACK_KEY)
            .expect("get next_pack")
            .map_or(FIRST_PACK_ID, |v| v.value());
        for (cell, raw) in data.chunks(MAX_PACK_RAW_LEN as usize).enumerate() {
            let id = ChunkId::of(raw);
            let existing = chunk
                .get(id.0.as_slice())
                .expect("get chunk")
                .map(|v| ChunkRecord::decode(v.value()).expect("chunk record"));
            let record = match existing {
                Some(mut rec) => {
                    rec.refcount += 1;
                    rec
                }
                None => {
                    let class = detect(raw);
                    let (codec, stored) = match codec {
                        Some(id) => {
                            let c = registry.get(id).expect("built-in codec");
                            (
                                id,
                                c.compress(raw, Level::Balanced, class).expect("compress"),
                            )
                        }
                        None => {
                            let e = chonkfs_codec::encode(&registry, raw, class, Level::Balanced)
                                .expect("encode");
                            (e.codec, e.bytes)
                        }
                    };
                    let rec = PackRecord {
                        extent: store.write_extent(&stored).expect("write the pack"),
                        codec,
                        transform: TransformId::NONE,
                        raw_len: raw.len() as u32,
                        live_bytes: raw.len() as u32,
                    };
                    pack.insert(pack_key(next).as_slice(), rec.encode().as_slice())
                        .expect("insert pack");
                    if percent > 0 {
                        let row = recovery_row_of(store, &rec.extent, &stored, percent);
                        recovery
                            .as_mut()
                            .expect("recovery table")
                            .insert(pack_key(next).as_slice(), row.encode().as_slice())
                            .expect("insert recovery row");
                    }
                    next += 1;
                    ChunkRecord {
                        pack: next - 1,
                        skip: 0,
                        len: raw.len() as u32,
                        refcount: 1,
                    }
                }
            };
            chunk
                .insert(id.0.as_slice(), record.encode().as_slice())
                .expect("insert chunk");
            let mapping = Mapping::Chunk(ChunkMapping {
                chunk: id,
                skip: 0,
                logical_len: raw.len() as u32,
            });
            let offset = (cell as u64) * u64::from(MAX_PACK_RAW_LEN);
            extmap
                .insert(
                    extmap_key(ino, offset).as_slice(),
                    mapping.encode().as_slice(),
                )
                .expect("insert mapping");
        }
        sup.insert(NEXT_PACK_KEY, next).expect("set next_pack");
    }
    txn.commit().expect("commit");
    vol.shared.free_extents(&freed);
}

/// Every `fs.pack` row as `(pack id, record)`, in id order.
///
/// # Panics
///
/// If the database can't be read or a row doesn't decode.
#[allow(clippy::expect_used)]
pub fn pack_rows(vol: &Volume) -> Vec<(u64, PackRecord)> {
    let txn = vol.shared.read_txn().expect("read txn");
    let t = txn.open_table(PACK).expect("pack table");
    t.iter()
        .expect("iter")
        .map(|row| {
            let (k, v) = row.expect("row");
            (
                decode_pack_key(k.value()).expect("key"),
                PackRecord::decode(v.value()).expect("pack record"),
            )
        })
        .collect()
}

/// Every `fs.chunk` row as `(chunk id, record)`, in key order.
///
/// # Panics
///
/// If the database can't be read or a row doesn't decode.
#[allow(clippy::expect_used)]
pub fn chunk_rows(vol: &Volume) -> Vec<(ChunkId, ChunkRecord)> {
    let txn = vol.shared.read_txn().expect("read txn");
    let t = txn.open_table(CHUNK).expect("chunk table");
    t.iter()
        .expect("iter")
        .map(|row| {
            let (k, v) = row.expect("row");
            (
                decode_chunk_key(k.value()).expect("key"),
                ChunkRecord::decode(v.value()).expect("chunk record"),
            )
        })
        .collect()
}

/// I-REF recounted on the volume's current rows (committed transactions,
/// whether or not the store has committed them yet): every chunk's refcount
/// equals the kind-2 rows naming it, every pack's `live_bytes` the sum of its
/// chunks' lengths, and no pack is without chunks. One line per mismatch.
///
/// # Panics
///
/// If the database can't be read or a row doesn't decode.
#[allow(clippy::expect_used)]
pub fn ref_problems(vol: &Volume) -> Vec<String> {
    use std::collections::BTreeMap;
    let txn = vol.shared.read_txn().expect("read txn");
    let extmap = txn.open_table(EXTMAP).expect("extmap table");
    let mut refs: BTreeMap<ChunkId, u64> = BTreeMap::new();
    for row in extmap.iter().expect("iter") {
        let (_, v) = row.expect("row");
        if let Mapping::Chunk(c) = Mapping::decode(v.value()).expect("mapping") {
            *refs.entry(c.chunk).or_default() += 1;
        }
    }
    let mut problems = Vec::new();
    let mut live: BTreeMap<u64, u64> = BTreeMap::new();
    for (id, rec) in chunk_rows(vol) {
        let named = refs.remove(&id).unwrap_or(0);
        if named != rec.refcount {
            problems.push(format!(
                "chunk {id:?}: refcount {} but {named} rows",
                rec.refcount
            ));
        }
        *live.entry(rec.pack).or_default() += u64::from(rec.len);
    }
    for (id, named) in refs {
        problems.push(format!("{named} rows name missing chunk {id:?}"));
    }
    for (id, rec) in pack_rows(vol) {
        let held = live.remove(&id).unwrap_or(0);
        if held != u64::from(rec.live_bytes) {
            problems.push(format!(
                "pack {id}: live_bytes {} but its chunks hold {held}",
                rec.live_bytes
            ));
        }
    }
    for (id, _) in live {
        problems.push(format!("chunks name missing pack {id}"));
    }
    problems
}

/// The `next_pack` row of `fs.super`, if there is one.
///
/// # Panics
///
/// If the database can't be read.
#[allow(clippy::expect_used)]
pub fn next_pack(vol: &Volume) -> Option<u64> {
    let txn = vol.shared.read_txn().expect("read txn");
    let t = txn.open_table(SUPER).expect("super table");
    t.get(NEXT_PACK_KEY).expect("get").map(|v| v.value())
}

/// Queues `extent` for freeing with no check: the double free in the pending
/// list an image can arrive with, which `Store::free` no longer makes.
///
/// # Panics
///
/// On a read-only or failed store.
#[allow(clippy::expect_used)]
pub fn free_unchecked(vol: &Volume, extent: &ExtentRef) {
    vol.shared
        .meta
        .store()
        .free_unchecked(extent)
        .expect("queue free");
}

/// Writes `bytes` to a new extent of the store, as a crafted pack's body; it
/// becomes durable with the next commit and counts as a leak until some row
/// names it.
///
/// # Panics
///
/// If the store write fails.
#[allow(clippy::expect_used)]
pub fn write_extent(vol: &Volume, bytes: &[u8]) -> ExtentRef {
    vol.shared
        .meta
        .store()
        .write_extent(bytes)
        .expect("write extent")
}

/// A new empty file in the root; its inode.
///
/// # Panics
///
/// If the file can't be created.
#[allow(clippy::expect_used)]
pub fn crafted_file(vol: &Volume, name: &str) -> u64 {
    let ctx = Ctx {
        uid: OWNER.uid,
        gid: OWNER.gid,
        pid: 0,
    };
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let (entry, fh) = vol
        .create(&ctx, Ino::ROOT, name.as_bytes(), 0o644, flags, true)
        .expect("create");
    vol.release(entry.attr.ino, fh);
    vol.forget(entry.attr.ino, 1);
    entry.attr.ino.0
}

/// `len` bytes that don't compress, the same for the same `seed`.
fn incompressible(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed
        .wrapping_mul(2)
        .wrapping_add(1)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// S7's image: a chain of cells, each of which a pass can read only after it
/// has stored the cell before. `check` lists these rows; a real writer never
/// names a chunk that doesn't exist.
///
/// Cell `i` is a file of 1 MiB: 16 bytes of its own in a raw row, and rows
/// naming chunks: one byte of the chunk cell `i - 1` becomes, and two chunks
/// that stay. A chunk's id is the hash of bytes the image's author chose, so
/// those rows can be written in advance; the first cell names a real 1 MiB
/// pack. Between the cells sits a small file holding the bytes of one of the
/// stable chunks, which the pass finds among the chunks queued units release:
/// it applies everything queued first, so the cell before is there when the
/// next is read.
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
#[allow(clippy::expect_used)]
pub fn credit_chain(cells: u64) -> Fixture {
    const CELL: usize = MAX_PACK_RAW_LEN as usize;
    let direct = |vol, bytes: &[u8]| {
        Mapping::Direct(ExtentMapping {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            logical_len: u32::try_from(bytes.len()).expect("a short row"),
            extent: write_extent(vol, bytes),
        })
    };
    let chunk = |chunk, len: usize| {
        Mapping::Chunk(ChunkMapping {
            chunk,
            skip: 0,
            logical_len: u32::try_from(len).expect("a short row"),
        })
    };
    let f = fixture(false);
    let v = &f.vol;
    let (base, first, stable) = (
        incompressible(5, CELL),
        incompressible(6, CELL),
        incompressible(7, 16),
    );
    for (name, bytes) in [("base", &base), ("first", &first), ("stable", &stable)] {
        let ino = crafted_file(v, name);
        for (i, part) in bytes.chunks(crate::MAX_IO).enumerate() {
            let at = (i * crate::MAX_IO) as u64;
            v.write(Ino(ino), None, at, part).expect("write");
        }
    }
    v.commit_now().expect("commit");
    v.squeeze(&SqueezeOptions {
        level: Some(Level::None),
        ..SqueezeOptions::default()
    })
    .expect("squeeze");
    let (base_id, stable_id) = (ChunkId::of(&base), ChunkId::of(&stable));
    for (id, rec) in chunk_rows(v) {
        if id == base_id || id == stable_id {
            let refcount = rec.refcount + cells + 1;
            put_chunk_row(v, &id, &ChunkRecord { refcount, ..rec });
        }
    }
    let (mut before, mut before_first) = (ChunkId::of(&first), first[0]);
    let rest = CELL - 17 - stable.len();
    for i in 1..=cells {
        let own = incompressible(1000 + i, 16);
        let ino = crafted_file(v, &format!("cell{i:07}"));
        put_mapping_row(v, ino, 0, &direct(v, &own));
        put_mapping_row(v, ino, 16, &chunk(before, 1));
        put_mapping_row(v, ino, 17, &chunk(stable_id, stable.len()));
        let at = 17 + stable.len() as u64;
        put_mapping_row(v, ino, at, &chunk(base_id, rest));
        edit_inode(v, ino, |r| r.size = CELL as u64);
        let mut bytes = own;
        bytes.push(before_first);
        bytes.extend_from_slice(&stable);
        bytes.extend_from_slice(&base[..rest]);
        (before, before_first) = (ChunkId::of(&bytes), bytes[0]);

        let settle = crafted_file(v, &format!("settle{i:07}"));
        put_mapping_row(v, settle, 0, &direct(v, &stable));
        edit_inode(v, settle, |r| r.size = stable.len() as u64);
    }
    force_commit(v);
    f
}

/// How a link of [`reversed_chains`] names what it spends.
#[derive(Clone, Copy, Debug)]
pub enum ChainLink {
    /// One byte of the chunk the link before becomes, as in [`credit_chain`].
    /// The link before goes when this one moves.
    Chunk,
    /// S8: a chunk row planted in advance, whatever its id, one byte short of
    /// the pack the link before will get. `next_pack` is in the image, so that
    /// id is known. The row reads once that pack exists, its death credits all
    /// but one block, and the byte left keeps the pack there for good.
    Planted,
}

/// `chains` chains of `links` cells of 1 MiB, each cell a raw row of its own,
/// one row spending the link before and rows of two chunks that stay. The files
/// are laid out in reverse link order, so a pass scans a link before the one it
/// needs, finds it damaged and remembers nothing, and the next pass reads it
/// with the pack it needs older than the pass: one link per chain per pass.
///
/// # Panics
///
/// On any setup failure; this is test scaffolding.
#[allow(clippy::expect_used)]
pub fn reversed_chains(links: u64, chains: u64, link: ChainLink) -> Fixture {
    const CELL: usize = MAX_PACK_RAW_LEN as usize;
    let direct = |vol, bytes: &[u8]| {
        Mapping::Direct(ExtentMapping {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            logical_len: u32::try_from(bytes.len()).expect("a short row"),
            extent: write_extent(vol, bytes),
        })
    };
    let chunk = |chunk, len: usize| {
        Mapping::Chunk(ChunkMapping {
            chunk,
            skip: 0,
            logical_len: u32::try_from(len).expect("a short row"),
        })
    };
    let f = fixture(false);
    let v = &f.vol;
    let (base, stable) = (incompressible(5, CELL), incompressible(7, 16));
    let firsts: Vec<_> = (0..chains)
        .map(|k| incompressible(6000 + k, CELL))
        .collect();
    let seeds = [&base, &stable].into_iter().chain(&firsts);
    for (n, bytes) in seeds.enumerate() {
        let ino = crafted_file(v, &format!("seed{n}"));
        for (i, part) in bytes.chunks(crate::MAX_IO).enumerate() {
            let at = (i * crate::MAX_IO) as u64;
            v.write(Ino(ino), None, at, part).expect("write");
        }
    }
    v.commit_now().expect("commit");
    v.squeeze(&SqueezeOptions {
        level: Some(Level::None),
        ..SqueezeOptions::default()
    })
    .expect("squeeze");
    let (base_id, stable_id) = (ChunkId::of(&base), ChunkId::of(&stable));
    let rows = chunk_rows(v);
    for (id, rec) in &rows {
        if *id == base_id || *id == stable_id {
            let refcount = rec.refcount + (links + 1) * chains;
            put_chunk_row(v, id, &ChunkRecord { refcount, ..*rec });
        }
    }
    let next = next_pack(v).expect("a pack");
    let pack_of = |first: &[u8]| {
        let id = ChunkId::of(first);
        rows.iter()
            .find(|r| r.0 == id)
            .expect("a first cell")
            .1
            .pack
    };
    let rest = CELL - 17 - stable.len();
    // Every link's rows first: the bytes of one decide the id the next names.
    let mut cells = Vec::new();
    for (k, first) in (0u64..).zip(&firsts) {
        let (mut before, mut before_first) = (ChunkId::of(first), first[0]);
        for i in 1..=links {
            let own = incompressible(100_000 * (k + 1) + i, 16);
            let spends = match link {
                ChainLink::Chunk => before,
                ChainLink::Planted => {
                    let id = ChunkId::of(format!("planted {i} {k}").as_bytes());
                    // Each pass writes one pack per chain, in chain order.
                    let pack = match i {
                        1 => pack_of(first),
                        _ => next + (i - 2) * chains + k,
                    };
                    let len = u32::try_from(CELL - 1).expect("a cell");
                    put_chunk_row(
                        v,
                        &id,
                        &ChunkRecord {
                            pack,
                            skip: 0,
                            len,
                            refcount: 1,
                        },
                    );
                    id
                }
            };
            cells.push((i, k, own.clone(), spends));
            let mut bytes = own;
            bytes.push(before_first);
            bytes.extend_from_slice(&stable);
            bytes.extend_from_slice(&base[..rest]);
            (before, before_first) = (ChunkId::of(&bytes), bytes[0]);
        }
    }
    cells.sort_by_key(|&(i, k, ..)| (std::cmp::Reverse(i), k));
    for (i, k, own, spends) in cells {
        let ino = crafted_file(v, &format!("cell{i:07}-{k}"));
        put_mapping_row(v, ino, 0, &direct(v, &own));
        put_mapping_row(v, ino, 16, &chunk(spends, 1));
        put_mapping_row(v, ino, 17, &chunk(stable_id, stable.len()));
        let at = 17 + stable.len() as u64;
        put_mapping_row(v, ino, at, &chunk(base_id, rest));
        edit_inode(v, ino, |r| r.size = CELL as u64);
    }
    force_commit(v);
    f
}

/// How many squeeze units and how many packs the volume remembers leaving
/// alone.
///
/// # Panics
///
/// If a pass panicked while holding one of them.
#[allow(clippy::expect_used)]
pub fn left_alone_memos(vol: &Volume) -> (usize, usize) {
    let s = &vol.shared;
    let units = s.units_left_alone.lock().expect("units").len();
    let packs = s.repack_left_alone.lock().expect("packs").len();
    (units, packs)
}

/// Writes the raw `fs.pack` row `id` → `rec`, bypassing every check (to plant
/// a pack that is out of range, say).
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn put_pack_row(vol: &Volume, id: u64, rec: &PackRecord) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(PACK).expect("pack table");
        t.insert(pack_key(id).as_slice(), rec.encode().as_slice())
            .expect("insert");
    }
    txn.commit().expect("commit");
}

/// Every `fs.recovery` row as `(pack id, record)`, in id order; none if the
/// table doesn't exist.
///
/// # Panics
///
/// If the database can't be read or a row doesn't decode.
#[allow(clippy::expect_used)]
pub fn recovery_rows(vol: &Volume) -> Vec<(u64, RecoveryRecord)> {
    let txn = vol.shared.read_txn().expect("read txn");
    let Some(t) = open_optional(&txn, RECOVERY).expect("recovery table") else {
        return Vec::new();
    };
    t.iter()
        .expect("iter")
        .map(|row| {
            let (k, v) = row.expect("row");
            (
                decode_pack_key(k.value()).expect("key"),
                RecoveryRecord::decode(v.value()).expect("recovery record"),
            )
        })
        .collect()
}

/// Whether the image has an `fs.recovery` table at all.
///
/// # Panics
///
/// If the database can't be read.
#[allow(clippy::expect_used)]
pub fn has_recovery_table(vol: &Volume) -> bool {
    let txn = vol.shared.read_txn().expect("read txn");
    open_optional(&txn, RECOVERY)
        .expect("recovery table")
        .is_some()
}

/// Builds the recovery row a squeezed pack would have: reads pack `id`'s
/// stored bytes, makes `m` parity shards, writes them as an extent and returns
/// the row. Writes no row; pair it with [`put_recovery_row`].
///
/// # Panics
///
/// If the pack doesn't exist or can't be read, or `m` is out of range.
#[allow(clippy::expect_used)]
pub fn recovery_row_for(vol: &Volume, id: u64, m: u16) -> RecoveryRecord {
    let pack = pack_rows(vol)
        .into_iter()
        .find(|(k, _)| *k == id)
        .expect("the pack exists")
        .1;
    let store = vol.shared.meta.store();
    let stored = store.read_extent(&pack.extent).expect("read the pack");
    recovery_row_with(store, &pack.extent, &stored, m)
}

/// The row of a pack with `stored` bytes at `percent`, its parity written.
fn recovery_row_of(store: &Store, pack: &ExtentRef, stored: &[u8], percent: u8) -> RecoveryRecord {
    let m = chonkfs_format::parity_shards(chonkfs_format::data_shards(pack.len), percent);
    recovery_row_with(store, pack, stored, m)
}

/// The row of a pack with `stored` bytes and `m` parity shards, its parity
/// written.
#[allow(clippy::expect_used)]
fn recovery_row_with(store: &Store, pack: &ExtentRef, stored: &[u8], m: u16) -> RecoveryRecord {
    let protection = chonkfs_codec::recovery::encode(stored, m).expect("encode");
    RecoveryRecord {
        data: chonkfs_format::data_shards(pack.len),
        parity_shards: m,
        pack_checksum: pack.checksum,
        parity: store
            .write_extent(&protection.parity)
            .expect("write the parity"),
        hashes: protection.hashes,
    }
}

/// Writes the raw `fs.recovery` row `id` → `rec`, bypassing every check
/// (creating the table if the image has none yet).
///
/// # Panics
///
/// If the database can't be written.
pub fn put_recovery_row(vol: &Volume, id: u64, rec: &RecoveryRecord) {
    put_recovery_bytes(vol, pack_key(id).as_slice(), &rec.encode());
}

/// Writes the raw `fs.recovery` row `key` → `value`, which need not be a
/// valid key or row.
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn put_recovery_bytes(vol: &Volume, key: &[u8], value: &[u8]) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(RECOVERY).expect("recovery table");
        t.insert(key, value).expect("insert");
    }
    txn.commit().expect("commit");
}

/// Deletes the `fs.recovery` row of pack `id`.
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn remove_recovery_row(vol: &Volume, id: u64) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(RECOVERY).expect("recovery table");
        t.remove(pack_key(id).as_slice()).expect("remove");
    }
    txn.commit().expect("commit");
}

/// Writes the raw `fs.chunk` row `id` → `rec`, bypassing every check.
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn put_chunk_row(vol: &Volume, id: &ChunkId, rec: &ChunkRecord) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(CHUNK).expect("chunk table");
        t.insert(id.0.as_slice(), rec.encode().as_slice())
            .expect("insert");
    }
    txn.commit().expect("commit");
}

/// Writes the mapping row `(ino, offset)`, bypassing every check.
///
/// # Panics
///
/// If the database can't be written.
pub fn put_mapping_row(vol: &Volume, ino: u64, offset: u64, m: &Mapping) {
    set_extmap_row(vol, ino, offset, &m.encode());
}

/// Deletes the `fs.chunk` row `id`.
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn remove_chunk_row(vol: &Volume, id: &ChunkId) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(CHUNK).expect("chunk table");
        t.remove(id.0.as_slice()).expect("remove");
    }
    txn.commit().expect("commit");
}

/// Deletes the `fs.pack` row `id`.
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn remove_pack_row(vol: &Volume, id: u64) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(PACK).expect("pack table");
        t.remove(pack_key(id).as_slice()).expect("remove");
    }
    txn.commit().expect("commit");
}

/// Sets the `next_pack` row of `fs.super`, or removes it with `None`.
///
/// # Panics
///
/// If the database can't be written.
#[allow(clippy::expect_used)]
pub fn set_next_pack(vol: &Volume, next: Option<u64>) {
    let txn = vol.shared.meta.begin_write().expect("write txn");
    {
        let mut t = txn.open_table(SUPER).expect("super table");
        match next {
            Some(n) => t.insert(NEXT_PACK_KEY, n).map(|_| ()),
            None => t.remove(NEXT_PACK_KEY).map(|_| ()),
        }
        .expect("edit");
    }
    txn.commit().expect("commit");
}

/// What the decoded-pack cache has done so far: hits, misses, bytes handed to
/// decoders, and what it holds.
pub fn pack_cache_stats(vol: &Volume) -> PackCacheStats {
    vol.shared.cache.stats()
}

/// Where the space of a committed image goes (see [`image_space`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSpace {
    /// End of the extent area (the file is this plus the tail header).
    pub data_end: u64,
    /// Blocks of live file data: kind-1 extents, pack extents and parity.
    pub data: u64,
    /// Blocks of live metadata: both copies of every metadata block, of the
    /// page table and of the allocator state.
    pub metadata: u64,
    /// Roots kept for rollback, the newest included.
    pub roots: usize,
}

impl ImageSpace {
    /// Bytes of the extent area that hold nothing live (free gaps, space
    /// waiting for the ring).
    pub fn slack(&self) -> u64 {
        (self.data_end - chonkfs_format::DATA_START).saturating_sub(self.data + self.metadata)
    }
}

/// Measures a committed image: its extent area against the blocks its
/// newest root keeps live.
///
/// # Panics
///
/// If the image doesn't open or a row doesn't decode.
#[allow(clippy::expect_used)]
pub fn image_space(image: Vec<u8>) -> ImageSpace {
    let blocks = |len: u32| u64::from(len).div_ceil(4096) * 4096;
    let (store, _) = Store::open(
        SimDisk::from_image(image),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .expect("open store");
    let header = store.header().expect("header");
    let root = *header.current_root().expect("a root");
    let mirrored =
        |m: &chonkfs_format::MirrorRef| m.copies.iter().map(|c| blocks(c.len)).sum::<u64>();
    let data_end = store.data_end().expect("data end");
    let meta = Meta::open(Arc::new(store)).expect("open meta");
    // Where the metadata lives comes from `Meta`, whose loader checked the
    // page table (C-META-DECODE), not from a second parser here.
    let metadata = std::iter::once(root.alloc)
        .chain(meta.page_table().expect("page table"))
        .chain(meta.block_mirrors().expect("blocks").into_iter().flatten())
        .map(|m| mirrored(&m))
        .sum::<u64>();
    // No read pin: `meta` is owned here and nothing writes beside it.
    let txn = meta.db().expect("meta").begin_read().expect("read txn");
    let mut data = 0;
    for row in txn
        .open_table(EXTMAP)
        .expect("extmap")
        .iter()
        .expect("iter")
    {
        let (_, v) = row.expect("row");
        if let Mapping::Direct(d) = Mapping::decode(v.value()).expect("mapping") {
            data += blocks(d.extent.len);
        }
    }
    if let Ok(t) = txn.open_table(PACK) {
        for row in t.iter().expect("iter") {
            let (_, v) = row.expect("row");
            data += blocks(PackRecord::decode(v.value()).expect("pack").extent.len);
        }
    }
    if let Ok(t) = txn.open_table(RECOVERY) {
        for row in t.iter().expect("iter") {
            let (_, v) = row.expect("row");
            data += blocks(RecoveryRecord::decode(v.value()).expect("row").parity.len);
        }
    }
    ImageSpace {
        data_end,
        data,
        metadata,
        roots: header.roots.len(),
    }
}

/// What a pack record's stored extent bytes decode to: the id checks and the
/// transform/codec half of the load path, with the extent read left out, so a
/// fuzzer can feed arbitrary `stored` bytes to exactly the code that reads
/// untrusted packs.
///
/// # Errors
///
/// What the load path reports for the same record and bytes.
pub fn decode_pack_stored(rec: &PackRecord, stored: &[u8]) -> CoreResult<Vec<u8>> {
    let pipeline = Pipeline::builtin();
    pipeline.check_pack_ids(rec)?;
    pipeline.decode_stored(rec, stored)
}
