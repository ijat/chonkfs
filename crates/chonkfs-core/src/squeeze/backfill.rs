//! Backfill: giving a pack without a usable recovery row its parity.
//!
//! Squeeze and repack protect the packs they write, in the pack's own
//! transaction, so this finds only packs an upgraded image brought along and
//! rows that no longer bind (D3). It runs at the end of a pass, after repack,
//! on images whose percentage isn't 0.
//!
//! A candidate's stored bytes are read through the checksum in its extent
//! reference: parity over damaged bytes would make the damage permanent, so a
//! pack that doesn't read is skipped (counted, no commit) and looked at again
//! by every later pass. The parity is computed on the coordinator (it costs
//! far less than the read and the hash, and a unit with no pack to compress
//! keeps the apply order for free).
//!
//! The apply is one epoch section: write the parity, one background
//! transaction, no stripe locks (no mapping changes). The foreground changes
//! pack rows only inside transactions, so the apply compares the pack and the
//! row with the scan inside its own (C-CAS): anything else and the parity goes
//! back (C-LEAK). A replaced stale row's parity is freed after the commit
//! (I-DEFER).

use chonkfs_codec::recovery::Protection;
use chonkfs_format::{ExtentRef, PackRecord, RecoveryRecord, decode_pack_key, pack_key};
use redb::ReadableTable;

use crate::checked::Checked;
use crate::data::Fresh;
use crate::error::{CoreError, Result};
use crate::schema::{
    PACK, RECOVERY, Tables, decode_recovery, find_pack, find_recovery, open_optional,
};
use crate::volume::{Outcome, Shared};

use super::apply::{packed_tables, recovery_row, recovery_table};
use super::claimed::{ClaimedBlocks, whole_table};
use super::worker::protect;

/// A pack to protect, as the scan saw it.
pub(super) struct Candidate {
    pack: u64,
    extent: ExtentRef,
    /// The row that doesn't bind; `None` if the pack has none.
    stale: Option<RecoveryRecord>,
}

/// Every pack in id order with no row, or with a row that doesn't bind. One
/// snapshot, closed before anything is applied. Fails with `Corrupt` on a row
/// that doesn't decode (D9), wherever it is: the pass must not write around
/// corruption it walked past.
///
/// Both tables are in pack id order, so they are walked side by side: only
/// candidates are kept, however many rows the image has.
///
/// No two rows may share a block ([`ClaimedBlocks`]), checked over every pack
/// and every parity extent, not only the candidates: pack rows sharing one
/// would each be read and given their own parity, a write without a limit the
/// image justifies, and rows sharing a parity extent would each free it. With
/// candidates it checks kind-1 rows too: a stale row's parity goes back.
pub(super) fn candidates(shared: &Shared) -> Result<Vec<Candidate>> {
    let mut claimed = ClaimedBlocks::default();
    let txn = shared.read_txn()?;
    let Some(packs) = open_optional(&txn, PACK)? else {
        return Ok(Vec::new());
    };
    let table = open_optional(&txn, RECOVERY)?;
    let mut rows = match &table {
        Some(t) => Some(Checked::new(t.iter()?, whole_table("fs.recovery scan"))),
        None => None,
    };
    let mut next_row = |claimed: &mut ClaimedBlocks| -> Result<Option<(u64, RecoveryRecord)>> {
        let Some((k, v)) = rows.as_mut().and_then(Iterator::next).transpose()? else {
            return Ok(None);
        };
        let id = decode_pack_key(k.value())
            .map_err(|e| CoreError::Corrupt(format!("fs.recovery key: {e}")))?;
        let found = decode_recovery(id, v.value())?;
        claimed.claim(&found.parity)?;
        Ok(Some((id, found)))
    };
    let mut out = Vec::new();
    let mut row = next_row(&mut claimed)?;
    for item in Checked::new(packs.iter()?, whole_table("fs.pack scan")) {
        let (k, v) = item?;
        let pack = decode_pack_key(k.value())?;
        let extent = PackRecord::decode(v.value())?.extent;
        claimed.claim(&extent)?;
        // A row before this pack names no pack: `check`'s to report.
        while row.as_ref().is_some_and(|(id, _)| *id < pack) {
            row = next_row(&mut claimed)?;
        }
        let stale = match row.take_if(|(id, _)| *id == pack) {
            Some((_, found)) => {
                row = next_row(&mut claimed)?;
                if found.binds(&extent) {
                    continue;
                }
                Some(found)
            }
            None => None,
        };
        out.push(Candidate {
            pack,
            extent,
            stale,
        });
    }
    while row.is_some() {
        row = next_row(&mut claimed)?;
    }
    if !out.is_empty() {
        claimed.claim_raw(&txn)?;
    }
    Ok(out)
}

impl Candidate {
    /// The stored bytes this candidate costs to read.
    pub fn stored_len(&self) -> u64 {
        u64::from(self.extent.len)
    }

    /// Reads the pack and computes its parity at `percent`; `None` (with a
    /// warning) if it can't be read or protected.
    pub fn prepare(self, shared: &Shared, percent: u8) -> Option<BackfillUnit> {
        let protected = shared
            .meta
            .store()
            .read_extent(&self.extent)
            .map_err(CoreError::from)
            .and_then(|stored| protect(&stored, percent).map_err(CoreError::from));
        match protected {
            Ok(protection) => Some(BackfillUnit {
                pack: self.pack,
                extent: self.extent,
                stale: self.stale,
                protection,
            }),
            Err(e) => {
                tracing::warn!(pack = self.pack, error = %e, "backfill: a pack didn't read; left unprotected");
                None
            }
        }
    }
}

/// Parity ready to store for one pack.
pub(super) struct BackfillUnit {
    pack: u64,
    extent: ExtentRef,
    stale: Option<RecoveryRecord>,
    protection: Protection,
}

impl BackfillUnit {
    /// The stored bytes of the pack.
    pub fn stored_len(&self) -> u64 {
        u64::from(self.extent.len)
    }

    /// The parity bytes this unit writes.
    pub fn parity_bytes(&self) -> u64 {
        self.protection.parity.len() as u64
    }
}

/// Applies `unit`; returns whether its row went in.
pub(super) fn apply(shared: &Shared, unit: &BackfillUnit) -> Result<bool> {
    // Nothing is held here, so a test can change the rows first.
    shared.race_point("backfill:before-apply");
    shared.epoch_section(|| {
        let store = shared.meta.store();
        let mut fresh = Fresh::new(store);
        let parity = store.write_extent(&unit.protection.parity)?;
        fresh.push(parity);
        let mut freed = Vec::new();
        let done = shared.run_background_txn(|t| insert_row(t, unit, parity, &mut freed))?;
        if done {
            fresh.keep();
        } else {
            // Unreferenced: returned now (C-LEAK).
            drop(fresh);
        }
        shared.free_extents(&freed);
        Ok(done)
    })
}

/// The transaction of [`apply`]: the row goes in if the pack still has the
/// bytes the parity was computed from and the row is still what the scan saw;
/// `Unchanged(false)` otherwise.
fn insert_row(
    t: &mut Tables<'_>,
    unit: &BackfillUnit,
    parity: ExtentRef,
    freed: &mut Vec<ExtentRef>,
) -> Result<Outcome<bool>> {
    let packed = packed_tables(t)?;
    let Some(pack) = find_pack(Some(&packed.pack), unit.pack)? else {
        return Ok(Outcome::Unchanged(false));
    };
    let (now, then) = (&pack.extent, &unit.extent);
    if (now.checksum, now.len) != (then.checksum, then.len) {
        return Ok(Outcome::Unchanged(false));
    }
    let table = recovery_table(packed)?;
    let row = find_recovery(Some(&*table), unit.pack)?;
    if row != unit.stale {
        return Ok(Outcome::Unchanged(false));
    }
    let new = recovery_row(&pack.extent, parity, &unit.protection)?;
    table.insert(pack_key(unit.pack).as_slice(), new.encode().as_slice())?;
    if let Some(old) = row {
        freed.push(old.parity);
    }
    Ok(Outcome::Changed(true))
}
