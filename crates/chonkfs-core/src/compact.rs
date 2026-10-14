//! Giving space back to the host: relocation and compaction.
//!
//! The allocator fills gaps first and trims free space off the end of the
//! file at every commit, but a live extent near the end pins everything
//! below it. **Relocation** copies live extents from the top of the image
//! into free gaps lower down and repoints their one referrer: a kind-1
//! mapping row (under its file's stripe lock, as writes take it) or a pack
//! row (packs are named by id, so their chunks and mappings don't change).
//! Each move compares the row with the scan inside its own transaction and
//! leaves an extent whose row changed (C-CAS: the user's change wins); the
//! old copy is freed after the commit, like any replaced extent (I-DEFER).
//! Relocation only lowers offsets (`write_extent_below`, never an append) and
//! drops no history, so it is safe on a volume in use.
//!
//! Freed space waits for the rollback ring (8 roots) before it is reused or
//! trimmed. **Compaction** (`Volume::compact`, offline only) doesn't wait: it
//! drops every root but the newest (D6), relocates, commits, and moves
//! metadata blocks down at a commit (`Meta::commit_relocating`), pass after
//! pass until nothing moves and the end stops falling, then closes the image
//! with a ring of one root and the file cut to its live data.

use std::sync::atomic::Ordering;
use std::sync::{Arc, TryLockError};

use chonkfs_format::{
    DATA_START, ExtentMapping, ExtentRef, HEADER_SIZE, Mapping, MetaPageTable, MirrorRef, Range,
    decode_extmap_key, decode_pack_key, extmap_key, pack_key,
};
use chonkfs_store::Store;
use chonkfs_vfs::VfsError;
use redb::ReadableTable;

use crate::commit::{Committer, not_in_epoch};
use crate::data::Fresh;
use crate::error::{CoreError, Result, vfs};
use crate::progress::{Progress, Unit};
use crate::release::release;
use crate::schema::{EXTMAP, PACK, Tables, find_pack, open_optional};
use crate::squeeze::Squeezer;
use crate::volume::{Outcome, Shared, Volume};

/// Compaction stops after this many passes even if the end is still falling
/// (each pass at least halves what is left to gain in practice; the cap only
/// guards against a pathological layout).
pub(crate) const MAX_COMPACT_PASSES: u32 = 16;

/// What a relocation pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelocateReport {
    /// Extents moved to a lower offset.
    pub extents_moved: u64,
    /// Their stored bytes.
    pub bytes_moved: u64,
    /// Extents left alone because their row changed (or their bytes couldn't
    /// be read) between the scan and the move.
    pub skipped: u64,
    /// Extents left alone because no free gap below them fits.
    pub no_room: u64,
}

/// What [`Volume::compact`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactReport {
    /// Relocation passes run.
    pub passes: u32,
    /// Extents moved down, over all passes, and their bytes.
    pub extents_moved: u64,
    /// Stored bytes of the extents moved.
    pub bytes_moved: u64,
    /// Image file length before.
    pub len_before: u64,
    /// Image file length after.
    pub len_after: u64,
    /// Older roots discarded (the rollback history the image had).
    pub roots_discarded: u64,
    /// Logical length of the metadata database before redb's own
    /// compaction, and after it (holes and redb's free pages included).
    pub meta_len_before: u64,
    /// See `meta_len_before`.
    pub meta_len_after: u64,
}

/// A live extent and the row that names it.
#[derive(Debug, Clone, Copy)]
enum Item {
    /// The kind-1 mapping of `ino` at file offset `at`.
    Block {
        ino: u64,
        at: u64,
        row: ExtentMapping,
    },
    /// Pack `id`, stored in `extent`.
    Pack { id: u64, extent: ExtentRef },
}

impl Item {
    fn extent(&self) -> ExtentRef {
        match self {
            Self::Block { row, .. } => row.extent,
            Self::Pack { extent, .. } => *extent,
        }
    }
}

/// How one move went.
enum Step {
    Moved,
    Skipped,
    NoRoom,
}

impl Volume {
    /// Moves live data extents from the top of the image into free gaps
    /// lower down, so that later commits can trim the file. Keeps every
    /// rollback root (moved-from space is reused only once the ring lets go
    /// of it), changes no file's content or attributes, and is safe while
    /// the volume is in use. Metadata blocks move only during
    /// [`compact`](Self::compact).
    ///
    /// Like a squeeze pass, its changes never arm the committer, and it
    /// commits once at its end if it moved anything (I-RING).
    ///
    /// Fails with `ReadOnly` on a read-only volume, `Busy` while a squeeze
    /// pass runs, and [`CoreError::LockOrder`] from inside an epoch section.
    pub fn relocate(&self) -> Result<RelocateReport> {
        let s = &self.shared;
        not_in_epoch("relocation inside an epoch section")?;
        if s.read_only {
            return vfs(VfsError::ReadOnly);
        }
        s.check_failed()?;
        let _engine = match s.squeeze_lock.try_lock() {
            Ok(g) => g,
            // The guard protects no data.
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => return vfs(VfsError::Busy),
        };
        let report = s.relocate_pass(&crate::squeeze::never, None)?;
        if s.bg_dirty.load(Ordering::Acquire) {
            s.commit_now()?;
        }
        Ok(report)
    }

    /// Shrinks the image file to about its live data, and closes the volume.
    ///
    /// **Discards the rollback history**: afterwards the image keeps only its
    /// newest root, so `chonkfs check --rollback 1` and a rollback mount
    /// have nothing to go back to (D6). Space that older roots still pinned
    /// (data squeeze replaced, files deleted) is reused at once.
    ///
    /// Offline only: the volume must not serve (or have served) a session,
    /// and this must be its last owner; else `InUse` (the volume is still
    /// closed as by [`close`](Self::close) if it is the last owner). Fails
    /// with `ReadOnly` on a read-only volume. A failure partway leaves the
    /// image at its last commit, which is consistent: every pass commits
    /// whole moves only.
    pub fn compact(self) -> Result<CompactReport> {
        self.compact_with(None)
    }

    /// [`compact`](Self::compact), publishing its passes to `progress`
    /// (phase `"compacting"`, counting passes, with a note per pass).
    pub fn compact_with(self, progress: Option<&Progress>) -> Result<CompactReport> {
        if self.committer.was_started() {
            // Served a mount: refuse, but don't leave the image looking crashed.
            let closed = self.close();
            return Err(closed.err().unwrap_or(CoreError::InUse));
        }
        let Self {
            squeezer,
            committer,
            shared,
        } = self;
        drop(squeezer);
        drop(committer);
        let mut shared = Arc::try_unwrap(shared).map_err(|_| CoreError::InUse)?;
        if shared.read_only {
            return vfs(VfsError::ReadOnly);
        }
        shared.check_failed()?;
        let mut report = CompactReport::default();
        if let Err(e) = shared.compact_passes(&mut report, progress) {
            // Every pass commits whole moves only: close at the last commit
            // (a failed commit makes this fail too, leaving that commit).
            let vol = Volume {
                squeezer: Squeezer::new(None),
                committer: Committer::default(),
                shared: Arc::new(shared),
            };
            if let Err(close) = vol.close() {
                tracing::warn!(error = %close, "closing after a failed compaction failed");
            }
            return Err(e);
        }
        report.len_after = shared.close_compacted()?;
        Ok(report)
    }
}

impl Shared {
    /// One relocation pass; see [`Volume::relocate`]. Only extents that end
    /// above `data_end − free bytes` move: below that line every gap is
    /// eventually filled by something from above it.
    ///
    /// `stop` is checked before every move; once it says so the pass fails
    /// with [`CoreError::Interrupted`], keeping the moves made so far (each
    /// is whole). With a `budget`, the pass ends once it moved that many
    /// bytes (the background service's per-pass bound).
    pub(crate) fn relocate_pass(
        &self,
        stop: crate::squeeze::Stop<'_>,
        budget: Option<u64>,
    ) -> Result<RelocateReport> {
        let store = self.meta.store();
        let mut report = RelocateReport::default();
        let free = store.free_bytes()?;
        if free == 0 {
            return Ok(report);
        }
        let line = store.data_end()?.saturating_sub(free);
        let mut items = self.relocation_items(line)?;
        items.sort_by_key(|it| std::cmp::Reverse(it.extent().offset));
        // A length that found no room: anything at least as long, lower
        // down, finds none either (the first gap that fits it is no lower,
        // and this pass only takes space). Skipped without reading it.
        let mut no_room_len = u32::MAX;
        for item in items {
            if stop() {
                return Err(CoreError::Interrupted);
            }
            if budget.is_some_and(|b| report.bytes_moved >= b) {
                break;
            }
            let len = item.extent().len;
            if len >= no_room_len {
                report.no_room += 1;
                continue;
            }
            match self.relocate_one(item)? {
                Step::Moved => {
                    report.extents_moved += 1;
                    report.bytes_moved += u64::from(len);
                }
                Step::Skipped => report.skipped += 1,
                Step::NoRoom => {
                    report.no_room += 1;
                    no_room_len = len;
                }
            }
        }
        Ok(report)
    }

    /// Every live extent that ends above `line`: kind-1 mappings and packs.
    /// One snapshot, closed before anything moves.
    fn relocation_items(&self, line: u64) -> Result<Vec<Item>> {
        let high = |e: &ExtentRef| e.offset + u64::from(e.len) > line;
        let txn = self.read_txn()?;
        let mut items = Vec::new();
        for row in txn.open_table(EXTMAP)?.iter()? {
            let (k, v) = row?;
            let (ino, at) = decode_extmap_key(k.value())?;
            if let Mapping::Direct(row) = Mapping::decode(v.value())?
                && high(&row.extent)
            {
                items.push(Item::Block { ino, at, row });
            }
        }
        if let Some(packs) = open_optional(&txn, PACK)? {
            for row in packs.iter()? {
                let (k, v) = row?;
                let rec = chonkfs_format::PackRecord::decode(v.value())?;
                if high(&rec.extent) {
                    items.push(Item::Pack {
                        id: decode_pack_key(k.value())?,
                        extent: rec.extent,
                    });
                }
            }
        }
        Ok(items)
    }

    /// Moves one extent: one epoch section (plus the file's stripe for a
    /// kind-1 mapping), the copy, one transaction that repoints the row if
    /// it is still the scanned one.
    fn relocate_one(&self, item: Item) -> Result<Step> {
        // Nothing is held here, so a test can change the row first.
        self.race_point("relocate:before-apply");
        self.epoch_section(|| {
            let _stripe = match item {
                Item::Block { ino, .. } => Some(self.locks.lock(ino)),
                Item::Pack { .. } => None,
            };
            let store = self.meta.store();
            let old = item.extent();
            let bytes = match store.read_extent(&old) {
                Ok(b) => b,
                Err(e) => {
                    // Replaced (and reused) since the scan, or damaged: either
                    // way not something to copy.
                    tracing::warn!(offset = old.offset, error = %e, "relocation: extent unreadable; left alone");
                    return Ok(Step::Skipped);
                }
            };
            let Some(new) = store.write_extent_below(&bytes, old.offset)? else {
                return Ok(Step::NoRoom);
            };
            let mut fresh = Fresh::new(store);
            fresh.push(new);
            let mut freed = Vec::new();
            let moved = self.run_background_txn(|t| repoint(t, &item, new, &mut freed))?;
            if !moved {
                // Unreferenced: returned now (C-LEAK).
                return Ok(Step::Skipped);
            }
            fresh.keep();
            self.free_extents(&freed);
            Ok(Step::Moved)
        })
    }

    /// The passes of [`Volume::compact`], with `self` the only owner: redb's
    /// own compaction first, then relocation passes.
    ///
    /// redb's compaction goes first (C-COMPACT-ORDER): it shrinks redb's
    /// file and rewrites many metadata blocks, so the passes must see the
    /// metadata at its final size, and it must not leave its dropped blocks
    /// pending at the last commit, where they would pin the space the
    /// closing commit's page table and allocator state then take.
    fn compact_passes(
        &mut self,
        report: &mut CompactReport,
        progress: Option<&Progress>,
    ) -> Result<()> {
        if let Some(p) = progress {
            p.phase("compacting", None, Unit::Items);
        }
        self.commit_now()?;
        report.len_before = file_len(self.meta.store())?;
        // The history the image had: the commit below adds a root of ours.
        report.roots_discarded = self.meta.store().header()?.roots.len().saturating_sub(1) as u64;
        report.meta_len_before = self.meta.logical_len()?;
        // No read transaction lives here (sole owner, no squeeze snapshot),
        // so redb doesn't refuse; if it does, nothing changed.
        let shrunk = tracing::debug_span!("redb.compact").in_scope(|| self.meta.compact())?;
        report.meta_len_after = self.meta.logical_len()?;
        tracing::debug!(
            shrunk,
            before = report.meta_len_before,
            after = report.meta_len_after,
            "redb compaction"
        );
        // Flush what redb rewrote, so the first pass's `drop_history` can
        // release the old copies before anything is measured.
        self.commit_compacting(None)?;
        let store = self.meta.store();
        let mut end = store.data_end()?;
        for pass in 1..=MAX_COMPACT_PASSES {
            store.drop_history()?;
            let moved = self.relocate_pass(&crate::squeeze::never, None)?;
            report.extents_moved += moved.extents_moved;
            report.bytes_moved += moved.bytes_moved;
            if moved.extents_moved > 0 {
                // Commit the moves and let go of the space they left, so the
                // metadata blocks can use it too.
                self.commit_compacting(None)?;
                store.drop_history()?;
            }
            self.commit_compacting(metadata_threshold(store)?)?;
            // And let go of what that moved, so the end can be measured: a
            // commit trims only space that is already free.
            store.drop_history()?;
            self.commit_compacting(None)?;
            report.passes = pass;
            self.race_point("compact:pass");
            let now = store.data_end()?;
            if let Some(p) = progress {
                p.set_done(u64::from(pass));
                p.note(format!(
                    "pass {pass}: {} extents moved, data ends at {now} bytes",
                    moved.extents_moved
                ));
            }
            tracing::debug!(
                pass,
                moved = moved.extents_moved,
                end = now,
                "compaction pass"
            );
            if moved.extents_moved == 0 && now >= end {
                break;
            }
            end = now;
        }
        Ok(())
    }

    /// Closes a compacted volume (as `Volume::close`) so that the image
    /// keeps one root and no free tail; returns the final file length.
    fn close_compacted(self) -> Result<u64> {
        self.check_failed()?;
        self.refs.clear();
        self.handles.clear();
        self.purge_orphans()?;
        // What the last pass left behind becomes free, so the closing
        // commit trims it off the end...
        self.meta.store().drop_history()?;
        let store = self.meta.close()?;
        // ...and the closing commit's own predecessor goes too.
        store.drop_history()?;
        let len = file_len(&store)?;
        Arc::into_inner(store).ok_or(CoreError::InUse)?.close()?;
        Ok(len)
    }
}

/// Repoints `item`'s row at `new` if it still names the scanned extent;
/// `Unchanged(false)` (nothing written) otherwise.
fn repoint(
    t: &mut Tables<'_>,
    item: &Item,
    new: ExtentRef,
    freed: &mut Vec<ExtentRef>,
) -> Result<Outcome<bool>> {
    match *item {
        Item::Block { ino, at, row } => {
            let key = extmap_key(ino, at);
            let planned = Mapping::Direct(row);
            let same = t
                .extmap
                .get(key.as_slice())?
                .is_some_and(|v| v.value() == planned.encode().as_slice());
            if !same {
                return Ok(Outcome::Unchanged(false));
            }
            let moved = Mapping::Direct(ExtentMapping { extent: new, ..row });
            t.extmap.insert(key.as_slice(), moved.encode().as_slice())?;
            // The old row is replaced: its extent goes the usual way
            // (C-RELEASE).
            release(t, &planned, freed)?;
        }
        Item::Pack { id, extent } => {
            let packed = t.packed.as_mut().ok_or_else(|| {
                CoreError::Corrupt("a pack row on an image without the packed tables".into())
            })?;
            let Some(mut rec) = find_pack(Some(&packed.pack), id)? else {
                return Ok(Outcome::Unchanged(false));
            };
            if rec.extent != extent {
                return Ok(Outcome::Unchanged(false));
            }
            // Only the place changes; live bytes are whatever they are now.
            rec.extent = new;
            packed
                .pack
                .insert(pack_key(id).as_slice(), rec.encode().as_slice())?;
            // The pack's old copy: no row names it any more.
            freed.push(extent);
        }
    }
    Ok(Outcome::Changed(true))
}

/// The file length of a committed image: the extent area, then the tail
/// header.
fn file_len(store: &Store) -> Result<u64> {
    Ok(store.data_end()? + HEADER_SIZE as u64)
}

/// Where `commit_relocating` should start moving metadata blocks, given the
/// image's metadata and free gaps now; `None` if no block can move down.
fn metadata_threshold(store: &Store) -> Result<Option<u64>> {
    let Some(root) = store.meta_root()? else {
        return Ok(None);
    };
    let table = MetaPageTable::decode(&store.read_mirrored(&root)?)?;
    let blocks: Vec<&MirrorRef> = table.blocks.iter().flatten().map(|b| &b.mirror).collect();
    Ok(threshold(&blocks, &store.alloc_state()?.free))
}

/// The lowest `above` such that the blocks with a copy at or above it fit,
/// first fit, into free gaps that end at or below it, or `None`.
///
/// `commit_relocating(above)` rewrites every such block (both copies), and
/// the allocator takes the lowest gap that fits each copy; so if the gaps
/// below `above` have room for all of them, every rewritten copy lands below
/// `above`: metadata only ever moves down. Room is counted in whole copy
/// slots per gap, which is exactly what first fit uses up for equal-sized
/// copies. Lowering `above` adds blocks and takes gaps away, so the blocks
/// that fit form a prefix of the highest ones: the scan stops at the first
/// that doesn't. The page table and the allocator state are written after
/// the blocks and don't take their room.
fn threshold(blocks: &[&MirrorRef], free: &[Range]) -> Option<u64> {
    let slot = blocks
        .iter()
        .flat_map(|m| m.copies.iter())
        .map(|c| u64::from(c.len).div_ceil(4096) * 4096)
        .max()?;
    let mut highs: Vec<(u64, u64)> = blocks
        .iter()
        .filter_map(|m| {
            let hi = m.copies.iter().map(|c| c.offset).max()?;
            Some((hi, m.copies.len() as u64))
        })
        .collect();
    highs.sort_unstable_by(|a, b| b.cmp(a));
    // Free gaps by end, with running slot counts.
    let mut gaps: Vec<(u64, u64)> = free
        .iter()
        .filter(|r| r.offset >= DATA_START)
        .map(|r| (r.offset + r.len, r.len / slot))
        .collect();
    gaps.sort_unstable();
    let mut room = Vec::with_capacity(gaps.len());
    let mut total = 0u64;
    for (end, slots) in &gaps {
        total += slots;
        room.push((*end, total));
    }
    let room_below = |above: u64| {
        let n = room.partition_point(|(end, _)| *end <= above);
        n.checked_sub(1).map_or(0, |i| room[i].1)
    };
    let mut best = None;
    let mut need = 0u64;
    let mut i = 0;
    while let Some(&(above, _)) = highs.get(i) {
        // Every block with this same highest offset moves together.
        while let Some(&(hi, copies)) = highs.get(i)
            && hi == above
        {
            need += copies;
            i += 1;
        }
        if room_below(above) < need {
            break;
        }
        best = Some(above);
    }
    best
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_format::Checksum;

    use super::*;

    const SLOT: u64 = 16 * 1024;

    fn block(a: u64, b: u64) -> MirrorRef {
        let copy = |offset| ExtentRef {
            slice_id: 0,
            len: SLOT as u32,
            offset,
            checksum: Checksum::of(b""),
        };
        MirrorRef {
            copies: [copy(a), copy(b)],
        }
    }

    fn gap(offset: u64, len: u64) -> Range {
        Range {
            slice_id: 0,
            offset,
            len,
        }
    }

    #[test]
    fn the_threshold_moves_only_what_fits_below_it() {
        let base = DATA_START;
        // Four blocks high up; a gap with room for exactly two blocks low down.
        let blocks = [
            block(base + 100 * SLOT, base + 101 * SLOT),
            block(base + 102 * SLOT, base + 103 * SLOT),
            block(base + 104 * SLOT, base + 105 * SLOT),
            block(base + 106 * SLOT, base + 107 * SLOT),
        ];
        let refs: Vec<&MirrorRef> = blocks.iter().collect();
        let free = [gap(base, 4 * SLOT + 4096)];
        // The two highest blocks fit below the higher one's top copy...
        assert_eq!(threshold(&refs, &free), Some(base + 105 * SLOT));
        // ...all four fit with room for eight copies.
        let free = [gap(base, 8 * SLOT)];
        assert_eq!(threshold(&refs, &free), Some(base + 101 * SLOT));
        // No gap below anything: nothing moves.
        assert_eq!(threshold(&refs, &[gap(base + 200 * SLOT, 8 * SLOT)]), None);
        // Small gaps hold no copy.
        assert_eq!(threshold(&refs, &[gap(base, SLOT - 4096)]), None);
        assert_eq!(threshold(&[], &free), None);
    }

    #[test]
    fn a_gap_above_the_threshold_does_not_count() {
        let base = DATA_START;
        let blocks = [block(base + 10 * SLOT, base + 50 * SLOT)];
        let refs: Vec<&MirrorRef> = blocks.iter().collect();
        // Room for two copies, but it ends past the block's top copy.
        assert_eq!(threshold(&refs, &[gap(base + 49 * SLOT, SLOT)]), None);
        assert_eq!(
            threshold(&refs, &[gap(base + 20 * SLOT, 2 * SLOT)]),
            Some(base + 50 * SLOT)
        );
    }
}
