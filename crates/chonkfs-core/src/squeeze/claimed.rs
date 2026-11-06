//! The rule every pass obeys before it writes: no two rows share a block.
//!
//! What a pass may write is justified by what it gives back: a raw extent as
//! its pack is written, an old pack and its parity as their chunks move. Honest
//! rows name each block once, so an honest pass stays within that. Rows that
//! share blocks (a crafted image) would each be read, each be credited with the
//! same space and each free it: the same few blocks pay for writes without a
//! limit.
//!
//! So a pass claims every extent it could count as freed, before it writes
//! anything, and the first overlap ends it with `Corrupt` (D9), the image as it
//! was. Which rows that takes:
//! - a pass with a unit to squeeze, or relocation with an extent to move, claims
//!   every row of `fs.extmap`, `fs.pack` and `fs.recovery` ([`check_rows`]): a
//!   unit's release can reach a pack and its parity through a kind-2 row, as well
//!   as the raw extents it replaces;
//! - repack and backfill claim the same rows in their own scans, once they have
//!   something to do.
//!
//! Every row, not only those of this pass: what the pass reaches changes with
//! `live_bytes`, `next_pack`, a row that binds, a file's age and the budget, and
//! the rule that needs no argument about those is that no two rows share a
//! block. It also means a budget can't spread aliases over passes. A claim is
//! made on one snapshot, so an honest image can't fail it: a snapshot names each
//! allocated block once, however the extents move and get reused around it.
//!
//! This compares rows with rows. A row over space the allocator holds free is
//! one row, and most frees run no scan: those are refused where they free
//! (`Allocator::free`).

use std::collections::BTreeMap;
use std::ops::Bound;

use chonkfs_format::{BLOCK_SIZE, ExtentRef, Mapping, PackRecord, decode_pack_key};
use redb::{ReadTransaction, ReadableTable};

use crate::checked::{Checked, KeyOrder};
use crate::error::{CoreError, Result};
use crate::schema::{EXTMAP, PACK, RECOVERY, decode_recovery, open_optional};

/// A check for a scan of a whole table.
pub(super) fn whole_table(scan: &str) -> KeyOrder {
    KeyOrder::new(scan, (Bound::Unbounded, Bound::Unbounded))
}

/// `Corrupt` if two rows of `txn` that name space share a block: kind-1
/// mappings, packs and, on an image with the bit (`recovery`), parity.
pub(crate) fn check_rows(txn: &ReadTransaction, recovery: bool) -> Result<()> {
    let mut claimed = ClaimedBlocks::default();
    if let Some(packs) = open_optional(txn, PACK)? {
        for row in Checked::new(packs.iter()?, whole_table("fs.pack scan")) {
            let (_, v) = row?;
            claimed.claim(&PackRecord::decode(v.value())?.extent)?;
        }
    }
    claimed.claim_parity(txn, recovery)?;
    claimed.claim_raw(txn)
}

/// The blocks that the extent rows of a scan name, as disjoint runs of block
/// numbers (start to end). Honest rows never share a block, whatever the
/// sizes: extents are allocated in whole blocks.
///
/// It compares blocks, not bytes or sums of bytes: a row costs its reader a
/// whole block of parity however short its extent is, and what repack writes
/// follows the raw bytes behind the extent, which no sum of stored lengths sees.
///
/// Memory is one entry per run, so at most one per row: nothing in the format
/// caps the rows, and the preflight reads 512 at most. Rows that alias cost
/// nothing, as the first ends the scan; extents that touch merge, so an honest
/// image costs about one run per gap in its allocation, not one per row.
#[derive(Debug, Default)]
pub(super) struct ClaimedBlocks {
    runs: BTreeMap<u64, u64>,
}

impl ClaimedBlocks {
    /// Records the blocks of `extent`; `Corrupt` if a row before it named one
    /// of them. An offset off the block grid can't be read, and still claims
    /// the blocks it touches.
    pub fn claim(&mut self, extent: &ExtentRef) -> Result<()> {
        let mut start = extent.offset / BLOCK_SIZE;
        let mut end = extent
            .offset
            .saturating_add(u64::from(extent.len))
            .div_ceil(BLOCK_SIZE);
        if let Some((&from, &to)) = self.runs.range(..end).next_back() {
            if to > start {
                return Err(CoreError::Corrupt(format!(
                    "two rows share blocks at offset {}: extents overlap",
                    start.max(from).saturating_mul(BLOCK_SIZE)
                )));
            }
            if to == start {
                self.runs.remove(&from);
                start = from;
            }
        }
        if let Some(to) = self.runs.remove(&end) {
            end = to;
        }
        self.runs.insert(start, end);
        Ok(())
    }

    /// Claims the parity extent of every `fs.recovery` row, on an image with
    /// the bit; a row that doesn't decode is `Corrupt` (D9).
    pub fn claim_parity(&mut self, txn: &ReadTransaction, recovery: bool) -> Result<()> {
        if recovery && let Some(rows) = open_optional(txn, RECOVERY)? {
            for row in Checked::new(rows.iter()?, whole_table("fs.recovery scan")) {
                let (k, v) = row?;
                let id = decode_pack_key(k.value())
                    .map_err(|e| CoreError::Corrupt(format!("fs.recovery key: {e}")))?;
                self.claim(&decode_recovery(id, v.value())?.parity)?;
            }
        }
        Ok(())
    }

    /// Claims the extent of every kind-1 row. Kind 1 owns its extent
    /// (`release`), and a kind-2 row names no blocks of its own.
    pub fn claim_raw(&mut self, txn: &ReadTransaction) -> Result<()> {
        let rows = txn.open_table(EXTMAP)?;
        for row in Checked::new(rows.iter()?, whole_table("fs.extmap scan")) {
            let (_, v) = row?;
            if let Mapping::Direct(m) = Mapping::decode(v.value())? {
                self.claim(&m.extent)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_format::Checksum;

    use super::*;

    fn extent(offset: u64, len: u32) -> ExtentRef {
        ExtentRef {
            slice_id: 0,
            len,
            offset,
            checksum: Checksum::of(&[]),
        }
    }

    const B: u64 = BLOCK_SIZE;

    #[test]
    fn neighbouring_extents_are_disjoint_in_any_order() {
        let mut c = ClaimedBlocks::default();
        for (block, len) in [(5, 4096), (3, 1), (4, 1), (7, 8192), (6, 4096), (20, 4097)] {
            c.claim(&extent(block * B, len)).unwrap();
        }
        // 3-8 merged, 20-21 apart.
        assert_eq!(c.runs.len(), 2);
    }

    #[test]
    fn one_shared_block_is_an_overlap_whatever_the_lengths() {
        for (a, b) in [
            ((10 * B, 1), (10 * B, 1)),
            ((10 * B, 4097), (11 * B, 1)),
            ((11 * B, 1), (10 * B, 4097)),
            ((10 * B, 3 * 4096), (11 * B, 1)),
            ((11 * B, 1), (10 * B, 3 * 4096)),
            // Off the grid, inside one block: disjoint in bytes.
            ((10 * B, 1), (10 * B + 1, 1)),
            ((10 * B + 100, 1), (10 * B + 200, 1)),
        ] {
            let mut c = ClaimedBlocks::default();
            c.claim(&extent(a.0, a.1)).unwrap();
            let e = c.claim(&extent(b.0, b.1));
            assert!(
                matches!(e, Err(CoreError::Corrupt(_))),
                "{a:?} {b:?}: {e:?}"
            );
        }
    }

    #[test]
    fn extents_at_the_end_of_the_offset_range_do_not_overflow() {
        let mut c = ClaimedBlocks::default();
        c.claim(&extent(u64::MAX - 1, u32::MAX)).unwrap();
        let e = c.claim(&extent(u64::MAX, 1));
        assert!(matches!(e, Err(CoreError::Corrupt(_))), "{e:?}");
    }
}
