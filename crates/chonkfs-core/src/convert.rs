//! Conversion: copies a whole volume into a new image with other keys, or
//! none. This is how a volume becomes encrypted and how it stops being so.
//!
//! The source is only read. Each table is copied row by row into a fresh
//! database, and each stored piece (kind-1 block, pack) is read, verified,
//! taken out of the source's transform and put through the target's. Packs
//! keep their codec bytes; nothing is compressed again. The few fields that
//! say where and how a piece is stored are the only ones that change.
//!
//! What has to hold, as the caller replaces the source with the result:
//! - **Nothing is left out silently.** A table, header record, feature bit or
//!   row encoding this build doesn't know ends the conversion, as does a piece
//!   that can't be read, verified or rebuilt.
//! - **An unfinished target can't pass for a volume.** `fs.super` is copied
//!   last, in the last commit but the closing one, and an image without it has
//!   no file system to open.
//! - **Memory is bounded** by [`BATCH_BYTES`], one piece and redb's page
//!   caches, not by the volume, if `source` was opened with a small cache
//!   ([`Meta::open_with_cache`]). Each commit drops the history before it, so
//!   the pages it replaced are reused.
//!
//! A conversion proves each piece as it reads it, not the volume as a whole
//! (reference counts, reachability): run [`fsck`](crate::fsck()) on the target
//! before relying on it.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::Arc;

use chonkfs_codec::recovery;
use chonkfs_crypt::{NewKeys, sealed_len};
use chonkfs_format::{
    ExtentMapping, ExtentRef, FeatureSet, Header, INCOMPAT_COMPRESSED_META, INCOMPAT_ENCRYPTED,
    INCOMPAT_PACKED, KNOWN_FEATURES, MAX_PACK_STORED_LEN, Mapping, PackRecord, data_shards,
    decode_extmap_key, decode_pack_key,
};
use chonkfs_meta::{Meta, SCHEMA_TABLE, SCHEMA_VERSION, WALK_CACHE_BYTES};
use chonkfs_store::{Backing, Store, StoreError};
use redb::{
    MultimapTableHandle, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, TableDefinition, TableHandle,
};

use crate::checked::{Checked, KeyOrder};
use crate::error::{CoreError, Result};
use crate::fsck::{FsDamage, files_of};
use crate::pipeline::Pipeline;
use crate::progress::{Progress, Unit};
use crate::schema::{
    CHUNK, EXTENTLESS, EXTMAP, PACK, RECOVERY, SUPER, decode_recovery, find_recovery, open_optional,
};
use crate::scrub::ScrubItem;
use crate::squeeze::{Stop, never, recovery_row};

type Bytes = &'static [u8];

/// Bytes of rows written between two commits of the target. What a commit
/// flushes is held in memory until then.
const BATCH_BYTES: u64 = 8 << 20;

/// What a row costs in the database beside its key and value, roughly.
const ROW_OVERHEAD: u64 = 32;

/// The most stored metadata bytes per row byte: pages half full (2), branch
/// and bookkeeping pages (1.6), two copies (2), and sealing a 16 KiB block
/// that doesn't compress into 20 KiB (1.25).
const META_FACTOR: u64 = 8;

/// What an image takes whatever it holds: headers, allocator state, page
/// table, redb's own pages, and what a commit writes before it can free.
const FIXED_BYTES: u64 = 2 << 20;

/// What [`convert`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConvertReport {
    /// Kind-1 mappings (single blocks of file data) copied.
    pub blocks: u64,
    /// Packs copied.
    pub packs: u64,
    /// Packs given recovery data: exactly those that had it.
    pub protected: u64,
    /// Damaged packs rebuilt from their recovery data. The target has them
    /// whole.
    pub healed: u64,
}

/// Creates the image [`convert`] fills from `source`: the volume id, settings,
/// creator version and feature bits stay, but for `encrypted`, which `keys`
/// decide, and the bits it needs. No key slot is taken over.
///
/// # Errors
///
/// As [`Store::create_from`]: a source with header records or feature bits
/// only a newer chonkfs knows, or a `backing` that isn't empty.
pub fn create_target(
    source: &Meta,
    backing: impl Backing + 'static,
    keys: Option<NewKeys>,
) -> Result<Store> {
    let header = source.store().header()?;
    let features = target_features(&header.features, keys.is_some());
    Ok(Store::create_from(backing, &header, features, keys)?)
}

/// The feature bits of a volume with `source`'s, encrypted or not.
fn target_features(source: &FeatureSet, encrypted: bool) -> FeatureSet {
    let needed = INCOMPAT_PACKED | INCOMPAT_COMPRESSED_META | INCOMPAT_ENCRYPTED;
    FeatureSet {
        incompat: if encrypted {
            source.incompat | needed
        } else {
            source.incompat & !INCOMPAT_ENCRYPTED
        },
        ..*source
    }
}

/// Copies the volume `source` into `target`, an image fresh from
/// [`create_target`], and commits it with a single root. `source` is only
/// read; it must be quiescent, and may hold orphans, which are copied too.
///
/// A pack gets recovery data exactly if it had some, computed anew with the
/// same number of parity blocks `m`. The one exception: decrypting can store a
/// pack in one block less, and the format allows no more parity blocks than
/// data blocks (`k`), so `m` becomes the smaller of the old `m` and the new
/// `k`. That is as much protection as the format has for the pack.
///
/// `stop` is asked before every row; once it says so the conversion fails with
/// [`CoreError::Interrupted`]. After any error `target` holds an unfinished
/// copy that has no file system to open: delete it. `progress` gets the phase
/// `"converting"`, in bytes read.
///
/// # Errors
///
/// [`CoreError::DamagedData`] for file data that can't be read, verified or
/// rebuilt, with the files it breaks; [`CoreError::NewerFormat`] or a store
/// error for anything this build doesn't know; [`CoreError::WrongTarget`] for
/// a target that wasn't made for `source`; otherwise what reading the one or
/// writing the other failed with.
pub fn convert(
    source: &Meta,
    target: Arc<Store>,
    progress: Option<&Progress>,
    stop: &(dyn Fn() -> bool + Sync),
) -> Result<ConvertReport> {
    check_target(&source.store().header()?, &target)?;
    // Held for the whole copy: every extent the snapshot names stays put.
    let _pin = source.store().pin();
    let txn = source.db()?.begin_read()?;
    check_tables(source, &txn)?;
    let volume = measure(&txn, stop)?;
    if let Some(p) = progress {
        p.phase("converting", Some(volume.to_read), Unit::Bytes);
    }

    let mut pieces = Pieces {
        source,
        from: Pipeline::for_store(source.store()),
        to: Pipeline::for_store(&target),
        target: target.clone(),
        recovery: open_optional(&txn, RECOVERY)?,
        report: ConvertReport::default(),
    };
    let mut sink = Sink {
        meta: Meta::create_with_cache(target, WALK_CACHE_BYTES)?,
        pending: 0,
        progress,
        stop,
    };
    for def in EXTENTLESS {
        // Every image has all but `fs.chunk`, which the packed feature adds.
        let table = if def.name() == CHUNK.name() {
            open_optional(&txn, def)?
        } else {
            Some(txn.open_table(def)?)
        };
        if let Some(table) = table {
            sink.copy(&table, def, false, |_, v| Ok(Row::plain(v.to_vec())))?;
        }
    }
    sink.copy(&txn.open_table(EXTMAP)?, EXTMAP, false, |k, v| {
        pieces.mapping(k, v)
    })?;
    if let Some(packs) = open_optional(&txn, PACK)? {
        let protected = pieces.recovery.is_some();
        sink.copy(&packs, PACK, protected, |k, v| pieces.pack(k, v))?;
    }
    // A row that names no pack can't be recomputed, and isn't dropped quietly.
    let rows = pieces.recovery.as_ref().map_or(Ok(0), |t| t.len())?;
    if rows != pieces.report.protected {
        return Err(CoreError::Corrupt(format!(
            "fs.recovery has {rows} rows, but {} packs have one",
            pieces.report.protected
        )));
    }
    sink.finish(&txn)?;
    Ok(pieces.report)
}

/// The most bytes the image [`convert`] makes of `source` takes, encrypted or
/// not, also while it is being written. Reads every row and no file data.
pub fn estimate(source: &Meta) -> Result<u64> {
    let txn = source.db()?.begin_read()?;
    check_tables(source, &txn)?;
    Ok(measure(&txn, &never)?.needed)
}

/// Refuses a target that isn't fresh, or isn't `source`'s twin.
fn check_target(source: &Header, target: &Store) -> Result<()> {
    let wrong = |what| Err(CoreError::WrongTarget(what));
    // `create_target` checks these too; a target can be made without it.
    if !KNOWN_FEATURES.contains(&source.features) {
        return Err(CoreError::Store(StoreError::UnknownFeatureBits {
            unknown: source.features.difference(&KNOWN_FEATURES),
        }));
    }
    if !source.unknown_records.is_empty() {
        return Err(CoreError::Store(StoreError::UnknownHeaderRecords));
    }
    if !target.is_writable() {
        return Err(CoreError::Store(StoreError::ReadOnly));
    }
    let new = target.header()?;
    if target.meta_root()?.is_some() {
        return wrong("it already holds a volume");
    }
    if new.image_uuid != source.image_uuid {
        return wrong("another volume id");
    }
    if new.settings != source.settings || new.creator_version != source.creator_version {
        return wrong("other settings");
    }
    if new.features != target_features(&source.features, target.keys().is_some()) {
        return wrong("other feature bits");
    }
    Ok(())
}

/// Refuses a database with a table this build doesn't know, or one the
/// image's feature bits don't allow: its rows would be lost.
fn check_tables(source: &Meta, txn: &ReadTransaction) -> Result<()> {
    let mut found: BTreeSet<String> = txn.list_tables()?.map(|t| t.name().to_owned()).collect();
    if !found.contains(SUPER.name()) {
        return Err(CoreError::NoFileSystem);
    }
    let features = source.store().features()?;
    for (def, allowed) in [
        (CHUNK, features.is_packed()),
        (PACK, features.is_packed()),
        (RECOVERY, features.has_recovery()),
    ] {
        if found.contains(def.name()) && !allowed {
            return Err(CoreError::Corrupt(format!(
                "table {} on an image without its feature",
                def.name()
            )));
        }
    }
    found.remove(SUPER.name());
    for def in EXTENTLESS.iter().chain([&EXTMAP, &PACK, &RECOVERY]) {
        found.remove(def.name());
    }
    // The target's own; its one row must be the one the target gets.
    if found.remove(SCHEMA_TABLE) {
        let schema = txn.open_table(TableDefinition::<&str, u64>::new(SCHEMA_TABLE))?;
        let version = schema.get("version")?.map(|v| v.value());
        if schema.len()? != 1 || version != Some(SCHEMA_VERSION) {
            return Err(CoreError::NewerFormat("another metadata schema".into()));
        }
    }
    found.extend(txn.list_multimap_tables()?.map(|t| t.name().to_owned()));
    match found.first() {
        // Debug: the name comes from the image.
        Some(name) => Err(CoreError::NewerFormat(format!("a table {name:?}"))),
        None => Ok(()),
    }
}

/// A scan of the whole table `def`, checked.
fn scan<'t>(
    table: &'t ReadOnlyTable<Bytes, Bytes>,
    def: TableDefinition<'static, Bytes, Bytes>,
) -> Result<Checked<redb::Range<'t, Bytes, Bytes>>> {
    let order = KeyOrder::new(def.name(), (Bound::Unbounded, Bound::Unbounded));
    Ok(Checked::new(table.iter()?, order))
}

fn len_of(k: &[u8], v: &[u8]) -> u64 {
    (k.len() + v.len()) as u64
}

/// The size of a conversion.
#[derive(Default)]
struct Size {
    /// Bytes [`convert`] reads, as it counts them for its progress.
    to_read: u64,
    /// See [`estimate`].
    needed: u64,
}

fn measure(txn: &ReadTransaction, stop: Stop<'_>) -> Result<Size> {
    // Stored bytes of the source, and what the target needs for them.
    let (mut stored, mut data) = (0u64, 0u64);
    let (mut rows, mut row_bytes, mut parity_rows) = (0u64, 0u64, 0u64);
    // Sealed is the longer form, so this holds for either kind of target.
    let sealed = |len: u32| {
        sealed_len(0, len as usize)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| CoreError::Corrupt(format!("a piece of {len} bytes")))
    };
    for def in EXTENTLESS.into_iter().chain([EXTMAP, PACK, RECOVERY]) {
        let Some(table) = open_optional(txn, def)? else {
            continue;
        };
        for row in scan(&table, def)? {
            if stop() {
                return Err(CoreError::Interrupted);
            }
            let (k, v) = row?;
            let (k, v) = (k.value(), v.value());
            rows += 1;
            row_bytes = row_bytes.saturating_add(len_of(k, v));
            if def.name() == EXTMAP.name() {
                if let Mapping::Direct(m) = Mapping::decode(v)? {
                    stored = stored.saturating_add(u64::from(m.extent.len));
                    data = data.saturating_add(sealed(m.logical_len)?);
                }
            } else if def.name() == PACK.name() {
                let pack = PackRecord::decode(v)?;
                stored = stored.saturating_add(u64::from(pack.extent.len));
                // Exact for a clear pack; a sealed one needs a block less.
                data = data.saturating_add(sealed(pack.extent.len)?);
            } else if def.name() == RECOVERY.name() {
                let parity = decode_recovery(decode_pack_key(k)?, v)?.parity;
                data = data.saturating_add(u64::from(parity.len));
                // One more hash if sealing adds a block to the pack.
                row_bytes = row_bytes.saturating_add(8);
                parity_rows = parity_rows.saturating_add(len_of(k, v) + 8);
            }
        }
    }
    Ok(Size {
        // The recovery rows are recomputed; only the packs' are read for it.
        to_read: stored.saturating_add(row_bytes - parity_rows),
        needed: rows
            .saturating_mul(ROW_OVERHEAD)
            .saturating_add(row_bytes)
            .saturating_mul(META_FACTOR)
            .saturating_add(data)
            .saturating_add(FIXED_BYTES),
    })
}

/// A row for the target.
struct Row {
    value: Vec<u8>,
    /// The pack's `fs.recovery` row.
    recovery: Option<Vec<u8>>,
    /// Stored bytes of file data read for it.
    read: u64,
}

impl Row {
    fn plain(value: Vec<u8>) -> Self {
        Self {
            value,
            recovery: None,
            read: 0,
        }
    }
}

/// Moves stored pieces from the source's transform to the target's.
struct Pieces<'a> {
    source: &'a Meta,
    from: Pipeline,
    to: Pipeline,
    target: Arc<Store>,
    /// The source's recovery rows, if it has the table.
    recovery: Option<ReadOnlyTable<Bytes, Bytes>>,
    report: ConvertReport,
}

impl Pieces<'_> {
    /// An `fs.extmap` row. Only the bytes the mapping covers are carried over;
    /// what a truncation left behind them in the extent is no file's content.
    fn mapping(&mut self, k: &[u8], v: &[u8]) -> Result<Row> {
        let Mapping::Direct(old) = Mapping::decode(v)? else {
            return Ok(Row::plain(v.to_vec()));
        };
        check_row(EXTMAP.name(), &Mapping::Direct(old).encode(), v)?;
        let data = self.from.load(self.source.store(), &old).or_else(|e| {
            let (ino, offset) = decode_extmap_key(k)?;
            let extent = old.extent;
            self.damaged(
                e,
                ScrubItem::Kind1 {
                    ino,
                    offset,
                    extent,
                },
                FsDamage::Kind1 {
                    ino,
                    offset,
                    extent,
                },
            )
        })?;
        let new = self.to.store_block(&self.target, &data)?;
        self.report.blocks += 1;
        Ok(Row {
            read: u64::from(old.extent.len),
            ..Row::plain(
                Mapping::Direct(ExtentMapping {
                    transform: new.transform,
                    extent: new.extent,
                    ..old
                })
                .encode(),
            )
        })
    }

    /// An `fs.pack` row, with the pack's recovery row if it had one.
    fn pack(&mut self, k: &[u8], v: &[u8]) -> Result<Row> {
        let id = decode_pack_key(k)?;
        let old = PackRecord::decode(v)?;
        check_row(PACK.name(), &old.encode(), v)?;
        let row = find_recovery(self.recovery.as_ref(), id)?;
        let (bytes, healed) = self
            .from
            .load_codec_bytes(self.source.store(), &old, row.as_ref())
            .or_else(|e| {
                let extent = old.extent;
                self.damaged(
                    e,
                    ScrubItem::Pack { id, extent },
                    FsDamage::Pack {
                        id,
                        extent,
                        row: row.clone(),
                    },
                )
            })?;
        let writer = self.to.transforms().writer()?;
        let (transform, stored) = (writer.id(), writer.apply(bytes)?);
        if stored.is_empty() || stored.len() > MAX_PACK_STORED_LEN as usize {
            return Err(CoreError::Corrupt(format!(
                "pack {id} would take {} stored bytes",
                stored.len()
            )));
        }
        let extent = self.target.write_extent(&stored)?;
        let recovery = row
            .map(|row| self.protect(&stored, &extent, row.parity_shards))
            .transpose()?;
        self.report.packs += 1;
        self.report.healed += u64::from(healed);
        let new = PackRecord {
            extent,
            transform,
            ..old
        };
        Ok(Row {
            value: new.encode(),
            recovery,
            read: u64::from(old.extent.len),
        })
    }

    /// Writes parity for a pack that had `m` parity blocks; returns its row.
    fn protect(&mut self, stored: &[u8], extent: &ExtentRef, m: u16) -> Result<Vec<u8>> {
        // See `convert`: a pack can have become a block shorter.
        let m = m.min(data_shards(extent.len));
        let protection = recovery::encode(stored, m)?;
        let parity = self.target.write_extent(&protection.parity)?;
        self.report.protected += 1;
        Ok(recovery_row(extent, parity, &protection)?.encode())
    }

    /// `e` as the damage of `item`, with the files it breaks. An id only a
    /// newer chonkfs knows isn't damage and stays what it is.
    fn damaged<T>(&self, e: CoreError, item: ScrubItem, damage: FsDamage) -> Result<T> {
        if matches!(
            e,
            CoreError::UnsupportedCodec(_) | CoreError::UnsupportedTransform(_)
        ) {
            return Err(e);
        }
        let files = files_of(self.source, &[damage])
            .inspect_err(|e| tracing::warn!(error = %e, "naming the files of damaged data"))
            .unwrap_or_default();
        Err(CoreError::DamagedData {
            item,
            files,
            source: Box::new(e),
        })
    }
}

/// Refuses a row that holds more than this build's encoding of it: writing it
/// anew would lose the rest.
fn check_row(table: &str, encoded: &[u8], row: &[u8]) -> Result<()> {
    if encoded == row {
        return Ok(());
    }
    Err(CoreError::NewerFormat(format!(
        "a longer or different row in {table}"
    )))
}

/// The target's database, committed batch by batch.
struct Sink<'a> {
    meta: Meta,
    /// Row bytes written since the last commit.
    pending: u64,
    progress: Option<&'a Progress>,
    stop: Stop<'a>,
}

impl Sink<'_> {
    /// Creates table `def` in the target and fills it with what `each` makes
    /// of the rows of `from`, keys unchanged. `protected` creates
    /// `fs.recovery` too, for the recovery rows `each` returns.
    fn copy(
        &mut self,
        from: &ReadOnlyTable<Bytes, Bytes>,
        def: TableDefinition<'static, Bytes, Bytes>,
        protected: bool,
        mut each: impl FnMut(&[u8], &[u8]) -> Result<Row>,
    ) -> Result<()> {
        let mut rows = scan(from, def)?;
        loop {
            let mut done = true;
            let txn = self.meta.begin_write()?;
            {
                let mut table = txn.open_table(def)?;
                let mut recovery = protected.then(|| txn.open_table(RECOVERY)).transpose()?;
                for row in rows.by_ref() {
                    if (self.stop)() {
                        return Err(CoreError::Interrupted);
                    }
                    let (k, v) = row?;
                    let (k, v) = (k.value(), v.value());
                    let new = each(k, v)?;
                    table.insert(k, new.value.as_slice())?;
                    self.pending += len_of(k, &new.value) + ROW_OVERHEAD;
                    if let (Some(table), Some(value)) = (&mut recovery, &new.recovery) {
                        table.insert(k, value.as_slice())?;
                        self.pending += len_of(k, value) + ROW_OVERHEAD;
                    }
                    if let Some(p) = self.progress {
                        p.add_done(len_of(k, v) + new.read);
                    }
                    if self.pending >= BATCH_BYTES {
                        done = false;
                        break;
                    }
                }
            }
            txn.commit()?;
            if done {
                return Ok(());
            }
            self.commit()?;
        }
    }

    /// Commits what was copied and lets go of what the commit replaced.
    fn commit(&mut self) -> Result<()> {
        self.meta.commit()?;
        self.meta.store().drop_history()?;
        self.pending = 0;
        Ok(())
    }

    /// Copies `fs.super`, which makes the target a volume, and closes the
    /// database, leaving one root.
    fn finish(mut self, source: &ReadTransaction) -> Result<()> {
        let mut order = KeyOrder::new(SUPER.name(), (Bound::Unbounded, Bound::Unbounded));
        let txn = self.meta.begin_write()?;
        {
            let from = source.open_table(SUPER)?;
            let mut to = txn.open_table(SUPER)?;
            for row in from.iter()? {
                if (self.stop)() {
                    return Err(CoreError::Interrupted);
                }
                let (k, v) = row?;
                order.admit(k.value().as_bytes())?;
                to.insert(k.value(), v.value())?;
            }
        }
        txn.commit()?;
        self.commit()?;
        let store = self.meta.close()?;
        store.drop_history()?;
        Ok(())
    }
}
