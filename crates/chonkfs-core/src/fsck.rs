//! `fsck`: a read-only, exhaustive check of the file system's invariants.
//!
//! Everything in the image is untrusted here. Rows that fail to decode, keys of
//! the wrong shape, references to missing inodes and extents outside the image
//! are *problems in the report*, never panics or errors, and nothing read from a
//! row is used as an allocation size or an index before it is bounds-checked.
//!
//! The checks are the on-disk invariants of the plan: I-NS (namespace), I-DATA
//! (mappings) and, through [`Meta::verify_with`], I-SPACE (every extent
//! checksummed, none shared, none overlapping a free range, no leaked space).
//! Memory is O(inodes + directories + chunks + packs), not the kind-1 mappings
//! (one per stored block of file data) and not the recovery rows (a hash for
//! every 4 KiB of a pack): those two tables are walked again where their rows
//! are needed. Every other table is scanned once and each pack is decoded
//! once, one at a time.
//!
//! On images with the `packed` feature it also checks the kind-2 chain
//! mapping → chunk → pack: reference counts, live bytes, pack ids, both
//! spacing rules, that every pack decodes to exactly its `raw_len`, and that
//! every chunk's bytes hash to its key. Anything the reader refuses is a
//! problem here (FORMAT.md → Limits that bound a read).
//!
//! With the `recovery` feature it checks `fs.recovery` too: each row names an
//! existing pack and still binds to it, its parity extent is part of the space
//! accounting, and parity and block hashes equal what Reed-Solomon makes of the
//! pack today. A pack with no row is not a problem; it is counted as
//! unprotected.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use chonkfs_format::{
    BLOCK_SIZE, ChunkId, ChunkMapping, ChunkRecord, DATA_START, DirentRecord, ExtentMapping,
    ExtentRef, FIRST_PACK_ID, FileKind, InodeRecord, MAX_NAME_LEN, MIN_CHUNK_MAPPING_SPACING,
    MIN_MAPPING_SPACING, Mapping, NEXT_INO_KEY, NEXT_PACK_KEY, PackRecord, ROOT_INO,
    RecoveryRecord, XattrValue, decode_chunk_key, decode_dirent_key, decode_extmap_key,
    decode_inode_key, decode_pack_key, decode_xattr_key, dirent_key, name_key,
};
use chonkfs_meta::{DamageSource, Damaged, ExtraExtents, Meta, VerifyReport};
use chonkfs_store::Store;
use redb::{
    ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition, TableError,
};

use crate::checked::{Checked, KeyOrder};
use crate::error::{CoreError, Result};
use crate::pipeline::Pipeline;
use crate::progress::{Progress, Unit};
use crate::schema::{
    CHUNK, DIRENT, EXTMAP, INODE, ORPHAN, PACK, RECOVERY, SUPER, SYMLINK, XATTR, find_recovery,
    open_optional,
};

/// The only extent slice a single-file image has (the store's `SLICE_ID`).
const SLICE: u32 = 0;

/// Problems listed in full; further ones are only counted, so a wrecked image
/// doesn't produce megabytes of output.
const MAX_LISTED_PROBLEMS: usize = 100;

type Bytes = &'static [u8];
type Rows = ReadOnlyTable<Bytes, Bytes>;

/// What the file system holds.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FsStats {
    /// Whether the image has file-system tables at all.
    pub has_file_system: bool,
    /// Regular files.
    pub files: u64,
    /// Directories, the root included.
    pub dirs: u64,
    /// Symbolic links.
    pub symlinks: u64,
    /// Everything else: pipes, sockets, devices.
    pub specials: u64,
    /// Unlinked inodes waiting to be purged.
    pub orphans: u64,
    /// Extended attributes.
    pub xattrs: u64,
    /// Kind-1 extent mappings (file data extents).
    pub extents: u64,
    /// Sum of the sizes of the regular files.
    pub file_bytes: u64,
    /// Sum of the lengths of the kind-1 data extents.
    pub stored_bytes: u64,
    /// Kind-2 mappings (file data inside chunks of packs).
    pub chunk_mappings: u64,
    /// Rows of `fs.chunk`.
    pub chunks: u64,
    /// Sum of the chunks' stored reference counts.
    pub chunk_refs: u64,
    /// Rows of `fs.pack`.
    pub packs: u64,
    /// Sum of the packs' stored (compressed) extent lengths.
    pub pack_stored_bytes: u64,
    /// Sum of the packs' decompressed lengths.
    pub pack_raw_bytes: u64,
    /// Sum of the packs' recorded live bytes.
    pub pack_live_bytes: u64,
    /// Bytes chunks shared by several mappings save: the sum over chunks of
    /// `(mappings naming it - 1) × len`.
    pub dedup_saved_bytes: u64,
    /// Rows of `fs.recovery` that decoded. The four recovery counts are
    /// meaningful only on an image with the `recovery` feature (0 otherwise).
    pub recovery_rows: u64,
    /// Packs without a recovery row that binds to them: stale rows protect
    /// nothing.
    pub packs_unprotected: u64,
    /// Sum over rows of the parity extents' lengths, `m × 4096`.
    pub recovery_parity_bytes: u64,
    /// What the rows themselves take up in `fs.recovery`, both copies of the
    /// metadata counted: the sum over rows of `2 × encoded_len`.
    pub recovery_row_bytes: u64,
}

/// What [`fsck`] found. Problems are listed, not returned as errors, so one
/// pass reports everything.
#[derive(Debug, Default)]
pub struct FsckReport {
    /// File-system counts.
    pub stats: FsStats,
    /// The container and metadata check (extent copies, space accounting),
    /// with file data counted as live. Its problems are also in `problems`.
    pub metadata: VerifyReport,
    /// One line per problem, the first [`MAX_LISTED_PROBLEMS`] in full.
    pub problems: Vec<String>,
    /// How many problems no [`FsDamage`] stands behind (namespace errors,
    /// leaks, a failed redb check, a pack that reads but doesn't decode, ...),
    /// counted past the cap of `problems`. A repair of damaged extents leaves
    /// them as they are.
    pub uncovered_problems: usize,
    /// The damaged extents and recovery rows behind the problem lines, each
    /// with its owner and where a repair can take the right bytes from. Built
    /// where the lines are pushed, so `check` and `scrub` read the same walk;
    /// bounded by what the image holds, not capped like `problems`.
    pub damage: Vec<FsDamage>,
    /// Some extent overlaps another, a free range or the end of the extent
    /// area, or two references claim the same space (from
    /// [`VerifyReport::overlap`]). A repair writes into extents, so it must
    /// refuse while this is set (FORMAT.md → Repair).
    pub overlap: bool,
}

/// One damaged extent (or recovery row) of a checked image.
///
/// An extent appears here only when its checksum read failed (or, for a
/// metadata copy, its decode); a pack that reads but doesn't decode stays a
/// problem line. Whether the right bytes exist is the repairer's to judge: a
/// `MetaCopy`'s `good` sibling may be damaged too (it is then listed itself),
/// and a `row` here is as decoded, so it may not [`bind`](RecoveryRecord::binds)
/// to the pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsDamage {
    /// A copy of a mirrored metadata structure failed its checksum.
    MetaCopy {
        /// The structure, as the problem line names it.
        what: &'static str,
        /// The copy that failed.
        bad: ExtentRef,
        /// The other copy: the bytes to restore from, if it verifies.
        good: ExtentRef,
    },
    /// A metadata copy that passes its checksum but doesn't decode: its
    /// sibling holds the same bytes, so nothing can restore it.
    MetaLost {
        /// The structure, as the problem line names it.
        what: &'static str,
        /// The copy that doesn't decode.
        bad: ExtentRef,
    },
    /// A kind-1 data extent failed its checksum. Nothing else holds its
    /// bytes.
    Kind1 {
        /// The inode whose mapping names the extent.
        ino: u64,
        /// The mapping's file offset.
        offset: u64,
        /// The extent.
        extent: ExtentRef,
    },
    /// A pack extent failed its checksum.
    Pack {
        /// The pack's id.
        id: u64,
        /// The pack's extent.
        extent: ExtentRef,
        /// Its recovery row as decoded; `None` if the pack has none or it
        /// doesn't decode.
        row: Option<RecoveryRecord>,
    },
    /// A parity extent failed its checksum, and the pack it protects has a
    /// row that binds to it: the parity can be recomputed from the pack.
    Parity {
        /// The protected pack's id.
        pack: u64,
        /// The pack's extent (the source of the recomputation).
        pack_extent: ExtentRef,
        /// The row that names the parity extent.
        row: RecoveryRecord,
    },
    /// A pack's row says other hashes or parity than the pack makes today,
    /// though both extents read.
    RowMismatch {
        /// The pack's id.
        pack: u64,
    },
    /// A damaged extent no repair can reach: a parity extent whose row
    /// doesn't bind to a pack that exists, or one the owner list doesn't
    /// know.
    Unowned {
        /// What the extent is, as the problem line names it.
        what: &'static str,
        /// The extent.
        extent: ExtentRef,
    },
}

impl FsckReport {
    /// Whether nothing is wrong.
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Checks the file system in `meta`, which must be quiescent: no open
/// [`Volume`](crate::Volume) is mutating it. Reads only; works on a read-only
/// store.
///
/// An image without file-system tables yields the problem "image has no file
/// system" and still gets the metadata check. `Err` means the check itself
/// couldn't run (the store or redb failed outside a table scan).
pub fn fsck(meta: &mut Meta) -> Result<FsckReport> {
    fsck_with(meta, None)
}

/// [`fsck`], publishing to `progress`: phase `"scanning tables"`, then
/// `"reading data"` (bytes checksum-read of every extent, metadata copies and
/// file data).
pub fn fsck_with(meta: &mut Meta, progress: Option<&Progress>) -> Result<FsckReport> {
    if let Some(p) = progress {
        p.phase("scanning tables", None, Unit::Items);
    }
    let case_sensitive = meta.store().header()?.settings.case_sensitive;
    let data_end = meta.store().data_end()?;
    let packed = meta.store().features()?.is_packed();
    let recovery = meta.store().features()?.has_recovery();
    let mut scan = Scan::new(
        case_sensitive,
        data_end,
        packed,
        recovery,
        meta.store().clone(),
    );
    {
        // No `Shared::read_txn` pin: `meta` is `&mut`, so no writer runs
        // beside this snapshot and nothing is freed while it is open.
        let txn = meta.db()?.begin_read()?;
        scan.run(&txn);
    }
    let Scan {
        mut problems,
        stats,
        extents,
        extent_bytes,
        extmap_read,
        row_mismatches,
        packs,
        read_failures,
        ..
    } = scan;
    if let Some(p) = progress {
        p.phase("reading data", None, Unit::Bytes);
    }
    let extents = LiveExtents {
        pack_extents: extents,
        extmap: extmap_read,
        bytes: extent_bytes,
        data_end,
        failed: RefCell::default(),
    };
    let mut metadata = meta.verify_walking(&extents, &mut |done, total| {
        if let Some(p) = progress {
            p.set_total_done(total, done);
        }
    })?;
    let owners = extents.owners_of(meta, &metadata.damage);
    if let Some(message) = extents.failed.into_inner() {
        problems.add(message);
    }
    for p in std::mem::take(&mut metadata.problems) {
        problems.add(p);
    }
    let mut damage: Vec<FsDamage> = metadata
        .damage
        .iter()
        .map(|d| match d.source {
            DamageSource::Mirror { .. } if d.undecodable => FsDamage::MetaLost {
                what: d.what,
                bad: d.extent,
            },
            DamageSource::Mirror { other } => FsDamage::MetaCopy {
                what: d.what,
                bad: d.extent,
                good: other,
            },
            DamageSource::Extra(i) => {
                owned_damage(meta, d.what, d.extent, owners.get(&i).copied(), &packs)
            }
        })
        .collect();
    damage.extend(row_mismatches);
    // Each damaged extent has a line from `verify` and every damaged pack a
    // second one from the scan's decode of it (`read_failures`).
    let uncovered_problems = problems
        .count()
        .saturating_sub(damage.len() + read_failures);
    Ok(FsckReport {
        stats,
        overlap: metadata.overlap,
        metadata,
        uncovered_problems,
        problems: problems.finish(),
        damage,
    })
}

/// Every extent of file data that passed the bounds checks, for the space
/// accounting: packs and parity as the scan found them, kind-1 extents read
/// from `fs.extmap` at each walk.
struct LiveExtents {
    pack_extents: Vec<(&'static str, ExtentRef, Owner)>,
    /// `fs.extmap` was read to its end. If not, the scan reported it, and a
    /// walk that ends at the same row has nothing to add.
    extmap: bool,
    /// Bytes of all of them, as the scan counted.
    bytes: u64,
    data_end: u64,
    /// Why a walk of `fs.extmap` ended early although the scan's didn't.
    failed: RefCell<Option<String>>,
}

impl LiveExtents {
    fn each(&self, meta: &Meta, mut visit: impl FnMut(&'static str, ExtentRef, Owner)) {
        for &(what, extent, owner) in &self.pack_extents {
            visit(what, extent, owner);
        }
        let walked = self.each_direct(meta, |ino, offset, extent| {
            visit("file data", extent, Owner::Kind1 { ino, offset });
        });
        if let (Err(message), true) = (walked, self.extmap) {
            self.failed.borrow_mut().get_or_insert(message);
        }
    }

    fn each_direct(
        &self,
        meta: &Meta,
        mut visit: impl FnMut(u64, u64, ExtentRef),
    ) -> std::result::Result<(), String> {
        let failed = |e: CoreError| format!("fs.extmap: {e}");
        let txn = meta.db().map_err(|e| failed(e.into()))?;
        let txn = txn.begin_read().map_err(|e| failed(e.into()))?;
        // The scan reported a missing table.
        let Some(table) = open_optional(&txn, EXTMAP).map_err(failed)? else {
            return Ok(());
        };
        walk_rows(&table, "fs.extmap", |k, v| {
            // The scan reported the rows that don't decode, too.
            if let (Ok((ino, offset)), Ok(Mapping::Direct(m))) =
                (decode_extmap_key(k), Mapping::decode(v))
                && in_extent_area(&m.extent, self.data_end)
            {
                visit(ino, offset, m.extent);
            }
        })
    }

    /// The owners of the damaged extents this walk handed out, by position.
    fn owners_of(&self, meta: &Meta, damage: &[Damaged]) -> BTreeMap<usize, Owner> {
        let damaged: BTreeMap<usize, ExtentRef> = damage
            .iter()
            .filter_map(|d| match d.source {
                DamageSource::Extra(i) => Some((i, d.extent)),
                DamageSource::Mirror { .. } => None,
            })
            .collect();
        let mut owners = BTreeMap::new();
        if !damaged.is_empty() {
            let mut index = 0;
            self.each(meta, |_, extent, owner| {
                // Compared: redb's integrity check ran since, and a repair (in
                // memory) of what it found could have changed the rows.
                if damaged.get(&index) == Some(&extent) {
                    owners.insert(index, owner);
                }
                index += 1;
            });
        }
        owners
    }
}

impl ExtraExtents for LiveExtents {
    fn bytes(&self) -> u64 {
        self.bytes
    }

    fn walk(&self, meta: &Meta, visit: &mut dyn FnMut(&'static str, ExtentRef)) {
        self.each(meta, |what, extent, _| visit(what, extent));
    }
}

/// The damage entry for a failed `extra` extent, by who owns it.
fn owned_damage(
    meta: &Meta,
    what: &'static str,
    extent: ExtentRef,
    owner: Option<Owner>,
    packs: &BTreeMap<u64, PackInfo>,
) -> FsDamage {
    match owner {
        Some(Owner::Kind1 { ino, offset }) => FsDamage::Kind1 {
            ino,
            offset,
            extent,
        },
        Some(Owner::Pack(id)) => FsDamage::Pack {
            id,
            extent,
            row: recovery_row_of(meta, id),
        },
        Some(Owner::Parity(pack)) => match (recovery_row_of(meta, pack), packs.get(&pack)) {
            (Some(row), Some(p)) if row.parity == extent && row.binds(&p.rec.extent) => {
                FsDamage::Parity {
                    pack,
                    pack_extent: p.rec.extent,
                    row,
                }
            }
            _ => FsDamage::Unowned { what, extent },
        },
        None => FsDamage::Unowned { what, extent },
    }
}

/// The recovery row of pack `id`, if it has one that reads and decodes: the
/// scan reported one that doesn't.
fn recovery_row_of(meta: &Meta, id: u64) -> Option<RecoveryRecord> {
    let read = || {
        let txn = meta.db()?.begin_read()?;
        find_recovery(open_optional(&txn, RECOVERY)?.as_ref(), id)
    };
    read()
        .inspect_err(|e| tracing::warn!(pack = id, error = %e, "reading a recovery row"))
        .ok()
        .flatten()
}

/// The problem list with its cap.
#[derive(Default)]
struct Problems {
    listed: Vec<String>,
    suppressed: usize,
}

impl Problems {
    fn add(&mut self, p: impl Into<String>) {
        if self.listed.len() < MAX_LISTED_PROBLEMS {
            self.listed.push(p.into());
        } else {
            self.suppressed += 1;
        }
    }

    fn count(&self) -> usize {
        self.listed.len() + self.suppressed
    }

    fn finish(mut self) -> Vec<String> {
        if self.suppressed > 0 {
            let n = self.suppressed;
            self.listed.push(format!("... and {n} more problems"));
        }
        self.listed
    }
}

/// How many dirents name an inode, and the directory of the first.
#[derive(Default, Clone, Copy)]
struct Naming {
    count: u64,
    first_parent: u64,
}

/// What the entries of one directory add up to.
#[derive(Default, Clone, Copy)]
struct DirTally {
    entries: u64,
    subdirs: u64,
}

/// A pack row that decoded.
struct PackInfo {
    rec: PackRecord,
    /// Its extent passed the bounds checks, so it may be read.
    readable: bool,
}

/// A chunk row that decoded, and how many kind-2 mappings name it.
struct ChunkInfo {
    rec: ChunkRecord,
    refs: u64,
}

/// Who an extent handed to the space accounting belongs to.
#[derive(Clone, Copy)]
enum Owner {
    /// The data extent of the mapping at this file offset.
    Kind1 { ino: u64, offset: u64 },
    /// The pack with this id.
    Pack(u64),
    /// The parity extent of the pack with this id.
    Parity(u64),
}

struct Scan {
    case_sensitive: bool,
    data_end: u64,
    packed: bool,
    /// The image has the `recovery` bit (whether or not it has `packed`).
    recovery: bool,
    store: Arc<Store>,
    pipeline: Pipeline,
    problems: Problems,
    stats: FsStats,
    /// Pack and parity extents that passed the bounds checks, for the space
    /// accounting, with who owns each. Kind-1 extents: see [`LiveExtents`].
    extents: Vec<(&'static str, ExtentRef, Owner)>,
    /// Bytes of those and of the kind-1 extents that passed.
    extent_bytes: u64,
    /// `fs.extmap` was read to its end.
    extmap_read: bool,
    /// Rows whose parity or hashes differ from what their pack makes.
    row_mismatches: Vec<FsDamage>,
    /// Packs whose decode failed in the store read: the damage `verify`
    /// lists for them is the same event, with a second problem line.
    read_failures: usize,
    inodes: BTreeMap<u64, InodeRecord>,
    /// Inodes whose row exists but doesn't decode: reported once, then
    /// excluded from cross-checks so one bad row isn't reported a dozen times.
    broken: BTreeSet<u64>,
    orphans: BTreeSet<u64>,
    naming: BTreeMap<u64, Naming>,
    tally: BTreeMap<u64, DirTally>,
    /// Directory → its child directories, for the walk from the root.
    subdirs: BTreeMap<u64, Vec<u64>>,
    symlinks_seen: BTreeSet<u64>,
    next_ino: Option<u64>,
    next_pack: Option<u64>,
    packs: BTreeMap<u64, PackInfo>,
    /// Pack rows that exist but don't decode (reported once).
    broken_packs: BTreeSet<u64>,
    chunks: BTreeMap<ChunkId, ChunkInfo>,
    /// Chunk rows that exist but don't decode (reported once).
    broken_chunks: BTreeSet<ChunkId>,
    chunks_by_pack: BTreeMap<u64, Vec<ChunkId>>,
    /// `fs.recovery` was read to its end.
    recovery_read: bool,
}

impl Scan {
    fn new(
        case_sensitive: bool,
        data_end: u64,
        packed: bool,
        recovery: bool,
        store: Arc<Store>,
    ) -> Self {
        Self {
            case_sensitive,
            data_end,
            packed,
            recovery,
            pipeline: Pipeline::for_store(&store),
            store,
            problems: Problems::default(),
            stats: FsStats::default(),
            extents: Vec::new(),
            extent_bytes: 0,
            extmap_read: false,
            row_mismatches: Vec::new(),
            read_failures: 0,
            inodes: BTreeMap::new(),
            broken: BTreeSet::new(),
            orphans: BTreeSet::new(),
            naming: BTreeMap::new(),
            tally: BTreeMap::new(),
            subdirs: BTreeMap::new(),
            symlinks_seen: BTreeSet::new(),
            next_ino: None,
            next_pack: None,
            packs: BTreeMap::new(),
            broken_packs: BTreeSet::new(),
            chunks: BTreeMap::new(),
            broken_chunks: BTreeSet::new(),
            chunks_by_pack: BTreeMap::new(),
            recovery_read: false,
        }
    }

    fn run(&mut self, txn: &ReadTransaction) {
        match txn.open_table(SUPER) {
            Ok(_) => self.stats.has_file_system = true,
            Err(TableError::TableDoesNotExist(_)) => {
                self.problems.add("image has no file system");
                return;
            }
            Err(e) => {
                self.problems.add(format!("fs.super: {e}"));
                return;
            }
        }
        let Some(tables) = Tables::open(txn, &mut self.problems) else {
            return;
        };
        self.read_super(txn);
        self.scan_packed_tables(txn);
        self.scan_recovery(txn);
        self.scan_inodes(&tables.inode);
        self.scan_orphans(&tables.orphan);
        self.scan_dirents(&tables.dirent);
        self.scan_symlinks(&tables.symlink);
        self.scan_xattrs(&tables.xattr);
        self.scan_extmap(&tables.extmap);
        self.check_inodes();
        self.check_reachable();
        self.check_packed();
        self.check_recovery(txn);
    }

    fn read_super(&mut self, txn: &ReadTransaction) {
        let table = match txn.open_table(SUPER) {
            Ok(t) => t,
            Err(e) => return self.problems.add(format!("fs.super: {e}")),
        };
        match table.get(NEXT_INO_KEY) {
            Ok(Some(v)) => self.next_ino = Some(v.value()),
            Ok(None) => self.problems.add("fs.super has no next_ino row"),
            Err(e) => self.problems.add(format!("fs.super: {e}")),
        }
        match table.get(NEXT_PACK_KEY) {
            Ok(Some(v)) => {
                self.next_pack = Some(v.value());
                if !self.packed {
                    self.problems
                        .add("fs.super has a next_pack row but the image lacks the packed feature");
                }
            }
            Ok(None) => {}
            Err(e) => self.problems.add(format!("fs.super: {e}")),
        }
    }

    /// Opens `fs.chunk` or `fs.pack`: a missing one is empty, and one on an
    /// image without the `packed` feature is a problem (and isn't scanned).
    fn open_packed(
        &mut self,
        txn: &ReadTransaction,
        def: TableDefinition<'static, Bytes, Bytes>,
        name: &str,
    ) -> Option<Rows> {
        match open_optional(txn, def) {
            Ok(Some(_)) if !self.packed => {
                self.problems.add(format!(
                    "{name} exists but the image lacks the packed feature"
                ));
                None
            }
            Ok(table) => table,
            Err(e) => {
                self.problems.add(format!("{name}: {e}"));
                None
            }
        }
    }

    fn scan_packed_tables(&mut self, txn: &ReadTransaction) {
        let pack = self.open_packed(txn, PACK, "fs.pack");
        let chunk = self.open_packed(txn, CHUNK, "fs.chunk");
        if let Some(table) = pack {
            self.scan_packs(&table);
        }
        if let Some(table) = chunk {
            self.scan_chunks(&table);
        }
    }

    /// `fs.recovery`: on an image without the bit its existence is a problem
    /// and it isn't scanned; with the bit, every row must decode, name a pack
    /// that exists and still bind to it, and its parity extent joins the
    /// space accounting whether or not the row is good, so a bad row doesn't
    /// also report its parity as leaked.
    fn scan_recovery(&mut self, txn: &ReadTransaction) {
        // Each row that binds takes one off.
        self.stats.packs_unprotected = if self.recovery { self.stats.packs } else { 0 };
        let table = match open_optional(txn, RECOVERY) {
            Ok(table) => table,
            Err(e) => return self.problems.add(format!("fs.recovery: {e}")),
        };
        if !self.recovery {
            if table.is_some() {
                self.problems
                    .add("fs.recovery exists but the image lacks the recovery feature");
            }
            return;
        }
        if let Some(table) = table {
            if self.packed {
                self.read_recovery_rows(&table);
            } else {
                let mut rows = 0u64;
                self.each_row(&table, "fs.recovery", |_, _, _| rows += 1);
                if rows > 0 {
                    self.problems.add(format!(
                        "fs.recovery has {rows} rows but the image lacks the packed feature"
                    ));
                }
            }
        }
    }

    fn read_recovery_rows(&mut self, table: &Rows) {
        let walked = walk_rows(table, "fs.recovery", |k, v| {
            let id = match decode_pack_key(k) {
                Ok(id) => id,
                Err(e) => return self.problems.add(format!("fs.recovery: bad key: {e}")),
            };
            match RecoveryRecord::decode(v) {
                Ok(rec) => self.read_recovery_row(id, &rec),
                Err(e) => self.problems.add(format!("recovery row of pack {id}: {e}")),
            }
        });
        match walked {
            Ok(()) => self.recovery_read = true,
            Err(message) => self.problems.add(message),
        }
    }

    fn read_recovery_row(&mut self, id: u64, rec: &RecoveryRecord) {
        let s = &mut self.stats;
        s.recovery_rows += 1;
        s.recovery_parity_bytes = s
            .recovery_parity_bytes
            .saturating_add(u64::from(rec.parity.len));
        s.recovery_row_bytes = s
            .recovery_row_bytes
            .saturating_add(2 * rec.encoded_len() as u64);
        match self.packs.get(&id) {
            Some(p) if rec.binds(&p.rec.extent) => {
                s.packs_unprotected = s.packs_unprotected.saturating_sub(1);
            }
            Some(p) => self.problems.add(format!(
                "recovery row of pack {id} is stale: it was made for another version of the pack \
                 ({} data blocks; the pack is {} bytes)",
                rec.data, p.rec.extent.len
            )),
            None if self.broken_packs.contains(&id) => {}
            None => self
                .problems
                .add(format!("recovery row of pack {id}: the pack doesn't exist")),
        }
        if self.extent_in_bounds(&format!("recovery row of pack {id}: parity"), &rec.parity) {
            self.account("parity", rec.parity, Owner::Parity(id));
        }
    }

    /// Recomputes the parity and block hashes of every bound row whose pack
    /// and parity both read, and compares. A read that fails is skipped: the
    /// space accounting reports that extent.
    fn check_recovery(&mut self, txn: &ReadTransaction) {
        if !self.recovery || !self.packed {
            return;
        }
        let walked = open_optional(txn, RECOVERY)
            .map_err(|e| format!("fs.recovery: {e}"))
            .and_then(|table| {
                table.map_or(Ok(()), |table| {
                    walk_rows(&table, "fs.recovery", |k, v| {
                        // The scan reported the rows that don't decode.
                        if let (Ok(id), Ok(rec)) = (decode_pack_key(k), RecoveryRecord::decode(v)) {
                            self.check_recovery_row(id, &rec);
                        }
                    })
                })
            });
        // The scan reported a table it couldn't read either.
        if let (Err(message), true) = (walked, self.recovery_read) {
            self.problems.add(message);
        }
    }

    fn check_recovery_row(&mut self, id: u64, rec: &RecoveryRecord) {
        let Some(pack) = self.packs.get(&id).filter(|p| p.readable) else {
            return;
        };
        if !rec.binds(&pack.rec.extent) || !in_extent_area(&rec.parity, self.data_end) {
            return;
        }
        let (Ok(stored), Ok(parity)) = (
            self.store.read_extent(&pack.rec.extent),
            self.store.read_extent(&rec.parity),
        ) else {
            return;
        };
        let problem = match chonkfs_codec::recovery::encode(&stored, rec.parity_shards) {
            Ok(p) if p.hashes == rec.hashes && p.parity == parity => return,
            Ok(_) => "its parity or block hashes differ from what the pack makes".to_owned(),
            Err(e) => format!("parity can't be recomputed: {e}"),
        };
        self.problems
            .add(format!("recovery row of pack {id}: {problem}"));
        self.row_mismatches.push(FsDamage::RowMismatch { pack: id });
    }

    fn scan_packs(&mut self, table: &Rows) {
        let mut rows: Vec<(u64, std::result::Result<PackRecord, String>)> = Vec::new();
        self.each_row(table, "fs.pack", |s, k, v| match decode_pack_key(k) {
            Ok(id) => rows.push((id, PackRecord::decode(v).map_err(|e| e.to_string()))),
            Err(e) => s.problems.add(format!("fs.pack: bad key: {e}")),
        });
        for (id, rec) in rows {
            if id < FIRST_PACK_ID {
                self.problems.add(format!("fs.pack: row for pack id {id}"));
                continue;
            }
            let rec = match rec {
                Ok(rec) => rec,
                Err(e) => {
                    self.problems.add(format!("pack {id}: {e}"));
                    self.broken_packs.insert(id);
                    continue;
                }
            };
            let s = &mut self.stats;
            s.packs += 1;
            s.pack_stored_bytes = s
                .pack_stored_bytes
                .saturating_add(u64::from(rec.extent.len));
            s.pack_raw_bytes = s.pack_raw_bytes.saturating_add(u64::from(rec.raw_len));
            s.pack_live_bytes = s.pack_live_bytes.saturating_add(u64::from(rec.live_bytes));
            let readable = self.extent_in_bounds(&format!("pack {id}"), &rec.extent);
            if readable {
                self.account("pack", rec.extent, Owner::Pack(id));
            }
            self.packs.insert(id, PackInfo { rec, readable });
        }
    }

    fn scan_chunks(&mut self, table: &Rows) {
        let mut rows: Vec<(ChunkId, std::result::Result<ChunkRecord, String>)> = Vec::new();
        self.each_row(table, "fs.chunk", |s, k, v| match decode_chunk_key(k) {
            Ok(id) => rows.push((id, ChunkRecord::decode(v).map_err(|e| e.to_string()))),
            Err(e) => s.problems.add(format!("fs.chunk: bad key: {e}")),
        });
        for (id, rec) in rows {
            let rec = match rec {
                Ok(rec) => rec,
                Err(e) => {
                    self.problems.add(format!("chunk {id:?}: {e}"));
                    self.broken_chunks.insert(id);
                    continue;
                }
            };
            self.stats.chunks += 1;
            self.stats.chunk_refs = self.stats.chunk_refs.saturating_add(rec.refcount);
            match self.packs.get(&rec.pack) {
                Some(p) if u64::from(rec.skip) + u64::from(rec.len) > u64::from(p.rec.raw_len) => {
                    self.problems.add(format!(
                        "chunk {id:?}: bytes {}+{} lie beyond pack {} ({} raw bytes)",
                        rec.skip, rec.len, rec.pack, p.rec.raw_len
                    ));
                }
                Some(_) => {}
                None if !self.broken_packs.contains(&rec.pack) => self
                    .problems
                    .add(format!("chunk {id:?}: pack {} doesn't exist", rec.pack)),
                None => {}
            }
            self.chunks_by_pack.entry(rec.pack).or_default().push(id);
            self.chunks.insert(id, ChunkInfo { rec, refs: 0 });
        }
    }

    fn scan_inodes(&mut self, table: &Rows) {
        let mut rows: Vec<(u64, std::result::Result<InodeRecord, String>)> = Vec::new();
        self.each_row(table, "fs.inode", |s, k, v| {
            let ino = match decode_inode_key(k) {
                Ok(0) => return s.problems.add("fs.inode: row for inode 0"),
                Ok(ino) => ino,
                Err(e) => return s.problems.add(format!("fs.inode: bad key: {e}")),
            };
            rows.push((ino, InodeRecord::decode(v).map_err(|e| e.to_string())));
        });
        for (ino, rec) in rows {
            match rec {
                Ok(rec) => {
                    self.count_kind(&rec);
                    self.inodes.insert(ino, rec);
                }
                Err(e) => {
                    self.problems.add(format!("inode {ino}: {e}"));
                    self.broken.insert(ino);
                }
            }
        }
    }

    fn count_kind(&mut self, rec: &InodeRecord) {
        match rec.kind {
            FileKind::File => {
                self.stats.files += 1;
                self.stats.file_bytes = self.stats.file_bytes.saturating_add(rec.size);
            }
            FileKind::Dir => self.stats.dirs += 1,
            FileKind::Symlink => self.stats.symlinks += 1,
            _ => self.stats.specials += 1,
        }
    }

    fn scan_orphans(&mut self, table: &Rows) {
        let mut found = Vec::new();
        self.each_row(table, "fs.orphan", |s, k, _| match decode_inode_key(k) {
            Ok(ino) => found.push(ino),
            Err(e) => s.problems.add(format!("fs.orphan: bad key: {e}")),
        });
        for ino in found {
            if !self.inodes.contains_key(&ino) && !self.broken.contains(&ino) {
                self.problems
                    .add(format!("fs.orphan lists inode {ino}, which doesn't exist"));
            }
            self.orphans.insert(ino);
        }
        self.stats.orphans = self.orphans.len() as u64;
    }

    fn scan_dirents(&mut self, table: &Rows) {
        let mut entries: Vec<(u64, Vec<u8>, DirentRecord)> = Vec::new();
        self.each_row(table, "fs.dirent", |s, k, v| {
            let (parent, key) = match decode_dirent_key(k) {
                Ok(pk) => pk,
                Err(e) => return s.problems.add(format!("fs.dirent: bad key: {e}")),
            };
            match DirentRecord::decode(v) {
                Ok(rec) => entries.push((parent, key.to_vec(), rec)),
                Err(e) => s
                    .problems
                    .add(format!("fs.dirent in directory {parent}: {e}")),
            }
        });
        for (parent, key, rec) in entries {
            self.check_dirent(parent, &key, &rec);
        }
    }

    fn check_dirent(&mut self, parent: u64, key: &[u8], rec: &DirentRecord) {
        let what = format!("entry {:?} in directory {parent}", rec.name);
        if dirent_key(parent, &name_key(&rec.name, self.case_sensitive)) != dirent_key(parent, key)
        {
            self.problems
                .add(format!("{what}: stored under the wrong name key"));
        }
        match self.inodes.get(&parent) {
            Some(p) if p.kind != FileKind::Dir => self
                .problems
                .add(format!("{what}: directory {parent} is not a directory")),
            Some(p) if p.nlink == 0 => self
                .problems
                .add(format!("{what}: directory {parent} is unlinked")),
            None if !self.broken.contains(&parent) => self
                .problems
                .add(format!("{what}: directory {parent} doesn't exist")),
            _ => {}
        }
        self.tally.entry(parent).or_default().entries += 1;
        match self.inodes.get(&rec.ino) {
            Some(child) => {
                if child.kind != rec.kind {
                    self.problems.add(format!(
                        "{what}: says {:?} but inode {} is {:?}",
                        rec.kind, rec.ino, child.kind
                    ));
                }
                if child.kind == FileKind::Dir {
                    self.tally.entry(parent).or_default().subdirs += 1;
                    self.subdirs.entry(parent).or_default().push(rec.ino);
                }
            }
            None if !self.broken.contains(&rec.ino) => self
                .problems
                .add(format!("{what}: inode {} doesn't exist", rec.ino)),
            None => {}
        }
        let n = self.naming.entry(rec.ino).or_default();
        if n.count == 0 {
            n.first_parent = parent;
        }
        n.count += 1;
    }

    fn scan_symlinks(&mut self, table: &Rows) {
        let mut found: Vec<(u64, u64)> = Vec::new();
        self.each_row(table, "fs.symlink", |s, k, v| match decode_inode_key(k) {
            Ok(ino) => found.push((ino, v.len() as u64)),
            Err(e) => s.problems.add(format!("fs.symlink: bad key: {e}")),
        });
        for (ino, len) in found {
            match self.inodes.get(&ino) {
                Some(rec) if rec.kind != FileKind::Symlink => self.problems.add(format!(
                    "inode {ino} is {:?} but has a symlink target",
                    rec.kind
                )),
                Some(rec) if rec.size != len => self.problems.add(format!(
                    "symlink {ino}: size {} but target is {len} bytes",
                    rec.size
                )),
                None if !self.broken.contains(&ino) => self
                    .problems
                    .add(format!("symlink target of missing inode {ino}")),
                _ => {}
            }
            self.symlinks_seen.insert(ino);
        }
    }

    fn scan_xattrs(&mut self, table: &Rows) {
        let mut found: Vec<(u64, std::result::Result<(), String>, usize)> = Vec::new();
        self.each_row(table, "fs.xattr", |s, k, v| {
            let (ino, name) = match decode_xattr_key(k) {
                Ok(x) => x,
                Err(e) => return s.problems.add(format!("fs.xattr: bad key: {e}")),
            };
            let res = XattrValue::decode(v).map(|_| ()).map_err(|e| e.to_string());
            found.push((ino, res, name.len()));
        });
        for (ino, res, name_len) in found {
            self.stats.xattrs += 1;
            if !self.inodes.contains_key(&ino) && !self.broken.contains(&ino) {
                self.problems
                    .add(format!("extended attribute of missing inode {ino}"));
            }
            if name_len > MAX_NAME_LEN {
                self.problems.add(format!(
                    "inode {ino}: attribute name of {name_len} bytes (limit {MAX_NAME_LEN})"
                ));
            }
            if let Err(e) = res {
                self.problems.add(format!("inode {ino}: attribute: {e}"));
            }
        }
    }

    fn scan_extmap(&mut self, table: &Rows) {
        // Rows come in key order: by inode, then offset.
        // (ino, start, end) of the previous mapping, and (ino, start) of the
        // previous kind-2 mapping.
        let mut prev: Option<(u64, u64, u64)> = None;
        let mut prev_chunk: Option<(u64, u64)> = None;
        let walked = walk_rows(table, "fs.extmap", |k, v| {
            let (ino, offset) = match decode_extmap_key(k) {
                Ok(key) => key,
                Err(e) => return self.problems.add(format!("fs.extmap: bad key: {e}")),
            };
            let mapping = match Mapping::decode(v) {
                Ok(m) => m,
                Err(e) => {
                    return self
                        .problems
                        .add(format!("inode {ino}: mapping at {offset}: {e}"));
                }
            };
            let before = prev
                .filter(|(p, _, _)| *p == ino)
                .map(|(_, start, end)| (start, end));
            let before_chunk = prev_chunk
                .filter(|(p, _)| *p == ino)
                .map(|(_, start)| start);
            if matches!(mapping, Mapping::Chunk(_)) {
                prev_chunk = Some((ino, offset));
            }
            let end = self.check_mapping(ino, offset, &mapping, before, before_chunk);
            prev = Some((ino, offset, end.unwrap_or(offset)));
        });
        match walked {
            Ok(()) => self.extmap_read = true,
            Err(message) => self.problems.add(message),
        }
    }

    /// Checks one mapping against the previous one of the same file (its
    /// start and end) and, for kind 2, the previous kind-2 start; returns
    /// where it ends if that is well defined.
    fn check_mapping(
        &mut self,
        ino: u64,
        offset: u64,
        m: &Mapping,
        before: Option<(u64, u64)>,
        before_chunk: Option<u64>,
    ) -> Option<u64> {
        let what = format!("inode {ino}: mapping at {offset}");
        match self.inodes.get(&ino) {
            Some(rec) if rec.kind != FileKind::File => {
                self.problems
                    .add(format!("{what}: inode is {:?}, not a file", rec.kind));
            }
            None if !self.broken.contains(&ino) => {
                self.problems.add(format!("{what}: inode doesn't exist"));
            }
            _ => {}
        }
        match m {
            Mapping::Direct(d) => self.check_direct(&what, d),
            Mapping::Chunk(c) => self.check_chunk_mapping(&what, offset, c, before_chunk),
        }
        let end = offset.checked_add(u64::from(m.logical_len()));
        match (end, self.inodes.get(&ino)) {
            (None, _) => self.problems.add(format!("{what}: runs past 2^64")),
            (Some(end), Some(rec)) if end > rec.size => self.problems.add(format!(
                "{what}: ends at {end}, past the file size {}",
                rec.size
            )),
            _ => {}
        }
        if let Some((prev_start, prev_end)) = before {
            if offset < prev_end {
                self.problems.add(format!(
                    "{what}: overlaps the previous mapping (ends {prev_end})"
                ));
            } else if offset - prev_start < MIN_MAPPING_SPACING {
                self.problems.add(format!(
                    "{what}: starts {} bytes after the previous mapping (at least \
                     {MIN_MAPPING_SPACING} required)",
                    offset - prev_start
                ));
            }
        }
        end
    }

    fn check_direct(&mut self, what: &str, m: &ExtentMapping) {
        if let Err(e) = self.pipeline.check_ids(m) {
            self.problems.add(format!("{what}: {e}"));
        } else if !self.pipeline.holds(m) {
            self.problems.add(format!(
                "{what}: covers {} bytes but its extent holds {}",
                m.logical_len, m.extent.len
            ));
        }
        self.stats.extents += 1;
        self.stats.stored_bytes = self
            .stats
            .stored_bytes
            .saturating_add(u64::from(m.extent.len));
        if self.extent_in_bounds(what, &m.extent) {
            self.extent_bytes = self.extent_bytes.saturating_add(m.extent.len.into());
        }
    }

    fn check_chunk_mapping(
        &mut self,
        what: &str,
        offset: u64,
        c: &ChunkMapping,
        before_chunk: Option<u64>,
    ) {
        self.stats.chunk_mappings += 1;
        if let Some(prev) = before_chunk
            && offset - prev < MIN_CHUNK_MAPPING_SPACING
        {
            self.problems.add(format!(
                "{what}: starts {} bytes after the previous kind-2 mapping (at least \
                 {MIN_CHUNK_MAPPING_SPACING} required)",
                offset - prev
            ));
        }
        if !self.packed {
            self.problems.add(format!(
                "{what}: kind-2 mapping on an image without the packed feature"
            ));
            return;
        }
        match self.chunks.get_mut(&c.chunk) {
            Some(info) => {
                info.refs = info.refs.saturating_add(1);
                if u64::from(c.skip) + u64::from(c.logical_len) > u64::from(info.rec.len) {
                    self.problems.add(format!(
                        "{what}: bytes {}+{} lie beyond its chunk ({} bytes)",
                        c.skip, c.logical_len, info.rec.len
                    ));
                }
            }
            None if !self.broken_chunks.contains(&c.chunk) => self.problems.add(format!(
                "{what}: names chunk {:?}, which doesn't exist",
                c.chunk
            )),
            None => {}
        }
    }

    /// Hands an extent that passed the bounds checks to the space accounting,
    /// remembering its owner for the damage list.
    fn account(&mut self, what: &'static str, extent: ExtentRef, owner: Owner) {
        self.extents.push((what, extent, owner));
        self.extent_bytes = self.extent_bytes.saturating_add(extent.len.into());
    }

    /// Whether `e` can safely be handed to the checksum reader: a garbage
    /// length must never reach an allocation.
    fn extent_in_bounds(&mut self, what: &str, e: &ExtentRef) -> bool {
        let inside = in_extent_area(e, self.data_end);
        if !inside {
            self.problems.add(format!(
                "{what}: extent (slice {}, offset {}, {} bytes) is outside the extent area (ends at {})",
                e.slice_id, e.offset, e.len, self.data_end
            ));
        }
        inside
    }

    /// Per-inode checks that need every table read.
    fn check_inodes(&mut self) {
        let inodes = std::mem::take(&mut self.inodes);
        if let Some(next) = self.next_ino
            && let Some((&max, _)) = inodes.last_key_value()
            && max >= next
        {
            self.problems
                .add(format!("inode {max} exists but next_ino is only {next}"));
        }
        match inodes.get(&ROOT_INO) {
            None => self.problems.add("the root directory (inode 1) is missing"),
            Some(root) if root.kind != FileKind::Dir => {
                self.problems.add("inode 1 is not a directory");
            }
            Some(root) if root.parent != ROOT_INO => self
                .problems
                .add(format!("root directory's parent is {}", root.parent)),
            Some(_) => {}
        }
        for (&ino, rec) in &inodes {
            let named = self.naming.get(&ino).copied().unwrap_or_default();
            let orphan = self.orphans.contains(&ino);
            if (rec.nlink == 0) != orphan {
                self.problems.add(format!(
                    "inode {ino}: link count {} but {} fs.orphan",
                    rec.nlink,
                    if orphan { "listed in" } else { "not in" }
                ));
            }
            match rec.kind {
                FileKind::Dir => self.check_dir(ino, rec, named),
                kind => {
                    if named.count != u64::from(rec.nlink) {
                        self.problems.add(format!(
                            "inode {ino}: link count {} but {} entries name it",
                            rec.nlink, named.count
                        ));
                    }
                    if rec.parent != 0 {
                        self.problems.add(format!(
                            "inode {ino}: {kind:?} with a parent ({})",
                            rec.parent
                        ));
                    }
                    if kind == FileKind::Symlink && !self.symlinks_seen.contains(&ino) {
                        self.problems
                            .add(format!("symlink {ino} has no target row"));
                    }
                }
            }
        }
        self.inodes = inodes;
    }

    fn check_dir(&mut self, ino: u64, rec: &InodeRecord, named: Naming) {
        let tally = self.tally.get(&ino).copied().unwrap_or_default();
        if rec.size != tally.entries {
            self.problems.add(format!(
                "directory {ino}: size {} but {} entries",
                rec.size, tally.entries
            ));
        }
        if ino == ROOT_INO {
            if named.count != 0 {
                self.problems.add("the root directory is named by an entry");
            }
        } else if rec.nlink == 0 {
            if named.count != 0 || tally.entries != 0 {
                self.problems.add(format!(
                    "directory {ino} is unlinked but named by {} entries and holds {}",
                    named.count, tally.entries
                ));
            }
            return;
        } else if named.count != 1 {
            self.problems.add(format!(
                "directory {ino} is named by {} entries (must be one)",
                named.count
            ));
        } else if rec.parent != named.first_parent {
            self.problems.add(format!(
                "directory {ino}: parent field is {} but its entry is in {}",
                rec.parent, named.first_parent
            ));
        }
        let want = 2 + tally.subdirs;
        if u64::from(rec.nlink) != want {
            self.problems.add(format!(
                "directory {ino}: link count {} but 2 + {} subdirectories = {want}",
                rec.nlink, tally.subdirs
            ));
        }
    }

    /// Every directory that isn't unlinked must be reachable from the root
    /// (this catches detached cycles); files then are, because every entry
    /// sits in a checked, reachable directory.
    fn check_reachable(&mut self) {
        if !self.inodes.contains_key(&ROOT_INO) {
            return;
        }
        let mut seen: BTreeSet<u64> = BTreeSet::from([ROOT_INO]);
        let mut stack = vec![ROOT_INO];
        while let Some(dir) = stack.pop() {
            for &child in self.subdirs.get(&dir).map_or(&[][..], Vec::as_slice) {
                if seen.insert(child) {
                    stack.push(child);
                }
            }
        }
        let lost: Vec<u64> = self
            .inodes
            .iter()
            .filter(|(ino, rec)| rec.kind == FileKind::Dir && rec.nlink > 0 && !seen.contains(ino))
            .map(|(ino, _)| *ino)
            .collect();
        for ino in lost {
            self.problems
                .add(format!("directory {ino} is not reachable from the root"));
        }
    }

    /// The reference counts, live bytes and ids of the pack tables, then every
    /// pack decoded once (one at a time) with each chunk's hash checked.
    fn check_packed(&mut self) {
        if !self.packed {
            return;
        }
        let chunks = std::mem::take(&mut self.chunks);
        let packs = std::mem::take(&mut self.packs);
        let mut live: BTreeMap<u64, u64> = BTreeMap::new();
        for (id, info) in &chunks {
            if info.refs != info.rec.refcount {
                self.problems.add(format!(
                    "chunk {id:?}: reference count {} but {} mappings name it",
                    info.rec.refcount, info.refs
                ));
            }
            let held = live.entry(info.rec.pack).or_default();
            *held = held.saturating_add(u64::from(info.rec.len));
            let saved = info.refs.saturating_sub(1);
            self.stats.dedup_saved_bytes = self
                .stats
                .dedup_saved_bytes
                .saturating_add(saved.saturating_mul(u64::from(info.rec.len)));
        }
        for (id, p) in &packs {
            let held = live.get(id).copied().unwrap_or(0);
            if held != u64::from(p.rec.live_bytes) {
                self.problems.add(format!(
                    "pack {id}: live bytes {} but its chunks hold {held}",
                    p.rec.live_bytes
                ));
            }
        }
        if let Some(&highest) = packs.keys().next_back() {
            match self.next_pack {
                None => self.problems.add(format!(
                    "fs.super has no next_pack row, but pack {highest} exists"
                )),
                Some(next) if next <= highest => self
                    .problems
                    .add(format!("next_pack is {next} but pack {highest} exists")),
                Some(_) => {}
            }
        }
        for (id, p) in &packs {
            if p.readable {
                self.check_pack_contents(*id, &p.rec, &chunks);
            }
        }
        self.chunks = chunks;
        self.packs = packs;
    }

    /// Decodes pack `id` and checks that each of its chunks hashes to its key.
    fn check_pack_contents(
        &mut self,
        id: u64,
        rec: &PackRecord,
        chunks: &BTreeMap<ChunkId, ChunkInfo>,
    ) {
        let raw = match self.pipeline.decode_pack(&self.store, rec) {
            Ok(raw) => raw,
            Err(e) => {
                // A failed read is the damage `verify` lists for this extent.
                if matches!(e, CoreError::Store(_)) {
                    self.read_failures += 1;
                }
                return self.problems.add(format!("pack {id}: {e}"));
            }
        };
        for key in self.chunks_by_pack.get(&id).map_or(&[][..], Vec::as_slice) {
            let Some(info) = chunks.get(key) else {
                continue;
            };
            let from = info.rec.skip as usize;
            match raw.get(from..from + info.rec.len as usize) {
                Some(bytes) if ChunkId::of(bytes) == *key => {}
                Some(_) => self.problems.add(format!(
                    "chunk {key:?}: its {} bytes at {} of pack {id} hash to a different id",
                    info.rec.len, info.rec.skip
                )),
                None => self.problems.add(format!(
                    "chunk {key:?}: bytes {}+{} lie beyond the decoded pack {id}",
                    info.rec.skip, info.rec.len
                )),
            }
        }
    }

    /// Calls `f` for every row of `table`; a read error, or a row the scan
    /// must not trust (outside the table, repeated or out of order, see
    /// [`Checked`]), ends the scan with a problem. `f` gets the scan back so
    /// it can record problems and state.
    fn each_row(&mut self, table: &Rows, name: &str, mut f: impl FnMut(&mut Self, &[u8], &[u8])) {
        if let Err(message) = walk_rows(table, name, |k, v| f(self, k, v)) {
            self.problems.add(message);
        }
    }
}

/// Whether `e` lies in the extent area, which ends at `data_end`, as extents do.
fn in_extent_area(e: &ExtentRef, data_end: u64) -> bool {
    e.slice_id == SLICE
        && e.len >= 1
        && e.offset >= DATA_START
        && e.offset.is_multiple_of(BLOCK_SIZE)
        && e.offset
            .checked_add(u64::from(e.len))
            .is_some_and(|end| end <= data_end)
}

/// Calls `f` for every row of `table`, in key order. A read error, or a row
/// that must not be trusted (outside the table, repeated or out of order, see
/// [`Checked`]), ends the walk with the message that names the table.
fn walk_rows(
    table: &Rows,
    name: &str,
    mut f: impl FnMut(&[u8], &[u8]),
) -> std::result::Result<(), String> {
    let rows = table.iter().map_err(|e| format!("{name}: {e}"))?;
    let order = KeyOrder::new(name, (Bound::Unbounded, Bound::Unbounded));
    for row in Checked::new(rows, order) {
        match row {
            Ok((k, v)) => f(k.value(), v.value()),
            // A refusal already names the table.
            Err(CoreError::Corrupt(message)) => return Err(message),
            Err(e) => return Err(format!("{name}: {e}")),
        }
    }
    Ok(())
}

/// Files [`files_of`] names in full; the rest are only counted.
pub const MAX_LISTED_FILES: usize = 20;

/// The files damaged data belongs to, as [`files_of`] found them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AffectedFiles {
    /// The first [`MAX_LISTED_FILES`] inodes in inode order, each with one
    /// path from the root, or `None` for an inode no directory entry reaches
    /// (an orphan, or a file in an unreachable directory).
    pub listed: Vec<(u64, Option<String>)>,
    /// How many more inodes are affected than are listed.
    pub more: u64,
}

/// Names the files that damaged data would break: the inodes whose mappings
/// name a damaged kind-1 extent, or a chunk of a damaged pack.
///
/// Only `Kind1` and `Pack` entries of `damage` matter here; metadata, parity
/// and row damage break no file's bytes. Run it on the same quiescent `meta`
/// the damage came from, after a check that found the tables sound: rows it
/// can't trust end its scans with an error, and a damaged image gets a
/// partial answer only through that error, never a guess. Control characters
/// in names are shown as `?`; a path longer than [`MAX_PATH_BYTES`] − 4
/// (room for the `…/` it may need) keeps its last components behind `…/`.
///
/// # Errors
///
/// A table can't be read, or a scan met a row it must not trust.
pub fn files_of(meta: &Meta, damage: &[FsDamage]) -> Result<AffectedFiles> {
    let mut kind1: BTreeSet<(u64, u64)> = BTreeSet::new();
    let mut packs: BTreeSet<u64> = BTreeSet::new();
    for d in damage {
        match d {
            FsDamage::Kind1 { ino, offset, .. } => {
                kind1.insert((*ino, *offset));
            }
            FsDamage::Pack { id, .. } => {
                packs.insert(*id);
            }
            _ => {}
        }
    }
    if kind1.is_empty() && packs.is_empty() {
        return Ok(AffectedFiles::default());
    }
    // No read pin: this reads rows only and maps no extent, and a bare `Meta`
    // (offline scrub, tests) has no core writer beside it.
    let txn = meta.db()?.begin_read()?;
    let mut chunks: BTreeSet<ChunkId> = BTreeSet::new();
    if !packs.is_empty()
        && let Some(table) = open_optional(&txn, CHUNK)?
    {
        walk_rows(&table, "fs.chunk", |k, v| {
            if let (Ok(id), Ok(rec)) = (decode_chunk_key(k), ChunkRecord::decode(v))
                && packs.contains(&rec.pack)
            {
                chunks.insert(id);
            }
        })
        .map_err(CoreError::Corrupt)?;
    }
    let mut found = AffectedFiles::default();
    // Rows come in key order, by inode first, so one inode's hits are
    // adjacent and counting distinct inodes needs no set.
    let mut last: Option<u64> = None;
    let extmap = txn.open_table(EXTMAP)?;
    walk_rows(&extmap, "fs.extmap", |k, v| {
        let (Ok((ino, offset)), Ok(mapping)) = (decode_extmap_key(k), Mapping::decode(v)) else {
            return;
        };
        let hit = match mapping {
            Mapping::Direct(_) => kind1.contains(&(ino, offset)),
            Mapping::Chunk(c) => chunks.contains(&c.chunk),
        };
        if hit && last != Some(ino) {
            last = Some(ino);
            if found.listed.len() < MAX_LISTED_FILES {
                found.listed.push((ino, None));
            } else {
                found.more += 1;
            }
        }
    })
    .map_err(CoreError::Corrupt)?;
    if found.listed.is_empty() {
        return Ok(found);
    }

    // One pass over the entries keeps every directory's name and the first
    // entry naming each listed inode: memory is the directories, not the files.
    let wanted: BTreeSet<u64> = found.listed.iter().map(|(ino, _)| *ino).collect();
    let mut names: BTreeMap<u64, (u64, String)> = BTreeMap::new();
    let dirent = txn.open_table(DIRENT)?;
    walk_rows(&dirent, "fs.dirent", |k, v| {
        let (Ok((parent, _)), Ok(rec)) = (decode_dirent_key(k), DirentRecord::decode(v)) else {
            return;
        };
        if (rec.kind == FileKind::Dir || wanted.contains(&rec.ino)) && !names.contains_key(&rec.ino)
        {
            names.insert(rec.ino, (parent, rec.name));
        }
    })
    .map_err(CoreError::Corrupt)?;
    for (ino, path) in &mut found.listed {
        *path = path_of(*ino, &names);
    }
    Ok(found)
}

/// The longest path [`files_of`] returns, in bytes, prefix included. A
/// directory chain is bounded only by the metadata it takes (about 500 bytes
/// a level), and up to `MAX_LISTED_FILES` files for each damaged item are
/// named, so an uncapped path would multiply a deep tree into the report.
pub const MAX_PATH_BYTES: usize = 1024;

/// Marks a path whose leading directories were dropped to fit
/// [`MAX_PATH_BYTES`].
const PATH_CUT: &str = "\u{2026}/";

/// The path from the root to `ino` through the first entry that names each
/// step, or `None` if the chain breaks or loops before the root. A path
/// longer than [`MAX_PATH_BYTES`] − 4 (room for the `…/` prefix, so every
/// path stays under the cap) keeps its last components (the ones that name
/// the file) behind a leading `…/`; the walk still checks that the chain
/// reaches the root, but holds only what it keeps.
fn path_of(ino: u64, names: &BTreeMap<u64, (u64, String)>) -> Option<String> {
    let budget = MAX_PATH_BYTES - PATH_CUT.len();
    // Nearest the file first, as the walk meets them.
    let mut parts: Vec<String> = Vec::new();
    let mut used = 0;
    let mut cut = false;
    let mut at = ino;
    // A chain longer than the entries we kept loops.
    for _ in 0..=names.len() {
        if at == ROOT_INO {
            parts.reverse();
            let path: String = parts.iter().flat_map(|p| ["/", p.as_str()]).collect();
            return Some(match (cut, path.is_empty()) {
                (true, _) => format!("{PATH_CUT}{}", path.trim_start_matches('/')),
                (false, true) => "/".into(),
                (false, false) => path,
            });
        }
        let (parent, name) = names.get(&at)?;
        if !cut {
            let part: String = name
                .chars()
                .map(|c| if c.is_control() { '?' } else { c })
                .collect();
            // A name is at most 255 bytes (the row decoder refuses longer
            // ones), far under the budget, so the nearest always fits.
            if used + 1 + part.len() <= budget {
                used += 1 + part.len();
                parts.push(part);
            } else {
                cut = true;
            }
        }
        at = *parent;
    }
    None
}

/// The byte-keyed tables of one read snapshot.
struct Tables {
    inode: Rows,
    dirent: Rows,
    extmap: Rows,
    xattr: Rows,
    symlink: Rows,
    orphan: Rows,
}

impl Tables {
    /// Opens the tables; a missing or unreadable one is a problem and ends the
    /// check, since the cross-checks need all of them.
    fn open(txn: &ReadTransaction, problems: &mut Problems) -> Option<Self> {
        let mut open = |def, name: &str| match txn.open_table(def) {
            Ok(t) => Some(t),
            Err(e) => {
                problems.add(format!("{name}: {e}"));
                None
            }
        };
        Some(Self {
            inode: open(INODE, "fs.inode")?,
            dirent: open(DIRENT, "fs.dirent")?,
            extmap: open(EXTMAP, "fs.extmap")?,
            xattr: open(XATTR, "fs.xattr")?,
            symlink: open(SYMLINK, "fs.symlink")?,
            orphan: open(ORPHAN, "fs.orphan")?,
        })
    }
}
