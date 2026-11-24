//! Block allocator: fill free gaps first, then append (DESIGN.md §4.1).
//!
//! When freed space is reusable depends on whether a durable root can
//! reference it:
//!
//! - **Committed space** (allocated before the last full commit) isn't
//!   reusable straight away. A range freed while building commit `S` is
//!   still referenced by older roots, and the image keeps the last
//!   [`ROOT_RING_LEN`](chonkfs_format::ROOT_RING_LEN) roots for rollback. So
//!   such frees wait in `pending` until every root in the on-disk ring is at
//!   least `S`, which also guarantees the freeing commit is durable.
//! - **Fresh space** (handed out since the last full commit) is in no root:
//!   the allocator remembers each such allocation, and a free of exactly one
//!   of them goes straight back to the free map. Without this, a file
//!   rewritten between two commits would hold every copy it ever wrote for a
//!   whole ring of commits. A free that matches a fresh allocation only in
//!   part goes to `pending`, which is always safe.
//!
//! Lock-free readers still see fresh space through their snapshot, so a
//! reader takes a read pin first (`pin`). A fresh range freed while a pin
//! taken before the free is open waits in `limbo` until those pins are gone;
//! limbo still waiting at a commit becomes an ordinary pending free of that
//! commit. None of this is persisted: an image holds only `free` and
//! `pending`, and an opened allocator starts with no fresh ranges, limbo or
//! pins.
//!
//! A range is freed once. A second free of space that is free, pending or in
//! limbo already is refused at [`free`](Allocator::free), where it is one
//! failed call. Let through, it would only be found when the ring turns,
//! inside a commit whose header is already durable, and then at every
//! writable open. No honest caller does this: only a crafted image, whose
//! rows name space that isn't theirs, can ask for it, and whatever else is
//! wrong with such a row (it may name live space) the allocator can't see. A
//! list that arrives with a duplicate is refused later, by
//! [`release`](Allocator::release).

use std::collections::{BTreeMap, VecDeque};

use chonkfs_format::{AllocState, BLOCK_SIZE, DATA_START, PendingFree, Range};

use crate::error::{Result, StoreError};

/// v1 images have exactly one slice (DESIGN.md §4.4).
pub(crate) const SLICE_ID: u32 = 0;

#[derive(Debug, Clone)]
pub(crate) struct Allocator {
    /// offset → length of reusable gaps; coalesced, non-overlapping.
    free: BTreeMap<u64, u64>,
    pending: Vec<PendingFree>,
    /// `pending` by offset: offset → length. `free` asks it, so a large unlink
    /// isn't quadratic; `pending` keeps its order, which is what the image
    /// stores. Exact while the entries are disjoint, which `free` keeps them; a
    /// committed list that isn't (crafted) can only make `free` miss an overlap
    /// that `release` then finds.
    pending_at: BTreeMap<u64, u64>,
    /// End of the extent area; appends happen here.
    data_end: u64,
    /// offset → block length of every range handed out since the last full
    /// commit's root became durable: space no root references. Disjoint, as
    /// live allocations are.
    fresh: BTreeMap<u64, u64>,
    /// Fresh ranges freed while a read pin from before the free was open, in
    /// the order of the frees (so their generations ascend).
    limbo: VecDeque<Limbo>,
    /// `limbo` by offset, for the double-free check.
    limbo_at: BTreeMap<u64, u64>,
    /// Open read pins: generation → how many.
    pins: BTreeMap<u64, usize>,
    /// Generation of the next fresh free that goes to limbo. A pin records the
    /// value when it was taken, so a limbo entry `e` may be seen by exactly
    /// the pins whose generation is at most `e.generation`.
    free_gen: u64,
}

/// A fresh range waiting for the read pins that may still see it.
#[derive(Debug, Clone, Copy)]
struct Limbo {
    generation: u64,
    offset: u64,
    len: u64,
}

/// Rounds a byte length up to whole blocks.
pub(crate) fn blocks_for(len: u64) -> u64 {
    len.div_ceil(BLOCK_SIZE) * BLOCK_SIZE
}

/// The range of `ranges` (offset → length, disjoint) that overlaps
/// `[off, end)`, if any. Disjoint, so the last one starting before `end` is
/// the one that reaches furthest.
fn overlapping(ranges: &BTreeMap<u64, u64>, off: u64, end: u64) -> Option<(u64, u64)> {
    let (&at, &len) = ranges.range(..end).next_back()?;
    (at + len > off).then_some((at, len))
}

impl Allocator {
    pub(crate) fn empty() -> Self {
        Self::with_end(DATA_START)
    }

    /// No free, pending, fresh or limbo ranges and no pins.
    fn with_end(data_end: u64) -> Self {
        Self {
            free: BTreeMap::new(),
            pending: Vec::new(),
            pending_at: BTreeMap::new(),
            data_end,
            fresh: BTreeMap::new(),
            limbo: VecDeque::new(),
            limbo_at: BTreeMap::new(),
            pins: BTreeMap::new(),
            free_gen: 0,
        }
    }

    /// Rebuilds the allocator from a committed state, rejecting anything
    /// that would let two extents share space.
    pub(crate) fn from_state(state: &AllocState, data_end: u64) -> Result<Self> {
        let bad = |msg: String| Err(StoreError::AllocatorCorrupt(msg));
        if data_end < DATA_START || !data_end.is_multiple_of(BLOCK_SIZE) {
            return bad(format!("data end {data_end} is not a valid offset"));
        }
        let mut a = Self::with_end(data_end);
        for r in &state.free {
            a.check_range(r)?;
            a.insert_free(r.offset, r.len)?;
        }
        for p in &state.pending {
            a.check_range(&p.range)?;
            a.pending_at.insert(p.range.offset, p.range.len);
        }
        a.pending = state.pending.clone();
        Ok(a)
    }

    /// The state to write. Only meaningful with an empty limbo (`commit_locked`
    /// retires it first): limbo is in neither list here.
    pub(crate) fn to_state(&self) -> AllocState {
        AllocState {
            free: self
                .free
                .iter()
                .map(|(&offset, &len)| Range {
                    slice_id: SLICE_ID,
                    offset,
                    len,
                })
                .collect(),
            pending: self.pending.clone(),
        }
    }

    /// The state as the next commit, `next_seq`, would write it: limbo counts
    /// as pending frees of that commit, which is what it becomes there. For
    /// callers that read a live allocator (verify's leak check, squeeze),
    /// which must see every range as either free, pending or live.
    pub(crate) fn state_as_of(&self, next_seq: u64) -> AllocState {
        let mut state = self.to_state();
        state.pending.extend(self.limbo.iter().map(|l| PendingFree {
            freed_in: next_seq,
            range: Range {
                slice_id: SLICE_ID,
                offset: l.offset,
                len: l.len,
            },
        }));
        state
    }

    pub(crate) fn data_end(&self) -> u64 {
        self.data_end
    }

    /// Bytes in reusable gaps (excludes pending frees).
    pub(crate) fn free_bytes(&self) -> u64 {
        self.free.values().sum()
    }

    /// Takes the first gap that fits, else appends.
    pub(crate) fn alloc(&mut self, len: u64) -> u64 {
        let len = blocks_for(len);
        let hit = self
            .free
            .iter()
            .find(|&(_, &gap)| gap >= len)
            .map(|(&off, &gap)| (off, gap));
        let off = match hit {
            Some((off, gap)) => {
                self.free.remove(&off);
                if gap > len {
                    self.free.insert(off + len, gap - len);
                }
                off
            }
            None => {
                let off = self.data_end;
                self.data_end += len;
                off
            }
        };
        self.fresh.insert(off, len);
        off
    }

    /// Like [`alloc`](Self::alloc), but only from a free gap and only if the
    /// allocation ends at or below `limit`; never appends. `None` leaves the
    /// allocator untouched.
    ///
    /// First fit takes the lowest gap that is big enough, and every later gap
    /// starts higher, so if that one ends past `limit` nothing else can fit.
    pub(crate) fn alloc_below(&mut self, len: u64, limit: u64) -> Option<u64> {
        let len = blocks_for(len);
        let (off, gap) = self
            .free
            .iter()
            .find(|&(_, &gap)| gap >= len)
            .map(|(&off, &gap)| (off, gap))?;
        if off.checked_add(len)? > limit {
            return None;
        }
        self.free.remove(&off);
        if gap > len {
            self.free.insert(off + len, gap - len);
        }
        self.fresh.insert(off, len);
        Some(off)
    }

    /// Takes back a range that [`alloc`](Self::alloc) just handed out and no
    /// root ever referenced (its write failed), so it needs no deferral.
    ///
    /// The range at the end of the area rolls `data_end` back; anything else
    /// becomes a gap again. Both leave the allocator as it was before the
    /// `alloc` unless other allocations happened in between.
    pub(crate) fn unalloc(&mut self, offset: u64, len: u64) -> Result<()> {
        let len = blocks_for(len);
        if len == 0 {
            return Ok(());
        }
        if self.fresh.get(&offset) == Some(&len) {
            self.fresh.remove(&offset);
        }
        if offset.checked_add(len) == Some(self.data_end) {
            self.data_end = offset;
            Ok(())
        } else {
            self.insert_free(offset, len)
        }
    }

    /// Frees a range. Exactly one fresh allocation is reusable at once, or
    /// waits in limbo while a read pin from before this free is open;
    /// anything else is queued as pending, freed by the commit being built
    /// (`freed_in`). Refuses, changing nothing, a range that is free, pending
    /// or in limbo already, in whole or in part. O(log n) in those ranges.
    pub(crate) fn free(&mut self, offset: u64, len: u64, freed_in: u64) -> Result<()> {
        let range = Range {
            slice_id: SLICE_ID,
            offset,
            len: blocks_for(len),
        };
        self.check_range(&range)?;
        let end = range.offset + range.len;
        for (state, ranges) in [
            ("free", &self.free),
            ("pending", &self.pending_at),
            ("limbo", &self.limbo_at),
        ] {
            if let Some((at, n)) = overlapping(ranges, range.offset, end) {
                return Err(StoreError::AllocatorCorrupt(format!(
                    "double free refused: {}+{} overlaps {state} {at}+{n}",
                    range.offset, range.len
                )));
            }
        }
        // By allocation, not by caller: only an exact match is space that no
        // root can reference. A partial or merged free may cover committed
        // blocks, and pending is safe for any range.
        if self.fresh.get(&range.offset) == Some(&range.len) {
            if self.pins.is_empty() {
                self.insert_free(range.offset, range.len)?;
            } else {
                self.limbo.push_back(Limbo {
                    generation: self.free_gen,
                    offset: range.offset,
                    len: range.len,
                });
                self.limbo_at.insert(range.offset, range.len);
                self.free_gen += 1;
            }
            self.fresh.remove(&range.offset);
            return Ok(());
        }
        self.pending_at.insert(range.offset, range.len);
        self.pending.push(PendingFree { freed_in, range });
        Ok(())
    }

    /// Opens a read pin and returns its generation, for [`unpin`](Self::unpin).
    /// Fresh ranges freed from now on wait in limbo until it is closed.
    pub(crate) fn pin(&mut self) -> u64 {
        *self.pins.entry(self.free_gen).or_insert(0) += 1;
        self.free_gen
    }

    /// Closes a pin [`pin`](Self::pin) opened, and makes reusable every limbo
    /// range that no open pin may see any more. An unknown generation changes
    /// no pin count.
    pub(crate) fn unpin(&mut self, generation: u64) -> Result<()> {
        if let Some(n) = self.pins.get_mut(&generation) {
            *n -= 1;
            if *n == 0 {
                self.pins.remove(&generation);
            }
        }
        self.drain_limbo()
    }

    /// Limbo ranges freed after the oldest open pin was taken are seen by no
    /// pin: they go to the free map, oldest first.
    fn drain_limbo(&mut self) -> Result<()> {
        let oldest = self.pins.first_key_value().map(|(&g, _)| g);
        while let Some(&l) = self.limbo.front() {
            if oldest.is_some_and(|g| g <= l.generation) {
                break;
            }
            self.limbo.pop_front();
            self.limbo_at.remove(&l.offset);
            self.insert_free(l.offset, l.len)?;
        }
        Ok(())
    }

    /// Start of a full commit `seq`: limbo still waiting becomes pending frees
    /// of that commit, so the state it writes accounts for every range and
    /// nothing a pin may still see is reused before the ring has turned.
    pub(crate) fn retire_limbo(&mut self, seq: u64) {
        for l in self.limbo.drain(..) {
            self.pending_at.insert(l.offset, l.len);
            self.pending.push(PendingFree {
                freed_in: seq,
                range: Range {
                    slice_id: SLICE_ID,
                    offset: l.offset,
                    len: l.len,
                },
            });
        }
        self.limbo_at.clear();
    }

    /// A full commit's root is durable (both header writes synced): what was
    /// fresh is now referenced by it and frees of it must wait for the ring.
    pub(crate) fn forget_fresh(&mut self) {
        self.fresh.clear();
    }

    /// Queues a range with no check at all: what an image that arrives with a
    /// double free in its pending list holds, which [`free`](Self::free) can
    /// no longer produce.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn free_unchecked(&mut self, offset: u64, len: u64, freed_in: u64) {
        let range = Range {
            slice_id: SLICE_ID,
            offset,
            len: blocks_for(len),
        };
        self.pending_at.insert(range.offset, range.len);
        self.pending.push(PendingFree { freed_in, range });
    }

    /// Makes pending frees reusable once no root in the on-disk ring can
    /// still reference them: every kept root is at least `oldest_root_seq`.
    pub(crate) fn release(&mut self, oldest_root_seq: u64) -> Result<()> {
        let (ready, keep): (Vec<_>, Vec<_>) = self
            .pending
            .iter()
            .partition(|p| p.freed_in <= oldest_root_seq);
        self.pending = keep;
        for p in ready {
            self.pending_at.remove(&p.range.offset);
            self.insert_free(p.range.offset, p.range.len)?;
        }
        Ok(())
    }

    /// Whether any part of `[offset, end)` is a reusable gap. Pending ranges
    /// don't count: older roots still reference them.
    pub(crate) fn overlaps_free(&self, offset: u64, end: u64) -> bool {
        overlapping(&self.free, offset, end).is_some()
    }

    /// Gives free space at the very end back to the file.
    pub(crate) fn trim_tail(&mut self) {
        while let Some((&off, &len)) = self.free.last_key_value() {
            if off + len != self.data_end {
                break;
            }
            self.free.remove(&off);
            self.data_end = off;
        }
    }

    fn check_range(&self, r: &Range) -> Result<()> {
        let ok = r.slice_id == SLICE_ID
            && r.len > 0
            && r.offset >= DATA_START
            && r.offset.is_multiple_of(BLOCK_SIZE)
            && r.len.is_multiple_of(BLOCK_SIZE)
            && r.offset
                .checked_add(r.len)
                .is_some_and(|e| e <= self.data_end);
        if ok {
            Ok(())
        } else {
            Err(StoreError::AllocatorCorrupt(format!(
                "range {r:?} is outside the extent area (end {})",
                self.data_end
            )))
        }
    }

    /// Inserts a gap, merging with neighbours; overlap means a double free.
    fn insert_free(&mut self, mut off: u64, mut len: u64) -> Result<()> {
        let end = off + len;
        if let Some((p_off, p_len)) = overlapping(&self.free, off, end) {
            return Err(StoreError::AllocatorCorrupt(format!(
                "double free: {off}+{len} overlaps free {p_off}+{p_len}"
            )));
        }
        if let Some((&p_off, &p_len)) = self.free.range(..off).next_back()
            && p_off + p_len == off
        {
            self.free.remove(&p_off);
            off = p_off;
            len += p_len;
        }
        if let Some(n_len) = self.free.remove(&end) {
            len += n_len;
        }
        self.free.insert(off, len);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const B: u64 = BLOCK_SIZE;

    /// What a full commit `seq` does to the allocator around writing its
    /// state (without the state's own copies): limbo becomes pending, and
    /// once the root is durable nothing allocated so far is fresh. Tests call
    /// it where their frees mean committed space.
    fn commit(a: &mut Allocator, seq: u64) {
        a.retire_limbo(seq);
        a.forget_fresh();
    }

    #[test]
    fn appends_then_fills_gaps() {
        let mut a = Allocator::empty();
        let x = a.alloc(10);
        let y = a.alloc(B + 1);
        assert_eq!((x, y), (DATA_START, DATA_START + B));
        commit(&mut a, 4);
        a.free(x, 10, 5).unwrap();
        // Not reusable until the ring has moved past commit 5.
        a.release(4).unwrap();
        assert_eq!(a.alloc(B), DATA_START + 3 * B);
        a.release(5).unwrap();
        assert_eq!(a.alloc(B), x);
    }

    #[test]
    fn alloc_below_uses_only_gaps_that_end_under_the_limit() {
        let mut a = Allocator::empty();
        let offs: Vec<u64> = (0..6).map(|_| a.alloc(B)).collect();
        commit(&mut a, 0);
        // Gaps: block 1, blocks 3-4 (two blocks).
        for &o in &[offs[1], offs[3], offs[4]] {
            a.free(o, B, 1).unwrap();
        }
        a.release(1).unwrap();
        let before = a.clone();

        // Nothing fits under a limit below the first gap's end.
        assert_eq!(a.alloc_below(B, offs[1]), None);
        assert_eq!(a.to_state(), before.to_state());
        // The first gap ends exactly at the limit: fits.
        assert_eq!(a.alloc_below(B, offs[1] + B), Some(offs[1]));
        // A two-block request skips the used-up gap and takes the next one,
        // if it ends under the limit.
        assert_eq!(a.alloc_below(2 * B, offs[4] + B - 1), None);
        assert_eq!(a.alloc_below(2 * B, offs[4] + B), Some(offs[3]));
        // Gaps are gone; alloc_below never appends.
        assert_eq!(a.alloc_below(B, u64::MAX), None);
        assert_eq!(a.data_end(), before.data_end());
        assert_eq!(a.free_bytes(), 0);
    }

    #[test]
    fn alloc_below_splits_a_gap_and_unalloc_restores_it() {
        let mut a = Allocator::empty();
        let x = a.alloc(4 * B);
        a.alloc(B);
        commit(&mut a, 0);
        a.free(x, 4 * B, 1).unwrap();
        a.release(1).unwrap();
        let before = a.clone();
        let got = a.alloc_below(B + 1, u64::MAX).unwrap();
        assert_eq!(got, x);
        assert_eq!(a.free_bytes(), 2 * B);
        a.unalloc(got, B + 1).unwrap();
        assert_eq!(a.to_state(), before.to_state());
    }

    #[test]
    fn unalloc_restores_the_state_before_alloc() {
        let mut a = Allocator::empty();
        let x = a.alloc(B);
        let y = a.alloc(2 * B);
        a.alloc(B);
        commit(&mut a, 0);
        a.free(x, B, 1).unwrap();
        a.free(y, 2 * B, 1).unwrap();
        a.release(1).unwrap();
        let before = a.clone();
        // From a gap, splitting it.
        let got = a.alloc(B + 1);
        assert_eq!(got, x);
        assert_ne!(a.to_state(), before.to_state());
        a.unalloc(got, B + 1).unwrap();
        assert_eq!(a.to_state(), before.to_state());
        assert_eq!(a.data_end(), before.data_end());
        // From the tail.
        let tail = a.alloc(5 * B);
        assert_eq!(tail, before.data_end());
        a.unalloc(tail, 5 * B).unwrap();
        assert_eq!(a.to_state(), before.to_state());
        assert_eq!(a.data_end(), before.data_end());
    }

    #[test]
    fn unalloc_in_the_middle_leaves_a_gap() {
        let mut a = Allocator::empty();
        let x = a.alloc(B);
        let y = a.alloc(B);
        a.unalloc(x, B).unwrap();
        assert_eq!(a.free_bytes(), B);
        assert_eq!(a.data_end(), y + B);
        // Now the tail goes too; the gap in front stays until trim_tail.
        a.unalloc(y, B).unwrap();
        assert_eq!(a.data_end(), y);
        assert_eq!(a.free_bytes(), B);
        a.trim_tail();
        assert_eq!(a.data_end(), DATA_START);
    }

    #[test]
    fn coalesces_and_trims() {
        let mut a = Allocator::empty();
        let offs: Vec<u64> = (0..4).map(|_| a.alloc(B)).collect();
        commit(&mut a, 0);
        for &o in offs.iter().rev() {
            a.free(o, B, 1).unwrap();
        }
        a.release(1).unwrap();
        assert_eq!(a.to_state().free.len(), 1);
        a.trim_tail();
        assert_eq!(a.data_end(), DATA_START);
    }

    fn refused(r: Result<()>) -> bool {
        matches!(r, Err(StoreError::AllocatorCorrupt(m)) if m.contains("double free"))
    }

    /// Whole or in part, from either side, of a pending range and then of a
    /// free one; a refusal changes nothing, and the rest of the image can
    /// still be freed around it.
    #[test]
    fn rejects_double_free() {
        let mut a = Allocator::empty();
        let offs: Vec<u64> = (0..6).map(|_| a.alloc(B)).collect();
        commit(&mut a, 0);
        a.free(offs[2], 2 * B, 1).unwrap();
        let queued = a.to_state();
        for (off, len) in [
            (offs[2], 2 * B),
            (offs[2], B),
            (offs[3], B),
            (offs[1], 2 * B),
            (offs[3], 2 * B),
            (offs[1], 4 * B),
        ] {
            assert!(refused(a.free(off, len, 2)), "pending: {off}+{len}");
            assert_eq!(a.to_state(), queued);
        }
        a.release(1).unwrap();
        let released = a.to_state();
        for (off, len) in [(offs[2], 2 * B), (offs[3], B), (offs[1], 3 * B)] {
            assert!(refused(a.free(off, len, 2)), "free: {off}+{len}");
            assert_eq!(a.to_state(), released);
        }
        a.free(offs[1], B, 2).unwrap();
        a.free(offs[4], B, 2).unwrap();
        a.release(2).unwrap();
        assert_eq!(a.free_bytes(), 4 * B);
    }

    /// A pending list that holds a duplicate when it arrives: `from_state`
    /// takes it (a read-only open has to), `release` refuses it.
    #[test]
    fn a_duplicate_in_a_committed_pending_list_fails_at_release() {
        let mut a = Allocator::empty();
        let x = a.alloc(B);
        a.alloc(B);
        commit(&mut a, 0);
        a.free(x, B, 1).unwrap();
        a.free_unchecked(x, B, 2);
        let mut a = Allocator::from_state(&a.to_state(), a.data_end()).unwrap();
        assert_eq!(a.to_state().pending.len(), 2);
        assert!(a.release(2).is_err());
    }

    /// `pending` is stored in the order of the frees; the index beside it
    /// doesn't change what an image holds.
    #[test]
    fn the_pending_list_keeps_the_order_of_the_frees() {
        let mut a = Allocator::empty();
        let offs: Vec<u64> = (0..4).map(|_| a.alloc(B)).collect();
        commit(&mut a, 0);
        for (i, &at) in [2usize, 0, 3, 1].iter().enumerate() {
            a.free(offs[at], B, i as u64 + 1).unwrap();
        }
        a.release(2).unwrap();
        let order: Vec<u64> = a
            .to_state()
            .pending
            .iter()
            .map(|p| p.range.offset)
            .collect();
        assert_eq!(order, [offs[3], offs[1]]);
    }

    #[test]
    fn rejects_state_outside_the_image() {
        let state = AllocState {
            free: vec![Range {
                slice_id: 0,
                offset: DATA_START,
                len: 2 * B,
            }],
            pending: vec![],
        };
        assert!(Allocator::from_state(&state, DATA_START + B).is_err());
        assert!(Allocator::from_state(&state, DATA_START + 2 * B).is_ok());
    }

    /// Space written since the last commit is in no root: its free is
    /// reusable by the very next allocation.
    #[test]
    fn a_fresh_free_with_no_pin_is_reused_at_once() {
        let mut a = Allocator::empty();
        a.alloc(B);
        commit(&mut a, 1);
        let x = a.alloc(2 * B);
        a.alloc(B);
        a.free(x, 2 * B, 2).unwrap();
        assert!(a.to_state().pending.is_empty());
        assert_eq!(a.free_bytes(), 2 * B);
        assert_eq!(a.alloc(2 * B), x);
    }

    /// Only an exact fresh allocation goes back at once: a part of one, two
    /// merged, or anything allocated before the commit waits as pending.
    #[test]
    fn partial_merged_and_committed_frees_stay_pending() {
        let mut a = Allocator::empty();
        let old = a.alloc(B);
        commit(&mut a, 1);
        let x = a.alloc(2 * B);
        let y = a.alloc(B);
        let z = a.alloc(B);
        let w = a.alloc(B);
        a.free(old, B, 2).unwrap();
        a.free(x, B, 2).unwrap();
        a.free(y, 2 * B, 2).unwrap();
        let pending: Vec<u64> = a
            .to_state()
            .pending
            .iter()
            .map(|p| p.range.offset)
            .collect();
        assert_eq!(pending, [old, x, y]);
        assert_eq!(a.free_bytes(), 0);
        // `z` went with `y`'s merged free; `w` is still an exact fresh range.
        assert!(z > y);
        a.free(w, B, 2).unwrap();
        assert_eq!(a.free_bytes(), B);
    }

    /// A failed write's `unalloc` takes the range out of `fresh`, so a later
    /// allocation over the same offset is classed by its own length.
    #[test]
    fn unalloc_forgets_the_fresh_range() {
        let mut a = Allocator::empty();
        let x = a.alloc(2 * B);
        a.alloc(B);
        a.unalloc(x, 2 * B).unwrap();
        assert!(!a.fresh.contains_key(&x));
        let y = a.alloc(B);
        assert_eq!(y, x);
        assert_eq!(a.fresh.get(&x), Some(&B));
    }

    /// A pin open at the free holds the range in limbo; closing it makes the
    /// range free. A pin taken after the free holds nothing.
    #[test]
    fn limbo_waits_only_for_pins_taken_before_the_free() {
        let mut a = Allocator::empty();
        let x = a.alloc(B);
        let y = a.alloc(B);
        a.alloc(B);
        let early = a.pin();
        a.free(x, B, 1).unwrap();
        let late = a.pin();
        a.free(y, B, 1).unwrap();
        assert_eq!(a.free_bytes(), 0);
        assert_ne!(a.alloc(B), x);
        // `late` was taken after x's free but before y's: only y waits for it.
        a.unpin(early).unwrap();
        assert_eq!(a.free_bytes(), B);
        assert!(a.limbo_at.contains_key(&y));
        a.unpin(late).unwrap();
        assert_eq!(a.free_bytes(), 2 * B);
        assert!(a.limbo.is_empty() && a.limbo_at.is_empty() && a.pins.is_empty());
    }

    /// Limbo still waiting at a commit is written as that commit's pending
    /// frees and round-trips; the pin closing later frees nothing twice.
    #[test]
    fn limbo_at_a_commit_is_written_as_pending_of_that_commit() {
        let mut a = Allocator::empty();
        let x = a.alloc(B);
        a.alloc(B);
        let pin = a.pin();
        a.free(x, B, 7).unwrap();
        assert_eq!(a.state_as_of(7).pending.len(), 1);
        a.retire_limbo(7);
        let state = a.to_state();
        assert_eq!(state.pending.len(), 1);
        assert_eq!(
            (state.pending[0].freed_in, state.pending[0].range.offset),
            (7, x)
        );
        assert_eq!(state, a.state_as_of(7));
        let back = Allocator::from_state(&state, a.data_end()).unwrap();
        assert_eq!(back.to_state(), state);
        a.unpin(pin).unwrap();
        assert_eq!(a.free_bytes(), 0);
        assert_eq!(a.to_state(), state);
    }

    /// A free over limbo, whole or in part, is refused and changes nothing.
    #[test]
    fn a_double_free_against_limbo_is_refused() {
        let mut a = Allocator::empty();
        let x = a.alloc(2 * B);
        a.alloc(B);
        let _pin = a.pin();
        a.free(x, 2 * B, 1).unwrap();
        let before = (a.to_state(), a.limbo_at.clone(), a.limbo.len(), a.free_gen);
        for (off, len) in [(x, 2 * B), (x, B), (x + B, B), (x + B, 2 * B)] {
            assert!(refused(a.free(off, len, 1)), "limbo: {off}+{len}");
            assert_eq!(
                (a.to_state(), a.limbo_at.clone(), a.limbo.len(), a.free_gen),
                before
            );
        }
    }

    #[derive(Debug, Clone)]
    enum PinOp {
        Alloc(u64),
        Free(usize),
        Commit,
        Pin,
        Unpin(usize),
    }

    fn pin_op() -> impl Strategy<Value = PinOp> {
        prop_oneof![
            3 => (1u64..4 * B).prop_map(PinOp::Alloc),
            3 => any::<usize>().prop_map(PinOp::Free),
            1 => Just(PinOp::Commit),
            1 => Just(PinOp::Pin),
            1 => any::<usize>().prop_map(PinOp::Unpin),
        ]
    }

    /// (offset, block length) pairs.
    type Ranges = Vec<(u64, u64)>;

    fn overlaps(set: &[(u64, u64)], off: u64, len: u64) -> Option<(u64, u64)> {
        set.iter()
            .copied()
            .find(|&(o, l)| off < o + l && o < off + len)
    }

    #[derive(Debug, Clone)]
    enum Op {
        Alloc(u64),
        Free(usize),
        Commit,
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (1u64..5 * B).prop_map(Op::Alloc),
            any::<usize>().prop_map(Op::Free),
            Just(Op::Commit),
        ]
    }

    /// Which of `0..BLOCKS` is free, pending or held by a caller, by plain
    /// lists: what the allocator's ordered structures must agree with.
    const BLOCKS: u64 = 24;

    #[derive(Debug, Clone)]
    enum FreeOp {
        /// Frees blocks `at..at + n`.
        Free(u64, u64),
        /// A commit: frees older than this many commits ripen.
        Commit(u64),
    }

    fn free_op() -> impl Strategy<Value = FreeOp> {
        prop_oneof![
            (0..BLOCKS, 1u64..5).prop_map(|(at, n)| FreeOp::Free(at, n)),
            (0u64..3).prop_map(FreeOp::Commit),
        ]
    }

    proptest! {
        /// `free` refuses exactly the ranges that touch free or pending space,
        /// against a list of what was freed, and what it refuses leaves no trace.
        #[test]
        fn a_free_is_refused_exactly_when_it_overlaps(
            ops in proptest::collection::vec(free_op(), 1..120),
        ) {
            let mut a = Allocator::empty();
            for _ in 0..BLOCKS {
                a.alloc(B);
            }
            commit(&mut a, 0);
            let block = |i: u64| DATA_START + i * B;
            let mut gone: Vec<(u64, u64)> = Vec::new();
            let mut seq = 1u64;
            for op in ops {
                match op {
                    FreeOp::Free(at, n) => {
                        let n = n.min(BLOCKS - at);
                        let hits = gone.iter().any(|&(_, b)| (at..at + n).contains(&b));
                        let before = a.to_state();
                        prop_assert_eq!(refused(a.free(block(at), n * B, seq)), hits);
                        if hits {
                            prop_assert_eq!(a.to_state(), before);
                        } else {
                            gone.extend((at..at + n).map(|b| (seq, b)));
                        }
                    }
                    FreeOp::Commit(back) => {
                        seq += 1;
                        a.release(seq.saturating_sub(back)).unwrap();
                    }
                }
            }
            let state = a.to_state();
            let held: u64 = state.free.iter().map(|r| r.len).sum::<u64>()
                + state.pending.iter().map(|p| p.range.len).sum::<u64>();
            prop_assert_eq!(held, gone.len() as u64 * B);
            let back = Allocator::from_state(&state, a.data_end()).unwrap();
            prop_assert_eq!(back.pending_at, a.pending_at);
        }

        /// The reuse rule as a property (I1-I4). An allocation never lands
        /// on space that is live now, was live at one of the last
        /// `ROOT_RING_LEN` commits (a rollback root may read it), or was live
        /// when an open pin was taken (its snapshot may read it). D6: a pin
        /// guards committed space only through the ring, so a pin that has
        /// seen `ROOT_RING_LEN` commits guards nothing more. After every
        /// commit the written state round-trips and accounts for every block:
        /// free + pending + live = the extent area.
        #[test]
        fn reuse_never_reaches_what_a_root_or_a_pin_may_read(
            ops in proptest::collection::vec(pin_op(), 1..250),
        ) {
            let ring = chonkfs_format::ROOT_RING_LEN;
            let mut a = Allocator::empty();
            let mut live: Vec<(u64, u64)> = Vec::new();
            // Newest first; like `Store::create`, the image starts with the
            // empty root of commit 1.
            let mut roots: std::collections::VecDeque<Ranges> = [Vec::new()].into();
            // (generation, live when taken, commits seen since)
            let mut pins: Vec<(u64, Ranges, usize)> = Vec::new();
            let mut seq = 1u64;
            for op in ops {
                match op {
                    PinOp::Alloc(len) => {
                        let off = a.alloc(len);
                        let len = blocks_for(len);
                        if let Some(o) = overlaps(&live, off, len) {
                            prop_assert!(false, "{off}+{len} overlaps live {o:?}");
                        }
                        for (k, root) in roots.iter().enumerate() {
                            if let Some(o) = overlaps(root, off, len) {
                                prop_assert!(false, "{off}+{len} overlaps root -{k}: {o:?}");
                            }
                        }
                        for (g, seen, commits) in &pins {
                            if *commits < ring
                                && let Some(o) = overlaps(seen, off, len)
                            {
                                prop_assert!(false, "{off}+{len} overlaps pin {g}: {o:?}");
                            }
                        }
                        live.push((off, len));
                    }
                    PinOp::Free(i) if !live.is_empty() => {
                        let (o, l) = live.swap_remove(i % live.len());
                        a.free(o, l, seq + 1).unwrap();
                    }
                    PinOp::Free(_) => {}
                    PinOp::Pin => pins.push((a.pin(), live.clone(), 0)),
                    PinOp::Unpin(i) if !pins.is_empty() => {
                        let (g, _, _) = pins.swap_remove(i % pins.len());
                        a.unpin(g).unwrap();
                    }
                    PinOp::Unpin(_) => {}
                    PinOp::Commit => {
                        // As `Store::commit_locked` does it, minus the state's
                        // own copies.
                        seq += 1;
                        a.retire_limbo(seq);
                        a.trim_tail();
                        let state = a.to_state();
                        a.forget_fresh();
                        roots.push_front(live.clone());
                        roots.truncate(ring);
                        // The oldest kept root, as `commit_locked` releases.
                        a.release(seq + 1 - roots.len() as u64).unwrap();
                        for p in &mut pins {
                            p.2 += 1;
                        }
                        let back = Allocator::from_state(&state, a.data_end()).unwrap();
                        prop_assert_eq!(back.to_state(), state.clone());
                        let held = state.free.iter().map(|r| r.len).sum::<u64>()
                            + state.pending.iter().map(|p| p.range.len).sum::<u64>()
                            + live.iter().map(|&(_, l)| l).sum::<u64>();
                        prop_assert_eq!(held, a.data_end() - DATA_START);
                    }
                }
            }
        }

        /// Live allocations never overlap, and a state round-trip through
        /// AllocState preserves the allocator exactly.
        #[test]
        fn live_extents_never_overlap(ops in proptest::collection::vec(op(), 1..200)) {
            let mut a = Allocator::empty();
            let mut live: Vec<(u64, u64)> = Vec::new();
            let mut seq = 1u64;
            for op in ops {
                match op {
                    Op::Alloc(len) => {
                        let off = a.alloc(len);
                        let len = blocks_for(len);
                        for &(o, l) in &live {
                            prop_assert!(off + len <= o || o + l <= off, "{off}+{len} overlaps {o}+{l}");
                        }
                        live.push((off, len));
                    }
                    Op::Free(i) if !live.is_empty() => {
                        let (o, l) = live.swap_remove(i % live.len());
                        a.free(o, l, seq).unwrap();
                    }
                    Op::Free(_) => {}
                    Op::Commit => {
                        seq += 1;
                        commit(&mut a, seq);
                        a.release(seq.saturating_sub(8)).unwrap();
                        a.trim_tail();
                        let back = Allocator::from_state(&a.to_state(), a.data_end()).unwrap();
                        prop_assert_eq!(back.to_state(), a.to_state());
                    }
                }
            }
        }
    }
}
