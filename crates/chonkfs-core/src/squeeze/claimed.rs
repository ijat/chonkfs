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
//! One more refusal sits beside it, as it is the same kind of row, but it is a
//! scan of its own, of `fs.chunk`: a chunk row may not name a pack that isn't
//! written yet ([`check_rows`]).
//!
//! This compares rows with rows. A row over space the allocator holds free is
//! one row, and most frees run no scan: those are refused where they free
//! (`Allocator::free`). What a pass may count as given back is narrower than
//! what it may free: only blocks in use when it began ([`PassStart`]).

use std::collections::BTreeMap;
use std::ops::Bound;

use chonkfs_format::{
    BLOCK_SIZE, ChunkRecord, ExtentRef, FIRST_PACK_ID, Mapping, NEXT_PACK_KEY, PackRecord,
    decode_pack_key,
};
use chonkfs_store::Store;
use redb::{ReadTransaction, ReadableTable};

use crate::checked::{Checked, KeyOrder};
use crate::error::{CoreError, Result};
use crate::schema::{CHUNK, EXTMAP, PACK, RECOVERY, SUPER, decode_recovery, open_optional};

/// A check for a scan of a whole table.
pub(super) fn whole_table(scan: &str) -> KeyOrder {
    KeyOrder::new(scan, (Bound::Unbounded, Bound::Unbounded))
}

/// The pack id the next pack gets: every pack of `txn` has a lower one.
pub(super) fn next_pack(txn: &ReadTransaction) -> Result<u64> {
    let sup = txn.open_table(SUPER)?;
    Ok(sup.get(NEXT_PACK_KEY)?.map_or(FIRST_PACK_ID, |v| v.value()))
}

/// `Corrupt` if two rows of `txn` that name space share a block: kind-1
/// mappings, packs and, on an image with the bit (`recovery`), parity. Or if a
/// chunk row names a pack at or past `next_pack` ([`check_chunks`]).
pub(crate) fn check_rows(txn: &ReadTransaction, recovery: bool) -> Result<()> {
    let mut claimed = ClaimedBlocks::default();
    if let Some(packs) = open_optional(txn, PACK)? {
        for row in Checked::new(packs.iter()?, whole_table("fs.pack scan")) {
            let (_, v) = row?;
            claimed.claim(&PackRecord::decode(v.value())?.extent)?;
        }
    }
    claimed.claim_parity(txn, recovery)?;
    claimed.claim_raw(txn)?;
    check_chunks(txn)
}

/// `Corrupt` if a chunk row names a pack that isn't written yet.
///
/// `next_pack` is in the image, so a row can name the id a later pack will get.
/// Its cell reads as damaged until that pack exists, so nothing remembers it,
/// and once it reads, the row's death is credited with the pack (`gives_back`)
/// and can leave it a live byte, so the pack stays: no ring level, and no reopen
/// needed (S8). The ids a pass hands out are `next_pack` and up, so in a pass
/// that ran this check no row can name a pack of this pass or a later one. A
/// pass in which no unit reads doesn't run it.
///
/// Unlike a row naming a missing chunk this can't be damage, which a pass reads
/// past: `next_pack` moves in the transaction that writes a pack and its chunks,
/// and a row lost since leaves an id below it.
fn check_chunks(txn: &ReadTransaction) -> Result<()> {
    if let Some(chunks) = open_optional(txn, CHUNK)? {
        let next = next_pack(txn)?;
        for row in Checked::new(chunks.iter()?, whole_table("fs.chunk scan")) {
            let (_, v) = row?;
            let pack = ChunkRecord::decode(v.value())?.pack;
            if pack >= next {
                return Err(CoreError::Corrupt(format!(
                    "a chunk names pack {pack}, and next_pack is {next}"
                )));
            }
        }
    }
    Ok(())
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

/// What the image held when a pass began, before it wrote anything: all that
/// the growth rules may count as given back.
///
/// Rows are compared with rows before the pass writes, so a row can name blocks
/// that are free then, or past the end of the extent area, and that a pack of
/// this very pass is about to take: by the time it is read it reads, a kind-1
/// row, a chunk row or an old pack row alike. Each pack would then pay for the
/// next, and none of it comes back while the pass runs, as freed blocks wait for
/// the ring: every step adds a pack.
///
/// Everything a pass allocates, packs, parity and metadata, comes from blocks
/// that were free or pending when it began, or from past the end of the area,
/// until the ring turns inside a pass. So a block counts only if it was none of
/// those ([`held`](Self::held)), which is also what makes it come back at all:
/// a free of space that is free or pending is refused. A chunk counts only if
/// its pack is older than the pass too, for a pass long enough to turn the ring
/// and reuse what it freed. The rows that remain are the rows of that moment,
/// and those share no block (`check_rows`), so the packs of a pass's units take
/// at most the blocks that were in use when it began, each counted once.
///
/// The allocator's lists and a later snapshot aren't one view, which is why
/// nothing is refused for this, unlike rows sharing a block. What they get
/// wrong is one way: a row a writer made after the pass began can name blocks
/// that were free. It earns nothing, and its unit waits for the next pass, or
/// for the next open if it can't pay for itself (a pass remembers those).
#[derive(Debug)]
pub(super) struct PassStart {
    /// Packs with lower ids existed before this pass.
    pub first_new_pack: u64,
    /// End of the extent area.
    data_end: u64,
    /// The free and pending ranges as sorted, disjoint runs (start to end):
    /// one entry per range at most, the size of what a commit stores.
    unused: Vec<(u64, u64)>,
}

impl PassStart {
    /// What `store` holds now. A pass takes this before anything else.
    pub fn new(store: &Store, first_new_pack: u64) -> Result<Self> {
        let data_end = store.data_end()?;
        let state = store.alloc_state()?;
        let pending = state.pending.iter().map(|p| &p.range);
        let mut unused: Vec<_> = state
            .free
            .iter()
            .chain(pending)
            .map(|r| (r.offset, r.offset.saturating_add(r.len)))
            .collect();
        unused.sort_unstable();
        // A pending list from a crafted image needn't be disjoint.
        unused.dedup_by(|next, run| {
            let joins = next.0 <= run.1;
            if joins {
                run.1 = run.1.max(next.1);
            }
            joins
        });
        Ok(Self {
            first_new_pack,
            data_end,
            unused,
        })
    }

    /// Whether every block of `extent` was in use: below the end of the extent
    /// area, neither free nor pending. O(log n) in the ranges.
    pub fn held(&self, extent: &ExtentRef) -> bool {
        let end = extent.offset.saturating_add(u64::from(extent.len));
        let next = self.unused.partition_point(|&(_, to)| to <= extent.offset);
        end <= self.data_end && self.unused.get(next).is_none_or(|&(from, _)| from >= end)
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

    /// In use: blocks 2-4 and 7. Free or pending: 5-6 and 8-9. The area ends
    /// at block 10.
    fn start() -> PassStart {
        PassStart {
            first_new_pack: 1,
            data_end: 10 * B,
            unused: vec![(5 * B, 7 * B), (8 * B, 10 * B)],
        }
    }

    #[test]
    fn a_block_counts_only_if_it_was_in_use_when_the_pass_began() {
        let s = start();
        for (at, len, held) in [
            (2 * B, 4096, true),
            (2 * B, 3 * 4096, true),
            // One byte into the block after: a whole block of it.
            (2 * B, 3 * 4096 + 1, false),
            (4 * B, 4096, true),
            (5 * B, 4096, false),
            (6 * B, 4096, false),
            (6 * B, 2 * 4096, false),
            (7 * B, 4096, true),
            (7 * B, 4097, false),
            (9 * B, 4096, false),
            // Past the end of the area, and across it.
            (10 * B, 4096, false),
            (12 * B, 4096, false),
            (u64::MAX - 1, u32::MAX, false),
        ] {
            assert_eq!(s.held(&extent(at, len)), held, "{at}+{len}");
        }
    }

    #[test]
    fn an_area_with_nothing_free_counts_up_to_its_end() {
        let s = PassStart {
            unused: Vec::new(),
            ..start()
        };
        assert!(s.held(&extent(9 * B, 4096)));
        assert!(!s.held(&extent(9 * B, 4097)));
        assert!(!s.held(&extent(10 * B, 1)));
    }

    /// The real lists: what the pass is about to take doesn't count, and what
    /// is pending doesn't, in any order and overlapping as a crafted list may.
    #[test]
    fn free_and_pending_ranges_of_a_store_make_disjoint_runs() {
        use crate::testing::{fixture, force_commit, write_extent};

        let f = fixture(false);
        let store = f.vol.shared.meta.store();
        let a = write_extent(&f.vol, &[1; 8192]);
        let b = write_extent(&f.vol, &[2; 4096]);
        let c = write_extent(&f.vol, &[3; 4096]);
        force_commit(&f.vol);
        let before = PassStart::new(store, 1).unwrap();
        assert!(before.held(&a) && before.held(&b) && before.held(&c));

        store.free(&c).unwrap();
        store.free(&a).unwrap();
        let after = PassStart::new(store, 1).unwrap();
        assert!(!after.held(&a) && !after.held(&c));
        assert!(after.held(&b), "between two pending ranges");

        store.free_unchecked(&a).unwrap();
        let doubled = PassStart::new(store, 1).unwrap();
        assert_eq!(
            doubled.unused, after.unused,
            "a range listed twice is one run"
        );
        let past = extent(store.data_end().unwrap(), 4096);
        assert!(!doubled.held(&past));
    }
}
