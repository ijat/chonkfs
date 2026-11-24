//! File data: reading, writing and truncating over `fs.extmap`.
//!
//! A regular file's bytes are described by *mappings*: row `(ino, offset)` of
//! `fs.extmap` says that file bytes `[offset, offset + logical_len)` live in
//! one extent (kind 1), or inside a chunk of a pack (kind 2, feature
//! `packed`). The reader accepts any sorted, non-overlapping mappings within
//! the format's limits (kind 1 covers at most `MAX_MAPPING_LEN` bytes from an
//! extent of at most `MAX_MAPPED_EXTENT_LEN`; every kind starts
//! `MIN_MAPPING_SPACING` apart and kind 2 `MIN_CHUNK_MAPPING_SPACING`) and
//! treats gaps as zeros (a hole). Those limits alone bound what one read
//! loads, hashes and decodes by a function of the requested length, whatever
//! an image claims (see `Shared::read_in`): a read that meets more mappings of
//! a kind than its spacing allows fails as corrupt (EIO) before loading
//! anything more, and every image within the limits reads.
//!
//! The writer is deliberately narrower: it only produces kind-1 mappings that
//! start on a multiple of [`FILE_BLOCK`] and cover at most one block. A write
//! that touches a kind-2 mapping (which starts on the block grid and covers up
//! to 1 MiB) rewrites that mapping's whole range as such blocks, so a chunk
//! reference is never cut in two; any other layout the write would have to
//! split is refused (`Unsupported`) before anything is written.
//!
//! Data is copy-on-write. A write stores new extents, then one transaction
//! swaps the mappings and the inode's size and times, and only after that
//! commits is the space of the replaced mappings freed (I-DEFER): freed
//! earlier, a failed transaction would leave a mapping pointing at reusable
//! space. Every extent a failed operation wrote is returned before the error
//! propagates (C-LEAK). Every replaced or deleted mapping goes through
//! `release` (C-RELEASE, `release.rs`), which also keeps chunk refcounts and
//! pack live bytes exact (I-REF).
//!
//! Truncating never rewrites data. It deletes the mappings past the new size
//! and shortens the one that straddles it (a kind-2 one keeps its chunk
//! reference); because a partial block is always rebuilt from the first
//! `logical_len` bytes of the old mapping, bytes beyond a shortened mapping can
//! never come back.
//!
//! Locks: writes and truncates hold the epoch read lock and, inside it, the
//! file's stripe lock from before they read the old mappings until the
//! transaction has committed. Reads take neither: they read one redb
//! snapshot, and extents are never overwritten in place (a snapshot that
//! outlives the store's rollback ring is handled by one retry; see
//! `read_retrying`). The only lock a read takes is the decoded-pack cache's
//! leaf mutex, held for a lookup or an insert and never while decoding.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use chonkfs_format::{
    ChunkMapping, ExtentMapping, ExtentRef, FileKind, MAX_MAPPING_LEN, MIN_CHUNK_MAPPING_SPACING,
    MIN_MAPPING_SPACING, Mapping, PackRecord, Timestamp, decode_extmap_key, extmap_key,
    inode_range,
};
use chonkfs_store::{Store, StoreError};
use chonkfs_vfs::{Attr, Fh, Ino, VfsError};
use redb::{ReadOnlyTable, ReadTransaction, Table};

use crate::checked::{Checked, KeyOrder, drain};
use crate::error::{CoreError, Result, vfs};
use crate::inode::{Working, attr_of};
use crate::pipeline;
use crate::release::release;
use crate::schema::{
    CHUNK, EXTMAP, INODE, PACK, RECOVERY, Rows, Tables, find_chunk, find_pack, find_recovery,
    get_inode, open_optional,
};
use crate::volume::{Outcome, ReadSnapshot, Shared};

/// Bytes of file data per stored block: the size writes are cut into. A
/// placeholder policy until the benchmark says otherwise; it is not on disk
/// (mappings record their own lengths), so it can change later within the
/// format's limits (checked below).
pub const FILE_BLOCK: u32 = 64 * 1024;

const _: () = assert!(
    FILE_BLOCK <= MAX_MAPPING_LEN && (FILE_BLOCK as u64).is_multiple_of(MIN_MAPPING_SPACING),
    "blocks must fit one mapping, and block-aligned mappings must be far enough apart"
);

/// Largest file: sizes and offsets must fit the signed 64-bit `off_t`.
pub use chonkfs_format::MAX_FILE_SIZE;

/// Most bytes one `read` or `write` call may carry. FUSE transfers at most
/// 1 MiB per request (probe P8); the cap keeps a bad caller from asking the
/// core to allocate gigabytes.
pub const MAX_IO: usize = 1 << 20;

const BLOCK: u64 = FILE_BLOCK as u64;

/// A mapping and the file offset it starts at.
pub(crate) type Mapped = (u64, Mapping);

fn decode_row(ino: u64, key: &[u8], value: &[u8]) -> Result<Mapped> {
    let (key_ino, offset) = decode_extmap_key(key)?;
    if key_ino != ino {
        return Err(CoreError::Corrupt(format!(
            "extent map scan of inode {ino} met inode {key_ino}"
        )));
    }
    Ok((offset, Mapping::decode(value)?))
}

/// The mappings of `ino` that start in `[from, to)`, in offset order.
///
/// Mapping starts are at least `MIN_MAPPING_SPACING` apart, and kind-2 starts
/// at least `MIN_CHUNK_MAPPING_SPACING`, so a valid file has at most
/// `⌈(to − from) / spacing⌉` of each here; meeting more is corruption,
/// reported before reading further rows (so before any pack is loaded).
pub(crate) fn mappings_in<T: Rows>(t: &T, ino: u64, from: u64, to: u64) -> Result<Vec<Mapped>> {
    if from >= to {
        return Ok(Vec::new());
    }
    let most = (to - from).div_ceil(MIN_MAPPING_SPACING);
    let most_chunks = (to - from).div_ceil(MIN_CHUNK_MAPPING_SPACING);
    let mut chunks = 0u64;
    let (lo, hi) = (extmap_key(ino, from), extmap_key(ino, to));
    let range = (
        Bound::Included(lo.as_slice()),
        Bound::Excluded(hi.as_slice()),
    );
    let order = KeyOrder::new(
        format!("inode {ino}: extent map scan of [{from}, {to})"),
        range,
    );
    let mut out = Vec::new();
    for item in Checked::new(t.range::<&[u8]>(range)?, order) {
        if out.len() as u64 >= most {
            return Err(CoreError::Corrupt(format!(
                "inode {ino}: more than {most} mappings start in [{from}, {to}), closer than \
                 {MIN_MAPPING_SPACING} bytes apart"
            )));
        }
        let (k, v) = item?;
        let row = decode_row(ino, k.value(), v.value())?;
        if matches!(row.1, Mapping::Chunk(_)) {
            chunks += 1;
            if chunks > most_chunks {
                return Err(CoreError::Corrupt(format!(
                    "inode {ino}: more than {most_chunks} kind-2 mappings start in [{from}, \
                     {to}), closer than {MIN_CHUNK_MAPPING_SPACING} bytes apart"
                )));
            }
        }
        out.push(row);
    }
    Ok(out)
}

/// Removes the mappings of `ino` that start at or after `from` from a file of
/// `size` bytes, and returns them in offset order for the caller to release.
///
/// The rows starting in `[from, size)` obey the same spacing as in
/// [`mappings_in`], so there are at most `⌈(size − from) / spacing⌉` of each
/// kind; a row at or past `size` (no file data starts there) or one too many
/// is corruption, refused before the drain removes anything further. The
/// caller's transaction must then abort, which restores what was removed.
pub(crate) fn drain_mappings(
    extmap: &mut Table<'_, &'static [u8], &'static [u8]>,
    ino: u64,
    from: u64,
    size: u64,
) -> Result<Vec<Mapping>> {
    let span = size.saturating_sub(from);
    let most = span.div_ceil(MIN_MAPPING_SPACING);
    let most_chunks = span.div_ceil(MIN_CHUNK_MAPPING_SPACING);
    let lo = extmap_key(ino, from);
    let range = inode_range(ino);
    let hi = range
        .end
        .as_ref()
        .map_or(Bound::Unbounded, |e| Bound::Excluded(e.as_slice()));
    let mut out = Vec::new();
    let mut chunks = 0u64;
    drain(
        extmap,
        format!("inode {ino}: extent map drain from {from} of a {size}-byte file"),
        (Bound::Included(lo.as_slice()), hi),
        Some(most),
        |k, v| {
            let (offset, m) = decode_row(ino, k, v)?;
            if offset >= size {
                return Err(CoreError::Corrupt(format!(
                    "inode {ino}: mapping at {offset} starts past its size {size}"
                )));
            }
            if matches!(m, Mapping::Chunk(_)) {
                chunks += 1;
                if chunks > most_chunks {
                    return Err(CoreError::Corrupt(format!(
                        "inode {ino}: more than {most_chunks} kind-2 mappings start in \
                         [{from}, {size}), closer than {MIN_CHUNK_MAPPING_SPACING} bytes apart"
                    )));
                }
            }
            out.push(m);
            Ok(())
        },
    )?;
    Ok(out)
}

/// The mapping of `ino` with the greatest start offset that is `<= at`.
pub(crate) fn mapping_at_or_before<T: Rows>(t: &T, ino: u64, at: u64) -> Result<Option<Mapped>> {
    let (lo, hi) = (extmap_key(ino, 0), extmap_key(ino, at));
    let range = (
        Bound::Included(lo.as_slice()),
        Bound::Included(hi.as_slice()),
    );
    match t.range::<&[u8]>(range)?.next_back() {
        Some(item) => {
            let (k, v) = item?;
            KeyOrder::new(format!("inode {ino}: extent map probe at {at}"), range)
                .admit(k.value())?;
            Ok(Some(decode_row(ino, k.value(), v.value())?))
        }
        None => Ok(None),
    }
}

/// Which of `old` (the mappings a write replaces, in offset order) holds each
/// block's current bytes, by block offset.
///
/// Refuses, before anything is decoded or written, what the writer can't
/// rewrite whole (`Unsupported`: a mapping off the block grid, or a kind-1
/// mapping longer than a block) and mappings that overlap or reach past the
/// planned range `hi` (corrupt).
fn block_sources(old: &[Mapped], hi: u64) -> Result<BTreeMap<u64, usize>> {
    let mut sources = BTreeMap::new();
    for (i, (start, m)) in old.iter().enumerate() {
        let len = u64::from(m.logical_len());
        if start % BLOCK != 0 || (matches!(m, Mapping::Direct(_)) && len > BLOCK) {
            return vfs(VfsError::Unsupported);
        }
        let covered_end = (start + len).next_multiple_of(BLOCK);
        if covered_end > hi {
            return Err(CoreError::Corrupt(format!(
                "mapping at {start} reaches past the write's range ({hi})"
            )));
        }
        for at in (*start..covered_end).step_by(FILE_BLOCK as usize) {
            if sources.insert(at, i).is_some() {
                return Err(CoreError::Corrupt(format!(
                    "mappings overlap in the block at {at}"
                )));
            }
        }
    }
    Ok(sources)
}

/// Only regular files have data.
fn require_regular(kind: FileKind) -> Result<()> {
    match kind {
        FileKind::File => Ok(()),
        FileKind::Dir => vfs(VfsError::IsDir),
        _ => vfs(VfsError::InvalidArgument),
    }
}

/// Extents written by an operation that no committed mapping references yet.
/// Dropping the guard returns them, so an error on any path out of the
/// operation can't leak space; [`keep`](Self::keep) is called once a
/// transaction has recorded them.
pub(crate) struct Fresh<'a> {
    store: &'a Store,
    extents: Vec<ExtentRef>,
}

impl<'a> Fresh<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self {
            store,
            extents: Vec::new(),
        }
    }

    /// Adds an extent the operation just wrote.
    pub(crate) fn push(&mut self, extent: ExtentRef) {
        self.extents.push(extent);
    }

    /// A transaction now references every extent: nothing to return.
    pub(crate) fn keep(mut self) {
        self.extents.clear();
    }
}

impl Drop for Fresh<'_> {
    fn drop(&mut self) {
        for e in self.extents.drain(..) {
            if let Err(err) = self.store.free(&e) {
                tracing::error!(error = %err, "returning the extent of a failed write failed");
            }
        }
    }
}

/// The packed tables of one read snapshot; a table the image doesn't have yet
/// reads as empty.
pub(crate) struct PackedView {
    pub chunk: Option<ReadOnlyTable<&'static [u8], &'static [u8]>>,
    pub pack: Option<ReadOnlyTable<&'static [u8], &'static [u8]>>,
    /// `fs.recovery`, which heals a damaged pack on read. Opened only by
    /// [`for_reads`](Self::for_reads) on an image with the `recovery` feature
    /// and `packed` (as `Tables`): an image without the bit is never asked
    /// for it, whatever its tables hold.
    pub recovery: Option<ReadOnlyTable<&'static [u8], &'static [u8]>>,
}

impl PackedView {
    /// The chunk and pack tables only: a view that never heals (squeeze's
    /// lookups, which treat a damaged pack as "no such chunk").
    pub(crate) fn open(txn: &ReadTransaction) -> Result<Self> {
        Ok(Self {
            chunk: open_optional(txn, CHUNK)?,
            pack: open_optional(txn, PACK)?,
            recovery: None,
        })
    }

    /// The view a file read uses: with `fs.recovery` when `recovery` (the
    /// volume's flag: the bit and `packed`), so damaged packs heal.
    pub(crate) fn for_reads(txn: &ReadTransaction, recovery: bool) -> Result<Self> {
        Ok(Self {
            recovery: if recovery {
                open_optional(txn, RECOVERY)?
            } else {
                None
            },
            ..Self::open(txn)?
        })
    }
}

/// One block a write stores.
struct Planned<'a> {
    /// File offset of the block (a multiple of [`FILE_BLOCK`]).
    at: u64,
    /// The block's new content.
    bytes: Cow<'a, [u8]>,
}

/// A write, planned against one snapshot.
struct Plan<'a> {
    /// One past the last byte written.
    end: u64,
    /// The block-aligned range the write rewrites: the blocks it touches,
    /// widened to the whole range of every kind-2 mapping among them.
    lo: u64,
    hi: u64,
    /// Every mapping that starts in `[lo, hi)`: all of them are replaced.
    old: Vec<Mapped>,
    blocks: Vec<Planned<'a>>,
}

/// A block whose new extent is written but not yet recorded.
struct Staged {
    at: u64,
    new: ExtentMapping,
}

impl Shared {
    /// Reads up to `size` bytes at `offset`; fewer at the end of the file.
    pub(crate) fn read(&self, ino: Ino, offset: u64, size: u32) -> Result<Vec<u8>> {
        self.read_retrying(self.read_txn()?, ino, offset, size)
    }

    /// Reads on `first`, and once more on a fresh snapshot if an extent
    /// `first` maps fails its check (H4).
    ///
    /// Reads take no lock. What keeps a reader off a reused extent is the
    /// read pin every snapshot holds ([`Shared::read_txn`]): an extent
    /// written and replaced between two commits is reused at once, but not
    /// while a pin from before its free is open. A committed extent waits for
    /// the rollback ring (8 commits) as before, so a snapshot open across a
    /// whole ring (a few hundred milliseconds under `sync`) can still meet
    /// one that was replaced, freed and reused. The blake3 checksum in the
    /// mapping catches that, so the bytes are never wrong, and a fresh
    /// snapshot maps only live extents. A second failure is real damage and
    /// reaches the caller.
    pub(crate) fn read_retrying(
        &self,
        first: ReadSnapshot,
        ino: Ino,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>> {
        match self.read_in(&first, ino, offset, size) {
            Err(CoreError::Store(StoreError::CorruptExtent { .. })) => {
                drop(first);
                #[cfg(any(test, feature = "testing"))]
                self.stale_reads.fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    ino = ino.0,
                    offset,
                    "stale extent; reading a fresh snapshot"
                );
                let second = self.read_txn()?;
                self.read_in(&second, ino, offset, size)
            }
            done => done,
        }
    }

    /// Reads `[offset, offset + size)` in one snapshot.
    ///
    /// Bound (S1, F4), from the format's limits alone: a read of `L` bytes
    /// meets at most `N = 1 + ⌈(L − 1) / MIN_MAPPING_SPACING⌉` mappings (the
    /// one at or before `offset`, then `mappings_in`'s count limit), at most
    /// `N₂ = 1 + ⌈(L − 1) / MIN_CHUNK_MAPPING_SPACING⌉` of them kind 2, and
    /// loads one extent per mapping, one at a time. Kind-1 extents are at most
    /// `MAX_MAPPED_EXTENT_LEN` stored bytes, packs at most
    /// `MAX_PACK_STORED_LEN` and decode to at most `MAX_PACK_RAW_LEN`. So a
    /// read loads at most `N × 69,632 + N₂ × 1,052,672` bytes (2,244,608 for
    /// a 4 KiB read, 23,158,784 for 1 MiB), decodes at most `N₂ × 1 MiB`, and
    /// holds the output plus one pack in memory (plus what the cache keeps).
    /// Degraded (damaged packs healed from their recovery data): each kind-2
    /// mapping loads its pack once and at most its parity on top, also at
    /// most 1,052,672 bytes, so `N × 69,632 + N₂ × 2 × 1,052,672` (4,349,952
    /// for 4 KiB, 28,422,144 for 1 MiB), plus Reed-Solomon work bounded by
    /// k, m ≤ 257; decoded bytes don't change. The stale-extent retry in
    /// `read` doubles either at most. Images within the limits always read,
    /// so `check` and the reader agree.
    pub(crate) fn read_in(
        &self,
        txn: &ReadTransaction,
        ino: Ino,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>> {
        if size as usize > MAX_IO {
            return vfs(VfsError::InvalidArgument);
        }
        let inode = get_inode(&txn.open_table(INODE)?, ino.0)?;
        require_regular(inode.kind)?;
        if offset >= inode.size || size == 0 {
            return Ok(Vec::new());
        }
        // `offset < size <= i64::MAX` and `size` is a u32: no overflow.
        let end = inode.size.min(offset + u64::from(size));
        let extmap = txn.open_table(EXTMAP)?;
        let mut mapped: Vec<Mapped> = mapping_at_or_before(&extmap, ino.0, offset)?
            .into_iter()
            .collect();
        mapped.extend(mappings_in(&extmap, ino.0, offset + 1, end)?);
        let store = self.meta.store();
        let mut packed: Option<PackedView> = None;
        let mut out = vec![0u8; (end - offset) as usize];
        for (start, m) in mapped {
            let lo = start.max(offset);
            let hi = (start + u64::from(m.logical_len())).min(end);
            if lo >= hi {
                continue;
            }
            // Owns the bytes of whichever kind this mapping is.
            let direct;
            let raw;
            let bytes: &[u8] = match m {
                Mapping::Direct(d) => {
                    direct = pipeline::load(store, &d)?;
                    &direct
                }
                Mapping::Chunk(c) => {
                    if packed.is_none() {
                        packed = Some(PackedView::for_reads(txn, self.recovery)?);
                    }
                    let Some(view) = packed.as_ref() else {
                        return Err(CoreError::Corrupt("packed tables unavailable".into()));
                    };
                    let (pack, skip) = self.load_chunk(view, &c)?;
                    raw = pack;
                    raw.get(skip..skip + c.logical_len as usize)
                        .ok_or_else(|| {
                            CoreError::Corrupt(format!(
                                "inode {} mapping at {start} doesn't fit its pack",
                                ino.0
                            ))
                        })?
                }
            };
            let dst = out.get_mut((lo - offset) as usize..(hi - offset) as usize);
            let src = bytes.get((lo - start) as usize..(hi - start) as usize);
            match (dst, src) {
                (Some(d), Some(s)) if d.len() == s.len() => d.copy_from_slice(s),
                _ => {
                    return Err(CoreError::Corrupt(format!(
                        "inode {} mapping at {start} doesn't fit its extent",
                        ino.0
                    )));
                }
            }
        }
        Ok(out)
    }

    /// The decoded pack holding kind-2 mapping `c`'s bytes, and where the
    /// mapping's first byte is inside it.
    ///
    /// Every cross-record bound is checked before the pack is touched, so a
    /// crafted row costs a few metadata lookups, not a decode: the mapping
    /// must lie inside its chunk, the chunk inside its pack, and the pack's
    /// codec and transform must be known. The pack comes from the cache or is
    /// decoded (extent checksum verified first); either way it has exactly
    /// `raw_len` bytes.
    pub(crate) fn load_chunk(
        &self,
        view: &PackedView,
        c: &ChunkMapping,
    ) -> Result<(Arc<Vec<u8>>, usize)> {
        if !self.packed {
            return Err(CoreError::Corrupt(
                "kind-2 mapping on an image without the packed feature".into(),
            ));
        }
        let chunk = find_chunk(view.chunk.as_ref(), &c.chunk)?.ok_or_else(|| {
            CoreError::Corrupt(format!("mapping names missing chunk {:?}", c.chunk))
        })?;
        if u64::from(c.skip) + u64::from(c.logical_len) > u64::from(chunk.len) {
            return Err(CoreError::Corrupt(format!(
                "mapping bytes {}+{} lie beyond chunk {:?} ({} bytes)",
                c.skip, c.logical_len, c.chunk, chunk.len
            )));
        }
        let pack = find_pack(view.pack.as_ref(), chunk.pack)?.ok_or_else(|| {
            CoreError::Corrupt(format!(
                "chunk {:?} names missing pack {}",
                c.chunk, chunk.pack
            ))
        })?;
        if u64::from(chunk.skip) + u64::from(chunk.len) > u64::from(pack.raw_len) {
            return Err(CoreError::Corrupt(format!(
                "chunk {:?} bytes {}+{} lie beyond pack {} ({} raw bytes)",
                c.chunk, chunk.skip, chunk.len, chunk.pack, pack.raw_len
            )));
        }
        self.pipeline.check_pack_ids(&pack)?;
        let raw = self
            .cache
            .get_or_decode(&pack, || self.decode_or_heal(view, chunk.pack, &pack))?;
        if raw.len() != pack.raw_len as usize {
            return Err(CoreError::Corrupt(format!(
                "pack {} decoded to {} bytes, expected {}",
                chunk.pack,
                raw.len(),
                pack.raw_len
            )));
        }
        let at = (chunk.skip as usize) + (c.skip as usize);
        Ok((raw, at))
    }

    /// The decoded bytes of pack `id`, rebuilt from the view's recovery row
    /// if its extent is damaged (self-heal). A heal is counted and logged
    /// once per decode, and writes nothing: `chonkfs scrub` is what repairs
    /// the image. A pack that can't be healed fails exactly as it would
    /// without recovery data (see `Pipeline::decode_pack_healing`).
    fn decode_or_heal(&self, view: &PackedView, id: u64, pack: &PackRecord) -> Result<Vec<u8>> {
        let decoded = self
            .pipeline
            .decode_pack_healing(self.meta.store(), pack, || {
                find_recovery(view.recovery.as_ref(), id)
                    .inspect_err(|e| {
                        tracing::debug!(pack = id, error = %e, "recovery row unreadable");
                    })
                    .ok()
                    .flatten()
            })?;
        if decoded.healed {
            self.healed.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                pack = id,
                "pack {id} is damaged; served from its recovery data, run chonkfs scrub"
            );
        }
        Ok(decoded.raw)
    }

    /// Writes `data` at `offset` (at the end of the file for an append handle)
    /// and returns how many bytes were written: all of them, or an error with
    /// the file unchanged.
    pub(crate) fn write(&self, ino: Ino, fh: Option<Fh>, offset: u64, data: &[u8]) -> Result<u32> {
        let written = u32::try_from(data.len())
            .ok()
            .filter(|n| *n as usize <= MAX_IO)
            .ok_or(CoreError::Vfs(VfsError::InvalidArgument))?;
        let append = fh.is_some_and(|fh| self.handles.is_append(fh));
        let now = self.now()?;
        self.epoch_section(|| {
            // Before the first read of the old mappings, so a concurrent write
            // or truncate of this file can't change them underneath us.
            let _file = self.locks.lock(ino.0);
            let store = self.meta.store();
            let Some(plan) = self.plan_write(ino.0, append, offset, data)? else {
                return Ok(written);
            };
            let mut fresh = Fresh::new(store);
            let mut staged = Vec::with_capacity(plan.blocks.len());
            for block in plan.blocks {
                let new = pipeline::store_block(store, &block.bytes)?;
                fresh.push(new.extent);
                staged.push(Staged { at: block.at, new });
            }
            let mut freed = Vec::new();
            self.run_txn(|t| {
                // The stripe lock makes this hold; checked, not trusted,
                // because releasing rows that aren't there would corrupt
                // refcounts.
                if mappings_in(&t.extmap, ino.0, plan.lo, plan.hi)? != plan.old {
                    return Err(CoreError::Corrupt(
                        "extent map changed under the inode lock".into(),
                    ));
                }
                for (start, _) in &plan.old {
                    t.extmap.remove(extmap_key(ino.0, *start).as_slice())?;
                }
                for s in &staged {
                    let key = extmap_key(ino.0, s.at);
                    t.extmap.insert(key.as_slice(), s.new.encode().as_slice())?;
                }
                // Every old row, including those a new row's key overwrote.
                for (_, m) in &plan.old {
                    release(t, m, &mut freed)?;
                }
                let mut w = Working::default();
                let r = w.edit(&t.inode, ino.0)?;
                r.size = r.size.max(plan.end);
                r.mtime = now;
                r.ctime = now;
                w.flush(&mut t.inode)?;
                Ok(Outcome::Changed(()))
            })?;
            fresh.keep();
            // The transaction is committed and the epoch lock still held: the
            // replaced space can go (I-DEFER).
            self.free_extents(&freed);
            Ok(written)
        })
    }

    /// Works out which blocks a write replaces and what each will contain.
    /// `None` for a write of no bytes.
    fn plan_write<'d>(
        &self,
        ino: u64,
        append: bool,
        offset: u64,
        data: &'d [u8],
    ) -> Result<Option<Plan<'d>>> {
        let store = self.meta.store();
        let txn = self.read_txn()?;
        let inode = get_inode(&txn.open_table(INODE)?, ino)?;
        require_regular(inode.kind)?;
        if data.is_empty() {
            return Ok(None);
        }
        let offset = if append { inode.size } else { offset };
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|end| *end <= MAX_FILE_SIZE)
            .ok_or(CoreError::Vfs(VfsError::FileTooLarge))?;
        // The blocks the bytes land in.
        let first = offset - offset % BLOCK;
        let touched_end = (end - 1) - (end - 1) % BLOCK + BLOCK;

        let extmap = txn.open_table(EXTMAP)?;
        let mut lo = first;
        let mut old: Vec<Mapped> = Vec::new();
        // A mapping that starts before the first block but reaches into it:
        // a kind-2 one is rewritten whole, a kind-1 one would have to be split.
        if let Some(before) = first.checked_sub(1)
            && let Some((start, m)) = mapping_at_or_before(&extmap, ino, before)?
            && start + u64::from(m.logical_len()) > first
        {
            if matches!(m, Mapping::Direct(_)) {
                return vfs(VfsError::Unsupported);
            }
            lo = start;
            old.push((start, m));
        }
        old.extend(mappings_in(&extmap, ino, first, touched_end)?);
        let hi = old
            .iter()
            .filter(|(_, m)| matches!(m, Mapping::Chunk(_)))
            .map(|(start, m)| (start + u64::from(m.logical_len())).next_multiple_of(BLOCK))
            .fold(touched_end, u64::max);
        // Rows in the widened tail can only overlap the kind-2 mapping that
        // widened it (or be off the grid); `block_sources` refuses both.
        old.extend(mappings_in(&extmap, ino, touched_end, hi)?);
        let sources = block_sources(&old, hi)?;

        // Every check is done: only now decode, once per kind-2 mapping.
        let mut decoded: Vec<Option<(Arc<Vec<u8>>, usize)>> = Vec::with_capacity(old.len());
        let mut packed: Option<PackedView> = None;
        for (_, m) in &old {
            decoded.push(match m {
                Mapping::Direct(_) => None,
                Mapping::Chunk(c) => {
                    if packed.is_none() {
                        packed = Some(PackedView::open(&txn)?);
                    }
                    let Some(view) = packed.as_ref() else {
                        return Err(CoreError::Corrupt("packed tables unavailable".into()));
                    };
                    Some(self.load_chunk(view, c)?)
                }
            });
        }

        let mut blocks = Vec::new();
        for at in (lo..hi).step_by(FILE_BLOCK as usize) {
            // The part of this block the write covers; empty for a block only
            // a kind-2 mapping brought in.
            let w_lo = offset.clamp(at, at + BLOCK) - at;
            let w_hi = end.clamp(at, at + BLOCK) - at;
            let touched = w_lo < w_hi;
            let piece = if touched {
                data.get((at + w_lo - offset) as usize..(at + w_hi - offset) as usize)
                    .ok_or_else(|| CoreError::Corrupt("write plan outside its data".into()))?
            } else {
                &[]
            };
            let bytes = if w_lo == 0 && w_hi == BLOCK {
                Cow::Borrowed(piece)
            } else {
                // Start from the old mapping's logical bytes only: whatever
                // its extent or chunk holds beyond them was cut off by a
                // truncate.
                let mut block = match sources.get(&at) {
                    None => Vec::new(),
                    Some(&i) => match (&old[i], &decoded[i]) {
                        ((_, Mapping::Direct(m)), _) => pipeline::load(store, m)?,
                        ((start, Mapping::Chunk(c)), Some((raw, skip))) => {
                            let from = skip + (at - start) as usize;
                            let to = skip
                                + ((at + BLOCK).min(start + u64::from(c.logical_len)) - start)
                                    as usize;
                            raw.get(from..to)
                                .ok_or_else(|| {
                                    CoreError::Corrupt(format!(
                                        "inode {ino} mapping at {start} doesn't fit its pack"
                                    ))
                                })?
                                .to_vec()
                        }
                        ((_, Mapping::Chunk(_)), None) => {
                            return Err(CoreError::Corrupt("kind-2 mapping not decoded".into()));
                        }
                    },
                };
                if touched {
                    block.resize(block.len().max(w_hi as usize), 0);
                    match block.get_mut(w_lo as usize..w_hi as usize) {
                        Some(dst) => dst.copy_from_slice(piece),
                        None => {
                            return Err(CoreError::Corrupt("write plan outside its block".into()));
                        }
                    }
                } else if block.is_empty() {
                    // Neither old bytes nor new ones: the hole stays a hole.
                    continue;
                }
                Cow::Owned(block)
            };
            blocks.push(Planned { at, bytes });
        }
        Ok(Some(Plan {
            end,
            lo,
            hi,
            old,
            blocks,
        }))
    }

    /// Empties a regular file (`open` and `create` with the truncate flag).
    pub(crate) fn truncate_to_zero(&self, ino: u64) -> Result<Attr> {
        let now = self.now()?;
        let mut freed = Vec::new();
        self.epoch_section(|| {
            let _file = self.locks.lock(ino);
            let attr = self.run_txn(|t| {
                let mut w = Working::default();
                let changed = truncate_rows(t, &mut w, ino, 0, now, &mut freed)?;
                let attr = attr_of(ino, w.peek(&t.inode, ino)?);
                w.flush(&mut t.inode)?;
                Ok(if changed {
                    Outcome::Changed(attr)
                } else {
                    Outcome::Unchanged(attr)
                })
            })?;
            self.free_extents(&freed);
            Ok(attr)
        })
    }

    /// Releases extents that no committed mapping references any more. Call
    /// only after the transaction that dropped the references has committed,
    /// inside the same epoch section (I-DEFER).
    ///
    /// A failure can only mean the store is already finished (poisoned) or its
    /// allocator is corrupt; the operation itself succeeded, so it is logged
    /// rather than returned.
    pub(crate) fn free_extents(&self, extents: &[ExtentRef]) {
        for e in extents {
            if let Err(err) = self.meta.store().free(e) {
                tracing::error!(error = %err, "freeing a replaced extent failed");
            }
        }
    }
}

/// Resizes the regular file `ino` to `new_size` inside a transaction, and
/// reports whether the size changed. Times change only if it did.
///
/// Shrinking deletes the mappings that start at or after `new_size` (each goes
/// through `release`; the space that frees is appended to `freed`, to be
/// freed after the commit) and shortens the one that straddles it. Growing
/// only changes the size: the new range is a hole.
pub(crate) fn truncate_rows(
    t: &mut Tables<'_>,
    w: &mut Working,
    ino: u64,
    new_size: u64,
    now: Timestamp,
    freed: &mut Vec<ExtentRef>,
) -> Result<bool> {
    let rec = w.peek(&t.inode, ino)?;
    require_regular(rec.kind)?;
    if new_size > MAX_FILE_SIZE {
        return vfs(VfsError::FileTooLarge);
    }
    let old_size = rec.size;
    if new_size == old_size {
        return Ok(false);
    }
    if new_size < old_size {
        // Nothing is released until the drain has finished: a refused row
        // fails the transaction with only its removals to undo.
        for m in drain_mappings(&mut t.extmap, ino, new_size, old_size)? {
            release(t, &m, freed)?;
        }
        if let Some(before) = new_size.checked_sub(1)
            && let Some((start, m)) = mapping_at_or_before(&t.extmap, ino, before)?
            && start + u64::from(m.logical_len()) > new_size
        {
            let len = u32::try_from(new_size - start)
                .map_err(|_| CoreError::Corrupt("mapping longer than 4 GiB".into()))?;
            // The row stays, so whatever it references stays too: a shorter
            // kind-2 mapping still names its chunk (no release).
            let shorter = match m {
                Mapping::Direct(mut d) => {
                    d.logical_len = len;
                    Mapping::Direct(d)
                }
                Mapping::Chunk(mut c) => {
                    c.logical_len = len;
                    Mapping::Chunk(c)
                }
            };
            t.extmap.insert(
                extmap_key(ino, start).as_slice(),
                shorter.encode().as_slice(),
            )?;
        }
    }
    let r = w.edit(&t.inode, ino)?;
    r.size = new_size;
    r.mtime = now;
    r.ctime = now;
    Ok(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};

    use super::*;
    use crate::testing::fixture;

    const CTX: Ctx = Ctx {
        uid: 1,
        gid: 1,
        pid: 0,
    };

    fn file(vol: &crate::Volume, name: &[u8]) -> Ino {
        let flags = OpenFlags {
            read: true,
            write: true,
            ..OpenFlags::default()
        };
        let (e, fh) = vol
            .create(&CTX, Ino::ROOT, name, 0o644, flags, true)
            .unwrap();
        vol.release(e.attr.ino, fh);
        e.attr.ino
    }

    /// H4: a read whose snapshot outlives the rollback ring meets a reused
    /// extent; the checksum catches it and one retry on a fresh snapshot
    /// returns the current bytes.
    #[test]
    fn a_read_on_a_snapshot_older_than_the_rollback_ring_retries_on_a_fresh_one() {
        let f = fixture(false);
        let v = &f.vol;
        let ino = file(v, b"f");
        let block = FILE_BLOCK as usize;
        v.write(ino, None, 0, &vec![1u8; block]).unwrap();
        v.commit_now().unwrap();
        let (stale, stale_too) = (v.shared.read_txn().unwrap(), v.shared.read_txn().unwrap());

        // Replace the block, then push its old extent through the whole ring
        // and refill the freed space with other bytes.
        v.write(ino, None, 0, &vec![2u8; block]).unwrap();
        let filler = file(v, b"filler");
        for round in 0..12u8 {
            v.write(filler, None, 0, &vec![100 + round; block]).unwrap();
            v.commit_now().unwrap();
        }

        let control = v.shared.read_in(&stale, ino, 0, FILE_BLOCK);
        assert!(
            matches!(
                control,
                Err(CoreError::Store(StoreError::CorruptExtent { .. }))
            ),
            "the stale snapshot should map a reused extent: {control:?}"
        );
        let got = v
            .shared
            .read_retrying(stale_too, ino, 0, FILE_BLOCK)
            .unwrap();
        assert_eq!(got, vec![2u8; block]);
    }

    /// Incompressible bytes, distinct per seed (xorshift).
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut x = (seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect()
    }

    /// H4 on a protected image (D8): the snapshot's pack and parity were
    /// both moved by relocation and their old space reused, so the stale
    /// snapshot's row binds its pack but can't rebuild it. No heal, the read
    /// fails with `CorruptExtent` as before, and the retry on a fresh
    /// snapshot serves the bytes from the moved pack.
    #[test]
    fn a_stale_row_does_not_heal_and_the_fresh_snapshot_serves_the_bytes() {
        use chonkfs_format::{CREATE_FEATURES, Level, ROOT_RING_LEN, Settings};

        use crate::SqueezeOptions;
        use crate::testing::{fixture_configured, force_commit, pack_rows, recovery_rows};

        let f = fixture_configured(Settings::default(), CREATE_FEATURES);
        let v = &f.vol;
        assert!(v.shared.recovery);
        let (low, high) = (file(v, b"low"), file(v, b"high"));
        let data = noise(2, 300_000);
        let put = |ino: Ino, bytes: &[u8]| {
            for (i, part) in bytes.chunks(1 << 20).enumerate() {
                v.write(ino, None, (i << 20) as u64, part).unwrap();
            }
        };
        put(low, &noise(1, 2 << 20));
        put(high, &data);
        v.commit_now().unwrap();
        let r = v
            .squeeze(&SqueezeOptions {
                threads: 2,
                level: Some(Level::Balanced),
                ..SqueezeOptions::default()
            })
            .unwrap();
        assert!(r.parity_bytes > 0, "{r:?}");
        v.unlink(&CTX, Ino::ROOT, b"low").unwrap();
        v.commit_now().unwrap();
        for _ in 0..=ROOT_RING_LEN {
            force_commit(v);
        }
        let (stale, stale_too) = (v.shared.read_txn().unwrap(), v.shared.read_txn().unwrap());
        let (packs, rows) = (pack_rows(v), recovery_rows(v));

        // Move the pack and its parity down, then push their old space
        // through the ring and refill it with other bytes.
        let moved = v.relocate().unwrap();
        assert!(moved.extents_moved >= 2, "{moved:?}");
        for ((_, was), (_, is)) in packs.iter().zip(&pack_rows(v)) {
            assert!(is.extent.offset < was.extent.offset);
        }
        for ((_, was), (_, is)) in rows.iter().zip(&recovery_rows(v)) {
            assert!(is.parity.offset < was.parity.offset);
        }
        for _ in 0..=ROOT_RING_LEN {
            force_commit(v);
        }
        let filler = file(v, b"filler");
        put(filler, &noise(3, 4 << 20));
        v.commit_now().unwrap();

        let control = v.shared.read_in(&stale, high, 0, FILE_BLOCK);
        assert!(
            matches!(
                control,
                Err(CoreError::Store(StoreError::CorruptExtent { .. }))
            ),
            "the stale snapshot should map a reused pack: {control:?}"
        );
        assert_eq!(v.healed_reads(), 0, "a stale row heals nothing");
        let got = v
            .shared
            .read_retrying(stale_too, high, 0, FILE_BLOCK)
            .unwrap();
        assert!(got == data[..FILE_BLOCK as usize], "other bytes");
        assert_eq!(v.healed_reads(), 0);
    }
}
