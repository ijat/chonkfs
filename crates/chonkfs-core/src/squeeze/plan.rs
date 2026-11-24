//! Planning a unit: its bytes, the rows it replaces, and what replaces them.
//!
//! Each unit is read in one snapshot (bytes through the reader, so the read
//! bound and kind-2 handling are the reader's, plus the rows it covers). The
//! rows and the inode are compared again inside the apply's transaction, so
//! nothing here has to stay true; it is the plan the apply checks against.
//!
//! What the new row points at (`Target`):
//! - nothing, for a unit of zeros (it becomes a hole);
//! - a chunk created by this pass: the same pack's entry, or a chunk an
//!   earlier unit of this pass stores (applied before this one, since units
//!   apply in order);
//! - an existing chunk, looked up in a fresh snapshot and referenced only
//!   after its bytes were decoded and hashed to its key (I-DEDUP-TRUST: a
//!   crafted chunk row must not make a file read someone else's bytes);
//! - new bytes: small files go to one open solid pack per detected class,
//!   flushed at [`SOLID_MIN`] raw bytes, [`SOLID_MAX_SWAPS`] files or the end
//!   of the pass; a 1 MiB unit
//!   gets a pack of its own.
//!
//! I-DETERMINISTIC: what a lookup of an existing chunk finds could depend on
//! how far the applies have got only if a queued, maybe unapplied unit
//! releases a reference to that chunk (its replaced rows name it). The
//! planner remembers those chunks, and before looking one of them up the
//! engine applies everything queued (`must_settle`), so the answer is the
//! same for any thread count. Snapshots are short: a read transaction kept
//! open across many applies keeps redb from reusing the pages they free, and
//! the metadata grows by gigabytes on a large tree (measured: 17 MB → 1 GB
//! for 39,000 units).
//!
//! A unit whose pack would take more of the image than it gives back is left
//! as it is (the growth rule, `apply`), which only the worker's bytes can
//! decide. It isn't read again while its rows stay the same and the volume
//! stays open: [`Shared::units_left_alone`] remembers it, without the rows, in
//! a few tens of bytes, and forgets it once it is gone (`memo`). So a unit left
//! alone costs one read, one compression and one parity computation per open,
//! and no write and no commit; what it gives back can only be looked at again
//! by the next open. Only units that can't pay for themselves are remembered
//! ([`Swap::pays_for_itself`]): one of those is what made a solid pack too big,
//! and the others get a pack without it on the next pass. A unit that reads as
//! damaged isn't left alone, so nothing remembers it: the next pass reads it
//! again, and if its chunk is on a pack older than that pass by then, and the
//! unit pays for itself, it gets a pack there and then.

use std::collections::{HashMap, HashSet};
use std::sync::PoisonError;

use chonkfs_codec::{Class, detect};
use chonkfs_format::{
    BLOCK_SIZE, Checksum, ChunkId, ChunkMapping, ChunkRecord, FileKind, Level, MAX_PACK_RAW_LEN,
    Mapping, Timestamp,
};
use chonkfs_store::StoreError;
use chonkfs_vfs::Ino;
use redb::ReadTransaction;

use crate::data::{Mapped, PackedView, mapping_at_or_before, mappings_in};
use crate::error::{CoreError, Result};
use crate::schema::{EXTMAP, INODE, find_chunk, find_inode};
use crate::volume::Shared;

use super::SqueezeReport;

/// Files up to this size are one unit and share solid packs.
pub(crate) const SMALL_MAX: u64 = 64 * 1024;
/// Larger files are cut into units on this grid (the most a chunk holds).
pub(crate) const CELL: u64 = MAX_PACK_RAW_LEN as u64;
/// A solid pack of small files is compressed once it holds this many bytes.
pub(crate) const SOLID_MIN: usize = 256 * 1024;

/// ...or once this many files share it: one apply changes every file of its
/// pack in one transaction under their stripe locks, so a pack of tiny files
/// must not hold writers and commits for long.
pub(crate) const SOLID_MAX_SWAPS: usize = 1024;

const _: () = assert!(
    SOLID_MIN as u64 + SMALL_MAX <= CELL,
    "a solid pack must stay within the pack limit"
);

/// Blocks `len` bytes take in the image.
pub(super) fn blocks(len: u64) -> u64 {
    len.div_ceil(BLOCK_SIZE)
}

/// What a unit left alone is known by: the level it was compressed at, as a
/// stronger one may make it fit, its length and its rows, which say what its
/// bytes are and what it gives back. Not its chunks' refcounts: when a planner
/// reads those depends on how far the applies have got (I-DETERMINISTIC).
fn fingerprint(level: Level, len: u64, rows: &[Mapped]) -> Checksum {
    let mut bytes = vec![level as u8];
    bytes.extend_from_slice(&len.to_le_bytes());
    for (start, m) in rows {
        bytes.extend_from_slice(&start.to_le_bytes());
        bytes.extend_from_slice(&m.encode());
    }
    Checksum::of(&bytes)
}

/// What a unit's new row names.
#[derive(Debug, Clone, Copy)]
pub(super) enum Target {
    /// Nothing: the unit is all zeros and becomes a hole.
    Hole,
    /// Entry `i` of this unit's pack.
    Entry(usize),
    /// A chunk that was there before this pass, verified; the apply checks it
    /// still is, at the same place.
    Existing(ChunkId, ChunkRecord),
    /// A chunk an earlier unit of this pass stores.
    ThisPass(ChunkId),
}

/// One file range to swap from its current rows to one kind-2 row (or none).
#[derive(Debug)]
pub(super) struct Swap {
    pub ino: u64,
    /// The range `[a, b)`; `a` is 0 or on the 1 MiB grid.
    pub a: u64,
    pub b: u64,
    /// The rows starting in `[a, b)` when planned; the apply requires the same.
    pub expected: Vec<Mapped>,
    pub target: Target,
}

impl Swap {
    /// Whether its kind-1 rows hold as many blocks as its bytes take stored
    /// raw. A codec that doesn't shrink them falls back to raw, so such a swap
    /// can't be what makes a pack bigger than its swaps give back, unless its
    /// rows are over blocks that don't count (`claimed::PassStart`), which only
    /// a crafted row or a racing writer has: it is read again by the next pass.
    fn pays_for_itself(&self) -> bool {
        let rows: u64 = self
            .expected
            .iter()
            .filter_map(|(_, m)| m.direct())
            .map(|d| blocks(u64::from(d.extent.len)))
            .sum();
        rows >= blocks(self.b - self.a)
    }
}

/// A chunk stored in a pack: its id and place in the pack's raw bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Entry {
    pub id: ChunkId,
    pub skip: u32,
    pub len: u32,
}

/// The pack a unit stores.
pub(super) struct PackPlan {
    /// The chunks back to back; handed to a worker when the unit is queued.
    pub raw: Vec<u8>,
    pub class: Class,
    pub entries: Vec<Entry>,
}

/// What one apply does: swap the rows of every `swaps` entry, storing `pack`
/// (if any) first.
pub(super) struct Unit {
    pub swaps: Vec<Swap>,
    pub pack: Option<PackPlan>,
}

impl Unit {
    /// The chunks of this unit's pack, if it has one.
    pub fn entries(&self) -> &[Entry] {
        self.pack.as_ref().map_or(&[], |p| &p.entries)
    }

    /// The chunks this unit's pack would create.
    pub fn entry_ids(&self) -> impl Iterator<Item = ChunkId> + '_ {
        self.entries().iter().map(|e| e.id)
    }
}

/// Where a chunk created by this pass lives.
#[derive(Debug, Clone, Copy)]
enum Owner {
    /// Entry `entry` of the open solid pack in builder slot `builder`.
    Open { builder: usize, entry: usize },
    /// A queued (or applied) unit's pack.
    Queued,
}

/// An open solid pack of small files of one class.
struct Builder {
    class: Class,
    raw: Vec<u8>,
    entries: Vec<Entry>,
    swaps: Vec<Swap>,
}

/// A unit's bytes and rows from one snapshot.
pub(super) struct UnitData {
    ino: u64,
    a: u64,
    b: u64,
    small: bool,
    expected: Vec<Mapped>,
    bytes: Vec<u8>,
    /// The chunk id of `bytes`; `None` if they are all zeros.
    id: Option<ChunkId>,
}

impl UnitData {
    /// The unit's length in file bytes.
    pub fn len(&self) -> u64 {
        self.b - self.a
    }
}

enum Read {
    /// Nothing to do (gone, unlinked, shrunk, no raw rows left, or left alone
    /// by an earlier pass as it still is).
    Skip,
    /// A row crosses the unit's boundary.
    Layout,
    Data(UnitData),
}

/// The planning state of one pass.
pub(super) struct Planner<'a> {
    shared: &'a Shared,
    cutoff: Timestamp,
    /// The level packs of this pass are compressed at.
    level: Level,
    ours: HashMap<ChunkId, Owner>,
    /// Chunks that queued units (applied or not, since the last settle)
    /// release a reference to.
    released: HashSet<ChunkId>,
    /// Chunks of this pass whose pack was left alone.
    unstored: HashSet<ChunkId>,
    /// Open solid packs; slots never move, so `Owner::Open` stays valid, and
    /// are flushed in slot order (first use), which is deterministic.
    builders: Vec<Builder>,
}

impl<'a> Planner<'a> {
    pub fn new(shared: &'a Shared, cutoff: Timestamp, level: Level) -> Self {
        Self {
            shared,
            cutoff,
            level,
            ours: HashMap::new(),
            released: HashSet::new(),
            unstored: HashSet::new(),
            builders: Vec::new(),
        }
    }

    pub fn cutoff(&self) -> Timestamp {
        self.cutoff
    }

    /// Reads unit `a` of file `ino`; `None` if there is nothing to do. A unit
    /// that can't be read is counted as damaged and skipped; the pass goes on.
    pub fn read(&self, ino: u64, a: u64, report: &mut SqueezeReport) -> Option<UnitData> {
        let data = match self.read_unit(ino, a) {
            Ok(Read::Data(d)) => d,
            Ok(Read::Skip) => return None,
            Ok(Read::Layout) => {
                report.skipped_layout += 1;
                return None;
            }
            Err(e) => {
                tracing::warn!(ino, offset = a, error = %e, "squeeze: unit unreadable; left alone");
                report.skipped_damaged += 1;
                return None;
            }
        };
        // No lock and no snapshot is held here: a test can change the file.
        self.shared.race_point("squeeze:planned");
        Some(data)
    }

    /// Whether everything queued must be applied before `data` is placed:
    /// it may match an existing chunk that a queued unit releases.
    pub fn must_settle(&self, data: &UnitData) -> bool {
        data.id
            .is_some_and(|id| self.released.contains(&id) && !self.ours.contains_key(&id))
    }

    /// Everything queued has been applied.
    pub fn settled(&mut self) {
        self.released.clear();
    }

    /// `unit` is queued: remember the chunks its replaced rows name.
    pub fn queued(&mut self, unit: &Unit) {
        for s in &unit.swaps {
            for (_, m) in &s.expected {
                if let Mapping::Chunk(c) = m {
                    self.released.insert(c.chunk);
                }
            }
        }
    }

    /// Decides what replaces the rows of `data`; returns the units to queue
    /// now, in order.
    pub fn place(&mut self, data: UnitData, report: &mut SqueezeReport) -> Result<Vec<Unit>> {
        let UnitData {
            ino,
            a,
            b,
            small,
            expected,
            bytes,
            id,
        } = data;
        let mut out = Vec::new();
        let swap = |target| Swap {
            ino,
            a,
            b,
            expected,
            target,
        };
        let Some(id) = id else {
            out.push(Unit {
                swaps: vec![swap(Target::Hole)],
                pack: None,
            });
            return Ok(out);
        };
        match self.ours.get(&id).copied() {
            Some(Owner::Open { builder, entry }) => {
                if let Some(bld) = self.builders.get_mut(builder) {
                    bld.swaps.push(swap(Target::Entry(entry)));
                    if bld.swaps.len() >= SOLID_MAX_SWAPS {
                        out.extend(self.take(builder));
                    }
                }
                return Ok(out);
            }
            Some(Owner::Queued) => {
                out.push(Unit {
                    swaps: vec![swap(Target::ThisPass(id))],
                    pack: None,
                });
                return Ok(out);
            }
            None => {}
        }
        if let Some(rec) = self.existing(&id, bytes.len()) {
            match rec {
                Ok(rec) => out.push(Unit {
                    swaps: vec![swap(Target::Existing(id, rec))],
                    pack: None,
                }),
                Err(()) => {
                    tracing::warn!(chunk = ?id, "squeeze: a chunk's bytes don't match its key; not deduplicated");
                    report.poisoned_chunks += 1;
                }
            }
            return Ok(out);
        }
        let len = u32::try_from(bytes.len())
            .map_err(|_| CoreError::Corrupt("unit longer than a pack".into()))?;
        let class = detect(&bytes);
        if small {
            let slot = self.builder_for(class);
            let bld = &mut self.builders[slot];
            let entry = bld.entries.len();
            let skip = u32::try_from(bld.raw.len())
                .map_err(|_| CoreError::Corrupt("solid pack too large".into()))?;
            bld.entries.push(Entry { id, skip, len });
            bld.raw.extend_from_slice(&bytes);
            bld.swaps.push(swap(Target::Entry(entry)));
            self.ours.insert(
                id,
                Owner::Open {
                    builder: slot,
                    entry,
                },
            );
            let full = &self.builders[slot];
            if full.raw.len() >= SOLID_MIN || full.swaps.len() >= SOLID_MAX_SWAPS {
                out.extend(self.take(slot));
            }
        } else {
            self.ours.insert(id, Owner::Queued);
            out.push(Unit {
                swaps: vec![swap(Target::Entry(0))],
                pack: Some(PackPlan {
                    raw: bytes,
                    class,
                    entries: vec![Entry { id, skip: 0, len }],
                }),
            });
        }
        Ok(out)
    }

    /// The pack of `unit` was left alone. Its chunks stay in `ours`, unlike
    /// the chunks of a pack that failed: a later unit with the same bytes then
    /// names one whether it was planned before this apply or after it, and
    /// [`names_left_alone`](Self::names_left_alone) settles it in apply order,
    /// so the image doesn't depend on the thread count (I-DETERMINISTIC).
    pub fn left_alone(&mut self, unit: &Unit) {
        self.unstored.extend(unit.entry_ids());
        self.remember(unit);
    }

    /// Whether `unit` names a chunk of a pack left alone in this pass. It has
    /// nothing to point at, and is left alone in turn, or many identical units
    /// would take a pass each.
    pub fn names_left_alone(&self, unit: &Unit) -> bool {
        unit.swaps
            .iter()
            .any(|s| matches!(s.target, Target::ThisPass(id) if self.unstored.contains(&id)))
    }

    /// Passes don't read the swaps of `unit` again, if they can't pay for
    /// themselves, until their rows change.
    pub fn remember(&self, unit: &Unit) {
        let mut memo = self
            .shared
            .units_left_alone
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for s in unit.swaps.iter().filter(|s| !s.pays_for_itself()) {
            let known = fingerprint(self.level, s.b - s.a, &s.expected);
            memo.insert((s.ino, s.a), known);
        }
    }

    /// Whether unit `[a, b)` of `ino`, with `rows` now, was left alone as it
    /// is.
    fn was_left_alone(&self, ino: u64, a: u64, b: u64, rows: &[Mapped]) -> bool {
        let mut memo = self
            .shared
            .units_left_alone
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match memo.get(&(ino, a)) {
            Some(known) if *known == fingerprint(self.level, b - a, rows) => true,
            Some(_) => {
                memo.remove(&(ino, a));
                false
            }
            None => false,
        }
    }

    /// The open solid packs, in slot order, at the end of the pass.
    pub fn finish(&mut self) -> Vec<Unit> {
        (0..self.builders.len())
            .filter_map(|slot| self.take(slot))
            .collect()
    }

    /// Chunks that `unit` didn't store after all (its pack failed, or the
    /// files changed): later units with the same bytes plan them anew.
    pub fn forget(&mut self, ids: impl IntoIterator<Item = ChunkId>) {
        for id in ids {
            self.ours.remove(&id);
        }
    }

    /// The builder slot for `class`, opened on first use.
    fn builder_for(&mut self, class: Class) -> usize {
        match self.builders.iter().position(|b| b.class == class) {
            Some(slot) => slot,
            None => {
                self.builders.push(Builder {
                    class,
                    raw: Vec::new(),
                    entries: Vec::new(),
                    swaps: Vec::new(),
                });
                self.builders.len() - 1
            }
        }
    }

    /// Closes the solid pack in `slot` as a unit; `None` if it is empty.
    fn take(&mut self, slot: usize) -> Option<Unit> {
        let bld = self.builders.get_mut(slot)?;
        if bld.entries.is_empty() {
            return None;
        }
        let entries = std::mem::take(&mut bld.entries);
        for e in &entries {
            self.ours.insert(e.id, Owner::Queued);
        }
        Some(Unit {
            swaps: std::mem::take(&mut bld.swaps),
            pack: Some(PackPlan {
                raw: std::mem::take(&mut bld.raw),
                class: bld.class,
                entries,
            }),
        })
    }

    /// The existing chunk `id`, if there is one: `Ok` once its `len` bytes
    /// were decoded and hash to `id` (I-DEDUP-TRUST), `Err` if they don't (or
    /// can't be read, or the row doesn't decode). One short snapshot, pinned until
    /// the extent read is done.
    fn existing(&self, id: &ChunkId, len: usize) -> Option<std::result::Result<ChunkRecord, ()>> {
        // `_snapshot` (and its read pin) lives until `verify` has read the pack
        // extent: the view's tables hold redb's snapshot alive, but not the pin.
        let (view, _snapshot) = match self
            .shared
            .read_txn()
            .and_then(|txn| Ok((PackedView::open(&txn)?, txn)))
        {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "squeeze: chunk lookup failed");
                return Some(Err(()));
            }
        };
        match find_chunk(view.chunk.as_ref(), id) {
            Ok(None) => None,
            Ok(Some(rec)) if self.verify(&view, id, &rec, len) => Some(Ok(rec)),
            Ok(Some(_)) | Err(_) => Some(Err(())),
        }
    }

    /// Whether chunk `id` (`rec`) holds `len` bytes that hash to `id`. The
    /// pack is decoded through the reader's checks and cache; any failure
    /// means "no".
    fn verify(&self, view: &PackedView, id: &ChunkId, rec: &ChunkRecord, len: usize) -> bool {
        if rec.len as usize != len {
            return false;
        }
        let whole = ChunkMapping {
            chunk: *id,
            skip: 0,
            logical_len: rec.len,
        };
        match self.shared.load_chunk(view, &whole) {
            Ok((raw, at)) => raw
                .get(at..at + len)
                .is_some_and(|bytes| ChunkId::of(bytes) == *id),
            Err(e) => {
                tracing::warn!(chunk = ?id, error = %e, "squeeze: an existing chunk didn't decode");
                false
            }
        }
    }

    /// Reads unit `a` of `ino`, once more on a fresh snapshot if an extent
    /// was reused under an old one (as `Shared::read_retrying`).
    fn read_unit(&self, ino: u64, a: u64) -> Result<Read> {
        let first = self.shared.read_txn()?;
        match self.read_unit_in(&first, ino, a) {
            Err(CoreError::Store(StoreError::CorruptExtent { .. })) => {
                drop(first);
                #[cfg(any(test, feature = "testing"))]
                self.shared
                    .stale_reads
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let second = self.shared.read_txn()?;
                self.read_unit_in(&second, ino, a)
            }
            done => done,
        }
    }

    fn read_unit_in(&self, txn: &ReadTransaction, ino: u64, a: u64) -> Result<Read> {
        let inode = match find_inode(&txn.open_table(INODE)?, ino)? {
            Some(r) if r.kind == FileKind::File && r.nlink > 0 => r,
            _ => return Ok(Read::Skip),
        };
        let small = inode.size <= SMALL_MAX;
        let b = if small {
            if a != 0 {
                return Ok(Read::Skip);
            }
            inode.size
        } else {
            a.saturating_add(CELL).min(inode.size)
        };
        if a >= b {
            return Ok(Read::Skip);
        }
        let extmap = txn.open_table(EXTMAP)?;
        if let Some(before) = a.checked_sub(1)
            && let Some((start, m)) = mapping_at_or_before(&extmap, ino, before)?
            && start + u64::from(m.logical_len()) > a
        {
            return Ok(Read::Layout);
        }
        let expected = mappings_in(&extmap, ino, a, b)?;
        if expected
            .iter()
            .any(|(start, m)| start + u64::from(m.logical_len()) > b)
        {
            return Ok(Read::Layout);
        }
        if !expected
            .iter()
            .any(|(_, m)| matches!(m, Mapping::Direct(_)))
        {
            return Ok(Read::Skip);
        }
        if self.was_left_alone(ino, a, b, &expected) {
            return Ok(Read::Skip);
        }
        // `b − a ≤ CELL = MAX_IO`, so this is one read.
        let len = u32::try_from(b - a).map_err(|_| CoreError::Corrupt("unit too long".into()))?;
        let bytes = self.shared.read_in(txn, Ino(ino), a, len)?;
        if bytes.len() as u64 != b - a {
            return Err(CoreError::Corrupt(format!(
                "inode {ino}: read {} of {} bytes at {a}",
                bytes.len(),
                b - a
            )));
        }
        let id = (!bytes.iter().all(|&x| x == 0)).then(|| ChunkId::of(&bytes));
        Ok(Read::Data(UnitData {
            ino,
            a,
            b,
            small,
            expected,
            bytes,
            id,
        }))
    }
}
