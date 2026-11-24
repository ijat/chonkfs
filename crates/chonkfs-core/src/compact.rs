//! Giving space back to the host: relocation and compaction.
//!
//! The allocator fills gaps first and trims free space off the end of the
//! file at every commit, but a live extent near the end pins everything
//! below it. **Relocation** copies live extents from the top of the image
//! into free gaps lower down and repoints their one referrer: a kind-1
//! mapping row (under its file's stripe lock, as writes take it), a pack row
//! (packs are named by id, so their chunks and mappings don't change, and a
//! recovery row still binds: it doesn't record where the pack is), or a
//! recovery row's parity extent.
//! Each move compares the row with the scan inside its own transaction and
//! leaves an extent whose row changed (C-CAS: the user's change wins); the
//! old copy is freed after the commit, like any replaced extent (I-DEFER).
//! Relocation only lowers offsets (`write_extent_below`, never an append) and
//! drops no history, so it is safe on a volume in use.
//!
//! Space a root once referenced waits for the rollback ring (8 roots) before
//! it is reused or trimmed; space written and replaced between two commits
//! (no root saw it) is reused at once, unless a reader's pin holds it. **Compaction** (`Volume::compact`, offline only) doesn't wait: it
//! drops every root but the newest (D6), relocates, commits, and moves
//! metadata blocks down at a commit (`Meta::commit_relocating`), pass after
//! pass until nothing moves and the end stops falling, then closes the image
//! with a ring of one root and the file cut to its live data.

use std::ops::Bound;
use std::sync::atomic::Ordering;
use std::sync::{Arc, TryLockError};

use chonkfs_format::{
    BLOCK_SIZE as EXTENT_BLOCK, DATA_START, ExtentMapping, ExtentRef, HEADER_SIZE, Mapping,
    MirrorRef, Range, decode_extmap_key, decode_pack_key, extmap_key, pack_key,
};
use chonkfs_store::Store;
use chonkfs_vfs::VfsError;
use redb::ReadableTable;

use crate::checked::{Checked, KeyOrder};
use crate::commit::{Committer, not_in_epoch};
use crate::data::Fresh;
use crate::error::{CoreError, Result, vfs};
use crate::progress::{Progress, Unit};
use crate::release::release;
use crate::schema::{
    EXTMAP, PACK, RECOVERY, Tables, decode_recovery, find_pack, find_recovery, open_optional,
};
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
    /// Logical length of the metadata database (redb's file, holes and
    /// redb's free pages included) before redb's own compaction.
    pub meta_len_before: u64,
    /// The same in the closed image: after the passes, the second redb
    /// compaction and the close.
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
    /// The parity of pack `pack`, stored in `extent`.
    Parity { pack: u64, extent: ExtentRef },
}

impl Item {
    fn extent(&self) -> ExtentRef {
        match self {
            Self::Block { row, .. } => row.extent,
            Self::Pack { extent, .. } | Self::Parity { extent, .. } => *extent,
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
        (report.len_after, report.meta_len_after) = shared.close_compacted()?;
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

    /// Every live extent that ends above `line`: kind-1 mappings, packs and
    /// parity. One snapshot, closed before anything moves. A move frees the old
    /// extent, so with anything to move, rows sharing a block end the pass with
    /// `Corrupt` (the background service gets here with no squeeze unit, and
    /// so with nothing else having looked at those rows).
    fn relocation_items(&self, line: u64) -> Result<Vec<Item>> {
        // Saturating: the rows come from the image.
        let high = |e: &ExtentRef| e.offset.saturating_add(u64::from(e.len)) > line;
        let txn = self.read_txn()?;
        let whole = |scan| KeyOrder::new(scan, (Bound::Unbounded, Bound::Unbounded));
        let mut items = Vec::new();
        for row in Checked::new(
            txn.open_table(EXTMAP)?.iter()?,
            whole("fs.extmap relocation scan"),
        ) {
            let (k, v) = row?;
            let (ino, at) = decode_extmap_key(k.value())?;
            if let Mapping::Direct(row) = Mapping::decode(v.value())?
                && high(&row.extent)
            {
                items.push(Item::Block { ino, at, row });
            }
        }
        if let Some(packs) = open_optional(&txn, PACK)? {
            for row in Checked::new(packs.iter()?, whole("fs.pack relocation scan")) {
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
        if self.recovery
            && let Some(rows) = open_optional(&txn, RECOVERY)?
        {
            for row in Checked::new(rows.iter()?, whole("fs.recovery relocation scan")) {
                let (k, v) = row?;
                let pack = decode_pack_key(k.value())?;
                let extent = decode_recovery(pack, v.value())?.parity;
                if high(&extent) {
                    items.push(Item::Parity { pack, extent });
                }
            }
        }
        if !items.is_empty() {
            crate::squeeze::check_rows(&txn, self.recovery)?;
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
                Item::Pack { .. } | Item::Parity { .. } => None,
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
    /// own compaction and the recompression of raw metadata blocks first,
    /// then relocation passes.
    ///
    /// redb's compaction goes first (C-COMPACT-ORDER): it shrinks redb's
    /// file and rewrites many metadata blocks, so the passes must see the
    /// metadata compacted, and it must not leave its dropped blocks pending
    /// at the last commit, where they would pin the space the closing
    /// commit's page table and allocator state then take. The passes' own
    /// transactions grow redb's file again (compaction leaves it no free
    /// page, so redb doubles it; the new part is holes, mostly), and
    /// [`close_compacted`](Self::close_compacted) trims that.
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
        tracing::debug!(
            shrunk,
            before = report.meta_len_before,
            after = self.meta.logical_len()?,
            "redb compaction"
        );
        // Blocks stored raw that would compress (an upgraded image) are
        // rewritten compressed by the same commit, before the passes
        // measure anything: they change size.
        let recompressed = self.meta.recompress()?;
        tracing::debug!(recompressed, "metadata blocks to store compressed");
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
            self.commit_compacting(metadata_threshold(&self.meta)?)?;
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
    /// keeps one root and no free tail; returns the final file length and
    /// redb's logical length as closed.
    ///
    /// redb is compacted once more right before the close, after the last
    /// write: the passes' transactions regrew its file (see
    /// [`compact_passes`](Self::compact_passes)), and the close keeps that
    /// length unless the pages pinning it move down (measured: 4.9 MB
    /// compacted, 9.7 MB closed without this). Cheap here: only what the
    /// passes wrote moves. A failure there still closes the image (at a
    /// boundary, so it needs no repair), then fails.
    fn close_compacted(mut self) -> Result<(u64, u64)> {
        self.check_failed()?;
        self.refs.clear();
        self.handles.clear();
        self.purge_orphans()?;
        // What the last pass left behind becomes free, so the closing
        // commit trims it off the end...
        self.meta.store().drop_history()?;
        let trimmed = tracing::debug_span!("redb.compact").in_scope(|| self.meta.compact());
        if trimmed.is_ok() {
            // That compaction rewrote blocks. Move them down now: placed by
            // the closing flush alone, their new copies would land above the
            // old ones, and a second compact would still have 82 KB to gain
            // on a tree of 3,000 files with parity (25 KB this way).
            self.commit_compacting(None)?;
            self.meta.store().drop_history()?;
            self.commit_compacting(metadata_threshold(&self.meta)?)?;
            self.meta.store().drop_history()?;
        }
        let (store, meta_len) = self.meta.close_with_len()?;
        // ...and the closing commit's own predecessor goes too.
        store.drop_history()?;
        let len = file_len(&store)?;
        Arc::into_inner(store).ok_or(CoreError::InUse)?.close()?;
        trimmed?;
        Ok((len, meta_len))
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
        Item::Parity { pack, extent } => {
            let rows = t
                .packed
                .as_mut()
                .and_then(|p| p.recovery.as_mut())
                .ok_or_else(|| {
                    CoreError::Corrupt("parity on an image without fs.recovery".into())
                })?;
            let Some(mut row) = find_recovery(Some(&*rows), pack)? else {
                return Ok(Outcome::Unchanged(false));
            };
            if row.parity != extent {
                return Ok(Outcome::Unchanged(false));
            }
            row.parity = new;
            rows.insert(pack_key(pack).as_slice(), row.encode().as_slice())?;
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

/// Where `commit_relocating` should start moving metadata blocks, given
/// where the blocks are as of the last commit and the free gaps now; `None`
/// if no block can move down.
fn metadata_threshold(meta: &chonkfs_meta::Meta) -> Result<Option<u64>> {
    let blocks: Vec<MirrorRef> = meta.block_mirrors()?.into_iter().flatten().collect();
    Ok(threshold(&blocks, &meta.store().alloc_state()?.free))
}

/// The lowest `above` such that every block with a copy at or above it
/// moves below it, or `None`. A heuristic since compressed metadata: the
/// store enforces that blocks only move down (`commit_relocating` moves a
/// block only if both its copies fit below `above`), so a wrong guess can
/// only leave blocks where they are, never move one up.
///
/// The guess is a simulation of what `commit_relocating(above)` does: the
/// blocks with a copy at or above `above`, highest first (ties in block
/// order), each copy rounded up to whole extent blocks and placed first fit
/// into the free gaps, cut off at `above` (an allocation must end at or
/// below it). With copies of different sizes a count of slots per gap can't
/// tell whether they fit (a small copy takes part of a gap a big one
/// needed), so it places them. The page table and the allocator state are
/// written after the blocks and don't take their room.
///
/// Lowering `above` adds blocks and takes gaps away, so the candidates
/// (every block's highest offset) are assumed to fit as a prefix from the
/// top and searched by bisection: O(log B × (B × G)) for B blocks and G
/// gaps. First fit isn't strictly monotone, so the bisection may stop short
/// of the true lowest `above`; the compaction loop's next pass gets
/// another try.
fn threshold(blocks: &[MirrorRef], free: &[Range]) -> Option<u64> {
    let round = |len: u32| u64::from(len).div_ceil(EXTENT_BLOCK) * EXTENT_BLOCK;
    // The flush's order: highest top first; the stable sort keeps block
    // order for ties.
    let mut order: Vec<(u64, [u64; 2])> = blocks
        .iter()
        .map(|m| {
            let [a, b] = &m.copies;
            (a.offset.max(b.offset), [round(a.len), round(b.len)])
        })
        .collect();
    order.sort_by_key(|&(end, _)| std::cmp::Reverse(end));
    let mut gaps: Vec<(u64, u64)> = free
        .iter()
        .filter(|r| r.offset >= DATA_START)
        .map(|r| (r.offset, r.len))
        .collect();
    gaps.sort_unstable();
    // Candidates: each distinct top, with how many blocks reach it.
    let mut candidates: Vec<(u64, usize)> = Vec::new();
    for (i, &(top, _)) in order.iter().enumerate() {
        match candidates.last_mut() {
            Some(last) if last.0 == top => last.1 = i + 1,
            _ => candidates.push((top, i + 1)),
        }
    }
    let fits = |&(above, n): &(u64, usize)| {
        let mut room: Vec<(u64, u64)> = gaps
            .iter()
            .take_while(|(off, _)| *off < above)
            .map(|&(off, len)| (off, len.min(above - off)))
            .collect();
        order[..n].iter().flat_map(|(_, sizes)| sizes).all(|&size| {
            match room.iter_mut().find(|(_, len)| *len >= size) {
                Some((off, len)) => {
                    *off += size;
                    *len -= size;
                    true
                }
                None => false,
            }
        })
    };
    let fitting = candidates.partition_point(fits);
    fitting.checked_sub(1).map(|k| candidates[k].0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_format::Checksum;

    use super::*;

    /// `repoint` of the parity of pack 1, whose row names `row_parity`, for a
    /// scan that saw `seen`; whether it moved, what it queued, and the row
    /// then.
    fn repoint_parity(
        row_parity: Option<ExtentRef>,
        seen: ExtentRef,
        new: ExtentRef,
    ) -> (bool, Vec<ExtentRef>, Option<chonkfs_format::RecoveryRecord>) {
        let f = crate::testing::fixture_configured(
            chonkfs_format::Settings::default(),
            chonkfs_format::FeatureSet {
                ro_compat: chonkfs_format::RO_COMPAT_RECOVERY,
                ..chonkfs_format::CREATE_FEATURES
            },
        );
        if let Some(parity) = row_parity {
            let row = chonkfs_format::RecoveryRecord {
                data: 1,
                parity_shards: 1,
                pack_checksum: Checksum::of(b"pack"),
                parity,
                hashes: vec![[1; 8], [2; 8]],
            };
            crate::testing::put_recovery_row(&f.vol, 1, &row);
        }
        let s = &f.vol.shared;
        let txn = s.meta.begin_write().unwrap();
        let mut freed = Vec::new();
        let moved = {
            let mut t = Tables::open(&txn, s.packed, s.recovery).unwrap();
            let item = Item::Parity {
                pack: 1,
                extent: seen,
            };
            match repoint(&mut t, &item, new, &mut freed).unwrap() {
                Outcome::Changed(m) => {
                    assert!(m);
                    true
                }
                Outcome::Unchanged(m) => {
                    assert!(!m);
                    false
                }
            }
        };
        txn.commit().unwrap();
        let row = crate::testing::recovery_rows(&f.vol)
            .into_iter()
            .next()
            .map(|(_, r)| r);
        (moved, freed, row)
    }

    fn parity_at(offset: u64) -> ExtentRef {
        ExtentRef {
            slice_id: 0,
            len: 4096,
            offset,
            checksum: Checksum::of(b"parity"),
        }
    }

    #[test]
    fn repoint_moves_only_the_parity_it_scanned() {
        let (at, new) = (parity_at(DATA_START + 8192), parity_at(DATA_START));
        // The row is as scanned: only `parity` changes, the old copy is queued.
        let (moved, freed, row) = repoint_parity(Some(at), at, new);
        assert!(moved);
        assert_eq!(freed, vec![at]);
        let row = row.unwrap();
        assert_eq!(row.parity, new);
        assert_eq!(row.hashes, vec![[1; 8], [2; 8]]);
        assert_eq!(row.pack_checksum, Checksum::of(b"pack"));

        // The row moved on or went: nothing changes, nothing is queued.
        let elsewhere = parity_at(DATA_START + 4096);
        let (moved, freed, row) = repoint_parity(Some(elsewhere), at, new);
        assert!(!moved && freed.is_empty());
        assert_eq!(row.unwrap().parity, elsewhere);
        let (moved, freed, row) = repoint_parity(None, at, new);
        assert!(!moved && freed.is_empty() && row.is_none());
    }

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
        let free = [gap(base, 4 * SLOT + 4096)];
        // The two highest blocks fit below the higher one's top copy...
        assert_eq!(threshold(&blocks, &free), Some(base + 105 * SLOT));
        // ...all four fit with room for eight copies.
        let free = [gap(base, 8 * SLOT)];
        assert_eq!(threshold(&blocks, &free), Some(base + 101 * SLOT));
        // No gap below anything: nothing moves.
        assert_eq!(
            threshold(&blocks, &[gap(base + 200 * SLOT, 8 * SLOT)]),
            None
        );
        // Small gaps hold no copy.
        assert_eq!(threshold(&blocks, &[gap(base, SLOT - 4096)]), None);
        assert_eq!(threshold(&[], &free), None);
    }

    fn sized(len: u32, a: u64, b: u64) -> MirrorRef {
        let mut m = block(a, b);
        m.copies.iter_mut().for_each(|c| c.len = len);
        m
    }

    /// Compressed blocks: copies of 4, 8, 12 or 16 KiB. Free bytes are not
    /// room: three 12 KiB gaps hold 36 KiB, but no 16 KiB copy.
    #[test]
    fn copies_of_different_sizes_are_placed_not_counted() {
        let base = DATA_START;
        let k = 4096;
        let gaps = [
            gap(base, 3 * k),
            gap(base + 4 * k, 3 * k),
            gap(base + 8 * k, 3 * k),
        ];
        let raw = [sized(16 * 1024, base + 100 * SLOT, base + 101 * SLOT)];
        assert_eq!(threshold(&raw, &gaps), None);
        // Two 8 KiB copies take two of the gaps' fronts; the 4 KiB pair
        // below them then finds the rest.
        let mixed = [
            sized(8 * 1024, base + 100 * SLOT, base + 101 * SLOT),
            sized(4 * 1024, base + 90 * SLOT, base + 91 * SLOT),
            sized(12 * 1024, base + 80 * SLOT, base + 81 * SLOT),
        ];
        assert_eq!(threshold(&mixed, &gaps), Some(base + 91 * SLOT));
        // With one bigger gap the 12 KiB pair fits too.
        let roomy = [
            gap(base, 3 * k),
            gap(base + 4 * k, 3 * k),
            gap(base + 8 * k, 9 * k),
        ];
        assert_eq!(threshold(&mixed, &roomy), Some(base + 81 * SLOT));
    }

    #[test]
    fn a_gap_above_the_threshold_does_not_count() {
        let base = DATA_START;
        let blocks = [block(base + 10 * SLOT, base + 50 * SLOT)];
        // Room for two copies, but it ends past the block's top copy.
        assert_eq!(threshold(&blocks, &[gap(base + 49 * SLOT, SLOT)]), None);
        assert_eq!(
            threshold(&blocks, &[gap(base + 20 * SLOT, 2 * SLOT)]),
            Some(base + 50 * SLOT)
        );
    }
}
