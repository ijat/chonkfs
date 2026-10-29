//! Which files a pass looks at, and which of their units.
//!
//! Files come in inode order (roughly creation order, so the small files of
//! one directory copied in together land in the same solid pack), a batch per
//! short read transaction. A unit is the whole file for a file of at most
//! [`SMALL_MAX`] bytes, else a 1 MiB grid range; only units holding a kind-1
//! (raw) row are worth squeezing. Everything found here is re-read and
//! re-checked later, so it only has to be a good guess.

use std::ops::Bound;

use chonkfs_format::{
    FileKind, InodeRecord, MIN_CHUNK_MAPPING_SPACING, MIN_MAPPING_SPACING, Mapping, Timestamp,
    decode_inode_key, inode_key, inode_range,
};

use crate::checked::{Checked, KeyOrder};
use crate::data::Mapped;
use crate::error::{CoreError, Result};
use crate::schema::{EXTMAP, INODE, Rows, bounds};
use crate::volume::Shared;

use super::plan::{CELL, SMALL_MAX};

/// Files read per read transaction.
const BATCH: usize = 64;

/// A file worth looking at.
pub(super) struct File {
    pub ino: u64,
    /// Start offsets of the units holding a kind-1 row, ascending; `None` if
    /// a mapping crosses a unit boundary (the file is left alone).
    pub units: Option<Vec<u64>>,
}

/// The scan's position.
pub(super) struct Scan {
    next_ino: Option<u64>,
    batch: std::vec::IntoIter<File>,
}

impl Scan {
    pub fn new() -> Self {
        Self {
            next_ino: Some(0),
            batch: Vec::new().into_iter(),
        }
    }

    /// The next regular file with at least one link and a `ctime` at or
    /// before `cutoff` that has data, in inode order.
    pub fn next(&mut self, shared: &Shared, cutoff: Timestamp) -> Result<Option<File>> {
        loop {
            if let Some(f) = self.batch.next() {
                return Ok(Some(f));
            }
            let Some(from) = self.next_ino else {
                return Ok(None);
            };
            let (files, next) = batch(shared, from, cutoff)?;
            self.batch = files.into_iter();
            self.next_ino = next;
        }
    }
}

/// Up to [`BATCH`] eligible files from inode `from` on, and where to go on.
fn batch(shared: &Shared, from: u64, cutoff: Timestamp) -> Result<(Vec<File>, Option<u64>)> {
    let txn = shared.read_txn()?;
    let inodes = txn.open_table(INODE)?;
    let extmap = txn.open_table(EXTMAP)?;
    let start = inode_key(from);
    let range = (Bound::Included(start.as_slice()), Bound::Unbounded);
    let order = KeyOrder::new(format!("fs.inode scan from inode {from}"), range);
    let mut files = Vec::new();
    // Keys are checked to start at `from` and ascend, so the key a batch
    // resumes at is above `from` and every call advances.
    for item in Checked::new(inodes.range::<&[u8]>(range)?, order) {
        let (k, v) = item?;
        let ino = decode_inode_key(k.value())?;
        if files.len() >= BATCH {
            return Ok((files, Some(ino)));
        }
        let rec = InodeRecord::decode(v.value())?;
        if rec.kind != FileKind::File || rec.nlink == 0 || rec.size == 0 || rec.ctime > cutoff {
            continue;
        }
        let units = units(&extmap, ino, rec.size)?;
        if units.as_ref().is_some_and(Vec::is_empty) {
            continue;
        }
        files.push(File { ino, units });
    }
    Ok((files, None))
}

/// The unit starts of file `ino` (of `size` bytes) that hold a kind-1 row, or
/// `None` if some row crosses a unit boundary. One pass over the file's rows.
///
/// The rows start inside `[0, size)` and obey the spacing of
/// [`crate::data::mappings_in`]: at most `⌈size / spacing⌉` of them, and of
/// kind 2 at most `⌈size / MIN_CHUNK_MAPPING_SPACING⌉`. A row past `size` or
/// one too many is corruption, refused before the scan reads further.
fn units<T: Rows>(extmap: &T, ino: u64, size: u64) -> Result<Option<Vec<u64>>> {
    let most = size.div_ceil(MIN_MAPPING_SPACING);
    let most_chunks = size.div_ceil(MIN_CHUNK_MAPPING_SPACING);
    let range = inode_range(ino);
    let order = KeyOrder::new(
        format!("inode {ino}: extent map scan of a {size}-byte file"),
        bounds(&range),
    )
    .capped(most);
    let mut chunks = 0u64;
    let mut starts: Vec<u64> = Vec::new();
    for item in Checked::new(extmap.range::<&[u8]>(bounds(&range))?, order) {
        let (k, v) = item?;
        let (start, m): Mapped = (
            chonkfs_format::decode_extmap_key(k.value())?.1,
            Mapping::decode(v.value())?,
        );
        if start >= size {
            return Err(CoreError::Corrupt(format!(
                "inode {ino}: mapping at {start} starts past its size {size}"
            )));
        }
        if matches!(m, Mapping::Chunk(_)) {
            chunks += 1;
            if chunks > most_chunks {
                return Err(CoreError::Corrupt(format!(
                    "inode {ino}: more than {most_chunks} kind-2 mappings in {size} bytes, \
                     closer than {MIN_CHUNK_MAPPING_SPACING} bytes apart"
                )));
            }
        }
        let end = start.saturating_add(u64::from(m.logical_len()));
        let unit = if size <= SMALL_MAX {
            0
        } else {
            let unit = start - start % CELL;
            if end > unit.saturating_add(CELL) {
                return Ok(None);
            }
            unit
        };
        if matches!(m, Mapping::Direct(_)) && starts.last() != Some(&unit) {
            starts.push(unit);
        }
    }
    Ok(Some(starts))
}

/// File bytes still stored raw (kind-1 rows), over the whole volume: what a
/// full pass would read at most, as a progress estimate. One read
/// transaction; only worth it when someone shows progress.
pub(super) fn raw_bytes(shared: &Shared) -> Result<u64> {
    let txn = shared.read_txn()?;
    let extmap = txn.open_table(EXTMAP)?;
    let mut total = 0u64;
    let all = (Bound::<&[u8]>::Unbounded, Bound::Unbounded);
    let order = KeyOrder::new("fs.extmap scan", all);
    for item in Checked::new(extmap.range::<&[u8]>(all)?, order) {
        let (_, v) = item?;
        if let Mapping::Direct(m) = Mapping::decode(v.value())? {
            total = total.saturating_add(u64::from(m.logical_len));
        }
    }
    Ok(total)
}
