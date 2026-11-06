//! Applying a planned unit: one short epoch section, one transaction.
//!
//! Order inside the section: take the stripe locks of every file in the unit
//! (ascending, `InodeLocks::lock_many`), then one transaction:
//! 1. C-CAS: per swap, the inode is still a linked regular file at least as
//!    long as the unit, no row reaches into the unit from before it, the rows
//!    in the unit are exactly the planned ones, and an existing or this-pass
//!    chunk it names is still there (at the same place). A swap that fails
//!    any of these is dropped: the user's change wins, a later pass retries.
//! 2. The growth rule: a pack that would take more blocks than the swaps left
//!    give back, of those in use when the pass began, is not written, and the
//!    unit is left alone ([`gives_back`]).
//! 3. A pack id from `next_pack`, failing closed if that id is taken (I-ID).
//! 4. The pack extent and right after it the parity extent, if the pack has
//!    parity.
//! 5. New references first: insert this pack's chunks (failing closed if one
//!    exists, I-ID) with the number of swaps naming them, bump the refcount of
//!    existing and this-pass chunks.
//! 6. Swap the rows, then release every replaced row (C-RELEASE). Adding
//!    before releasing keeps a chunk alive that a swap both drops and names.
//! 7. The pack row, with the live bytes of the chunks inserted, and its
//!    `fs.recovery` row if the pack has parity.
//!
//! The writes come after the rule, inside the transaction, so that the rule
//! sees the rows the swap replaces and a unit left alone writes nothing: an
//! extent written first could only go back through the ring, a pack per unit,
//! however many units a pass leaves alone. The price is that the stripes and
//! the redb writer are held for one pack write; a background pass stops at any
//! request, so a request meets at most one.
//!
//! A transaction that fails after the writes returns both extents (C-LEAK);
//! released space is freed inside the same epoch section (I-DEFER). The
//! transaction sets `bg_dirty`, never arms the committer.

use std::collections::HashMap;

use chonkfs_codec::recovery::Protection;
use chonkfs_format::{
    ChunkId, ChunkMapping, ChunkRecord, ExtentRef, FIRST_PACK_ID, FileKind, Mapping, NEXT_PACK_KEY,
    PackRecord, RECOVERY_SHARD_LEN, RecoveryRecord, data_shards, extmap_key, pack_key,
};
use chonkfs_store::Store;

use redb::ReadableTable;

use crate::data::{Fresh, mapping_at_or_before, mappings_in};
use crate::error::{CoreError, Result};
use crate::release::release;
use crate::schema::{PackedTables, Tables, find_chunk, find_inode, find_pack};
use crate::volume::{Outcome, Shared};

use super::claimed::PassStart;
use super::plan::{Entry, Swap, Target, Unit, blocks};
use super::worker::PackBytes;

/// What one apply changed.
#[derive(Debug, Default)]
pub(super) struct Applied {
    /// Swaps applied, their file bytes, and how many were holes.
    pub units: u64,
    pub bytes_in: u64,
    pub zero_units: u64,
    /// Swaps that name a chunk stored once already, and their bytes.
    pub dedup_hits: u64,
    pub dedup_bytes: u64,
    /// Swaps dropped because their file changed.
    pub skipped: u64,
    /// Swaps left alone because their pack would have grown the image: nothing
    /// was written, and the transaction changed nothing.
    pub left_alone: u64,
    /// Whether the pack was stored (its row inserted), its stored size and
    /// its parity bytes.
    pub pack_used: bool,
    pub stored_bytes: u64,
    pub parity_bytes: u64,
    /// Files with a swap applied.
    pub inos: Vec<u64>,
    /// This unit's chunks that weren't stored.
    pub unused: Vec<ChunkId>,
}

/// Where a pack just went: its extent and, if it has parity, the parity's.
#[derive(Debug, Clone, Copy)]
pub(super) struct WrittenPack {
    pub extent: ExtentRef,
    pub parity: Option<ExtentRef>,
}

/// Writes `bytes`: the pack, then its parity, both held by `fresh` until a
/// transaction names them. A failed parity write leaves the pack's extent in
/// `fresh`, to be returned.
pub(super) fn write_pack<'s>(
    store: &'s Store,
    bytes: &PackBytes,
    fresh: &mut Fresh<'s>,
) -> Result<WrittenPack> {
    let extent = store.write_extent(&bytes.stored)?;
    fresh.push(extent);
    let parity = match &bytes.recovery {
        Some(p) => {
            let parity = store.write_extent(&p.parity)?;
            fresh.push(parity);
            Some(parity)
        }
        None => None,
    };
    Ok(WrittenPack { extent, parity })
}

/// The recovery row binding `pack` to `protection`, stored in `parity`.
pub(super) fn recovery_row(
    pack: &ExtentRef,
    parity: ExtentRef,
    protection: &Protection,
) -> Result<RecoveryRecord> {
    let m = u16::try_from(parity.len / RECOVERY_SHARD_LEN)
        .map_err(|_| CoreError::Corrupt("parity extent too long".into()))?;
    Ok(RecoveryRecord {
        data: data_shards(pack.len),
        parity_shards: m,
        pack_checksum: pack.checksum,
        parity,
        hashes: protection.hashes.clone(),
    })
}

/// `fs.recovery` of a transaction on an image with the bit.
pub(super) fn recovery_table<'a, 't>(
    p: &'a mut PackedTables<'t>,
) -> Result<&'a mut redb::Table<'t, &'static [u8], &'static [u8]>> {
    p.recovery
        .as_mut()
        .ok_or_else(|| CoreError::Corrupt("parity on an image without fs.recovery".into()))
}

/// Inserts the recovery row of pack `id`, just inserted, if it has parity;
/// returns the parity bytes. Fails closed (I-ID) if `id` already has a row: a
/// new pack's id names nothing yet, and overwriting would leak that parity.
pub(super) fn insert_recovery(
    p: &mut PackedTables<'_>,
    id: u64,
    written: WrittenPack,
    bytes: &PackBytes,
) -> Result<u64> {
    let (Some(parity), Some(protection)) = (written.parity, &bytes.recovery) else {
        return Ok(0);
    };
    let row = recovery_row(&written.extent, parity, protection)?;
    let old = recovery_table(p)?.insert(pack_key(id).as_slice(), row.encode().as_slice())?;
    if old.is_some() {
        return Err(CoreError::Corrupt(format!(
            "new pack {id} already has a recovery row"
        )));
    }
    Ok(u64::from(parity.len))
}

/// Applies `unit`, whose pack (if it has one) is `built`, in the pass that
/// began as `start`.
pub(super) fn apply(
    shared: &Shared,
    unit: &Unit,
    built: Option<PackBytes>,
    start: &PassStart,
) -> Result<Applied> {
    if unit.pack.as_ref().is_none_or(|p| p.entries.is_empty()) != built.is_none() {
        return Err(CoreError::Corrupt(
            "squeeze unit and its pack disagree".into(),
        ));
    }
    // Nothing is held here, so a test can change the files first.
    shared.race_point("squeeze:before-apply");
    shared.epoch_section(|| {
        let store = shared.meta.store();
        let mut fresh = Fresh::new(store);
        let _stripes = shared.locks.lock_many(unit.swaps.iter().map(|s| s.ino));
        let mut freed = Vec::new();
        let applied = shared.run_background_txn(|t| {
            swap_rows(
                t,
                unit,
                built.as_ref(),
                start,
                store,
                &mut fresh,
                &mut freed,
            )
        })?;
        // A pack is written only by a transaction that names it; one that
        // failed returned above, and `fresh` gave the extents back.
        fresh.keep();
        shared.free_extents(&freed);
        Ok(applied)
    })
}

/// The transaction of [`apply`]. A pack goes to `store`, and `fresh` holds it
/// until the transaction is over.
fn swap_rows<'s>(
    t: &mut Tables<'_>,
    unit: &Unit,
    built: Option<&PackBytes>,
    start: &PassStart,
    store: &'s Store,
    fresh: &mut Fresh<'s>,
    freed: &mut Vec<ExtentRef>,
) -> Result<Outcome<Applied>> {
    let entries: &[Entry] = unit.pack.as_ref().map_or(&[], |p| &p.entries);
    let mut applied = Applied::default();
    let mut live: Vec<&Swap> = Vec::new();
    for s in &unit.swaps {
        if still_planned(t, s)? {
            live.push(s);
        } else {
            applied.skipped += 1;
        }
    }
    let mut uses = vec![0u64; entries.len()];
    for s in &live {
        if let Target::Entry(i) = s.target {
            *uses
                .get_mut(i)
                .ok_or_else(|| CoreError::Corrupt("squeeze swap names no entry".into()))? += 1;
        }
    }
    let built = built.filter(|_| uses.iter().any(|&n| n > 0));

    // 2. The growth rule. `unused` stays empty: the engine keeps what it knows
    // about these chunks, so that what later units of the pass do doesn't
    // depend on how far the applies have got (`Planner::left_alone`).
    if let Some(bytes) = built
        && blocks(bytes.stored.len() as u64) > gives_back(t, &live, start)?
    {
        applied.left_alone = live.len() as u64;
        return Ok(Outcome::Unchanged(applied));
    }
    applied.unused = entries
        .iter()
        .zip(&uses)
        .filter(|(_, n)| built.is_none() || **n == 0)
        .map(|(e, _)| e.id)
        .collect();
    if live.is_empty() {
        return Ok(Outcome::Unchanged(applied));
    }

    // 3. The pack id (I-ID), and 4. the pack and its parity.
    let pack_id = match built {
        Some(_) => Some(take_pack_id(t)?),
        None => None,
    };
    let pack = match built {
        Some(bytes) => Some((write_pack(store, bytes, fresh)?, bytes)),
        None => None,
    };

    // 5. New references first.
    let mut live_bytes = 0u32;
    {
        let packed = packed_tables(t)?;
        for (e, &n) in entries.iter().zip(&uses) {
            let Some(pack_id) = pack_id.filter(|_| n > 0) else {
                continue;
            };
            if packed.chunk.get(e.id.0.as_slice())?.is_some() {
                return Err(CoreError::Corrupt(format!(
                    "new chunk {:?} already exists",
                    e.id
                )));
            }
            let rec = ChunkRecord {
                pack: pack_id,
                skip: e.skip,
                len: e.len,
                refcount: n,
            };
            packed
                .chunk
                .insert(e.id.0.as_slice(), rec.encode().as_slice())?;
            live_bytes = live_bytes
                .checked_add(e.len)
                .ok_or_else(|| CoreError::Corrupt("pack live bytes overflow".into()))?;
            applied.dedup_hits += n - 1;
            applied.dedup_bytes += (n - 1) * u64::from(e.len);
        }
        for s in &live {
            let (Target::Existing(id, _) | Target::ThisPass(id)) = s.target else {
                continue;
            };
            let mut rec = find_chunk(Some(&packed.chunk), &id)?
                .ok_or_else(|| CoreError::Corrupt(format!("chunk {id:?} vanished")))?;
            rec.refcount = rec
                .refcount
                .checked_add(1)
                .ok_or_else(|| CoreError::Corrupt(format!("chunk {id:?} refcount overflow")))?;
            packed
                .chunk
                .insert(id.0.as_slice(), rec.encode().as_slice())?;
            applied.dedup_hits += 1;
            applied.dedup_bytes += s.b - s.a;
        }
    }

    // 6. Swap the rows, then release the replaced ones.
    for s in &live {
        for (offset, _) in &s.expected {
            t.extmap.remove(extmap_key(s.ino, *offset).as_slice())?;
        }
        let chunk = match s.target {
            Target::Hole => None,
            Target::Entry(i) => entries.get(i).map(|e| e.id),
            Target::Existing(id, _) | Target::ThisPass(id) => Some(id),
        };
        match chunk {
            Some(chunk) => {
                let logical_len = u32::try_from(s.b - s.a)
                    .map_err(|_| CoreError::Corrupt("squeeze unit too long".into()))?;
                let row = Mapping::Chunk(ChunkMapping {
                    chunk,
                    skip: 0,
                    logical_len,
                });
                t.extmap
                    .insert(extmap_key(s.ino, s.a).as_slice(), row.encode().as_slice())?;
            }
            None => applied.zero_units += 1,
        }
        applied.units += 1;
        applied.bytes_in += s.b - s.a;
        applied.inos.push(s.ino);
    }
    for s in &live {
        for (_, m) in &s.expected {
            release(t, m, freed)?;
        }
    }

    // 7. The pack row and its recovery row.
    if let (Some(id), Some((written, bytes))) = (pack_id, pack) {
        let packed = packed_tables(t)?;
        let rec = PackRecord {
            extent: written.extent,
            codec: bytes.codec,
            transform: bytes.transform,
            raw_len: bytes.raw_len,
            live_bytes,
        };
        packed
            .pack
            .insert(pack_key(id).as_slice(), rec.encode().as_slice())?;
        applied.parity_bytes = insert_recovery(packed, id, written, bytes)?;
        applied.pack_used = true;
        applied.stored_bytes = u64::from(written.extent.len);
    }
    Ok(Outcome::Changed(applied))
}

/// What the swaps in `live` give back, in blocks of the image, on the rows of
/// this transaction: the extents of their kind-1 rows, and for a chunk they
/// take to no references, its share of its pack. The growth rule compares a new
/// pack with this, so its sum is what bounds a pass.
///
/// Only what was there before the pass counts ([`PassStart`]): a block that
/// wasn't in use when it began earns nothing, and neither does a chunk of a
/// pack it wrote. Without that a pack written a moment ago pays for the next,
/// whose blocks pay for the one after, and nothing comes back until the ring
/// has turned: a chain of rows written in advance took an image 85 times its
/// size in one pass. With it, what a pass's units write in packs is paid for by
/// rows they found there, each once, and those share no block (`check_rows`): at
/// most the blocks that were in use when it began.
///
/// A unit is read whole, so its pack holds more than its kind-1 rows do: the
/// holes as zeros, and every kind-2 row as decoded bytes. Compared with those
/// rows alone, a squeezed cell someone appended to would stay as it is for
/// good, with the dead bytes of its old pack; the share is what lets it through,
/// and a chunk that keeps a reference elsewhere earns nothing, as its pack stays.
///
/// The share is of the pack's raw bytes, a denominator that doesn't move, so a
/// pack's shares add up to at most its blocks, however its chunks are spread
/// over units (`drop_live_bytes` refuses more than the live bytes it has, and
/// repack's rule, which divides by what is left, is what shows why that
/// matters). A pack that keeps other chunks hasn't given anything back yet: its
/// space comes back once repack has moved them. Rounded down, so that small
/// chunks earn nothing by being many.
///
/// Parity isn't counted on either side. A raw row has none to give back, an
/// incompressible file needs some, and `m ≤ k` bounds it.
fn gives_back(t: &Tables<'_>, live: &[&Swap], start: &PassStart) -> Result<u64> {
    let mut given = 0u64;
    let mut named: HashMap<ChunkId, u64> = HashMap::new();
    for (_, m) in live.iter().flat_map(|s| &s.expected) {
        match m {
            Mapping::Direct(d) if start.held(&d.extent) => {
                given += blocks(u64::from(d.extent.len));
            }
            Mapping::Direct(_) => {}
            Mapping::Chunk(c) => *named.entry(c.chunk).or_default() += 1,
        }
    }
    let Some(packed) = t.packed.as_ref() else {
        return Ok(given);
    };
    let mut dying: HashMap<u64, u64> = HashMap::new();
    for (id, rows) in named {
        let chunk = find_chunk(Some(&packed.chunk), &id)?
            .ok_or_else(|| CoreError::Corrupt(format!("mapping names missing chunk {id:?}")))?;
        if chunk.refcount == rows && chunk.pack < start.first_new_pack {
            *dying.entry(chunk.pack).or_default() += u64::from(chunk.len);
        }
    }
    for (id, bytes) in dying {
        let pack = find_pack(Some(&packed.pack), id)?
            .ok_or_else(|| CoreError::Corrupt(format!("a chunk names missing pack {id}")))?;
        if start.held(&pack.extent) {
            let raw_len = u64::from(pack.raw_len);
            given += blocks(u64::from(pack.extent.len)) * bytes.min(raw_len) / raw_len.max(1);
        }
    }
    Ok(given)
}

/// The id of the pack this transaction inserts: `next_pack`, which moves on
/// by one. Fails closed (I-ID) if that id is out of range or already names a
/// pack: the transaction must abort rather than overwrite anything.
pub(super) fn take_pack_id(t: &mut Tables<'_>) -> Result<u64> {
    let id = t
        .sup
        .get(NEXT_PACK_KEY)?
        .map_or(FIRST_PACK_ID, |v| v.value());
    let next = id
        .checked_add(1)
        .filter(|_| id >= FIRST_PACK_ID)
        .ok_or_else(|| CoreError::Corrupt(format!("next_pack is {id}")))?;
    t.sup.insert(NEXT_PACK_KEY, next)?;
    if packed_tables(t)?
        .pack
        .get(pack_key(id).as_slice())?
        .is_some()
    {
        return Err(CoreError::Corrupt(format!(
            "next_pack names pack {id}, which exists"
        )));
    }
    Ok(id)
}

/// `fs.chunk` and `fs.pack` of a transaction on a `packed` image.
pub(super) fn packed_tables<'a, 't>(t: &'a mut Tables<'t>) -> Result<&'a mut PackedTables<'t>> {
    t.packed
        .as_mut()
        .ok_or_else(|| CoreError::Corrupt("squeeze on an image without the packed tables".into()))
}

/// C-CAS for one swap: whether the file and the chunk it would name are as
/// planned.
fn still_planned(t: &Tables<'_>, s: &Swap) -> Result<bool> {
    match find_inode(&t.inode, s.ino)? {
        Some(r) if r.kind == FileKind::File && r.nlink > 0 && r.size >= s.b => {}
        _ => return Ok(false),
    }
    if let Some(before) = s.a.checked_sub(1)
        && let Some((start, m)) = mapping_at_or_before(&t.extmap, s.ino, before)?
        && start + u64::from(m.logical_len()) > s.a
    {
        return Ok(false);
    }
    if mappings_in(&t.extmap, s.ino, s.a, s.b)? != s.expected {
        return Ok(false);
    }
    let chunks = t.packed.as_ref().map(|p| &p.chunk);
    Ok(match s.target {
        Target::Hole | Target::Entry(_) => true,
        Target::Existing(id, planned) => find_chunk(chunks, &id)?.is_some_and(|now| {
            (now.pack, now.skip, now.len) == (planned.pack, planned.skip, planned.len)
        }),
        Target::ThisPass(id) => find_chunk(chunks, &id)?.is_some(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_codec::recovery::encode;
    use chonkfs_format::{
        CREATE_FEATURES, CodecId, FeatureSet, RO_COMPAT_RECOVERY, Settings, TransformId,
    };
    use chonkfs_vfs::Filesystem;

    use super::*;
    use crate::squeeze::SqueezeOptions;
    use crate::testing::{Fixture, fixture_configured, write_extent};

    fn fixture(ro_compat: u64) -> Fixture {
        fixture_configured(
            Settings::default(),
            FeatureSet {
                ro_compat,
                ..CREATE_FEATURES
            },
        )
    }

    fn insert(f: &Fixture, id: u64) -> Result<u64> {
        let s = &f.vol.shared;
        let stored = vec![9u8; 5000];
        let bytes = PackBytes {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            raw_len: 5000,
            recovery: Some(encode(&stored, 1).unwrap()),
            stored,
        };
        let written = WrittenPack {
            extent: write_extent(&f.vol, &bytes.stored),
            parity: Some(write_extent(
                &f.vol,
                &bytes.recovery.as_ref().unwrap().parity,
            )),
        };
        let txn = s.meta.begin_write().unwrap();
        let r = {
            let mut t = Tables::open(&txn, s.packed, s.recovery).unwrap();
            insert_recovery(t.packed.as_mut().unwrap(), id, written, &bytes)
        };
        match r {
            Ok(n) => {
                txn.commit().unwrap();
                Ok(n)
            }
            Err(e) => {
                txn.abort().unwrap();
                Err(e)
            }
        }
    }

    /// The file `name` of one squeezed chunk, as a swap that takes the chunk to
    /// no references.
    fn swap_of_a_packed_file(f: &Fixture) -> Swap {
        let bytes: Vec<u8> = (0..20_000u32).map(|i| (i * 31 / 7) as u8).collect();
        let ino = crate::testing::crafted_file(&f.vol, "packed");
        f.vol.write(chonkfs_vfs::Ino(ino), None, 0, &bytes).unwrap();
        f.vol.commit_now().unwrap();
        let r = f.vol.squeeze(&SqueezeOptions::default()).unwrap();
        assert_eq!(r.packs, 1, "{r:?}");
        Swap {
            ino,
            a: 0,
            b: bytes.len() as u64,
            expected: crate::testing::mappings(&f.vol, ino),
            target: Target::Hole,
        }
    }

    fn given(f: &Fixture, swap: &Swap, first_new_pack: u64) -> u64 {
        let s = &f.vol.shared;
        let start = PassStart::new(s.meta.store(), first_new_pack).unwrap();
        let txn = s.meta.begin_write().unwrap();
        let n = {
            let t = Tables::open(&txn, s.packed, s.recovery).unwrap();
            gives_back(&t, &[swap], &start).unwrap()
        };
        txn.abort().unwrap();
        n
    }

    /// The pack's blocks were in use when this pass began, as a ring that
    /// turned inside a pass can give it: only the id says the pass wrote them.
    #[test]
    fn a_chunk_of_a_pack_of_this_pass_gives_nothing_back() {
        let f = fixture(RO_COMPAT_RECOVERY);
        let swap = swap_of_a_packed_file(&f);
        let (id, pack) = crate::testing::pack_rows(&f.vol)[0];
        assert_eq!(given(&f, &swap, id + 1), blocks(u64::from(pack.extent.len)));
        assert_eq!(given(&f, &swap, id), 0);
    }

    #[test]
    fn parity_without_an_open_table_is_corrupt() {
        let r = insert(&fixture(0), 1);
        assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    }

    #[test]
    fn a_new_pack_id_that_already_has_a_row_is_corrupt() {
        let f = fixture(RO_COMPAT_RECOVERY);
        assert_eq!(insert(&f, 1).unwrap(), 4096);
        let r = insert(&f, 1);
        assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    }
}
