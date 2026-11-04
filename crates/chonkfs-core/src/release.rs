//! Giving back what a dropped mapping referenced (class C-RELEASE).
//!
//! Every site that removes or replaces an `fs.extmap` row hands the old
//! mapping to [`release`], inside the transaction that drops the row: a write
//! over old data, a shrinking truncate (and truncate to zero), the purge of an
//! unlinked inode, and later squeeze swaps and relocation. No site frees a
//! mapping's extent on its own, so the two kinds can't drift apart:
//!
//! - kind 1 owns its extent, which is queued in `freed`;
//! - kind 2 holds one reference to a chunk. The chunk's refcount drops by one
//!   (I-REF: it counts the kind-2 rows naming it); at zero the chunk row goes
//!   and its bytes stop being live in its pack; a pack with no live bytes left
//!   goes too, and its extent is queued in `freed`, followed by its recovery
//!   row's parity extent if it has one (repack, which moves live chunks out of
//!   a pack, empties packs through the same [`drop_live_bytes`]).
//!
//! `freed` is acted on only after the transaction commits, inside the same
//! epoch section (I-DEFER): if the transaction aborts, the rows it would have
//! deleted still name that space. `release` reads the current chunk and pack
//! rows of the transaction, never a plan's snapshot, so another file sharing
//! the chunk can't make it count wrong.

use chonkfs_format::{ChunkId, ExtentRef, Mapping, pack_key};

use crate::error::{CoreError, Result};
use crate::schema::{PackedTables, Tables, find_chunk, find_pack, find_recovery};

/// Releases the references of `m`, a mapping row this transaction removes or
/// overwrites; space that becomes unreferenced is appended to `freed`.
///
/// Fails (and the caller's transaction must abort) on a kind-2 mapping whose
/// chunk or pack row is missing, or whose counts would drop below zero:
/// carrying on would free space something still names, or leak it.
pub(crate) fn release(t: &mut Tables<'_>, m: &Mapping, freed: &mut Vec<ExtentRef>) -> Result<()> {
    match m {
        Mapping::Direct(d) => {
            freed.push(d.extent);
            Ok(())
        }
        Mapping::Chunk(c) => {
            let packed = t.packed.as_mut().ok_or_else(|| {
                CoreError::Corrupt("kind-2 mapping on an image without the packed feature".into())
            })?;
            release_chunk(packed, &c.chunk, freed)
        }
    }
}

/// Drops one reference to chunk `id`, cascading to its pack.
fn release_chunk(p: &mut PackedTables<'_>, id: &ChunkId, freed: &mut Vec<ExtentRef>) -> Result<()> {
    let mut chunk = find_chunk(Some(&p.chunk), id)?
        .ok_or_else(|| CoreError::Corrupt(format!("mapping names missing chunk {id:?}")))?;
    // The record decoder refuses a refcount of 0, so this can't underflow on
    // a decoded row; checked anyway rather than trusted.
    chunk.refcount = chunk
        .refcount
        .checked_sub(1)
        .ok_or_else(|| CoreError::Corrupt(format!("chunk {id:?} has no references to drop")))?;
    if chunk.refcount > 0 {
        p.chunk.insert(id.0.as_slice(), chunk.encode().as_slice())?;
        return Ok(());
    }
    p.chunk.remove(id.0.as_slice())?;
    drop_live_bytes(p, chunk.pack, id, chunk.len, freed)?;
    Ok(())
}

/// Chunk `id` (`len` bytes) no longer lives in pack `pack`: because its last
/// reference went (above), or because repack moved it to another pack. A
/// pack with no live bytes left goes: its extent is appended to `freed`, then
/// the parity extent of its recovery row, which goes with it. Returns whether
/// the pack went; `freed` can't say, it grows by one or two.
///
/// Fails (the transaction must abort) on a recovery row that doesn't decode:
/// its parity extent could be neither freed nor kept named.
pub(crate) fn drop_live_bytes(
    p: &mut PackedTables<'_>,
    pack_id: u64,
    id: &ChunkId,
    len: u32,
    freed: &mut Vec<ExtentRef>,
) -> Result<bool> {
    let mut pack = find_pack(Some(&p.pack), pack_id)?
        .ok_or_else(|| CoreError::Corrupt(format!("chunk {id:?} names missing pack {pack_id}")))?;
    pack.live_bytes = pack.live_bytes.checked_sub(len).ok_or_else(|| {
        CoreError::Corrupt(format!(
            "pack {pack_id} has {} live bytes, fewer than its chunk {id:?} ({len})",
            pack.live_bytes
        ))
    })?;
    let key = pack_key(pack_id);
    if pack.live_bytes > 0 {
        p.pack.insert(key.as_slice(), pack.encode().as_slice())?;
        return Ok(false);
    }
    p.pack.remove(key.as_slice())?;
    freed.push(pack.extent);
    if let Some(table) = p.recovery.as_mut()
        && let Some(row) = find_recovery(Some(&*table), pack_id)?
    {
        table.remove(key.as_slice())?;
        freed.push(row.parity);
    }
    Ok(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_format::{ChunkMapping, ChunkRecord, CodecId, PackRecord, TransformId};

    use super::*;
    use crate::testing::{
        Fixture, chunk_rows, fixture, fixture_v1, pack_rows, put_chunk_row, put_pack_row,
        write_extent,
    };

    fn chunk_ref(id: ChunkId) -> Mapping {
        Mapping::Chunk(ChunkMapping {
            chunk: id,
            skip: 0,
            logical_len: 10,
        })
    }

    /// Pack 1 (100 raw bytes, `live` of them live) and chunks `a` (60 bytes)
    /// and `b` (40 bytes) in it, with `refs_a` and 1 references.
    fn seed(f: &Fixture, live: u32, refs_a: u64) -> (ChunkId, ChunkId, ExtentRef) {
        let extent = write_extent(&f.vol, &[7u8; 100]);
        put_pack_row(
            &f.vol,
            1,
            &PackRecord {
                extent,
                codec: CodecId::RAW,
                transform: TransformId::NONE,
                raw_len: 100,
                live_bytes: live,
            },
        );
        let (a, b) = (ChunkId::of(b"a"), ChunkId::of(b"b"));
        for (id, skip, len, refcount) in [(a, 0, 60, refs_a), (b, 60, 40, 1)] {
            put_chunk_row(
                &f.vol,
                &id,
                &ChunkRecord {
                    pack: 1,
                    skip,
                    len,
                    refcount,
                },
            );
        }
        (a, b, extent)
    }

    /// Runs `release` on each of `ms` in one transaction, commits if all
    /// succeed, and returns what was queued for freeing.
    fn release_all(f: &Fixture, ms: &[Mapping]) -> Result<Vec<ExtentRef>> {
        let txn = f.vol.shared.meta.begin_write().unwrap();
        let mut freed = Vec::new();
        let r = {
            let mut t = Tables::open(&txn, f.vol.shared.packed, f.vol.shared.recovery).unwrap();
            ms.iter().try_for_each(|m| release(&mut t, m, &mut freed))
        };
        match r {
            Ok(()) => {
                txn.commit().unwrap();
                Ok(freed)
            }
            Err(e) => {
                txn.abort().unwrap();
                Err(e)
            }
        }
    }

    fn refcount(f: &Fixture, id: ChunkId) -> Option<u64> {
        chunk_rows(&f.vol)
            .into_iter()
            .find(|(k, _)| *k == id)
            .map(|(_, r)| r.refcount)
    }

    #[test]
    fn a_direct_mapping_queues_its_extent() {
        let f = fixture(false);
        let extent = write_extent(&f.vol, &[1u8; 10]);
        let m = Mapping::Direct(chonkfs_format::ExtentMapping {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            logical_len: 10,
            extent,
        });
        assert_eq!(release_all(&f, &[m]).unwrap(), vec![extent]);
    }

    #[test]
    fn a_shared_chunk_only_loses_one_reference() {
        let f = fixture(false);
        let (a, _, _) = seed(&f, 100, 3);
        assert!(release_all(&f, &[chunk_ref(a)]).unwrap().is_empty());
        assert_eq!(refcount(&f, a), Some(2));
        assert_eq!(pack_rows(&f.vol)[0].1.live_bytes, 100);
    }

    #[test]
    fn the_last_reference_drops_the_chunk_and_its_live_bytes() {
        let f = fixture(false);
        let (a, b, _) = seed(&f, 100, 1);
        assert!(release_all(&f, &[chunk_ref(a)]).unwrap().is_empty());
        assert_eq!(refcount(&f, a), None);
        assert_eq!(refcount(&f, b), Some(1));
        assert_eq!(pack_rows(&f.vol)[0].1.live_bytes, 40);
    }

    #[test]
    fn the_last_chunk_of_a_pack_frees_the_pack() {
        let f = fixture(false);
        let (a, b, extent) = seed(&f, 100, 2);
        let freed = release_all(&f, &[chunk_ref(a), chunk_ref(b), chunk_ref(a)]).unwrap();
        assert_eq!(freed, vec![extent], "freed once, after the last chunk");
        assert!(chunk_rows(&f.vol).is_empty());
        assert!(pack_rows(&f.vol).is_empty());
    }

    #[test]
    fn inconsistent_rows_fail_and_change_nothing() {
        // A missing chunk.
        let f = fixture(false);
        seed(&f, 100, 1);
        let ghost = ChunkId::of(b"ghost");
        assert!(matches!(
            release_all(&f, &[chunk_ref(ghost)]),
            Err(CoreError::Corrupt(_))
        ));

        // Live bytes that would go below zero: the transaction aborts, so the
        // chunk keeps its row and reference.
        let f = fixture(false);
        let (a, _, _) = seed(&f, 50, 1);
        assert!(matches!(
            release_all(&f, &[chunk_ref(a)]),
            Err(CoreError::Corrupt(_))
        ));
        assert_eq!(refcount(&f, a), Some(1));
        assert_eq!(pack_rows(&f.vol)[0].1.live_bytes, 50);

        // A chunk naming a missing pack.
        let f = fixture(false);
        let orphan = ChunkId::of(b"o");
        put_chunk_row(
            &f.vol,
            &orphan,
            &ChunkRecord {
                pack: 9,
                skip: 0,
                len: 1,
                refcount: 1,
            },
        );
        assert!(matches!(
            release_all(&f, &[chunk_ref(orphan)]),
            Err(CoreError::Corrupt(_))
        ));
        assert_eq!(refcount(&f, orphan), Some(1));
    }

    #[test]
    fn a_kind_2_mapping_without_the_packed_feature_is_corrupt() {
        let f = fixture_v1(false);
        assert!(matches!(
            release_all(&f, &[chunk_ref(ChunkId::of(b"x"))]),
            Err(CoreError::Corrupt(_))
        ));
    }
}
