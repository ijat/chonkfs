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
//! Memory is O(inodes + directories); each table is scanned once.

use std::collections::{BTreeMap, BTreeSet};

use chonkfs_format::{
    BLOCK_SIZE, DATA_START, DirentRecord, ExtentMapping, ExtentRef, FileKind, InodeRecord,
    MAX_NAME_LEN, MIN_MAPPING_SPACING, NEXT_INO_KEY, ROOT_INO, XattrValue, decode_dirent_key,
    decode_extmap_key, decode_inode_key, decode_xattr_key, dirent_key, name_key,
};
use chonkfs_meta::{Meta, VerifyReport};
use redb::{ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable, TableError};

use crate::error::Result;
use crate::pipeline::check_ids;
use crate::schema::{DIRENT, EXTMAP, INODE, ORPHAN, SUPER, SYMLINK, XATTR};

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
    /// Extent mappings (file data extents).
    pub extents: u64,
    /// Sum of the sizes of the regular files.
    pub file_bytes: u64,
    /// Sum of the lengths of the data extents.
    pub stored_bytes: u64,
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
    let case_sensitive = meta.store().header()?.settings.case_sensitive;
    let data_end = meta.store().data_end()?;
    let mut scan = Scan::new(case_sensitive, data_end);
    {
        let txn = meta.db().begin_read()?;
        scan.run(&txn);
    }
    let Scan {
        mut problems,
        stats,
        extents,
        ..
    } = scan;
    let mut metadata = meta.verify_with(&extents)?;
    for p in std::mem::take(&mut metadata.problems) {
        problems.add(p);
    }
    Ok(FsckReport {
        stats,
        metadata,
        problems: problems.finish(),
    })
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

struct Scan {
    case_sensitive: bool,
    data_end: u64,
    problems: Problems,
    stats: FsStats,
    /// Data extents that passed the bounds checks, for the space accounting.
    extents: Vec<(&'static str, ExtentRef)>,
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
}

impl Scan {
    fn new(case_sensitive: bool, data_end: u64) -> Self {
        Self {
            case_sensitive,
            data_end,
            problems: Problems::default(),
            stats: FsStats::default(),
            extents: Vec::new(),
            inodes: BTreeMap::new(),
            broken: BTreeSet::new(),
            orphans: BTreeSet::new(),
            naming: BTreeMap::new(),
            tally: BTreeMap::new(),
            subdirs: BTreeMap::new(),
            symlinks_seen: BTreeSet::new(),
            next_ino: None,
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
        self.scan_inodes(&tables.inode);
        self.scan_orphans(&tables.orphan);
        self.scan_dirents(&tables.dirent);
        self.scan_symlinks(&tables.symlink);
        self.scan_xattrs(&tables.xattr);
        self.scan_extmap(&tables.extmap);
        self.check_inodes();
        self.check_reachable();
    }

    fn read_super(&mut self, txn: &ReadTransaction) {
        let value = txn
            .open_table(SUPER)
            .map_err(|e| e.to_string())
            .and_then(|t| t.get(NEXT_INO_KEY).map_err(|e| e.to_string()));
        match value {
            Ok(Some(v)) => self.next_ino = Some(v.value()),
            Ok(None) => self.problems.add("fs.super has no next_ino row"),
            Err(e) => self.problems.add(format!("fs.super: {e}")),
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
        let mut found: Vec<(u64, u64, std::result::Result<ExtentMapping, String>)> = Vec::new();
        self.each_row(table, "fs.extmap", |s, k, v| {
            match decode_extmap_key(k) {
                Ok((ino, offset)) => found.push((
                    ino,
                    offset,
                    ExtentMapping::decode(v).map_err(|e| e.to_string()),
                )),
                Err(e) => s.problems.add(format!("fs.extmap: bad key: {e}")),
            };
        });
        // Rows come in key order: by inode, then offset.
        // (ino, start, end) of the previous mapping.
        let mut prev: Option<(u64, u64, u64)> = None;
        for (ino, offset, mapping) in found {
            let before = prev
                .filter(|(p, _, _)| *p == ino)
                .map(|(_, start, end)| (start, end));
            let mapping = match mapping {
                Ok(m) => m,
                Err(e) => {
                    self.problems
                        .add(format!("inode {ino}: mapping at {offset}: {e}"));
                    continue;
                }
            };
            let end = self.check_mapping(ino, offset, &mapping, before);
            prev = Some((ino, offset, end.unwrap_or(offset)));
        }
    }

    /// Checks one mapping against the previous one of the same file (its
    /// start and end); returns where it ends if that is well defined.
    fn check_mapping(
        &mut self,
        ino: u64,
        offset: u64,
        m: &ExtentMapping,
        before: Option<(u64, u64)>,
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
        if let Err(e) = check_ids(m) {
            self.problems.add(format!("{what}: {e}"));
        } else if u64::from(m.logical_len) > u64::from(m.extent.len) {
            self.problems.add(format!(
                "{what}: covers {} bytes but its extent holds {}",
                m.logical_len, m.extent.len
            ));
        }
        let end = offset.checked_add(u64::from(m.logical_len));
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
        self.stats.extents += 1;
        self.stats.stored_bytes = self
            .stats
            .stored_bytes
            .saturating_add(u64::from(m.extent.len));
        if self.extent_in_bounds(&what, &m.extent) {
            self.extents.push(("file data", m.extent));
        }
        end
    }

    /// Whether `e` can safely be handed to the checksum reader: a garbage
    /// length must never reach an allocation.
    fn extent_in_bounds(&mut self, what: &str, e: &ExtentRef) -> bool {
        let inside = e.slice_id == SLICE
            && e.len >= 1
            && e.offset >= DATA_START
            && e.offset.is_multiple_of(BLOCK_SIZE)
            && e.offset
                .checked_add(u64::from(e.len))
                .is_some_and(|end| end <= self.data_end);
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

    /// Calls `f` for every row of `table`; a read error ends the scan with a
    /// problem. `f` gets the scan back so it can record problems and state.
    fn each_row(&mut self, table: &Rows, name: &str, mut f: impl FnMut(&mut Self, &[u8], &[u8])) {
        let rows = match table.iter() {
            Ok(rows) => rows,
            Err(e) => return self.problems.add(format!("{name}: {e}")),
        };
        for row in rows {
            match row {
                Ok((k, v)) => f(self, k.value(), v.value()),
                Err(e) => return self.problems.add(format!("{name}: {e}")),
            }
        }
    }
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
