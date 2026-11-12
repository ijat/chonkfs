//! Whole-volume totals: how much data the volume holds and how big its image
//! is, for `chonkfs status` and the apps.

use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};

use chonkfs_format::{FileKind, InodeRecord};
use redb::ReadableTable;

use crate::checked::{Checked, KeyOrder};
use crate::error::{CoreError, Result};
use crate::schema::View;
use crate::volume::Volume;

/// How many inode rows the scan reads between looks at the stop flag.
const STOP_CHECK_ROWS: u64 = 4096;

/// What a volume holds and what it costs on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeTotals {
    /// The sum of the sizes of the regular files: what the data would take
    /// uncompressed.
    pub logical_bytes: u64,
    /// How many regular files the volume has; a file with two names counts
    /// once.
    pub logical_files: u64,
    /// The image's size on the host (see `Store::image_bytes`).
    pub image_bytes: u64,
}

impl Volume {
    /// Counts the regular files and their bytes in one read transaction, and
    /// reads the image's size.
    ///
    /// The scan walks the inode table once, so each inode counts once whatever
    /// its number of names. Symlinks, directories and special files don't
    /// count, and neither do holes: a sparse file counts its full size, as
    /// `ls -l` does. A file unlinked but still open stays in the table until
    /// the volume purges it, and counts until then, as its data still takes
    /// room in the image.
    ///
    /// Cost: time and memory O(1) in the inode rows beyond one pass over
    /// them; it holds a read snapshot while it runs, so run it on a thread of
    /// its own. It reads `stop` before the first row and every 4096 rows
    /// after it.
    ///
    /// Returns `Ok(None)` if `stop` was set before it finished.
    ///
    /// # Errors
    ///
    /// If a row is damaged or out of key order, or the sizes overflow `u64`
    /// (both [`CoreError::Corrupt`]), or the store can't be read.
    pub fn totals(&self, stop: &AtomicBool) -> Result<Option<VolumeTotals>> {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let txn = self.shared.read_txn()?;
        let view = View::open(&txn)?;
        let order = KeyOrder::new("fs.inode totals scan", (Bound::Unbounded, Bound::Unbounded));
        let mut files = 0u64;
        let mut bytes = 0u64;
        for (n, row) in Checked::new(view.inode.iter()?, order).enumerate() {
            if (n as u64).is_multiple_of(STOP_CHECK_ROWS) && stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let (_, value) = row?;
            let rec = InodeRecord::decode(value.value())?;
            if rec.kind == FileKind::File {
                (files, bytes) = add_file(files, bytes, rec.size)?;
            }
        }
        Ok(Some(VolumeTotals {
            logical_bytes: bytes,
            logical_files: files,
            image_bytes: self.shared.meta.store().image_bytes()?,
        }))
    }
}

/// `files` and `bytes` with one more file of `size` bytes in them; a sum that
/// doesn't fit `u64` can't be a real volume, so it is corruption.
fn add_file(files: u64, bytes: u64, size: u64) -> Result<(u64, u64)> {
    let overflow =
        || CoreError::Corrupt("fs.inode totals scan: the file sizes add up past u64".into());
    Ok((
        files.checked_add(1).ok_or_else(overflow)?,
        bytes.checked_add(size).ok_or_else(overflow)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_that_overflow_u64_are_corruption() {
        let (files, bytes) = add_file(0, 0, u64::MAX - 1).unwrap();
        assert_eq!((files, bytes), (1, u64::MAX - 1));
        assert!(matches!(
            add_file(files, bytes, u64::MAX - 1),
            Err(CoreError::Corrupt(_))
        ));
        assert!(matches!(
            add_file(u64::MAX, 0, 1),
            Err(CoreError::Corrupt(_))
        ));
    }
}
