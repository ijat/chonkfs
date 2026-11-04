//! Repack: moving the live chunks out of packs that are mostly dead.
//!
//! A pack's bytes stay stored until its last chunk dies, so deleting most of
//! the small files of a solid pack leaves the space of all of them in use.
//! At the end of every squeeze pass, packs that existed before the pass and
//! are at most half live (`live_bytes × 2 ≤ raw_len`) give their live chunks
//! to new solid packs (one open pack per detected class, as squeeze's small
//! files); the old pack goes once its last live chunk has moved.
//!
//! Only `fs.chunk`, `fs.pack` and `fs.recovery` rows change: the kind-2
//! mappings name chunks by id, so no file row and no stripe lock is involved
//! (I-COHERENT). A new pack gets its parity like a squeezed one, and an old
//! pack's parity goes with it (`drop_live_bytes`). The
//! foreground changes those rows only inside transactions (a release lowers
//! a refcount, deletes a chunk, lowers a pack's live bytes), so the apply
//! compares each chunk's place (pack, skip, len) inside its own transaction
//! and leaves a chunk that moved or went (C-CAS); its refcount may have
//! changed meanwhile and is kept as it is now.
//!
//! Each chunk's bytes are read through the reader's checks and must hash to
//! the chunk's id before they move (a damaged or crafted chunk is left
//! where it is). Snapshots last for one pack.
//!
//! A move must not make the image bigger: a new pack and its parity, as the
//! worker built them, are written only if they take no more blocks than their
//! share of the old packs gives back. A crafted image can hold a pack whose few
//! stored blocks decode to 128 times as much that compresses to nothing at the
//! image's level; left to run, that undoes its whole compression ratio. Packs
//! left alone aren't looked at again until their live bytes change, for as
//! long as the volume stays open.
//!
//! The scan ends the pass with `Corrupt` if two pack rows share a block
//! ([`ClaimedBlocks`]).

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::{Arc, PoisonError};

use chonkfs_codec::{Class, detect};
use chonkfs_format::{
    BLOCK_SIZE, ChunkId, ChunkMapping, ChunkRecord, ExtentRef, FIRST_PACK_ID, NEXT_PACK_KEY,
    PackRecord, decode_chunk_key, decode_pack_key, pack_key,
};
use redb::{ReadTransaction, ReadableTable};

use crate::checked::{Checked, KeyOrder};
use crate::data::{Fresh, PackedView};
use crate::error::{CoreError, Result};
use crate::release::drop_live_bytes;
use crate::schema::{RECOVERY, SUPER, Tables, find_chunk, find_pack, find_recovery, open_optional};
use crate::volume::{Outcome, Shared};

use super::SqueezeReport;
use super::apply::{WrittenPack, insert_recovery, packed_tables, take_pack_id, write_pack};
use super::plan::{Entry, PackPlan, SMALL_MAX, SOLID_MAX_SWAPS, SOLID_MIN};
use super::worker::PackBytes;

/// A chunk to move: entry `entry` of the new pack, now at `from` in pack
/// `from_pack`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Move {
    pub entry: usize,
    pub from_pack: u64,
    pub from_skip: u32,
    /// The live bytes of `from_pack` when the chunk was read.
    pub from_live: u32,
}

/// One new pack and the chunks it takes over.
pub(super) struct RepackUnit {
    pub pack: PackPlan,
    pub moves: Vec<Move>,
    /// Bytes of the image the moves give back, in whole blocks of the old
    /// packs and their parity (see [`Repacker::add_pack`]).
    pub gives_back: u64,
}

/// An open solid pack of moved chunks of one class.
struct Builder {
    class: Class,
    raw: Vec<u8>,
    entries: Vec<Entry>,
    moves: Vec<Move>,
    gives_back: u64,
}

/// A chunk of a pack: its id and row.
pub(super) type PackChunk = (ChunkId, ChunkRecord);

/// A check for a scan of a whole table.
pub(super) fn whole_table(scan: &str) -> KeyOrder {
    KeyOrder::new(scan, (Bound::Unbounded, Bound::Unbounded))
}

/// Bytes `len` takes in the image: whole blocks.
fn in_blocks(len: u64) -> u64 {
    len.div_ceil(BLOCK_SIZE).saturating_mul(BLOCK_SIZE)
}

/// The blocks that the extent rows of a scan name, as disjoint runs of block
/// numbers (start to end). Honest rows never share a block, whatever the
/// sizes: extents are allocated in whole blocks. Rows that do (a crafted
/// image) would each be read, moved and given parity again, for as long as
/// there are rows, so the pass ends with `Corrupt` (D9) at the first one.
///
/// It compares blocks, not bytes or sums of bytes: a row costs its reader a
/// whole block of parity however short its extent is, and what repack writes
/// follows the raw bytes behind the extent, which no sum of stored lengths sees.
///
/// A scan claims every row of the table, not only the packs it lists: what
/// is a candidate changes from pass to pass (`live_bytes`, `next_pack`, a row
/// that binds), and the rule that needs no argument about those is that no
/// two rows share a block.
///
/// Memory is one entry per run, so at most one per row: nothing in the format
/// caps the rows of `fs.pack`, and the preflight reads 512 at most. Rows that
/// alias cost nothing, as the first ends the scan. Disjoint rows cost about what
/// the candidate lists beside this already do.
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
}

/// Packs worth repacking: those older than the pass (`id < before`) that
/// are at most half live, in id order, with their chunks in pack order.
/// One snapshot, closed before anything is applied. Fails with `Corrupt` if
/// two pack rows share a block ([`ClaimedBlocks`]). A pack left alone because
/// moving it would make it bigger isn't listed until its live bytes change.
pub(super) fn candidates(shared: &Shared, before: u64) -> Result<Vec<(u64, Vec<PackChunk>)>> {
    let txn = shared.read_txn()?;
    let view = PackedView::open(&txn)?;
    let (Some(packs), Some(chunks)) = (view.pack.as_ref(), view.chunk.as_ref()) else {
        return Ok(Vec::new());
    };
    let left_alone = shared
        .repack_left_alone
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut sparse = BTreeMap::new();
    let mut claimed = ClaimedBlocks::default();
    for row in Checked::new(packs.iter()?, whole_table("fs.pack scan")) {
        let (k, v) = row?;
        let id = decode_pack_key(k.value())?;
        let rec = PackRecord::decode(v.value())?;
        claimed.claim(&rec.extent)?;
        if id < before
            && u64::from(rec.live_bytes) * 2 <= u64::from(rec.raw_len)
            && left_alone.get(&id) != Some(&rec.live_bytes)
        {
            sparse.insert(id, Vec::new());
        }
    }
    if sparse.is_empty() {
        return Ok(Vec::new());
    }
    for row in Checked::new(chunks.iter()?, whole_table("fs.chunk scan")) {
        let (k, v) = row?;
        let rec = ChunkRecord::decode(v.value())?;
        if let Some(list) = sparse.get_mut(&rec.pack) {
            list.push((decode_chunk_key(k.value())?, rec));
        }
    }
    let mut out: Vec<_> = sparse.into_iter().collect();
    for (_, chunks) in &mut out {
        chunks.sort_by_key(|(id, rec)| (rec.skip, id.0));
    }
    Ok(out)
}

/// Collects moved chunks into new packs.
pub(super) struct Repacker<'a> {
    shared: &'a Shared,
    builders: Vec<Builder>,
}

impl<'a> Repacker<'a> {
    pub fn new(shared: &'a Shared) -> Self {
        Self {
            shared,
            builders: Vec::new(),
        }
    }

    /// Reads the live chunks of pack `pack_id` (as the scan listed them) on
    /// one fresh snapshot and adds every one that is still there and intact;
    /// returns the packs that filled up, in order, and the input bytes read.
    pub fn add_pack(
        &mut self,
        pack_id: u64,
        chunks: &[PackChunk],
        report: &mut SqueezeReport,
    ) -> Result<(Vec<RepackUnit>, u64)> {
        let mut out = Vec::new();
        let mut read = 0u64;
        let txn = self.shared.read_txn()?;
        let view = PackedView::open(&txn)?;
        let mut here = Vec::new();
        for (id, _) in chunks {
            // The row now, not the scan's: it may have moved or gone.
            if let Some(rec) = find_chunk(view.chunk.as_ref(), id)?
                && rec.pack == pack_id
            {
                here.push((id, rec));
            }
        }
        let source = Source::read(&txn, &view, pack_id, &here)?;
        let mut pack = None;
        for (id, rec) in here {
            let Some(bytes) = self.chunk_bytes(&view, id, &rec, &mut pack, report) else {
                continue;
            };
            read += bytes.len() as u64;
            let mv = |entry| Move {
                entry,
                from_pack: pack_id,
                from_skip: rec.skip,
                from_live: source.live_bytes,
            };
            let entry = |skip| Entry {
                id: *id,
                skip,
                len: rec.len,
            };
            let class = detect(&bytes);
            if bytes.len() as u64 > SMALL_MAX {
                out.push(RepackUnit {
                    pack: PackPlan {
                        raw: bytes,
                        class,
                        entries: vec![entry(0)],
                    },
                    moves: vec![mv(0)],
                    gives_back: source.share(rec.len),
                });
                continue;
            }
            let slot = self.builder_for(class);
            let bld = &mut self.builders[slot];
            let skip = u32::try_from(bld.raw.len())
                .map_err(|_| CoreError::Corrupt("repack pack too large".into()))?;
            bld.moves.push(mv(bld.entries.len()));
            bld.entries.push(entry(skip));
            bld.gives_back = bld.gives_back.saturating_add(source.share(rec.len));
            bld.raw.extend_from_slice(&bytes);
            if bld.raw.len() >= SOLID_MIN || bld.entries.len() >= SOLID_MAX_SWAPS {
                out.extend(self.take(slot));
            }
        }
        Ok((out, read))
    }

    /// The open packs, in slot order, at the end of the pass.
    pub fn finish(&mut self) -> Vec<RepackUnit> {
        (0..self.builders.len())
            .filter_map(|slot| self.take(slot))
            .collect()
    }

    /// Chunk `id`'s bytes, decoded through the reader's checks and hashing
    /// to `id`; `None` (counted) if they can't be read or don't match.
    fn chunk_bytes(
        &self,
        view: &PackedView,
        id: &ChunkId,
        rec: &ChunkRecord,
        pack: &mut Option<Arc<Vec<u8>>>,
        report: &mut SqueezeReport,
    ) -> Option<Vec<u8>> {
        // The pack is decoded once (through the reader's checks), for its
        // first chunk; the others are slices of the same bytes, bounds
        // checked by `get`.
        let at = rec.skip as usize;
        let raw = match pack {
            Some(raw) => Some((raw.clone(), at)),
            None => {
                let whole = ChunkMapping {
                    chunk: *id,
                    skip: 0,
                    logical_len: rec.len,
                };
                match self.shared.load_chunk(view, &whole) {
                    Ok((raw, at)) => {
                        *pack = Some(raw.clone());
                        Some((raw, at))
                    }
                    Err(e) => {
                        tracing::warn!(chunk = ?id, error = %e, "repack: a chunk didn't decode; left where it is");
                        None
                    }
                }
            }
        };
        let bytes =
            raw.and_then(|(raw, at)| raw.get(at..at + rec.len as usize).map(<[u8]>::to_vec));
        match bytes {
            Some(b) if ChunkId::of(&b) == *id => Some(b),
            _ => {
                tracing::warn!(chunk = ?id, "repack: a chunk's bytes don't match its key; left where it is");
                report.poisoned_chunks += 1;
                None
            }
        }
    }

    fn builder_for(&mut self, class: Class) -> usize {
        match self.builders.iter().position(|b| b.class == class) {
            Some(slot) => slot,
            None => {
                self.builders.push(Builder {
                    class,
                    raw: Vec::new(),
                    entries: Vec::new(),
                    moves: Vec::new(),
                    gives_back: 0,
                });
                self.builders.len() - 1
            }
        }
    }

    fn take(&mut self, slot: usize) -> Option<RepackUnit> {
        let bld = self.builders.get_mut(slot)?;
        if bld.entries.is_empty() {
            return None;
        }
        Some(RepackUnit {
            pack: PackPlan {
                raw: std::mem::take(&mut bld.raw),
                class: bld.class,
                entries: std::mem::take(&mut bld.entries),
            },
            moves: std::mem::take(&mut bld.moves),
            gives_back: std::mem::take(&mut bld.gives_back),
        })
    }
}

/// What moving the chunks out of one old pack gives back.
struct Source {
    live_bytes: u32,
    /// Blocks the pack and its parity free when it goes; 0 if it won't go.
    frees: u64,
}

impl Source {
    /// The pack `id` as `txn` has it, with `here`, its chunks. A pack whose
    /// chunks don't add up to its live bytes never empties, so moving them
    /// frees nothing (`check` reports it; only a crafted image has one). Parity
    /// counts only behind a row that binds: another row says nothing about
    /// this pack, and could name any extent.
    fn read(
        txn: &ReadTransaction,
        view: &PackedView,
        id: u64,
        here: &[(&ChunkId, ChunkRecord)],
    ) -> Result<Self> {
        let Some(pack) = find_pack(view.pack.as_ref(), id)? else {
            return Ok(Self {
                live_bytes: 0,
                frees: 0,
            });
        };
        let held: u64 = here.iter().map(|(_, rec)| u64::from(rec.len)).sum();
        let frees = if held == u64::from(pack.live_bytes) {
            let table = open_optional(txn, RECOVERY)?;
            let parity = find_recovery(table.as_ref(), id)?
                .filter(|row| row.binds(&pack.extent))
                .map_or(0, |row| u64::from(row.parity.len));
            in_blocks(u64::from(pack.extent.len)) + in_blocks(parity)
        } else {
            0
        };
        Ok(Self {
            live_bytes: pack.live_bytes,
            frees,
        })
    }

    /// The share of what the pack frees that belongs to a chunk of `len`
    /// bytes. A pack's chunks can go to different new packs. Rounded up, so
    /// the shares add up to at least the whole.
    fn share(&self, len: u32) -> u64 {
        self.frees
            .saturating_mul(u64::from(len))
            .div_ceil(u64::from(self.live_bytes).max(1))
    }
}

/// What one repack apply changed.
#[derive(Debug, Default)]
pub(super) struct Repacked {
    /// Chunks moved, and their bytes.
    pub chunks: u64,
    pub bytes: u64,
    /// Chunks left alone because they moved or went meanwhile.
    pub skipped: u64,
    /// Old packs that emptied and went.
    pub packs_freed: u64,
    /// Whether the new pack was stored, its stored size and its parity bytes.
    pub pack_used: bool,
    pub stored_bytes: u64,
    pub parity_bytes: u64,
    /// The new pack would have been bigger than what it gives back: nothing
    /// was written, and the old packs stay.
    pub left_alone: bool,
}

/// Bytes `built` would take in the image, parity included.
fn written_by(built: &PackBytes) -> u64 {
    let parity = built.recovery.as_ref().map_or(0, |p| p.parity.len());
    in_blocks(built.stored.len() as u64) + in_blocks(parity as u64)
}

/// Applies `unit`, whose new pack is `built`: one epoch section (no stripe
/// locks: no mapping changes), the pack and parity writes, one transaction.
/// A pack that would take more of the image than the move gives back is
/// dropped first, with nothing written or committed. `built` depends only on
/// the unit, so this decides the same for any thread count (D12).
pub(super) fn apply(shared: &Shared, unit: &RepackUnit, built: &PackBytes) -> Result<Repacked> {
    if written_by(built) > unit.gives_back {
        let mut left_alone = shared
            .repack_left_alone
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        left_alone.extend(unit.moves.iter().map(|m| (m.from_pack, m.from_live)));
        return Ok(Repacked {
            left_alone: true,
            ..Repacked::default()
        });
    }
    // Nothing is held here, so a test can change the chunks first.
    shared.race_point("repack:before-apply");
    shared.epoch_section(|| {
        let store = shared.meta.store();
        let mut fresh = Fresh::new(store);
        let written = write_pack(store, built, &mut fresh)?;
        let mut freed = Vec::new();
        let done =
            shared.run_background_txn(|t| move_chunks(t, unit, written, built, &mut freed))?;
        if done.pack_used {
            fresh.keep();
        } else {
            // Unreferenced: returned now (C-LEAK).
            drop(fresh);
        }
        shared.free_extents(&freed);
        Ok(done)
    })
}

/// The transaction of [`apply`].
fn move_chunks(
    t: &mut Tables<'_>,
    unit: &RepackUnit,
    written: WrittenPack,
    built: &PackBytes,
    freed: &mut Vec<ExtentRef>,
) -> Result<Outcome<Repacked>> {
    let mut done = Repacked::default();
    let mut live = Vec::new();
    {
        let packed = packed_tables(t)?;
        for m in &unit.moves {
            let e = unit
                .pack
                .entries
                .get(m.entry)
                .ok_or_else(|| CoreError::Corrupt("repack move names no entry".into()))?;
            match find_chunk(Some(&packed.chunk), &e.id)? {
                Some(rec) if (rec.pack, rec.skip, rec.len) == (m.from_pack, m.from_skip, e.len) => {
                    live.push((*m, *e, rec));
                }
                _ => done.skipped += 1,
            }
        }
    }
    if live.is_empty() {
        return Ok(Outcome::Unchanged(done));
    }
    let id = take_pack_id(t)?;
    let packed = packed_tables(t)?;
    let mut live_bytes = 0u32;
    for (m, e, mut rec) in live {
        if drop_live_bytes(packed, m.from_pack, &e.id, e.len, freed)? {
            done.packs_freed += 1;
        }
        rec.pack = id;
        rec.skip = e.skip;
        packed
            .chunk
            .insert(e.id.0.as_slice(), rec.encode().as_slice())?;
        live_bytes = live_bytes
            .checked_add(e.len)
            .ok_or_else(|| CoreError::Corrupt("pack live bytes overflow".into()))?;
        done.chunks += 1;
        done.bytes += u64::from(e.len);
    }
    let rec = PackRecord {
        extent: written.extent,
        codec: built.codec,
        transform: built.transform,
        raw_len: built.raw_len,
        live_bytes,
    };
    packed
        .pack
        .insert(pack_key(id).as_slice(), rec.encode().as_slice())?;
    done.parity_bytes = insert_recovery(packed, id, written, built)?;
    done.pack_used = true;
    done.stored_bytes = u64::from(written.extent.len);
    Ok(Outcome::Changed(done))
}

/// The pack id the next pack of this pass gets: packs below it existed
/// before the pass.
pub(super) fn first_new_pack(shared: &Shared) -> Result<u64> {
    let txn = shared.read_txn()?;
    let sup = txn.open_table(SUPER)?;
    Ok(sup.get(NEXT_PACK_KEY)?.map_or(FIRST_PACK_ID, |v| v.value()))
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
