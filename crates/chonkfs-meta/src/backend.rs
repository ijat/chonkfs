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
//! `sync_data` is a no-op: durability comes from the store commit. A flush
//! is therefore only meaningful between redb transactions (see
//! [`crate::Meta::commit`]).

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use chonkfs_format::{MetaPageTable, MirrorRef};
use chonkfs_store::Store;

use crate::error::{MetaError, Result};

/// Logical block size. Placeholder until benchmarked: smaller blocks cut
/// write amplification, larger ones shrink the page table.
pub const BLOCK_SIZE: u32 = 16 * 1024;
const BLOCK: u64 = BLOCK_SIZE as u64;

#[derive(Debug)]
pub(crate) struct Pages {
    store: Arc<Store>,
    /// Committed block locations; `None` = all zeros.
    blocks: Vec<Option<MirrorRef>>,
    /// Blocks changed since the last flush, always `BLOCK` bytes long.
    dirty: BTreeMap<u64, Vec<u8>>,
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
            store,
            blocks: Vec::new(),
            dirty: BTreeMap::new(),
            len: 0,
            dropped: Vec::new(),
            root: None,
            poisoned: false,
        }
    }

    pub(crate) fn load(store: Arc<Store>, root: MirrorRef) -> Result<Self> {
        let table = MetaPageTable::decode(&store.read_mirrored(&root)?)?;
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
        // Every page is written as exactly one block. A longer extent pointer
        // is corrupt, and refusing it here keeps a crafted page table from
        // making each page read load and hash far more than a block.
        if let Some(e) = table
            .blocks
            .iter()
            .flatten()
            .flat_map(|m| m.copies.iter())
            .find(|e| e.len > BLOCK_SIZE)
        {
            return Err(MetaError::PageTable(format!(
                "a page extent of {} bytes (blocks are {BLOCK_SIZE})",
                e.len
            )));
        }
        Ok(Self {
            store,
            blocks: table.blocks,
            dirty: BTreeMap::new(),
            len: table.logical_len,
            dropped: Vec::new(),
            root: Some(root),
            poisoned: false,
        })
    }

    /// Location of the page table as of the last flush.
    pub(crate) fn root(&self) -> Option<MirrorRef> {
        self.root
    }

    /// Logical length (for verification).
    pub(crate) fn len_for_verify(&self) -> u64 {
        self.len
    }

    /// Committed block locations (for verification).
    pub(crate) fn blocks(&self) -> &[Option<MirrorRef>] {
        &self.blocks
    }

    pub(crate) fn has_changes(&self) -> bool {
        !self.dirty.is_empty()
            || !self.dropped.is_empty()
            || self.blocks.len() as u64 != self.len.div_ceil(BLOCK)
    }

    fn block(&self, idx: u64) -> Result<Vec<u8>> {
        if let Some(d) = self.dirty.get(&idx) {
            return Ok(d.clone());
        }
        match self.blocks.get(idx as usize).copied().flatten() {
            Some(m) => {
                let _span = tracing::trace_span!("meta.block_load").entered();
                let mut data = self.store.read_mirrored(&m)?;
                data.resize(BLOCK_SIZE as usize, 0);
                Ok(data)
            }
            None => Ok(vec![0; BLOCK_SIZE as usize]),
        }
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < out.len() {
            let pos = offset + done as u64;
            let (idx, within) = (pos / BLOCK, (pos % BLOCK) as usize);
            let n = (BLOCK_SIZE as usize - within).min(out.len() - done);
            match self.dirty.get(&idx) {
                Some(d) => out[done..done + n].copy_from_slice(&d[within..within + n]),
                None => {
                    let b = self.block(idx)?;
                    out[done..done + n].copy_from_slice(&b[within..within + n]);
                }
            }
            done += n;
        }
        Ok(())
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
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
        if len < self.len {
            let keep = len.div_ceil(BLOCK);
            self.dirty.retain(|&idx, _| idx < keep);
            let cut = (keep as usize).min(self.blocks.len());
            self.dropped.extend(self.blocks.drain(cut..).flatten());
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

    /// Marks dirty every block with a copy at offset `above` or higher, so the
    /// next [`flush`](Self::flush) rewrites it through the allocator (first fit,
    /// which prefers gaps near the front). Returns how many blocks it marked.
    pub(crate) fn mark_relocating(&mut self, above: u64) -> Result<usize> {
        let high: Vec<usize> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(idx, m)| {
                let m = m.as_ref()?;
                m.copies.iter().any(|c| c.offset >= above).then_some(idx)
            })
            .filter(|idx| !self.dirty.contains_key(&(*idx as u64)))
            .collect();
        for &idx in &high {
            let data = self.block(idx as u64)?;
            self.dirty.insert(idx as u64, data);
        }
        Ok(high.len())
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
        for old in std::mem::take(&mut self.dropped) {
            self.store.free_mirrored(&old)?;
        }
        self.blocks.resize(self.len.div_ceil(BLOCK) as usize, None);
        for (idx, data) in std::mem::take(&mut self.dirty) {
            let slot = &mut self.blocks[idx as usize];
            if let Some(old) = slot.take() {
                self.store.free_mirrored(&old)?;
            }
            // All-zero blocks are stored as holes.
            if data.iter().any(|&b| b != 0) {
                *slot = Some(self.store.write_mirrored(&data)?);
            }
        }
        let table = MetaPageTable {
            logical_len: self.len,
            block_size: BLOCK_SIZE,
            blocks: self.blocks.clone(),
        };
        if let Some(old) = self.root.take() {
            self.store.free_mirrored(&old)?;
        }
        let root = self.store.write_mirrored(&table.encode())?;
        self.root = Some(root);
        Ok(root)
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
            blocks: p.blocks.clone(),
        };
        assert!(
            Pages::load(
                store.clone(),
                store.write_mirrored(&table.encode()).unwrap()
            )
            .is_ok()
        );
        if let Some(m) = table.blocks[0].as_mut() {
            m.copies[1].len = BLOCK_SIZE + 1;
        }
        let root = store.write_mirrored(&table.encode()).unwrap();
        assert!(matches!(
            Pages::load(store, root),
            Err(MetaError::PageTable(msg)) if msg.contains("page extent")
        ));
    }

    proptest! {
        /// The paged space behaves like a plain byte vector, before and
        /// after flushes and a reload through a committed store.
        #[test]
        fn behaves_like_a_vec(ops in proptest::collection::vec(
            (0u64..3 * BLOCK, proptest::collection::vec(any::<u8>(), 0..2 * BLOCK as usize), any::<u8>()),
            1..20,
        )) {
            let disk = SimDisk::new();
            let s = Arc::new(Store::create(disk.clone(), CreateOptions::default()).unwrap());
            let mut p = Pages::empty(s.clone());
            let mut model: Vec<u8> = Vec::new();
            for (off, data, action) in ops {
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
            let p = Pages::load(s, root).unwrap();
            let mut out = vec![0; model.len()];
            p.read(0, &mut out).unwrap();
            prop_assert!(out == model);
        }
    }
}
