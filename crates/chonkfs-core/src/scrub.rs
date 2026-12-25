//! `scrub`: repairs damaged copies in place from the bytes the image still
//! holds elsewhere (FORMAT.md → Repair).
//!
//! Two phases on one backing, so the lock a caller took on it covers both.
//! Phase 1 opens the image read-only and runs exactly `check`'s walk
//! ([`fsck_with`]) plus the header copies and every older ring root's mirrored
//! structures ([`root_mirrors`]), and turns the structured damage into a plan
//! of *instructions*: which ref to restore and where its right bytes are. It
//! also rehearses each instruction (reads and rebuilds the bytes, then drops
//! them), so the report says what a repair would really do. Phase 2 reopens
//! the same backing writable, store only (no metadata layer, no commit, no
//! ring slot), checks nothing moved, recomputes every instruction's bytes from
//! the store and hands them to [`Store::restore_extents`], which writes only
//! bytes equal to the ref's checksum. Bytes are never carried from phase 1
//! into a write.
//!
//! What is restorable, and only this: a metadata copy from its sibling (same
//! length and checksum, sibling verifies); a pack from its recovery row
//! (`binds`, `reconstruct`); a parity extent from its pack (verified or
//! rebuilt first) when the recomputed parity hashes to the row's checksum;
//! the A/B header slots, by the writable open and close themselves; a tail
//! copy that doesn't decode, by [`Store::rewrite_tail`]. Everything else is
//! damage left, named, with the files it breaks.
//!
//! A scrub that has nothing to restore, and every `dry_run`, never opens the
//! image writable, so the image stays byte for byte as it was.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use chonkfs_codec::recovery;
use chonkfs_crypt::Unlock;
use chonkfs_format::{BLOCK_SIZE, Checksum, ExtentRef, HeaderSlot, MirrorRef, RecoveryRecord};
use chonkfs_meta::{Meta, root_mirrors};
use chonkfs_store::{Backing, ExtentRead, OpenOptions, OpenReport, Store, StoreError};
use tracing::{debug, warn};

use crate::error::{CoreError, Result};
use crate::fsck::{AffectedFiles, FsDamage, files_of, fsck_with};
use crate::progress::{Progress, Unit};

/// Bytes handed to one [`Store::restore_extents`] call at most, so a badly
/// damaged image doesn't hold every rebuilt pack in memory at once.
const MAX_BATCH_BYTES: usize = 64 << 20;

/// Unrepairable data items that get their files named; each lookup scans the
/// mappings once, so a wrecked image doesn't cost one scan per extent.
pub const MAX_ITEMS_WITH_FILES: usize = 20;

/// How [`scrub`] runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScrubOptions {
    /// Plan and report only: the image is never opened writable.
    pub dry_run: bool,
}

/// Something scrub found damaged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScrubItem {
    /// A copy of a mirrored metadata structure (allocator state, page table,
    /// metadata block) of ring root `root` (0 = the newest).
    MetaCopy {
        /// The structure.
        what: &'static str,
        /// Ring index of the first root found naming it.
        root: usize,
        /// The damaged copy.
        extent: ExtentRef,
    },
    /// A pack extent.
    Pack {
        /// The pack's id.
        id: u64,
        /// Its extent.
        extent: ExtentRef,
    },
    /// The parity extent of a pack's recovery row.
    Parity {
        /// The protected pack's id.
        pack: u64,
        /// The parity extent.
        extent: ExtentRef,
    },
    /// A kind-1 file data extent.
    Kind1 {
        /// The inode whose mapping names it.
        ino: u64,
        /// The mapping's file offset.
        offset: u64,
        /// The extent.
        extent: ExtentRef,
    },
    /// A recovery row that disagrees with the pack it binds to.
    RecoveryRow {
        /// The pack's id.
        pack: u64,
    },
    /// An older root's page table that can't be loaded (both copies, or
    /// beyond the limits an open applies), so its blocks can't be listed.
    PageTable {
        /// Ring index of the root.
        root: usize,
    },
    /// A damaged extent nothing known owns.
    Unowned {
        /// What `check` calls it.
        what: &'static str,
        /// The extent.
        extent: ExtentRef,
    },
    /// A header copy (A, B or the tail) that doesn't decode.
    Header(HeaderSlot),
}

impl ScrubItem {
    /// The extent this item is, if it is one.
    pub fn extent(&self) -> Option<ExtentRef> {
        match self {
            Self::MetaCopy { extent, .. }
            | Self::Pack { extent, .. }
            | Self::Parity { extent, .. }
            | Self::Kind1 { extent, .. }
            | Self::Unowned { extent, .. } => Some(*extent),
            Self::RecoveryRow { .. } | Self::PageTable { .. } | Self::Header(_) => None,
        }
    }
}

fn at(e: &ExtentRef) -> String {
    format!("{}+{}", e.offset, e.len)
}

impl fmt::Display for ScrubItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MetaCopy { what, root, extent } => {
                write!(f, "{what} copy at {}", at(extent))?;
                if *root > 0 {
                    write!(f, " (root {root})")?;
                }
                Ok(())
            }
            Self::Pack { id, extent } => write!(f, "pack {id} at {}", at(extent)),
            Self::Parity { pack, extent } => {
                write!(f, "parity of pack {pack} at {}", at(extent))
            }
            Self::Kind1 {
                ino,
                offset,
                extent,
            } => {
                write!(
                    f,
                    "data of inode {ino} at file offset {offset}, extent {}",
                    at(extent)
                )
            }
            Self::RecoveryRow { pack } => write!(f, "recovery row of pack {pack}"),
            Self::PageTable { root } => write!(f, "page table of root {root}"),
            Self::Unowned { what, extent } => write!(f, "{what} at {}", at(extent)),
            Self::Header(HeaderSlot::Tail) => write!(f, "header copy Tail"),
            Self::Header(slot) => write!(f, "header slot {slot:?}"),
        }
    }
}

/// Where a repair takes the right bytes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairSource {
    /// The other copy of the mirrored structure.
    Mirror {
        /// The sibling copy.
        from: ExtentRef,
    },
    /// The pack's recovery row and parity (Reed-Solomon).
    RecoveryData,
    /// Parity recomputed from the pack's bytes.
    RecomputedParity,
    /// The header-only commits of the repair's own open and close.
    HeaderCommit,
    /// The current header, written as the tail copy.
    TailRewrite,
}

impl fmt::Display for RepairSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Mirror { from } => write!(f, "from its mirror copy at {}", at(from)),
            Self::RecoveryData => f.write_str("from the recovery data"),
            Self::RecomputedParity => f.write_str("by recomputing the parity from the pack"),
            Self::HeaderCommit => f.write_str("by rewriting the header slots"),
            Self::TailRewrite => f.write_str("by rewriting the tail copy"),
        }
    }
}

/// A repair done (or, under `dry_run`, one that would be done).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repair {
    /// What was damaged.
    pub item: ScrubItem,
    /// Where the right bytes came from.
    pub source: RepairSource,
}

/// Damage scrub can't repair (or a restore that didn't read back).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unrepairable {
    /// What is damaged.
    pub item: ScrubItem,
    /// Why nothing can repair it.
    pub reason: String,
    /// For file data (kind-1 extents, packs): the files it breaks. `None`
    /// for other items, past [`MAX_ITEMS_WITH_FILES`], or when the tables
    /// couldn't be trusted to say.
    pub files: Option<AffectedFiles>,
}

/// A repair scrub could do but refused, and why (an image with overlapping
/// extents, or a precondition of the in-place write).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The repair.
    pub repair: Repair,
    /// Why it wasn't done.
    pub reason: String,
}

/// What [`scrub`] found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// The run was a dry run: `repairs` lists what would be repaired, and
    /// nothing was written.
    pub dry_run: bool,
    /// The image was closed cleanly before the scrub. A scrub keeps the
    /// marker as it found it.
    pub was_clean: bool,
    /// `check`'s problem lines for the newest root, as found before any
    /// repair.
    pub problems: Vec<String>,
    /// How many of those problems no repair covers (namespace errors, leaks,
    /// a failed redb check, ...): [`FsckReport::uncovered_problems`](crate::FsckReport::uncovered_problems). They
    /// stay after a repair, so `chonkfs check` would still flag them.
    pub other_problems: usize,
    /// Repairs done and read back (or that would be done).
    pub repairs: Vec<Repair>,
    /// Damage left: nothing holds the right bytes, or a restore didn't read
    /// back.
    pub unrepairable: Vec<Unrepairable>,
    /// Repairs not done, with the reason.
    pub refused: Vec<Refused>,
}

impl ScrubReport {
    /// Whether scrub found nothing damaged.
    pub fn is_clean(&self) -> bool {
        self.repairs.is_empty() && self.unrepairable.is_empty() && self.refused.is_empty()
    }

    /// The process exit code (FORMAT.md → Repair): 0 = nothing `check` would
    /// flag is left (none found, or all repaired and read back), 1 = damage
    /// or another problem left. Under `dry_run`: 0 = clean, 1 = damage found.
    /// An `Err` from [`scrub`] is 2.
    pub fn exit_code(&self) -> i32 {
        let left =
            !self.unrepairable.is_empty() || !self.refused.is_empty() || self.other_problems > 0;
        if left || (self.dry_run && !self.repairs.is_empty()) {
            1
        } else {
            0
        }
    }
}

/// One restore instruction: refs and rows only, never bytes.
#[derive(Debug, Clone)]
enum Plan {
    /// Copy `from` over `target` (siblings of a mirrored structure).
    Copy { target: ExtentRef, from: ExtentRef },
    /// Rebuild a pack from its row.
    Rebuild {
        extent: ExtentRef,
        row: RecoveryRecord,
    },
    /// Recompute a pack's parity extent.
    Reparity {
        pack_extent: ExtentRef,
        row: RecoveryRecord,
    },
}

impl Plan {
    fn target(&self) -> ExtentRef {
        match self {
            Self::Copy { target, .. } => *target,
            Self::Rebuild { extent, .. } => *extent,
            Self::Reparity { row, .. } => row.parity,
        }
    }

    fn source(&self) -> RepairSource {
        match self {
            Self::Copy { from, .. } => RepairSource::Mirror { from: *from },
            Self::Rebuild { .. } => RepairSource::RecoveryData,
            Self::Reparity { .. } => RepairSource::RecomputedParity,
        }
    }

    /// The bytes this instruction restores, computed from what the store
    /// holds now and checked against the target's checksum; `Err` says why
    /// there are none.
    fn bytes(&self, store: &Store) -> std::result::Result<Vec<u8>, String> {
        let bytes = match self {
            Self::Copy { target, from } => {
                if from.len != target.len || from.checksum != target.checksum {
                    return Err("the two copies' references differ".into());
                }
                store
                    .read_extent(from)
                    .map_err(|e| format!("the other copy is damaged too ({e})"))?
            }
            Self::Rebuild { extent, row } => pack_bytes(store, extent, row)?,
            Self::Reparity { pack_extent, row } => {
                let pack = pack_bytes(store, pack_extent, row)
                    .map_err(|e| format!("its pack can't be read or rebuilt ({e})"))?;
                recovery::encode(&pack, row.parity_shards)
                    .map_err(|e| format!("parity can't be recomputed ({e})"))?
                    .parity
            }
        };
        // The primitive checks this too; saying it here gives the report a
        // line instead of a refused batch.
        let target = self.target();
        if bytes.len() != target.len as usize || Checksum::of(&bytes) != target.checksum {
            return Err("the recomputed bytes don't match the extent's checksum".into());
        }
        Ok(bytes)
    }
}

/// A pack's stored bytes: as read when they verify, else rebuilt from `row`.
fn pack_bytes(
    store: &Store,
    extent: &ExtentRef,
    row: &RecoveryRecord,
) -> std::result::Result<Vec<u8>, String> {
    let read = store
        .read_extent_or_blocks(extent)
        .map_err(|e| e.to_string())?;
    let blocks = match read {
        ExtentRead::Verified(bytes) => return Ok(bytes),
        ExtentRead::Damaged { blocks, .. } => blocks,
    };
    if !row.binds(extent) {
        return Err("its recovery row is stale (doesn't bind to the pack)".into());
    }
    let parity = store
        .read_extent_blocks(&row.parity)
        .map_err(|e| format!("its parity extent can't be read ({e})"))?;
    recovery::reconstruct(&blocks, &parity, &row.hashes, extent).map_err(|e| e.to_string())
}

/// What phase 1 decided.
#[derive(Default)]
struct Planned {
    /// Restore instructions with the item each repairs.
    restores: Vec<(ScrubItem, Plan)>,
    /// Start slots that don't decode; the repair's open and close rewrite them.
    bad_slots: Vec<HeaderSlot>,
    /// The tail copy doesn't decode.
    bad_tail: bool,
}

impl Planned {
    fn repairs(&self) -> Vec<Repair> {
        let restores = self.restores.iter().map(|(item, plan)| Repair {
            item: item.clone(),
            source: plan.source(),
        });
        let headers = self.bad_slots.iter().map(|&s| Repair {
            item: ScrubItem::Header(s),
            source: RepairSource::HeaderCommit,
        });
        let tail = self.bad_tail.then_some(Repair {
            item: ScrubItem::Header(HeaderSlot::Tail),
            source: RepairSource::TailRewrite,
        });
        restores.chain(headers).chain(tail).collect()
    }

    fn is_empty(&self) -> bool {
        self.restores.is_empty() && self.bad_slots.is_empty() && !self.bad_tail
    }
}

/// Scrubs the image on `backing`: finds damaged copies and, unless
/// `opts.dry_run`, restores every one whose right bytes the image still
/// holds, in place.
///
/// The caller holds the lock: for a repair, `backing` must have been opened
/// for writing (a [`FileBacking`](chonkfs_store::FileBacking) then holds its
/// exclusive lock for both phases); a dry run needs only read access. The
/// image keeps its "closed cleanly" marker as found.
///
/// `Err` means the scrub couldn't run (the image doesn't open, its metadata
/// doesn't load, it changed between the phases, a write failed); the report
/// otherwise says what is left, see [`ScrubReport::exit_code`].
///
/// An encrypted image needs [`scrub_with`].
pub fn scrub(
    backing: Box<dyn Backing>,
    opts: ScrubOptions,
    progress: Option<&Progress>,
) -> Result<ScrubReport> {
    scrub_opened(backing, opts, None, progress)
}

/// [`scrub`] of an encrypted image, opened with `way`. The repairs are the
/// same: they copy and rebuild stored bytes, never re-encrypting one, and
/// header copies that don't pass their keyed check or hold other key slots
/// are rewritten. A key is refused for an image that isn't encrypted.
pub fn scrub_with(
    backing: Box<dyn Backing>,
    opts: ScrubOptions,
    way: &Unlock,
    progress: Option<&Progress>,
) -> Result<ScrubReport> {
    scrub_opened(backing, opts, Some(way), progress)
}

fn open_store(
    backing: Box<dyn Backing>,
    writable: bool,
    way: Option<&Unlock>,
) -> Result<(Store, OpenReport)> {
    let opts = OpenOptions {
        writable,
        rollback: 0,
    };
    Ok(match way {
        Some(way) => Store::open_with(backing, opts, way)?,
        None => Store::open(backing, opts)?,
    })
}

fn scrub_opened(
    backing: Box<dyn Backing>,
    opts: ScrubOptions,
    way: Option<&Unlock>,
    progress: Option<&Progress>,
) -> Result<ScrubReport> {
    // ---- phase 1: read-only, the same walk as `check` ----
    let (store, open) = open_store(backing, false, way)?;
    let header = store.header()?;
    let mut report = ScrubReport {
        dry_run: opts.dry_run,
        was_clean: open.was_clean,
        ..ScrubReport::default()
    };
    let mut planned = Planned::default();
    check_headers(&store, header.sequence, &mut planned)?;

    let store = Arc::new(store);
    let mut meta = Meta::open(store.clone())?;
    let fsck = fsck_with(&mut meta, progress)?;
    report.problems = fsck.problems.clone();
    report.other_problems = fsck.uncovered_problems;
    let mut files_left = MAX_ITEMS_WITH_FILES;
    for d in &fsck.damage {
        plan_damage(&meta, d, &mut planned, &mut report, &mut files_left);
    }
    let older = OlderRoots::scan(&store, &header.roots, progress)?;
    older.plan(&store, &mut planned, &mut report);
    refuse_overlapping(&mut planned, &mut report);
    let overlap = fsck.overlap;
    drop(fsck);
    drop(store);
    // The last owner now: nothing kept a clone of the read-only store.
    let store = Arc::try_unwrap(meta.close()?).map_err(|_| CoreError::InUse)?;

    if overlap {
        let reason = "the image has overlapping extents: an in-place write could hit live bytes";
        report
            .refused
            .extend(planned.repairs().into_iter().map(|repair| Refused {
                repair,
                reason: reason.into(),
            }));
        return Ok(report);
    }
    if opts.dry_run || planned.is_empty() {
        report.repairs = planned.repairs();
        return Ok(report);
    }

    // ---- phase 2: writable, store only, on the same backing ----
    let (store, _) = open_store(store.into_backing(), true, way)?;
    let now = store.header()?;
    if now.roots != header.roots || now.sequence != header.sequence + 1 {
        // Nothing restored; the open's own header commit is all that changed.
        let _ = store.close_keeping_state();
        return Err(CoreError::ImageChanged);
    }
    match repair(&store, &planned, &mut report, progress) {
        Ok(()) => store.close_keeping_state()?,
        Err(e) => {
            // Keep the marker if the store still can; a poisoned one is left
            // as a power cut would leave it.
            if let Err(close) = store.close_keeping_state() {
                warn!(error = %close, "closing after a failed repair");
            }
            return Err(e);
        }
    }
    // The open and close rewrote both start slots.
    report
        .repairs
        .extend(planned.bad_slots.iter().map(|&s| Repair {
            item: ScrubItem::Header(s),
            source: RepairSource::HeaderCommit,
        }));
    Ok(report)
}

/// Header copies that don't decode: A and B (but the slot a single commit
/// hasn't written yet), and the tail copy.
fn check_headers(store: &Store, sequence: u64, planned: &mut Planned) -> Result<()> {
    for (slot, copy) in store.header_copies()? {
        let Err(why) = copy else { continue };
        match slot {
            HeaderSlot::Tail => planned.bad_tail = true,
            // After a single commit one start slot is legitimately empty.
            s if sequence == 1 && s != HeaderSlot::for_sequence(1) => continue,
            s => planned.bad_slots.push(s),
        }
        debug!(?slot, why, "header copy doesn't decode");
    }
    Ok(())
}

/// Sorts one entry of `fsck`'s damage list into a restore instruction or
/// damage left, rehearsing the instruction so the verdict is real.
fn plan_damage(
    meta: &Meta,
    d: &FsDamage,
    planned: &mut Planned,
    report: &mut ScrubReport,
    files_left: &mut usize,
) {
    let store = meta.store();
    let mut lost = |item: ScrubItem, reason: String, data: bool| {
        let files = if data && *files_left > 0 {
            *files_left -= 1;
            files_of(meta, std::slice::from_ref(d))
                .inspect_err(|e| warn!(error = %e, "naming the files of damaged data"))
                .ok()
        } else {
            None
        };
        report.unrepairable.push(Unrepairable {
            item,
            reason,
            files,
        });
    };
    let (item, plan) = match d {
        FsDamage::MetaCopy { what, bad, good } => (
            ScrubItem::MetaCopy {
                what,
                root: 0,
                extent: *bad,
            },
            Plan::Copy {
                target: *bad,
                from: *good,
            },
        ),
        FsDamage::MetaLost { what, bad } => {
            let item = ScrubItem::MetaCopy {
                what,
                root: 0,
                extent: *bad,
            };
            let reason = "the copy passes its checksum but doesn't decode, and its mirror holds \
                          the same bytes";
            return lost(item, reason.into(), false);
        }
        FsDamage::Kind1 {
            ino,
            offset,
            extent,
        } => {
            let item = ScrubItem::Kind1 {
                ino: *ino,
                offset: *offset,
                extent: *extent,
            };
            return lost(item, "file data has no second copy".into(), true);
        }
        FsDamage::Pack { id, extent, row } => {
            let item = ScrubItem::Pack {
                id: *id,
                extent: *extent,
            };
            match row {
                Some(row) if row.binds(extent) => (
                    item,
                    Plan::Rebuild {
                        extent: *extent,
                        row: row.clone(),
                    },
                ),
                Some(_) => {
                    let reason = "its recovery row is stale (doesn't bind to the pack)";
                    return lost(item, reason.into(), true);
                }
                None => return lost(item, "it has no recovery data".into(), true),
            }
        }
        FsDamage::Parity {
            pack,
            pack_extent,
            row,
        } => (
            ScrubItem::Parity {
                pack: *pack,
                extent: row.parity,
            },
            Plan::Reparity {
                pack_extent: *pack_extent,
                row: row.clone(),
            },
        ),
        FsDamage::RowMismatch { pack } => {
            let reason =
                "it differs from what the pack makes today; which one is right isn't known";
            return lost(ScrubItem::RecoveryRow { pack: *pack }, reason.into(), false);
        }
        FsDamage::Unowned { what, extent } => {
            let item = ScrubItem::Unowned {
                what,
                extent: *extent,
            };
            return lost(item, "no repair reaches it".into(), false);
        }
    };
    match plan.bytes(store) {
        Ok(_) => planned.restores.push((item, plan)),
        Err(reason) => lost(item, reason, matches!(d, FsDamage::Pack { .. })),
    }
}

/// The older ring roots' mirrored structures that `check` doesn't read.
struct OlderRoots {
    /// Each copy not already covered by a newer root, with its sibling and
    /// the root it was found in.
    copies: Vec<(usize, &'static str, ExtentRef, ExtentRef)>,
    /// Roots whose page table can't be loaded, with why.
    lost_tables: Vec<(usize, String)>,
    /// Pending ranges of the newest allocator, merged: the only space an
    /// older root's own structures may occupy.
    pending: Vec<(u64, u64)>,
}

impl OlderRoots {
    /// Lists every older root's allocator, page-table and metadata-block
    /// copies, skipping any (offset, len) a newer root already covers (the
    /// newest root's are `check`'s). Reads nothing but the page tables.
    fn scan(
        store: &Arc<Store>,
        roots: &[chonkfs_format::RootSet],
        progress: Option<&Progress>,
    ) -> Result<Self> {
        let mut covered: BTreeSet<(u64, u32)> = BTreeSet::new();
        let mut out = Self {
            copies: Vec::new(),
            lost_tables: Vec::new(),
            pending: merged_pending(store)?,
        };
        if let Some(p) = progress {
            p.phase(
                "checking older roots",
                Some(roots.len() as u64),
                Unit::Items,
            );
        }
        for (index, root) in roots.iter().enumerate() {
            let mirrors = match root_mirrors(store, root) {
                Ok(m) => m,
                Err(e) if index > 0 => {
                    out.lost_tables.push((index, e.to_string()));
                    // Its allocator state is still named by the root itself.
                    out.add(index, "allocator state", &root.alloc, &mut covered);
                    continue;
                }
                // The newest root's table loaded for `check`; this can only
                // be the same failure, so report it the same way.
                Err(e) => return Err(e.into()),
            };
            let all = std::iter::once(("allocator state", &mirrors.alloc))
                .chain(mirrors.page_table.iter().map(|t| ("page table", t)))
                .chain(mirrors.blocks.iter().map(|b| ("metadata block", b)));
            for (what, m) in all {
                if index == 0 {
                    covered.extend(m.copies.iter().map(|c| (c.offset, c.len)));
                } else {
                    out.add(index, what, m, &mut covered);
                }
            }
            if let Some(p) = progress {
                p.set_done(index as u64 + 1);
            }
        }
        Ok(out)
    }

    fn add(
        &mut self,
        root: usize,
        what: &'static str,
        m: &MirrorRef,
        covered: &mut BTreeSet<(u64, u32)>,
    ) {
        for (i, c) in m.copies.iter().enumerate() {
            if covered.insert((c.offset, c.len)) {
                self.copies.push((root, what, *c, m.copies[1 - i]));
            }
        }
    }

    /// Checksum-reads each copy and plans the damaged ones. A copy outside
    /// the newest allocator's pending space is refused: an older root's own
    /// structures can live nowhere else (space is reused only once no ring
    /// root names it), so such a ref is crafted and may name live bytes.
    fn plan(self, store: &Store, planned: &mut Planned, report: &mut ScrubReport) {
        for (root, reason) in self.lost_tables {
            report.unrepairable.push(Unrepairable {
                item: ScrubItem::PageTable { root },
                reason,
                files: None,
            });
        }
        for (root, what, extent, sibling) in self.copies {
            if store.read_extent(&extent).is_ok() {
                continue;
            }
            let item = ScrubItem::MetaCopy { what, root, extent };
            let plan = Plan::Copy {
                target: extent,
                from: sibling,
            };
            let placed =
                block_end(&extent).is_some_and(|end| inside(&self.pending, extent.offset, end));
            if !placed {
                report.refused.push(Refused {
                    repair: Repair {
                        item,
                        source: plan.source(),
                    },
                    reason: "an older root's copy outside the space older roots may hold".into(),
                });
                continue;
            }
            match plan.bytes(store) {
                Ok(_) => planned.restores.push((item, plan)),
                Err(reason) => report.unrepairable.push(Unrepairable {
                    item,
                    reason,
                    files: None,
                }),
            }
        }
    }
}

/// Refuses every planned restore whose blocks overlap another's: two refs
/// claiming the same space can't both be right. (On a sound image none do;
/// the newest root's are covered by `check`'s overlap test already.)
fn refuse_overlapping(planned: &mut Planned, report: &mut ScrubReport) {
    let mut spans: Vec<(u64, u64, usize)> = planned
        .restores
        .iter()
        .enumerate()
        .map(|(i, (_, p))| {
            let t = p.target();
            (t.offset, block_end(&t).unwrap_or(u64::MAX), i)
        })
        .collect();
    spans.sort_unstable();
    let mut bad = BTreeSet::new();
    let mut reach: Option<(u64, usize)> = None;
    for &(start, end, i) in &spans {
        if let Some((prev_end, j)) = reach
            && start < prev_end
        {
            bad.insert(i);
            bad.insert(j);
        }
        if reach.is_none_or(|(e, _)| end > e) {
            reach = Some((end, i));
        }
    }
    if bad.is_empty() {
        return;
    }
    let restores = std::mem::take(&mut planned.restores);
    for (i, (item, plan)) in restores.into_iter().enumerate() {
        if bad.contains(&i) {
            report.refused.push(Refused {
                repair: Repair {
                    item,
                    source: plan.source(),
                },
                reason: "it overlaps another extent scrub would restore".into(),
            });
        } else {
            planned.restores.push((item, plan));
        }
    }
}

/// The newest allocator's pending ranges as sorted, merged `(start, end)`.
fn merged_pending(store: &Store) -> Result<Vec<(u64, u64)>> {
    let mut ranges: Vec<(u64, u64)> = store
        .alloc_state()?
        .pending
        .iter()
        .map(|p| (p.range.offset, p.range.offset.saturating_add(p.range.len)))
        .collect();
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    Ok(out)
}

/// Whether `[start, end)` lies inside one merged range.
fn inside(ranges: &[(u64, u64)], start: u64, end: u64) -> bool {
    let i = ranges.partition_point(|r| r.1 < end);
    ranges.get(i).is_some_and(|r| r.0 <= start && end <= r.1)
}

fn block_end(e: &ExtentRef) -> Option<u64> {
    e.offset
        .checked_add(u64::from(e.len).div_ceil(BLOCK_SIZE) * BLOCK_SIZE)
}

/// Phase 2: recomputes and restores every instruction in bounded batches,
/// rewrites the tail if it was bad, then reads every restored ref back.
fn repair(
    store: &Store,
    planned: &Planned,
    report: &mut ScrubReport,
    progress: Option<&Progress>,
) -> Result<()> {
    if let Some(p) = progress {
        p.phase(
            "repairing",
            Some(planned.restores.len() as u64),
            Unit::Items,
        );
    }
    let mut restored: Vec<Repair> = Vec::new();
    let mut batch: Vec<(ExtentRef, Vec<u8>)> = Vec::new();
    let mut batch_items: Vec<Repair> = Vec::new();
    let mut batch_bytes = 0usize;
    for (n, (item, plan)) in planned.restores.iter().enumerate() {
        let repair = Repair {
            item: item.clone(),
            source: plan.source(),
        };
        match plan.bytes(store) {
            Ok(bytes) => {
                if batch_bytes + bytes.len() > MAX_BATCH_BYTES && !batch.is_empty() {
                    flush(store, &mut batch, &mut batch_items, &mut restored, report)?;
                    batch_bytes = 0;
                }
                batch_bytes += bytes.len();
                batch.push((plan.target(), bytes));
                batch_items.push(repair);
            }
            Err(reason) => report.unrepairable.push(Unrepairable {
                item: item.clone(),
                reason,
                files: None,
            }),
        }
        if let Some(p) = progress {
            p.set_done(n as u64 + 1);
        }
    }
    flush(store, &mut batch, &mut batch_items, &mut restored, report)?;
    if planned.bad_tail {
        store.rewrite_tail()?;
        report.repairs.push(Repair {
            item: ScrubItem::Header(HeaderSlot::Tail),
            source: RepairSource::TailRewrite,
        });
    }
    for r in restored {
        let Some(extent) = r.item.extent() else {
            continue;
        };
        match store.read_extent(&extent) {
            Ok(_) => report.repairs.push(r),
            Err(e) => report.unrepairable.push(Unrepairable {
                item: r.item,
                reason: format!("restored, but it doesn't read back ({e})"),
                files: None,
            }),
        }
    }
    Ok(())
}

/// Restores one batch. If the store refuses the batch, each item is tried
/// alone, so one refused item doesn't hold back the rest.
fn flush(
    store: &Store,
    batch: &mut Vec<(ExtentRef, Vec<u8>)>,
    items: &mut Vec<Repair>,
    restored: &mut Vec<Repair>,
    report: &mut ScrubReport,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    match store.restore_extents(batch) {
        Ok(()) => restored.append(items),
        Err(StoreError::RestoreRefused { .. }) => {
            for (one, repair) in batch.drain(..).zip(items.drain(..)) {
                match store.restore_extents(std::slice::from_ref(&one)) {
                    Ok(()) => restored.push(repair),
                    Err(StoreError::RestoreRefused { reason, .. }) => {
                        report.refused.push(Refused {
                            repair,
                            reason: reason.into(),
                        })
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Err(e) => return Err(e.into()),
    }
    batch.clear();
    items.clear();
    Ok(())
}
