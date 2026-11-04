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

use std::ops::Bound;
use std::sync::Arc;

use chonkfs_codec::{Class, detect};
use chonkfs_format::{
    ChunkId, ChunkMapping, ChunkRecord, ExtentRef, FIRST_PACK_ID, NEXT_PACK_KEY, PackRecord,
    decode_chunk_key, decode_pack_key, pack_key,
};
use redb::ReadableTable;

use crate::checked::{Checked, KeyOrder};
use crate::data::{Fresh, PackedView};
use crate::error::{CoreError, Result};
use crate::release::drop_live_bytes;
use crate::schema::{SUPER, Tables, find_chunk};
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
}

/// One new pack and the chunks it takes over.
pub(super) struct RepackUnit {
    pub pack: PackPlan,
    pub moves: Vec<Move>,
}

/// An open solid pack of moved chunks of one class.
struct Builder {
    class: Class,
    raw: Vec<u8>,
    entries: Vec<Entry>,
    moves: Vec<Move>,
}

/// A chunk of a pack: its id and row.
pub(super) type PackChunk = (ChunkId, ChunkRecord);

/// A check for a scan of a whole table.
pub(super) fn whole_table(scan: &str) -> KeyOrder {
    KeyOrder::new(scan, (Bound::Unbounded, Bound::Unbounded))
}

/// The stored bytes of the packs a scan means to read and write again, held
/// to what the image can honestly justify. Honest packs never overlap, so
/// those of one scan together fit below the end of the extent area; more
/// means pack rows sharing extents (a crafted image), where each row would be
/// read, moved and given parity again: `Corrupt` (D9), before anything is
/// written. O(1) memory.
pub(super) struct StoredBound {
    image: u64,
    stored: u64,
}

impl StoredBound {
    pub fn new(shared: &Shared) -> Result<Self> {
        Ok(Self {
            image: shared.meta.store().data_end().map_err(CoreError::from)?,
            stored: 0,
        })
    }

    /// Counts a pack of `len` stored bytes.
    pub fn add(&mut self, len: u32) -> Result<()> {
        self.stored = self.stored.saturating_add(u64::from(len));
        if self.stored > self.image {
            return Err(CoreError::Corrupt(format!(
                "the packs this scan lists hold more stored bytes than the image's {}: pack rows share extents",
                self.image
            )));
        }
        Ok(())
    }
}

/// Packs worth repacking: those older than the pass (`id < before`) that
/// are at most half live, in id order, with their chunks in pack order.
/// One snapshot, closed before anything is applied. Fails with `Corrupt` if
/// they hold more stored bytes than the image does ([`StoredBound`]).
pub(super) fn candidates(shared: &Shared, before: u64) -> Result<Vec<(u64, Vec<PackChunk>)>> {
    let txn = shared.read_txn()?;
    let view = PackedView::open(&txn)?;
    let (Some(packs), Some(chunks)) = (view.pack.as_ref(), view.chunk.as_ref()) else {
        return Ok(Vec::new());
    };
    let mut sparse = std::collections::BTreeMap::new();
    let mut bound = StoredBound::new(shared)?;
    for row in Checked::new(packs.iter()?, whole_table("fs.pack scan")) {
        let (k, v) = row?;
        let id = decode_pack_key(k.value())?;
        let rec = PackRecord::decode(v.value())?;
        if id < before && u64::from(rec.live_bytes) * 2 <= u64::from(rec.raw_len) {
            bound.add(rec.extent.len)?;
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
        let mut pack = None;
        for (id, _) in chunks {
            // The row now, not the scan's: it may have moved or gone.
            let Some(rec) = find_chunk(view.chunk.as_ref(), id)? else {
                continue;
            };
            if rec.pack != pack_id {
                continue;
            }
            let Some(bytes) = self.chunk_bytes(&view, id, &rec, &mut pack, report) else {
                continue;
            };
            read += bytes.len() as u64;
            let mv = |entry| Move {
                entry,
                from_pack: pack_id,
                from_skip: rec.skip,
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
                });
                continue;
            }
            let slot = self.builder_for(class);
            let bld = &mut self.builders[slot];
            let skip = u32::try_from(bld.raw.len())
                .map_err(|_| CoreError::Corrupt("repack pack too large".into()))?;
            bld.moves.push(mv(bld.entries.len()));
            bld.entries.push(entry(skip));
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
        })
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
}

/// Applies `unit`, whose new pack is `built`: one epoch section (no stripe
/// locks: no mapping changes), the pack and parity writes, one transaction.
pub(super) fn apply(shared: &Shared, unit: &RepackUnit, built: &PackBytes) -> Result<Repacked> {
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
