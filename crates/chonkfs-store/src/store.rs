//! The container: header copies, extents and crash-safe commits.
//!
//! Commit protocol (DESIGN.md §4.1, FORMAT.md → Commit):
//! 1. New extents go to free gaps or the end; nothing live is overwritten.
//! 2. The allocator state is appended, then the tail header copy.
//! 3. `F_FULLFSYNC`.
//! 4. The header goes to the slot the previous commit didn't use.
//! 5. `F_FULLFSYNC`.
//!
//! A power cut before step 5 completes leaves the previous header intact and
//! everything it references untouched, so opening finds the last commit.

use std::sync::{Mutex, MutexGuard};

use chonkfs_format::{
    Access, AllocState, BLOCK_SIZE, Checksum, DATA_START, ExtentRef, FeatureSet, HEADER_SIZE,
    Header, HeaderSlot, KNOWN_FEATURES, MirrorRef, ROOT_RING_LEN, RootSet, Settings, VolumeState,
};
use tracing::{debug, warn};

use crate::alloc::{Allocator, SLICE_ID, blocks_for};
use crate::backing::{Backing, HostSpace};
use crate::error::{Result, StoreError};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Options for [`Store::create`].
#[derive(Debug, Clone, Default)]
pub struct CreateOptions {
    /// Volume settings recorded in the header.
    pub settings: Settings,
    /// Fixed image UUID (tests, fixtures); random when `None`.
    pub image_uuid: Option<[u8; 16]>,
}

/// Options for [`Store::open`].
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenOptions {
    /// Open for writing; marks the image open until [`Store::close`].
    pub writable: bool,
    /// Open the root this many commits back in the ring (0 = latest).
    /// Writable rollback discards the newer roots.
    pub rollback: usize,
}

/// What [`Store::open`] found, for `check` and mount diagnostics.
#[derive(Debug, Clone)]
pub struct OpenReport {
    /// The copy the image was opened from.
    pub slot: HeaderSlot,
    /// Header copies that failed to decode, with the reason.
    pub bad_slots: Vec<(HeaderSlot, String)>,
    /// Whether the last writer closed the image cleanly.
    pub was_clean: bool,
}

/// An open image.
#[derive(Debug)]
pub struct Store {
    backing: Box<dyn Backing>,
    writable: bool,
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// The newest header on disk (or about to be, during a commit).
    header: Header,
    alloc: Allocator,
    /// Set when a commit failed halfway; see [`StoreError::Poisoned`].
    poisoned: bool,
    /// Mirrored reads that had to fall back to the second copy.
    degraded_reads: u64,
}

fn slot_offset(slot: HeaderSlot) -> u64 {
    match slot {
        HeaderSlot::A => 0,
        HeaderSlot::B => HEADER_SIZE as u64,
        // The tail lives at `data_end`; callers pass that explicitly.
        HeaderSlot::Tail => u64::MAX,
    }
}

impl Store {
    /// Initialises an empty backing as a new image and returns it open for
    /// writing.
    pub fn create(backing: impl Backing + 'static, opts: CreateOptions) -> Result<Self> {
        if !backing.is_empty()? {
            return Err(StoreError::NotEmpty);
        }
        // Slots A and B start zeroed (invalid) until commits fill them.
        backing.set_len(DATA_START)?;
        let image_uuid = opts
            .image_uuid
            .unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes());
        let header = Header {
            slot: HeaderSlot::A,
            state: VolumeState::Open,
            features: FeatureSet::default(),
            image_uuid,
            sequence: 0,
            roots: Vec::new(),
            settings: opts.settings,
            creator_version: VERSION.to_owned(),
            writer_version: VERSION.to_owned(),
            unknown_records: Vec::new(),
        };
        let store = Self {
            backing: Box::new(backing),
            writable: true,
            inner: Mutex::new(Inner {
                header,
                alloc: Allocator::empty(),
                poisoned: false,
                degraded_reads: 0,
            }),
        };
        store.commit(None)?;
        Ok(store)
    }

    /// Opens an image at its newest valid header (or an older root with
    /// `opts.rollback`).
    pub fn open(backing: impl Backing + 'static, opts: OpenOptions) -> Result<(Self, OpenReport)> {
        let len = backing.len()?;
        let mut bad_slots = Vec::new();
        let mut found: Option<Header> = None;
        let mut candidates = vec![(HeaderSlot::A, 0), (HeaderSlot::B, HEADER_SIZE as u64)];
        // The tail copy is the last resort, only tried when A and B are both bad.
        let tail_at = len.checked_sub(HEADER_SIZE as u64);
        for pass in 0..2 {
            if pass == 1 {
                match (found.is_some(), tail_at) {
                    (false, Some(at)) if at >= DATA_START => {
                        candidates = vec![(HeaderSlot::Tail, at)]
                    }
                    _ => break,
                }
            }
            for &(slot, at) in &candidates {
                match read_header(&backing, at, len) {
                    Ok(h) if found.as_ref().is_none_or(|f| h.sequence > f.sequence) => {
                        found = Some(h)
                    }
                    Ok(_) => {}
                    Err(e) => bad_slots.push((slot, e.to_string())),
                }
            }
        }
        let header = found.ok_or(StoreError::NoValidHeader)?;
        for (slot, why) in &bad_slots {
            debug!(?slot, why, "header copy unusable");
        }

        match header.features.access(&KNOWN_FEATURES) {
            Access::ReadWrite => {}
            Access::ReadOnly { unknown_ro_compat } if opts.writable => {
                return Err(StoreError::ReadOnlyFeatures {
                    unknown: unknown_ro_compat,
                });
            }
            Access::ReadOnly { .. } => {}
            Access::Refuse { unknown_incompat } => {
                return Err(StoreError::UnsupportedFeatures {
                    unknown: unknown_incompat,
                });
            }
        }

        let available = header.roots.len();
        let mut header = header;
        if opts.rollback >= available {
            return Err(StoreError::NoSuchRoot {
                requested: opts.rollback,
                available,
            });
        }
        header.roots.drain(..opts.rollback);
        let root = header.roots[0];
        if root.data_end > len {
            return Err(StoreError::Truncated {
                expected: root.data_end,
                actual: len,
            });
        }

        let report = OpenReport {
            slot: header.slot,
            bad_slots,
            was_clean: header.state == VolumeState::Clean,
        };
        let store = Self {
            backing: Box::new(backing),
            writable: opts.writable,
            inner: Mutex::new(Inner {
                header,
                alloc: Allocator::empty(),
                poisoned: false,
                degraded_reads: 0,
            }),
        };
        let state = AllocState::decode(&store.read_mirrored(&root.alloc)?)?;
        let mut alloc = Allocator::from_state(&state, root.data_end)?;
        {
            let mut g = store.lock()?;
            let oldest = g.header.roots.last().map_or(root.seq, |r| r.seq);
            alloc.release(oldest)?;
            g.alloc = alloc;
            if store.writable {
                store.write_header_only(&mut g, VolumeState::Open)?;
            }
        }
        Ok((store, report))
    }

    /// Marks the image cleanly closed. Dropping a writable store without
    /// closing leaves it marked open, exactly like a crash would.
    pub fn close(self) -> Result<()> {
        if self.writable {
            let mut g = self.lock()?;
            self.write_header_only(&mut g, VolumeState::Clean)?;
        }
        Ok(())
    }

    /// Whether writes are allowed.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// A copy of the newest header.
    pub fn header(&self) -> Result<Header> {
        Ok(self.lock()?.header.clone())
    }

    /// The metadata root of the newest commit.
    pub fn meta_root(&self) -> Result<Option<MirrorRef>> {
        Ok(self.lock()?.header.current_root().and_then(|r| r.meta))
    }

    /// The allocator state as it would be committed now.
    pub fn alloc_state(&self) -> Result<AllocState> {
        Ok(self.lock()?.alloc.to_state())
    }

    /// End of the extent area.
    pub fn data_end(&self) -> Result<u64> {
        Ok(self.lock()?.alloc.data_end())
    }

    /// Free space on the host volume, if the backing has one (see
    /// [`HostSpace`]). Compare with the bytes a write needs before starting it.
    pub fn host_space(&self) -> Result<Option<HostSpace>> {
        Ok(self.backing.host_space()?)
    }

    /// Bytes in reusable gaps.
    pub fn free_bytes(&self) -> Result<u64> {
        Ok(self.lock()?.alloc.free_bytes())
    }

    /// Mirrored reads served from the second copy since opening; non-zero
    /// means `scrub` has something to repair.
    pub fn degraded_reads(&self) -> Result<u64> {
        Ok(self.lock()?.degraded_reads)
    }

    /// Decodes all three header copies for `check`: slots A and B, and the
    /// tail copy belonging to the newest root (also when opened with
    /// rollback). Each entry is the copy's sequence number or why it is
    /// unusable.
    pub fn header_copies(&self) -> Result<Vec<(HeaderSlot, std::result::Result<u64, String>)>> {
        let len = self.backing.len()?;
        let start: Vec<_> = [HeaderSlot::A, HeaderSlot::B]
            .into_iter()
            .map(|slot| (slot, read_header(&*self.backing, slot_offset(slot), len)))
            .collect();
        let newest_end = start
            .iter()
            .filter_map(|(_, h)| h.as_ref().ok())
            .max_by_key(|h| h.sequence)
            .and_then(|h| h.current_root().map(|r| r.data_end));
        let tail = match newest_end {
            Some(at) => read_header(&*self.backing, at, len),
            None => Err(StoreError::NoValidHeader),
        };
        Ok(start
            .into_iter()
            .chain([(HeaderSlot::Tail, tail)])
            .map(|(slot, h)| (slot, h.map(|h| h.sequence).map_err(|e| e.to_string())))
            .collect())
    }

    /// Reads and verifies one extent.
    pub fn read_extent(&self, r: &ExtentRef) -> Result<Vec<u8>> {
        let _span = tracing::trace_span!("store.read_extent").entered();
        let corrupt = |problem| StoreError::CorruptExtent {
            slice_id: r.slice_id,
            offset: r.offset,
            len: r.len,
            problem,
        };
        if r.slice_id != SLICE_ID {
            return Err(corrupt("unknown slice"));
        }
        if r.offset < DATA_START || !r.offset.is_multiple_of(BLOCK_SIZE) {
            return Err(corrupt("misaligned or inside the header area"));
        }
        // Before allocating: an extent pointer is untrusted, and one claiming
        // up to 4 GiB must not cost more than the image actually holds.
        let image_end = self.backing.len()?;
        if r.offset
            .checked_add(u64::from(r.len))
            .is_none_or(|end| end > image_end)
        {
            return Err(corrupt("beyond the end of the image"));
        }
        let mut buf = vec![0; r.len as usize];
        self.backing.read_at(r.offset, &mut buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                corrupt("beyond the end of the image")
            } else {
                e.into()
            }
        })?;
        if Checksum::of(&buf) != r.checksum {
            return Err(corrupt("checksum mismatch"));
        }
        Ok(buf)
    }

    /// Reads a mirrored structure, falling back to the second copy.
    pub fn read_mirrored(&self, m: &MirrorRef) -> Result<Vec<u8>> {
        let [a, b] = &m.copies;
        match self.read_extent(a) {
            Ok(data) => Ok(data),
            Err(first) => {
                warn!(error = %first, "first metadata copy unreadable, trying the mirror");
                let data = self.read_extent(b).map_err(|_| StoreError::MirrorLost {
                    offset_a: a.offset,
                    offset_b: b.offset,
                })?;
                self.lock()?.degraded_reads += 1;
                Ok(data)
            }
        }
    }

    /// Writes `data` to a new extent. It becomes durable with the next
    /// [`commit`](Self::commit) and is lost if the image closes without one.
    ///
    /// If the write fails the space goes straight back to the allocator: no
    /// root references it, so it needs no deferral and must not leak.
    pub fn write_extent(&self, data: &[u8]) -> Result<ExtentRef> {
        let _span = tracing::trace_span!("store.write_extent").entered();
        let len = extent_len(data)?;
        let offset = {
            let mut g = self.lock_writable()?;
            g.alloc.alloc(len)
        };
        self.write_at_padded(offset, data)
            .inspect_err(|_| self.give_back(offset, len))
    }

    /// Writes two copies of `data` in separate extents. If the second copy
    /// fails, the first is released again.
    pub fn write_mirrored(&self, data: &[u8]) -> Result<MirrorRef> {
        let a = self.write_extent(data)?;
        let b = self
            .write_extent(data)
            .inspect_err(|_| self.give_back(a.offset, u64::from(a.len)))?;
        Ok(MirrorRef { copies: [a, b] })
    }

    /// Returns a range that was allocated for a write that failed.
    ///
    /// Best effort: a poisoned store is finished anyway, and a failure to
    /// return the range (allocator corruption) is logged, not raised over the
    /// error that got us here.
    fn give_back(&self, offset: u64, len: u64) {
        match self.lock() {
            Ok(mut g) => {
                if let Err(e) = g.alloc.unalloc(offset, len) {
                    warn!(error = %e, offset, len, "couldn't return the range of a failed write");
                }
            }
            Err(e) => debug!(error = %e, "store poisoned, not returning a failed write's range"),
        }
    }

    /// Releases an extent. Its space is reused only after every root that
    /// may still reference it has left the rollback ring.
    pub fn free(&self, r: &ExtentRef) -> Result<()> {
        let mut g = self.lock_writable()?;
        let freed_in = g.header.sequence + 1;
        g.alloc.free(r.offset, u64::from(r.len), freed_in)
    }

    /// Releases both copies of a mirrored structure.
    pub fn free_mirrored(&self, m: &MirrorRef) -> Result<()> {
        m.copies.iter().try_for_each(|c| self.free(c))
    }

    /// Makes everything written so far durable and `meta` the new metadata
    /// root. Returns the commit's sequence number.
    pub fn commit(&self, meta: Option<MirrorRef>) -> Result<u64> {
        let _span = tracing::trace_span!("store.commit").entered();
        let mut g = self.lock_writable()?;
        let res = self.commit_locked(&mut g, meta);
        if res.is_err() {
            g.poisoned = true;
        }
        res
    }

    fn commit_locked(&self, g: &mut Inner, meta: Option<MirrorRef>) -> Result<u64> {
        let seq = g.header.sequence + 1;
        if let Some(old) = g.header.current_root().map(|r| r.alloc) {
            for c in &old.copies {
                g.alloc.free(c.offset, u64::from(c.len), seq)?;
            }
        }
        g.alloc.trim_tail();

        // The state describes the free list, so its own extents must be
        // carved out before it is serialised. Carving a gap never lengthens
        // the free list, so the size measured beforehand is an upper bound;
        // the record is zero-padded up to it (the envelope gives its length).
        let reserved = blocks_for(extent_len(&g.alloc.to_state().encode())?);
        let a = g.alloc.alloc(reserved);
        let b = g.alloc.alloc(reserved);
        let mut state = g.alloc.to_state().encode();
        if state.len() as u64 > reserved {
            return Err(StoreError::AllocatorCorrupt(format!(
                "allocator state grew from {reserved} to {} bytes while placing it",
                state.len()
            )));
        }
        state.resize(reserved as usize, 0);
        let alloc = MirrorRef {
            copies: [
                self.write_at_padded(a, &state)?,
                self.write_at_padded(b, &state)?,
            ],
        };

        let data_end = g.alloc.data_end();
        let mut roots = Vec::with_capacity(ROOT_RING_LEN);
        roots.push(RootSet {
            seq,
            data_end,
            alloc,
            meta,
        });
        roots.extend(g.header.roots.iter().take(ROOT_RING_LEN - 1).copied());
        let mut header = Header {
            state: VolumeState::Open,
            sequence: seq,
            roots,
            writer_version: VERSION.to_owned(),
            ..g.header.clone()
        };

        header.slot = HeaderSlot::Tail;
        self.backing.write_at(data_end, &header.encode()?)?;
        self.backing.sync()?;
        header.slot = HeaderSlot::for_sequence(seq);
        self.backing
            .write_at(slot_offset(header.slot), &header.encode()?)?;
        self.backing.sync()?;
        debug!(seq, data_end, "committed");

        // Shrinking is safe only now: the space past the new tail was free,
        // and the old header that still pointed there has been superseded.
        let file_end = data_end + HEADER_SIZE as u64;
        if self.backing.len()? > file_end {
            self.backing.set_len(file_end)?;
        }
        g.header = header;
        let oldest = g.header.roots.last().map_or(seq, |r| r.seq);
        g.alloc.release(oldest)?;
        Ok(seq)
    }

    /// Records a state change (open/clean, rollback) without a new root.
    fn write_header_only(&self, g: &mut Inner, state: VolumeState) -> Result<()> {
        if g.poisoned {
            return Err(StoreError::Poisoned);
        }
        let seq = g.header.sequence + 1;
        let header = Header {
            slot: HeaderSlot::for_sequence(seq),
            state,
            sequence: seq,
            writer_version: VERSION.to_owned(),
            ..g.header.clone()
        };
        let res = self
            .backing
            .write_at(slot_offset(header.slot), &header.encode()?)
            .and_then(|()| self.backing.sync());
        if let Err(e) = res {
            g.poisoned = true;
            return Err(e.into());
        }
        g.header = header;
        Ok(())
    }

    fn write_at_padded(&self, offset: u64, data: &[u8]) -> Result<ExtentRef> {
        // Zero padding keeps images byte-for-byte deterministic, which golden
        // fixtures and block-level sync tools both rely on.
        let mut buf = Vec::with_capacity(blocks_for(data.len() as u64) as usize);
        buf.extend_from_slice(data);
        buf.resize(blocks_for(data.len() as u64) as usize, 0);
        self.backing.write_at(offset, &buf)?;
        Ok(ExtentRef {
            slice_id: SLICE_ID,
            len: extent_len(data)? as u32,
            offset,
            checksum: Checksum::of(data),
        })
    }

    fn lock(&self) -> Result<MutexGuard<'_, Inner>> {
        // A panic while holding the lock can leave Inner half-updated.
        let g = self.inner.lock().map_err(|_| StoreError::Poisoned)?;
        if g.poisoned {
            return Err(StoreError::Poisoned);
        }
        Ok(g)
    }

    fn lock_writable(&self) -> Result<MutexGuard<'_, Inner>> {
        if !self.writable {
            return Err(StoreError::ReadOnly);
        }
        self.lock()
    }
}

/// Extents are addressed with a u32 length.
fn extent_len(data: &[u8]) -> Result<u64> {
    u32::try_from(data.len())
        .map(u64::from)
        .map_err(|_| StoreError::ExtentTooLarge(data.len()))
}

fn read_header(backing: &(impl Backing + ?Sized), at: u64, len: u64) -> Result<Header> {
    if at + HEADER_SIZE as u64 > len {
        return Err(StoreError::Truncated {
            expected: at + HEADER_SIZE as u64,
            actual: len,
        });
    }
    let mut buf = vec![0; HEADER_SIZE];
    backing.read_at(at, &mut buf)?;
    Ok(Header::decode(&buf)?)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::sync::Arc;

    use super::*;
    use crate::backing::FileBacking;
    use crate::testing::SimDisk;

    fn new_store() -> (Arc<SimDisk>, Store) {
        let disk = SimDisk::new();
        let store = Store::create(disk.clone(), CreateOptions::default()).unwrap();
        (disk, store)
    }

    /// Everything a leaked range would change.
    fn snapshot(store: &Store) -> (AllocState, u64, u64) {
        (
            store.alloc_state().unwrap(),
            store.data_end().unwrap(),
            store.free_bytes().unwrap(),
        )
    }

    /// Leaves reusable gaps in front of live data.
    fn make_gap(store: &Store) {
        let hole = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 100]).unwrap();
        store.commit(None).unwrap();
        store.free(&hole).unwrap();
        // The freed range is reusable once every ring root is newer.
        for _ in 0..=ROOT_RING_LEN {
            store.commit(None).unwrap();
        }
        assert!(store.free_bytes().unwrap() >= 2 * BLOCK_SIZE);
    }

    /// Where first-fit allocation puts the next block-sized extent.
    fn first_gap(before: &(AllocState, u64, u64)) -> u64 {
        before.0.free[0].offset
    }

    #[test]
    fn failed_append_gives_the_space_back() {
        let (disk, store) = new_store();
        store.write_extent(&[9; 10]).unwrap();
        let before = snapshot(&store);
        disk.fail_write(0, ErrorKind::StorageFull);
        let err = store.write_extent(&[7; 9000]).unwrap_err();
        assert!(matches!(err, StoreError::Io(ref e) if e.kind() == ErrorKind::StorageFull));
        assert_eq!(snapshot(&store), before);
        // The same space is handed out again, so nothing was skipped.
        let again = store.write_extent(&[7; 9000]).unwrap();
        assert_eq!(again.offset, before.1);
    }

    #[test]
    fn failed_write_into_a_gap_gives_the_gap_back() {
        let (disk, store) = new_store();
        make_gap(&store);
        let before = snapshot(&store);
        disk.fail_write(0, ErrorKind::Other);
        store.write_extent(&[7; 4096]).unwrap_err();
        assert_eq!(snapshot(&store), before);
        assert_eq!(
            store.write_extent(&[7; 4096]).unwrap().offset,
            first_gap(&before)
        );
    }

    #[test]
    fn failed_second_mirror_copy_releases_the_first() {
        let (disk, store) = new_store();
        make_gap(&store);
        let before = snapshot(&store);
        disk.fail_write(1, ErrorKind::Other);
        store.write_mirrored(&[3; 100]).unwrap_err();
        assert_eq!(snapshot(&store), before);
        let m = store.write_mirrored(&[3; 100]).unwrap();
        assert_eq!(m.copies[0].offset, first_gap(&before));
    }

    #[test]
    fn failed_first_mirror_copy_leaves_nothing() {
        let (disk, store) = new_store();
        let before = snapshot(&store);
        disk.fail_write(0, ErrorKind::Other);
        store.write_mirrored(&[3; 100]).unwrap_err();
        assert_eq!(snapshot(&store), before);
    }

    #[test]
    fn a_failed_write_does_not_poison_the_store() {
        let (disk, store) = new_store();
        disk.fail_write(0, ErrorKind::Other);
        store.write_extent(&[1; 10]).unwrap_err();
        let e = store.write_extent(&[1; 10]).unwrap();
        assert_eq!(store.read_extent(&e).unwrap(), vec![1; 10]);
        store.commit(None).unwrap();
    }

    #[test]
    fn simulated_disks_have_no_host_space() {
        let (_disk, store) = new_store();
        assert_eq!(store.host_space().unwrap(), None);
    }

    #[test]
    fn file_backing_reports_host_space() {
        let dir = tempfile::tempdir().unwrap();
        let backing = FileBacking::create(&dir.path().join("a.chonk")).unwrap();
        let store = Store::create(backing, CreateOptions::default()).unwrap();
        let space = store.host_space().unwrap().expect("a file has a volume");
        assert!(space.total > 0);
        assert!(space.avail > 0, "{space:?}");
        assert!(
            space.avail <= space.free && space.free <= space.total,
            "{space:?}"
        );
    }
}
