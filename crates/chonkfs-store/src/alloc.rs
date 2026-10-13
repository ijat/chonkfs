//! Block allocator: fill free gaps first, then append (DESIGN.md §4.1).
//!
//! Freed space isn't reusable straight away. A range freed while building
//! commit `S` is still referenced by older roots, and the image keeps the last
//! [`ROOT_RING_LEN`](chonkfs_format::ROOT_RING_LEN) roots for rollback. So
//! frees wait in `pending` until every root in the on-disk ring is at least
//! `S`, which also guarantees the freeing commit is durable.

use std::collections::BTreeMap;

use chonkfs_format::{AllocState, BLOCK_SIZE, DATA_START, PendingFree, Range};

use crate::error::{Result, StoreError};

/// v1 images have exactly one slice (DESIGN.md §4.4).
pub(crate) const SLICE_ID: u32 = 0;

#[derive(Debug, Clone)]
pub(crate) struct Allocator {
    /// offset → length of reusable gaps; coalesced, non-overlapping.
    free: BTreeMap<u64, u64>,
    pending: Vec<PendingFree>,
    /// End of the extent area; appends happen here.
    data_end: u64,
}

/// Rounds a byte length up to whole blocks.
pub(crate) fn blocks_for(len: u64) -> u64 {
    len.div_ceil(BLOCK_SIZE) * BLOCK_SIZE
}

impl Allocator {
    pub(crate) fn empty() -> Self {
        Self {
            free: BTreeMap::new(),
            pending: Vec::new(),
            data_end: DATA_START,
        }
    }

    /// Rebuilds the allocator from a committed state, rejecting anything
    /// that would let two extents share space.
    pub(crate) fn from_state(state: &AllocState, data_end: u64) -> Result<Self> {
        let bad = |msg: String| Err(StoreError::AllocatorCorrupt(msg));
        if data_end < DATA_START || !data_end.is_multiple_of(BLOCK_SIZE) {
            return bad(format!("data end {data_end} is not a valid offset"));
        }
        let mut a = Self {
            free: BTreeMap::new(),
            pending: Vec::new(),
            data_end,
        };
        for r in &state.free {
            a.check_range(r)?;
            a.insert_free(r.offset, r.len)?;
        }
        for p in &state.pending {
            a.check_range(&p.range)?;
        }
        a.pending = state.pending.clone();
        Ok(a)
    }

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
        match hit {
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
        }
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
        if offset.checked_add(len) == Some(self.data_end) {
            self.data_end = offset;
            Ok(())
        } else {
            self.insert_free(offset, len)
        }
    }

    /// Queues a range freed by the commit being built (`freed_in`).
    pub(crate) fn free(&mut self, offset: u64, len: u64, freed_in: u64) -> Result<()> {
        let range = Range {
            slice_id: SLICE_ID,
            offset,
            len: blocks_for(len),
        };
        self.check_range(&range)?;
        self.pending.push(PendingFree { freed_in, range });
        Ok(())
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
            self.insert_free(p.range.offset, p.range.len)?;
        }
        Ok(())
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
        if let Some((&p_off, &p_len)) = self.free.range(..end).next_back()
            && p_off + p_len > off
        {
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

    #[test]
    fn appends_then_fills_gaps() {
        let mut a = Allocator::empty();
        let x = a.alloc(10);
        let y = a.alloc(B + 1);
        assert_eq!((x, y), (DATA_START, DATA_START + B));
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
        for &o in offs.iter().rev() {
            a.free(o, B, 1).unwrap();
        }
        a.release(1).unwrap();
        assert_eq!(a.to_state().free.len(), 1);
        a.trim_tail();
        assert_eq!(a.data_end(), DATA_START);
    }

    #[test]
    fn rejects_double_free() {
        let mut a = Allocator::empty();
        let x = a.alloc(B);
        a.alloc(B);
        a.free(x, B, 1).unwrap();
        a.free(x, B, 2).unwrap();
        assert!(a.release(2).is_err());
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

    proptest! {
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
