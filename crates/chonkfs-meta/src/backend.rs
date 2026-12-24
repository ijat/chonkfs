//! redb's storage, mapped onto copy-on-write extents (DESIGN.md §4.2, risk R3).
//!
//! redb sees one flat, overwritable file. Underneath, that logical space is
//! cut into [`BLOCK_SIZE`] blocks. Writes land in RAM ("dirty" blocks);
//! [`Pages::flush`] writes every dirty block to fresh mirrored extents and a
//! new page table, and the caller commits the table's location as the
//! image's metadata root. The previous version stays intact until that
//! commit is durable, so an image always opens with redb's file exactly as it
//! was at some flush, never half-updated.
//!
//! On an image with the `compressed-meta` feature a block may be stored
//! compressed (see [`crate::coding`]) and the page table is record kind 3;
//! without it, blocks are raw and the table is kind 2, exactly as chonkfs
//! 0.2.0 writes them. On an encrypted image every block is sealed and the
//! store seals the table.
//!
//! `sync_data` is a no-op: durability comes from the store commit. A flush
//! is therefore only meaningful between redb transactions (see
//! [`crate::Meta::commit`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use chonkfs_format::{CodecId, Level, MetaBlock, MetaPageTable, MirrorRef};
use chonkfs_store::Store;

use crate::coding::Coding;
use crate::error::{MetaError, Result};

/// Logical block size. Placeholder until benchmarked: smaller blocks cut
/// write amplification, larger ones shrink the page table.
pub const BLOCK_SIZE: u32 = 16 * 1024;
const BLOCK: u64 = BLOCK_SIZE as u64;

#[derive(Debug)]
pub(crate) struct Pages {
    store: Arc<Store>,
    coding: Coding,
    /// Committed block locations and codings; `None` = all zeros.
    blocks: Vec<Option<MetaBlock>>,
    /// Blocks changed since the last flush, always `BLOCK` bytes long.
    dirty: BTreeMap<u64, Vec<u8>>,
    /// Clean blocks the next flush moves below `moving_limit` if there is
    /// room, copying their stored bytes (see [`mark_relocating`](Self::mark_relocating)).
    moving: BTreeSet<u64>,
    moving_limit: u64,
    /// With a small page cache above, the block read last: redb's pages are
    /// smaller than a block, and a walk asks for them one by one.
    recent: Option<(u64, Vec<u8>)>,
    keeps_recent: bool,
    /// Current logical length.
    len: u64,
    /// Committed blocks cut off by a shrink, freed at the next flush.
    dropped: Vec<MirrorRef>,
    /// Where the current page table lives, if it has been written.
    root: Option<MirrorRef>,
    poisoned: bool,
}

impl Pages {
    pub(crate) fn empty(store: Arc<Store>) -> Self {
        Self {
            coding: Coding::for_store(&store),
            store,
            blocks: Vec::new(),
            dirty: BTreeMap::new(),
            moving: BTreeSet::new(),
            moving_limit: 0,
            recent: None,
            keeps_recent: false,
            len: 0,
            dropped: Vec::new(),
            root: None,
            poisoned: false,
        }
    }

    /// Loads the page table at `root` and checks every entry's limits
    /// before any block is read through it (I-META-BOUND); `check` reaches
    /// metadata only through here, so both refuse the same tables.
    pub(crate) fn load(store: Arc<Store>, root: MirrorRef) -> Result<Self> {
        let table = MetaPageTable::decode(&store.read_record(&root)?)?;
        if table.coded && !store.features()?.has_compressed_meta() {
            return Err(MetaError::PageTable(
                "a kind-3 page table on an image without the compressed-meta feature".into(),
            ));
        }
        if table.block_size != BLOCK_SIZE {
            return Err(MetaError::PageTable(format!(
                "block size {} (this build uses {BLOCK_SIZE})",
                table.block_size
            )));
        }
        if table.blocks.len() as u64 != table.logical_len.div_ceil(BLOCK) {
            return Err(MetaError::PageTable(format!(
                "{} blocks for {} bytes",
                table.blocks.len(),
                table.logical_len
            )));
        }
        // A longer extent pointer than a stored block can need is corrupt,
        // and refusing it here keeps a crafted page table from making each
        // page read load and hash far more than a block.
        let coding = Coding::for_store(&store);
        for (idx, b) in table.blocks.iter().enumerate() {
            if let Some(b) = b {
                coding
                    .check(b)
                    .map_err(|e| MetaError::PageTable(format!("block {idx}: {e}")))?;
            }
        }
        Ok(Self {
            store,
            coding,
            blocks: table.blocks,
            dirty: BTreeMap::new(),
            moving: BTreeSet::new(),
            moving_limit: 0,
            recent: None,
            keeps_recent: false,
            len: table.logical_len,
            dropped: Vec::new(),
            root: Some(root),
            poisoned: false,
        })
    }

    /// Keeps the block read last, for a redb that caches little.
    pub(crate) fn keep_recent(mut self) -> Self {
        self.keeps_recent = true;
        self
    }

    /// Location of the page table as of the last flush.
    pub(crate) fn root(&self) -> Option<MirrorRef> {
        self.root
    }

    /// Logical length of redb's file.
    pub(crate) fn len_for_verify(&self) -> u64 {
        self.len
    }

    /// Committed block locations and codings (for verification).
    pub(crate) fn blocks(&self) -> &[Option<MetaBlock>] {
        &self.blocks
    }

    /// Whether a flush failed: the page table is half rewritten, so redb must
    /// not be reopened on it (only `dirty` still holds what redb wrote).
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    pub(crate) fn has_changes(&self) -> bool {
        !self.dirty.is_empty()
            || !self.moving.is_empty()
            || !self.dropped.is_empty()
            || self.blocks.len() as u64 != self.len.div_ceil(BLOCK)
    }

    fn block(&self, idx: u64) -> Result<Vec<u8>> {
        if let Some(d) = self.dirty.get(&idx) {
            return Ok(d.clone());
        }
        match self.blocks.get(idx as usize).copied().flatten() {
            Some(b) => {
                let _span = tracing::trace_span!("meta.block_load").entered();
                self.coding.read(&self.store, idx, &b)
            }
            None => Ok(vec![0; BLOCK_SIZE as usize]),
        }
    }

    fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < out.len() {
            let pos = offset + done as u64;
            let (idx, within) = (pos / BLOCK, (pos % BLOCK) as usize);
            let n = (BLOCK_SIZE as usize - within).min(out.len() - done);
            match self.dirty.get(&idx) {
                Some(d) => out[done..done + n].copy_from_slice(&d[within..within + n]),
                None => {
                    let b = match self.recent.take() {
                        Some((at, b)) if at == idx => b,
                        _ => self.block(idx)?,
                    };
                    out[done..done + n].copy_from_slice(&b[within..within + n]);
                    if self.keeps_recent {
                        self.recent = Some((idx, b));
                    }
                }
            }
            done += n;
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        self.recent = None;
        let mut done = 0;
        while done < data.len() {
            let pos = offset + done as u64;
            let (idx, within) = (pos / BLOCK, (pos % BLOCK) as usize);
            let n = (BLOCK_SIZE as usize - within).min(data.len() - done);
            if !self.dirty.contains_key(&idx) {
                let b = self.block(idx)?;
                self.dirty.insert(idx, b);
            }
            if let Some(b) = self.dirty.get_mut(&idx) {
                b[within..within + n].copy_from_slice(&data[done..done + n]);
            }
            done += n;
        }
        self.len = self.len.max(offset + data.len() as u64);
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> Result<()> {
        self.recent = None;
        if len < self.len {
            let keep = len.div_ceil(BLOCK);
            self.dirty.retain(|&idx, _| idx < keep);
            let cut = (keep as usize).min(self.blocks.len());
            self.dropped
                .extend(self.blocks.drain(cut..).flatten().map(|b| b.mirror));
            // Bytes past the new end must read as zero if the file regrows.
            let within = (len % BLOCK) as usize;
            if within != 0 {
                let idx = len / BLOCK;
                let mut b = self.block(idx)?;
                b[within..].fill(0);
                self.dirty.insert(idx, b);
            }
        }
        self.len = len;
        Ok(())
    }

    /// Marks every clean block with a copy at offset `above` or higher for
    /// relocation: the next [`flush`](Self::flush) copies its stored bytes
    /// (no decoding, no re-encoding) to two new extents that both end at or
    /// below `above`, or leaves the block where it is if the free gaps there
    /// have no room for both (`Store::write_mirrored_below`). So a block
    /// only ever moves down (I-DOWN), whatever the sizes of the copies
    /// competing for the gaps. Blocks changed since the last flush are left
    /// to the flush's normal write. Returns how many blocks it marked.
    pub(crate) fn mark_relocating(&mut self, above: u64) -> usize {
        let high: Vec<u64> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(idx, m)| {
                let m = &m.as_ref()?.mirror;
                m.copies
                    .iter()
                    .any(|c| c.offset >= above)
                    .then_some(idx as u64)
            })
            .filter(|idx| !self.dirty.contains_key(idx))
            .collect();
        self.moving.extend(&high);
        self.moving_limit = above;
        high.len()
    }

    /// Marks changed every block stored raw that would now be stored
    /// compressed, so the next flush rewrites it compressed: an image that
    /// gained `compressed-meta` through an upgrade, or was written at level
    /// `none`, ends fully converted. Nothing on an image without the bit or
    /// at level `none`. Returns how many blocks it marked.
    ///
    /// Encodes each candidate once to decide (the flush encodes it again,
    /// with the same codec: that choice is deterministic), so a block that
    /// doesn't compress is never rewritten: rewriting it would only move it,
    /// possibly up.
    pub(crate) fn mark_recompressing(&mut self) -> Result<usize> {
        let header = self.store.header()?;
        if !header.features.has_compressed_meta() || header.settings.level == Level::None {
            return Ok(0);
        }
        let raw: Vec<u64> = self
            .blocks
            .iter()
            .enumerate()
            // By codec alone: on an encrypted image every block is sealed.
            .filter_map(|(idx, b)| (b.as_ref()?.codec == CodecId::RAW).then_some(idx as u64))
            .filter(|idx| !self.dirty.contains_key(idx))
            .collect();
        let mut marked = 0;
        for idx in raw {
            let page = self.block(idx)?;
            if self.coding.encode(&page, true)?.0 != CodecId::RAW {
                self.dirty.insert(idx, page);
                marked += 1;
            }
        }
        Ok(marked)
    }

    /// Writes dirty blocks and a new page table; returns the table's
    /// location, to be committed as the metadata root. Old copies are freed
    /// (the store defers reuse until the rollback ring lets go of them).
    pub(crate) fn flush(&mut self) -> Result<MirrorRef> {
        if self.poisoned {
            return Err(MetaError::Poisoned);
        }
        let res = self.flush_inner();
        if res.is_err() {
            self.poisoned = true;
        }
        res
    }

    fn flush_inner(&mut self) -> Result<MirrorRef> {
        if let (Some(root), false) = (self.root, self.has_changes()) {
            return Ok(root);
        }
        // Read at every flush: `chonkfs upgrade` may have set the bit since
        // the load. Without it, write exactly what 0.2.0 writes.
        let header = self.store.header()?;
        let coded = header.features.has_compressed_meta();
        let compress = coded && header.settings.level != Level::None;
        for old in std::mem::take(&mut self.dropped) {
            self.store.free_mirrored(&old)?;
        }
        self.blocks.resize(self.len.div_ceil(BLOCK) as usize, None);
        self.relocate()?;
        // `dirty` is emptied only once the table is written: after a failed
        // flush redb still reads these pages (a read-only volume keeps
        // serving, and redb's close commits), and their slots are gone or old.
        for (&idx, data) in &self.dirty {
            let slot = &mut self.blocks[idx as usize];
            if let Some(old) = slot.take() {
                self.store.free_mirrored(&old.mirror)?;
            }
            // All-zero blocks are stored as holes.
            if data.iter().any(|&b| b != 0) {
                let (codec, transform, stored) = self.coding.encode(data, compress)?;
                *slot = Some(MetaBlock {
                    codec,
                    transform,
                    mirror: self.store.write_mirrored(&stored)?,
                });
            }
        }
        let table = MetaPageTable {
            logical_len: self.len,
            block_size: BLOCK_SIZE,
            coded,
            blocks: self.blocks.clone(),
        };
        let encoded = table.encode()?;
        if let Some(old) = self.root.take() {
            self.store.free_mirrored(&old)?;
        }
        let root = self.store.write_record(&encoded)?;
        self.root = Some(root);
        self.dirty.clear();
        Ok(root)
    }
}

impl Pages {
    /// The relocation half of a flush: moves each block marked by
    /// [`mark_relocating`](Self::mark_relocating) below the limit, highest
    /// first (those pin the end of the image), before the changed blocks
    /// take any gap.
    fn relocate(&mut self) -> Result<()> {
        let limit = self.moving_limit;
        let mut order: Vec<(u64, u64, MetaBlock)> = std::mem::take(&mut self.moving)
            .into_iter()
            // Changed since it was marked (content wins), or cut off by a
            // shrink: not a relocation any more.
            .filter(|idx| !self.dirty.contains_key(idx))
            .filter_map(|idx| {
                let b = self.blocks.get(idx as usize).copied().flatten()?;
                let top = b.mirror.copies.iter().map(|c| c.offset).max()?;
                Some((top, idx, b))
            })
            .collect();
        order.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut moved = 0usize;
        for (_, idx, old) in order {
            let stored = self.coding.read_stored(&self.store, idx, &old)?;
            if let Some(mirror) = self.store.write_mirrored_below(&stored, limit)? {
                self.store.free_mirrored(&old.mirror)?;
                if let Some(slot) = self.blocks.get_mut(idx as usize) {
                    *slot = Some(MetaBlock { mirror, ..old });
                }
                moved += 1;
            }
        }
        tracing::debug!(moved, limit, "metadata blocks relocated");
        Ok(())
    }
}

/// Hooks for fuzzing and tests of the metadata loader (feature `testing`).
#[cfg(feature = "testing")]
impl Pages {
    /// Writes `logical` as redb's whole file into fresh pages of `store`,
    /// flushes them and commits the page table as the image's metadata root.
    pub(crate) fn seal(store: Arc<Store>, logical: &[u8]) -> Result<MirrorRef> {
        let mut pages = Self::empty(store.clone());
        pages.set_len(logical.len() as u64)?;
        pages.write(0, logical)?;
        let root = pages.flush()?;
        store.commit(Some(root))?;
        Ok(root)
    }

    /// Redb's whole file, read through the page reader (dirty blocks and
    /// holes included).
    pub(crate) fn logical_bytes(&mut self) -> Result<Vec<u8>> {
        let len = usize::try_from(self.len)
            .map_err(|_| MetaError::PageTable(format!("logical length {}", self.len)))?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| MetaError::PageTable(format!("cannot hold {len} logical bytes")))?;
        out.resize(len, 0);
        self.read(0, &mut out)?;
        Ok(out)
    }

    /// Every committed block as (codec id, transform id, stored bytes), holes
    /// skipped, read with the limits checked first as a page read does.
    pub(crate) fn coded_blocks(&self) -> Result<Vec<(u16, u16, Vec<u8>)>> {
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(idx, b)| Some((idx as u64, b.as_ref()?)))
            .map(|(idx, b)| {
                let stored = self.coding.read_stored(&self.store, idx, b)?;
                Ok((b.codec.0, b.transform.0, stored))
            })
            .collect()
    }
}

/// The [`redb::StorageBackend`] handed to redb; shares [`Pages`] with
/// [`crate::Meta`], which flushes them.
#[derive(Debug, Clone)]
pub(crate) struct Backend {
    pages: Arc<Mutex<Pages>>,
}

impl Backend {
    pub(crate) fn new(pages: Pages) -> Self {
        Self {
            pages: Arc::new(Mutex::new(pages)),
        }
    }

    pub(crate) fn pages(&self) -> Result<MutexGuard<'_, Pages>> {
        self.pages.lock().map_err(|_| MetaError::Poisoned)
    }

    fn with<T>(&self, f: impl FnOnce(&mut Pages) -> Result<T>) -> io::Result<T> {
        let mut p = self.pages().map_err(io::Error::other)?;
        f(&mut p).map_err(io::Error::other)
    }
}

impl redb::StorageBackend for Backend {
    fn len(&self) -> io::Result<u64> {
        self.with(|p| Ok(p.len))
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let _span = tracing::trace_span!("redb.backend_read").entered();
        self.with(|p| {
            if offset + out.len() as u64 > p.len {
                return Err(MetaError::PageTable(format!(
                    "read {}+{} past logical end {}",
                    offset,
                    out.len(),
                    p.len
                )));
            }
            p.read(offset, out)
        })
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.with(|p| p.set_len(len))
    }

    fn sync_data(&self) -> io::Result<()> {
        // Durability is the store commit's job; see the module docs.
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let _span = tracing::trace_span!("redb.backend_write").entered();
        self.with(|p| p.write(offset, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_format::{FeatureSet, INCOMPAT_COMPRESSED_META};
    use chonkfs_store::testing::SimDisk;
    use chonkfs_store::{CreateOptions, OpenOptions};
    use proptest::prelude::*;

    fn store() -> Arc<Store> {
        Arc::new(Store::create(SimDisk::new(), CreateOptions::default()).unwrap())
    }

    #[test]
    fn regrown_tail_reads_zero() {
        let mut p = Pages::empty(store());
        p.write(0, &[0xaa; 100]).unwrap();
        p.set_len(10).unwrap();
        p.set_len(100).unwrap();
        let mut out = [1u8; 100];
        p.read(0, &mut out).unwrap();
        assert_eq!(&out[..10], &[0xaa; 10]);
        assert!(out[10..].iter().all(|&b| b == 0));
    }

    #[test]
    fn zero_blocks_become_holes() {
        let mut p = Pages::empty(store());
        p.write(BLOCK, &[0; 10]).unwrap();
        p.write(0, &[1; 10]).unwrap();
        p.flush().unwrap();
        assert!(p.blocks[0].is_some());
        assert!(p.blocks[1].is_none());
    }

    /// F11 (M2 review): a failed flush keeps every dirty page, so redb, which
    /// reads them after the failure, still sees what it wrote; the next flush
    /// is refused and writes nothing. Debug-build guard for `flush_inner`
    /// emptying `dirty` only once the table is written: with `mem::take` up
    /// front the unwritten page reads back as zeros.
    #[test]
    fn a_failed_flush_keeps_its_pages_and_a_second_flush_is_refused() {
        let disk = SimDisk::new();
        let s = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
        let mut p = Pages::empty(s);
        let pages: Vec<Vec<u8>> = (1..=3u8).map(|n| vec![n; BLOCK_SIZE as usize]).collect();
        for (idx, page) in pages.iter().enumerate() {
            p.write(idx as u64 * BLOCK, page).unwrap();
        }
        // One page's copies get written, a later write fails.
        disk.fail_write(2, io::ErrorKind::StorageFull);
        assert!(p.flush().is_err());
        assert!(p.is_poisoned());
        for (idx, page) in pages.iter().enumerate() {
            let mut out = vec![0; BLOCK_SIZE as usize];
            p.read(idx as u64 * BLOCK, &mut out).unwrap();
            assert!(out == *page, "block {idx}: {}", out[0]);
        }
        let image = disk.image();
        assert!(matches!(p.flush(), Err(MetaError::Poisoned)));
        assert!(disk.image() == image, "a refused flush wrote");
    }

    /// S1 (class review): a page table whose page pointer claims more than a
    /// block is refused at load, before any page is read through it.
    #[test]
    fn a_page_extent_longer_than_a_block_is_refused() {
        let store = store();
        let mut p = Pages::empty(store.clone());
        p.write(0, &[1; 10]).unwrap();
        p.flush().unwrap();
        let mut table = MetaPageTable {
            logical_len: p.len,
            block_size: BLOCK_SIZE,
            coded: false,
            blocks: p.blocks.clone(),
        };
        assert!(
            Pages::load(
                store.clone(),
                store.write_mirrored(&table.encode().unwrap()).unwrap()
            )
            .is_ok()
        );
        if let Some(b) = table.blocks[0].as_mut() {
            b.mirror.copies[1].len = BLOCK_SIZE + 1;
        }
        let root = store.write_mirrored(&table.encode().unwrap()).unwrap();
        assert!(matches!(
            Pages::load(store, root),
            Err(MetaError::PageTable(msg)) if msg.contains("page extent")
        ));
    }

    /// The page table record a flush wrote, raw.
    fn table_bytes(p: &Pages) -> Vec<u8> {
        p.store.read_mirrored(&p.root.unwrap()).unwrap()
    }

    fn compressible() -> Vec<u8> {
        (0..BLOCK_SIZE).map(|i| (i % 7) as u8).collect()
    }

    /// Without the feature: kind 2 and raw, full-block copies, as 0.2.0.
    #[test]
    fn without_the_feature_blocks_stay_raw_in_a_kind_2_table() {
        let mut p = Pages::empty(store());
        p.write(0, &compressible()).unwrap();
        p.flush().unwrap();
        assert_eq!(&table_bytes(&p)[..2], &2u16.to_le_bytes());
        let b = p.blocks[0].unwrap();
        assert!(b.is_raw());
        assert!(b.mirror.copies.iter().all(|c| c.len == BLOCK_SIZE));
    }

    /// With it: kind 3, compressed where that saves a 4 KiB block, raw
    /// where it doesn't, and both read back.
    #[test]
    fn with_the_feature_blocks_compress_in_a_kind_3_table() {
        let mut p = Pages::empty(coded_store(SimDisk::new()));
        // Hash output: incompressible.
        let noise: Vec<u8> = (0..BLOCK / 32)
            .flat_map(|i| chonkfs_format::Checksum::of(&i.to_le_bytes()).0)
            .collect();
        p.write(0, &compressible()).unwrap();
        p.write(BLOCK, &noise).unwrap();
        p.flush().unwrap();
        assert_eq!(&table_bytes(&p)[..2], &3u16.to_le_bytes());
        let (z, raw) = (p.blocks[0].unwrap(), p.blocks[1].unwrap());
        assert_eq!(z.codec, chonkfs_format::CodecId::ZSTD);
        assert!(z.mirror.copies.iter().all(|c| c.len < 4096));
        assert!(raw.is_raw() && raw.mirror.copies[0].len == BLOCK_SIZE);
        let mut out = vec![0; 2 * BLOCK as usize];
        p.read(0, &mut out).unwrap();
        assert_eq!(out[..BLOCK as usize], compressible()[..]);
        assert_eq!(out[BLOCK as usize..], noise[..]);
    }

    /// On an encrypted image the table is stored sealed and loads back, and a
    /// table in the clear is refused.
    #[test]
    fn an_encrypted_image_has_a_sealed_page_table() {
        use chonkfs_crypt::{Label, NewKeys, SlotKind, Unlock};
        let mut keys = NewKeys::generate().unwrap();
        keys.add(
            Unlock::from_secret(SlotKind::KEY_FILE, &[1; 32]).unwrap(),
            Label::new("key", 0).unwrap(),
        );
        let opts = CreateOptions {
            features: chonkfs_format::CREATE_FEATURES,
            ..CreateOptions::default()
        };
        let store = Arc::new(Store::create_encrypted(SimDisk::new(), opts, keys).unwrap());
        let mut p = Pages::empty(store.clone());
        p.write(0, &compressible()).unwrap();
        let root = p.flush().unwrap();
        assert_eq!(&table_bytes(&p)[..2], &4u16.to_le_bytes());
        let table = store.read_record(&root).unwrap();
        assert_eq!(&table[..2], &3u16.to_le_bytes());
        let mut out = vec![0; BLOCK as usize];
        Pages::load(store.clone(), root)
            .unwrap()
            .read(0, &mut out)
            .unwrap();
        assert_eq!(out, compressible());

        let clear = store.write_mirrored(&table).unwrap();
        assert!(matches!(
            Pages::load(store, clear),
            Err(MetaError::Store(chonkfs_store::StoreError::Format(_)))
        ));
    }

    /// Level `none` keeps blocks raw, still in a kind-3 table.
    #[test]
    fn level_none_stores_raw_blocks() {
        let opts = CreateOptions {
            features: FeatureSet {
                incompat: INCOMPAT_COMPRESSED_META,
                ..FeatureSet::default()
            },
            settings: chonkfs_format::Settings {
                level: Level::None,
                ..chonkfs_format::Settings::default()
            },
            ..CreateOptions::default()
        };
        let mut p = Pages::empty(Arc::new(Store::create(SimDisk::new(), opts).unwrap()));
        p.write(0, &compressible()).unwrap();
        p.flush().unwrap();
        assert_eq!(&table_bytes(&p)[..2], &3u16.to_le_bytes());
        assert!(p.blocks[0].unwrap().is_raw());
    }

    fn coded_store(disk: Arc<SimDisk>) -> Arc<Store> {
        let opts = CreateOptions {
            features: FeatureSet {
                incompat: INCOMPAT_COMPRESSED_META,
                ..FeatureSet::default()
            },
            ..CreateOptions::default()
        };
        Arc::new(Store::create(disk, opts).unwrap())
    }

    /// The paged space behaves like a plain byte vector, before and after
    /// flushes and a reload through a committed store. `squash` makes the
    /// data compressible (2-bit symbols), so a coded image stores blocks
    /// compressed.
    fn behaves_like_a_vec(
        s: Arc<Store>,
        disk: Arc<SimDisk>,
        ops: Vec<(u64, Vec<u8>, u8)>,
        squash: bool,
    ) -> std::result::Result<(), TestCaseError> {
        let mut p = Pages::empty(s.clone());
        let mut model: Vec<u8> = Vec::new();
        for (off, mut data, action) in ops {
            if squash {
                data.iter_mut().for_each(|b| *b %= 4);
            }
            match action % 4 {
                0 => {
                    p.set_len(off).unwrap();
                    model.resize(off as usize, 0);
                }
                1 => {
                    let root = p.flush().unwrap();
                    s.commit(Some(root)).unwrap();
                }
                _ => {
                    p.write(off, &data).unwrap();
                    let end = off as usize + data.len();
                    if model.len() < end {
                        model.resize(end, 0);
                    }
                    model[off as usize..end].copy_from_slice(&data);
                }
            }
            let mut out = vec![0; model.len()];
            p.read(0, &mut out).unwrap();
            prop_assert_eq!(p.len, model.len() as u64);
            prop_assert!(out == model);
        }
        let root = p.flush().unwrap();
        s.commit(Some(root)).unwrap();
        drop(p);
        let s = Arc::try_unwrap(s).unwrap();
        s.close().unwrap();
        let (s, _) = Store::open(disk, OpenOptions::default()).unwrap();
        let s = Arc::new(s);
        let root = s.meta_root().unwrap().unwrap();
        let mut p = Pages::load(s, root).unwrap();
        let mut out = vec![0; model.len()];
        p.read(0, &mut out).unwrap();
        prop_assert!(out == model);
        Ok(())
    }

    fn ops() -> impl Strategy<Value = Vec<(u64, Vec<u8>, u8)>> {
        proptest::collection::vec(
            (
                0u64..3 * BLOCK,
                proptest::collection::vec(any::<u8>(), 0..2 * BLOCK as usize),
                any::<u8>(),
            ),
            1..20,
        )
    }

    proptest! {
        /// Raw blocks, kind-2 table: the 0.2.0 format.
        #[test]
        fn behaves_like_a_vec_raw(ops in ops(), squash in any::<bool>()) {
            let disk = SimDisk::new();
            let s = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
            behaves_like_a_vec(s, disk, ops, squash)?;
        }

        /// `compressed-meta`: compressed blocks where they shrink, kind 3.
        #[test]
        fn behaves_like_a_vec_compressed(ops in ops(), squash in any::<bool>()) {
            let disk = SimDisk::new();
            behaves_like_a_vec(coded_store(disk.clone()), disk, ops, squash)?;
        }
    }
}
