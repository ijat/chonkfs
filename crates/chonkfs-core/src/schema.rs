//! The file-system tables as redb sees them, and typed readers over them.
//!
//! Writers hold a [`Tables`] (every table of one write transaction), readers a
//! [`View`] (every table of one read snapshot). Lookups that both need are free
//! functions generic over redb's `ReadableTable`, so a read-only call and a
//! mutation run the same code.

use std::ops::Bound;

use chonkfs_format::{
    CHUNK_TABLE, ChunkId, ChunkRecord, DIRENT_TABLE, DirentRecord, EXTMAP_TABLE, INODE_TABLE,
    InodeRange, InodeRecord, ORPHAN_TABLE, PACK_TABLE, PackRecord, RECOVERY_TABLE, RecoveryRecord,
    SUPER_TABLE, SYMLINK_TABLE, XATTR_TABLE, decode_inode_key, inode_key, inode_range, pack_key,
};
use chonkfs_vfs::VfsError;
use redb::{
    ReadOnlyTable, ReadTransaction, ReadableTable, Table, TableDefinition, TableError,
    WriteTransaction,
};

use crate::checked::{Checked, KeyOrder};
use crate::error::{CoreError, Result, vfs};

pub(crate) const SUPER: TableDefinition<&str, u64> = TableDefinition::new(SUPER_TABLE);
pub(crate) const INODE: TableDefinition<&[u8], &[u8]> = TableDefinition::new(INODE_TABLE);
pub(crate) const DIRENT: TableDefinition<&[u8], &[u8]> = TableDefinition::new(DIRENT_TABLE);
pub(crate) const EXTMAP: TableDefinition<&[u8], &[u8]> = TableDefinition::new(EXTMAP_TABLE);
pub(crate) const XATTR: TableDefinition<&[u8], &[u8]> = TableDefinition::new(XATTR_TABLE);
pub(crate) const SYMLINK: TableDefinition<&[u8], &[u8]> = TableDefinition::new(SYMLINK_TABLE);
pub(crate) const ORPHAN: TableDefinition<&[u8], &[u8]> = TableDefinition::new(ORPHAN_TABLE);
/// Exists only on images with the `packed` feature.
pub(crate) const CHUNK: TableDefinition<&[u8], &[u8]> = TableDefinition::new(CHUNK_TABLE);
/// Exists only on images with the `packed` feature.
pub(crate) const PACK: TableDefinition<&[u8], &[u8]> = TableDefinition::new(PACK_TABLE);
/// Exists only on images with the `packed` and `recovery` features.
pub(crate) const RECOVERY: TableDefinition<&[u8], &[u8]> = TableDefinition::new(RECOVERY_TABLE);

/// The tables whose rows name no extent, so a conversion copies them as they
/// are. With [`EXTMAP`], [`PACK`], [`RECOVERY`] and [`SUPER`] these are all
/// tables of the file system; a new one must be added here or be converted.
pub(crate) const EXTENTLESS: [TableDefinition<&[u8], &[u8]>; 6] =
    [INODE, DIRENT, XATTR, SYMLINK, ORPHAN, CHUNK];

/// A table with byte keys and byte values (all but `fs.super`).
pub(crate) trait Rows: ReadableTable<&'static [u8], &'static [u8]> {}
impl<T: ReadableTable<&'static [u8], &'static [u8]>> Rows for T {}

type Bytes = &'static [u8];

/// Every file-system table of one write transaction.
pub(crate) struct Tables<'t> {
    pub sup: Table<'t, &'static str, u64>,
    pub inode: Table<'t, Bytes, Bytes>,
    pub dirent: Table<'t, Bytes, Bytes>,
    pub extmap: Table<'t, Bytes, Bytes>,
    pub xattr: Table<'t, Bytes, Bytes>,
    pub symlink: Table<'t, Bytes, Bytes>,
    pub orphan: Table<'t, Bytes, Bytes>,
    /// `fs.chunk` and `fs.pack`; `None` on an image without the `packed`
    /// feature.
    pub packed: Option<PackedTables<'t>>,
}

/// The tables of the `packed` feature in one write transaction.
pub(crate) struct PackedTables<'t> {
    pub chunk: Table<'t, Bytes, Bytes>,
    pub pack: Table<'t, Bytes, Bytes>,
    /// `fs.recovery`; `None` on an image without the `recovery` feature.
    pub recovery: Option<Table<'t, Bytes, Bytes>>,
}

impl<'t> Tables<'t> {
    /// Opens (creating on first use) all tables. On a `packed` image that
    /// includes `fs.chunk` and `fs.pack`, and with `recovery` as well
    /// `fs.recovery` (an upgraded image gets them with its first write); an
    /// image without the feature never gets them (I-NOUPGRADE). `recovery`
    /// without `packed` opens nothing: the rows describe packs.
    pub fn open(txn: &'t WriteTransaction, packed: bool, recovery: bool) -> Result<Self> {
        let packed = if packed {
            Some(PackedTables {
                chunk: txn.open_table(CHUNK)?,
                pack: txn.open_table(PACK)?,
                recovery: if recovery {
                    Some(txn.open_table(RECOVERY)?)
                } else {
                    None
                },
            })
        } else {
            None
        };
        Ok(Self {
            sup: txn.open_table(SUPER)?,
            inode: txn.open_table(INODE)?,
            dirent: txn.open_table(DIRENT)?,
            extmap: txn.open_table(EXTMAP)?,
            xattr: txn.open_table(XATTR)?,
            symlink: txn.open_table(SYMLINK)?,
            orphan: txn.open_table(ORPHAN)?,
            packed,
        })
    }
}

/// The tables a read-only call needs, from one consistent snapshot.
pub(crate) struct View {
    pub inode: ReadOnlyTable<Bytes, Bytes>,
    pub dirent: ReadOnlyTable<Bytes, Bytes>,
    pub xattr: ReadOnlyTable<Bytes, Bytes>,
    pub symlink: ReadOnlyTable<Bytes, Bytes>,
}

impl View {
    /// Opens the tables of `txn`; they exist in every formatted image.
    pub fn open(txn: &ReadTransaction) -> Result<Self> {
        Ok(Self {
            inode: txn.open_table(INODE)?,
            dirent: txn.open_table(DIRENT)?,
            xattr: txn.open_table(XATTR)?,
            symlink: txn.open_table(SYMLINK)?,
        })
    }
}

/// Opens a table that exists only on `packed` images; `None` if this image
/// doesn't have it (yet), which readers treat as empty.
pub(crate) fn open_optional(
    txn: &ReadTransaction,
    def: TableDefinition<'static, Bytes, Bytes>,
) -> Result<Option<ReadOnlyTable<Bytes, Bytes>>> {
    match txn.open_table(def) {
        Ok(t) => Ok(Some(t)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The chunk with this id; a missing table is an empty one.
pub(crate) fn find_chunk<T: Rows>(t: Option<&T>, id: &ChunkId) -> Result<Option<ChunkRecord>> {
    t.map(|t| t.get(id.0.as_slice()))
        .transpose()?
        .flatten()
        .map(|v| ChunkRecord::decode(v.value()))
        .transpose()
        .map_err(CoreError::from)
}

/// The pack with this id; a missing table is an empty one.
pub(crate) fn find_pack<T: Rows>(t: Option<&T>, id: u64) -> Result<Option<PackRecord>> {
    t.map(|t| t.get(pack_key(id).as_slice()))
        .transpose()?
        .flatten()
        .map(|v| PackRecord::decode(v.value()))
        .transpose()
        .map_err(CoreError::from)
}

/// The recovery row of pack `id`; a missing table is an empty one. A row that
/// doesn't decode is corruption (`Corrupt`): a writer that carried on would
/// free or move a parity extent it can't name.
pub(crate) fn find_recovery<T: Rows>(t: Option<&T>, id: u64) -> Result<Option<RecoveryRecord>> {
    t.map(|t| t.get(pack_key(id).as_slice()))
        .transpose()?
        .flatten()
        .map(|v| decode_recovery(id, v.value()))
        .transpose()
}

/// The `fs.recovery` row of pack `id` from its stored bytes; see
/// [`find_recovery`].
pub(crate) fn decode_recovery(id: u64, row: &[u8]) -> Result<RecoveryRecord> {
    RecoveryRecord::decode(row)
        .map_err(|e| CoreError::Corrupt(format!("fs.recovery row of pack {id}: {e}")))
}

/// The inode, or `None` if there is no such row.
pub(crate) fn find_inode<T: Rows>(t: &T, ino: u64) -> Result<Option<InodeRecord>> {
    t.get(inode_key(ino).as_slice())?
        .map(|v| InodeRecord::decode(v.value()))
        .transpose()
        .map_err(CoreError::from)
}

/// The inode a caller named; `NotFound` if there is none.
pub(crate) fn get_inode<T: Rows>(t: &T, ino: u64) -> Result<InodeRecord> {
    match find_inode(t, ino)? {
        Some(r) => Ok(r),
        None => vfs(VfsError::NotFound),
    }
}

/// The directory entry stored under `key` in `parent`.
pub(crate) fn find_dirent<T: Rows>(
    t: &T,
    parent: u64,
    name_key: &[u8],
) -> Result<Option<DirentRecord>> {
    t.get(chonkfs_format::dirent_key(parent, name_key).as_slice())?
        .map(|v| DirentRecord::decode(v.value()))
        .transpose()
        .map_err(CoreError::from)
}

/// Borrowed bounds for a range scan over `range`.
pub(crate) fn bounds(range: &InodeRange) -> (Bound<&[u8]>, Bound<&[u8]>) {
    (
        Bound::Included(range.start.as_slice()),
        range
            .end
            .as_ref()
            .map_or(Bound::Unbounded, |e| Bound::Excluded(e.as_slice())),
    )
}

/// Whether `ino` has at least one directory entry.
pub(crate) fn has_children<T: Rows>(t: &T, ino: u64) -> Result<bool> {
    let range = inode_range(ino);
    let order = KeyOrder::new(format!("directory {ino}: entry probe"), bounds(&range));
    Ok(Checked::new(t.range::<&[u8]>(bounds(&range))?, order)
        .next()
        .transpose()?
        .is_some())
}

/// The entries of directory `ino` in name-key order. `entries` is the
/// directory's `size`, the number of entries it holds: more rows than that is
/// corruption, reported before the extra row is decoded or kept.
pub(crate) fn list_dir<T: Rows>(t: &T, ino: u64, entries: u64) -> Result<Vec<DirentRecord>> {
    let range = inode_range(ino);
    let order = KeyOrder::new(format!("directory {ino}: listing"), bounds(&range)).capped(entries);
    let mut out = Vec::new();
    for item in Checked::new(t.range::<&[u8]>(bounds(&range))?, order) {
        let (_, v) = item?;
        out.push(DirentRecord::decode(v.value())?);
    }
    Ok(out)
}

/// Every inode in `fs.orphan`, ascending.
pub(crate) fn list_orphans<T: Rows>(t: &T) -> Result<Vec<u64>> {
    let order = KeyOrder::new("fs.orphan scan", (Bound::Unbounded, Bound::Unbounded));
    let mut out = Vec::new();
    for item in Checked::new(t.iter()?, order) {
        let (k, _) = item?;
        out.push(decode_inode_key(k.value())?);
    }
    Ok(out)
}

/// Whether `ino` is listed in `fs.orphan`.
pub(crate) fn is_orphan<T: Rows>(t: &T, ino: u64) -> Result<bool> {
    Ok(t.get(inode_key(ino).as_slice())?.is_some())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_format::{
        CREATE_FEATURES, Checksum, ExtentRef, FeatureSet, INCOMPAT_PACKED, RO_COMPAT_RECOVERY,
        Settings,
    };

    use super::*;
    use crate::testing::{
        Fixture, fixture_configured, fixture_featured, put_recovery_bytes, put_recovery_row,
    };

    fn row() -> RecoveryRecord {
        RecoveryRecord {
            data: 1,
            parity_shards: 1,
            pack_checksum: Checksum([3; 32]),
            parity: ExtentRef {
                slice_id: 0,
                len: 4096,
                offset: 8192,
                checksum: Checksum([4; 32]),
            },
            hashes: vec![[1; 8], [2; 8]],
        }
    }

    fn with_bit() -> Fixture {
        fixture_configured(
            Settings::default(),
            FeatureSet {
                ro_compat: RO_COMPAT_RECOVERY,
                ..CREATE_FEATURES
            },
        )
    }

    /// `find_recovery` on the committed table, `None` if there is no table.
    fn find(f: &Fixture, id: u64) -> Result<Option<RecoveryRecord>> {
        let txn = f.vol.shared.read_txn().unwrap();
        let table = open_optional(&txn, RECOVERY).unwrap();
        find_recovery(table.as_ref(), id)
    }

    #[test]
    fn a_recovery_row_is_found_and_a_missing_one_is_none() {
        let f = with_bit();
        assert_eq!(find(&f, 1).unwrap(), None, "the table starts empty");
        put_recovery_row(&f.vol, 1, &row());
        assert_eq!(find(&f, 1).unwrap(), Some(row()));
        assert_eq!(find(&f, 2).unwrap(), None);
    }

    #[test]
    fn a_recovery_row_that_does_not_decode_is_corrupt() {
        let f = with_bit();
        put_recovery_bytes(&f.vol, &pack_key(1), &[0; 9]);
        assert!(matches!(find(&f, 1), Err(CoreError::Corrupt(_))));
    }

    #[test]
    fn the_table_exists_only_on_images_with_the_bit() {
        assert!(find(&with_bit(), 1).is_ok());
        let txn = with_bit().vol.shared.read_txn().unwrap();
        assert!(
            open_optional(&txn, RECOVERY).unwrap().is_some(),
            "format creates it on an image with the bit"
        );
        for features in [
            FeatureSet::default(),
            FeatureSet {
                incompat: INCOMPAT_PACKED,
                ..FeatureSet::default()
            },
        ] {
            let f = fixture_featured(false, features);
            let txn = f.vol.shared.read_txn().unwrap();
            assert!(open_optional(&txn, RECOVERY).unwrap().is_none());
        }
    }
}
