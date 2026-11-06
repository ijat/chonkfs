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
    Header, HeaderSlot, KNOWN_FEATURES, MirrorRef, PendingFree, ROOT_RING_LEN, Range, RootSet,
    Settings, VolumeState,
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
    /// Feature bits to set on the new image; must be ones this build knows
    /// (`KNOWN_FEATURES`). Empty makes a format-v1 image without any.
    pub features: FeatureSet,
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

fn corrupt_extent(r: &ExtentRef, problem: &'static str) -> StoreError {
    StoreError::CorruptExtent {
        slice_id: r.slice_id,
        offset: r.offset,
        len: r.len,
        problem,
    }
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
        check_known(&opts.features)?;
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
            features: opts.features,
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
        // Where the extent area ends in this file: the newest root's tail
        // header fills the last `HEADER_SIZE` bytes.
        let area_end = len.saturating_sub(HEADER_SIZE as u64) / BLOCK_SIZE * BLOCK_SIZE;
        let mut clamped = false;
        if header.roots[0].data_end > len {
            // The newest root must lie inside the file: anything else is a
            // truncated image. A rollback root may legitimately end past the
            // file, because commits trim the tail: the allocator only trims
            // space in its free list, space enters the free list only once
            // every root in the ring is newer than the commit that freed it,
            // so no root still retained references anything the trim cut
            // off, and such a root's own `data_end` is just a stale upper
            // bound. It opens if everything it points at directly (its
            // allocator state and metadata root, both copies) lies inside
            // the file; what they point at in turn is checked when it is
            // read (`read_extent` refuses extents past the end) and by
            // `verify`. Failing that, the image really is truncated.
            let root = &header.roots[0];
            let outside = if opts.rollback == 0 || area_end < DATA_START {
                Some(root.data_end)
            } else {
                root_outside(root, area_end)
            };
            if let Some(expected) = outside {
                return Err(StoreError::Truncated {
                    expected,
                    actual: len,
                });
            }
            // From here the root's tail is the file's: nothing may allocate
            // past the end into a hole, and the header-only commit `open`
            // writes must not record an end the file doesn't have.
            header.roots[0].data_end = area_end;
            clamped = true;
        }
        let root = header.roots[0];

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
        let mut state = AllocState::decode(&store.read_mirrored(&root.alloc)?)?;
        if clamped {
            state = clamp_state(state, root.data_end);
        }
        let mut alloc = Allocator::from_state(&state, root.data_end)?;
        {
            let mut g = store.lock()?;
            let oldest = g.header.roots.last().map_or(root.seq, |r| r.seq);
            if store.writable {
                alloc.release(oldest)?;
            } else {
                // Read-only allocates nothing, so a double free in the
                // committed list (only a crafted image has one) isn't a
                // reason to lock the user out of the image, at any root:
                // `check` lists it, and what it stores can be copied out.
                // Nothing changes on any other image: the same list comes out.
                let mut ripe = alloc.clone();
                match ripe.release(oldest) {
                    Ok(()) => alloc = ripe,
                    Err(e) => warn!(error = %e, "pending frees left unreleased"),
                }
            }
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

    /// The image's feature bits.
    pub fn features(&self) -> Result<FeatureSet> {
        Ok(self.lock()?.header.features)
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

    /// Checks that `r` names a block-aligned range inside this image's data
    /// area. An extent pointer is untrusted, so every reader runs this before
    /// it allocates or reads.
    fn check_extent(&self, r: &ExtentRef) -> Result<()> {
        if r.slice_id != SLICE_ID {
            return Err(corrupt_extent(r, "unknown slice"));
        }
        if r.offset < DATA_START || !r.offset.is_multiple_of(BLOCK_SIZE) {
            return Err(corrupt_extent(r, "misaligned or inside the header area"));
        }
        // Before allocating: one claiming up to 4 GiB must not cost more than
        // the image actually holds.
        let image_end = self.backing.len()?;
        if r.offset
            .checked_add(u64::from(r.len))
            .is_none_or(|end| end > image_end)
        {
            return Err(corrupt_extent(r, "beyond the end of the image"));
        }
        Ok(())
    }

    /// Reads and verifies one extent.
    pub fn read_extent(&self, r: &ExtentRef) -> Result<Vec<u8>> {
        let _span = tracing::trace_span!("store.read_extent").entered();
        self.check_extent(r)?;
        let mut buf = vec![0; r.len as usize];
        self.backing.read_at(r.offset, &mut buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                corrupt_extent(r, "beyond the end of the image")
            } else {
                e.into()
            }
        })?;
        if Checksum::of(&buf) != r.checksum {
            return Err(corrupt_extent(r, "checksum mismatch"));
        }
        Ok(buf)
    }

    /// Reads an extent block by block without verifying its checksum, for
    /// recovery: a block that can't be read is `None` and the rest still come
    /// back, so a caller can rebuild around the hole. `⌈len/4096⌉` entries; the
    /// last is zero-padded in memory (only the bytes up to `len` are read, so
    /// rot in the on-disk padding can't reach the caller). Corrupt blocks are
    /// returned as they are. The bounds checks are `read_extent`'s.
    pub fn read_extent_blocks(&self, r: &ExtentRef) -> Result<Vec<Option<Vec<u8>>>> {
        let _span = tracing::trace_span!("store.read_extent_blocks").entered();
        self.check_extent(r)?;
        let block = BLOCK_SIZE as usize;
        let len = r.len as usize;
        Ok((0..len.div_ceil(block))
            .map(|i| {
                let start = i * block;
                let take = (len - start).min(block);
                let mut buf = vec![0; block];
                self.backing
                    .read_at(r.offset + start as u64, &mut buf[..take])
                    .ok()
                    .map(|()| buf)
            })
            .collect())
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

    /// Writes `data` to a new extent in a free gap that ends at or below
    /// `limit`, or returns `None` and changes nothing if there is no such gap
    /// (it never appends). Used to move data toward the front of the image.
    /// Durability and failure handling are those of [`write_extent`](Self::write_extent).
    pub fn write_extent_below(&self, data: &[u8], limit: u64) -> Result<Option<ExtentRef>> {
        let _span = tracing::trace_span!("store.write_extent_below").entered();
        let len = extent_len(data)?;
        let Some(offset) = ({
            let mut g = self.lock_writable()?;
            g.alloc.alloc_below(len, limit)
        }) else {
            return Ok(None);
        };
        self.write_at_padded(offset, data)
            .map(Some)
            .inspect_err(|_| self.give_back(offset, len))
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

    /// Writes two copies of `data` in free gaps that end at or below `limit`,
    /// or neither: `None` (and nothing changed) if the gaps have no room for
    /// both. Never appends. This is what makes "metadata only moves down"
    /// a property of the store, whatever the sizes of the copies being
    /// moved (DECISIONS.md → D9). If a write fails, both copies' space goes
    /// back to the allocator.
    pub fn write_mirrored_below(&self, data: &[u8], limit: u64) -> Result<Option<MirrorRef>> {
        let Some(a) = self.write_extent_below(data, limit)? else {
            return Ok(None);
        };
        match self.write_extent_below(data, limit) {
            Ok(Some(b)) => Ok(Some(MirrorRef { copies: [a, b] })),
            Ok(None) => {
                self.give_back(a.offset, u64::from(a.len));
                Ok(None)
            }
            Err(e) => {
                self.give_back(a.offset, u64::from(a.len));
                Err(e)
            }
        }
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
    ///
    /// An extent over space that is free or waiting for the ring is refused
    /// with [`StoreError::AllocatorCorrupt`], changing nothing: only a crafted
    /// row asks for that. A caller may log it and go on, as the space is free
    /// either way.
    pub fn free(&self, r: &ExtentRef) -> Result<()> {
        let mut g = self.lock_writable()?;
        let freed_in = g.header.sequence + 1;
        g.alloc.free(r.offset, u64::from(r.len), freed_in)
    }

    /// Like [`free`](Self::free) with no check: leaves the double free in the
    /// pending list that an image from an older build or a crafted file can
    /// arrive with, which `free` no longer produces.
    #[cfg(any(test, feature = "testing"))]
    pub fn free_unchecked(&self, r: &ExtentRef) -> Result<()> {
        let mut g = self.lock_writable()?;
        let freed_in = g.header.sequence + 1;
        g.alloc.free_unchecked(r.offset, u64::from(r.len), freed_in);
        Ok(())
    }

    /// Releases both copies of a mirrored structure.
    pub fn free_mirrored(&self, m: &MirrorRef) -> Result<()> {
        m.copies.iter().try_for_each(|c| self.free(c))
    }

    /// Sets feature bits on the image with one header-only commit: the
    /// sequence advances, the root ring is untouched, and no root is added.
    /// Does nothing (and writes nothing) if the bits are already set.
    ///
    /// This is the only way an existing image gains a feature (`chonkfs
    /// upgrade`); opening and closing never change the bits. The tail header
    /// copy isn't rewritten: it describes the last full commit and is used
    /// only if both start slots are lost, and no data that needs the new bit
    /// can exist before a full commit writes it.
    pub fn enable_features(&self, add: FeatureSet) -> Result<()> {
        check_known(&add)?;
        let mut g = self.lock_writable()?;
        if g.header.features.contains(&add) {
            return Ok(());
        }
        let features = g.header.features.union(&add);
        self.write_header_with(&mut g, VolumeState::Open, |h| h.features = features)
    }

    /// Gives up every rollback root but the newest, with one header-only
    /// commit, then makes the space only the dropped roots held reusable.
    /// Returns how many roots were dropped (0: nothing to do, nothing written).
    ///
    /// Frees wait for the ring (see the allocator), so after bulk deletes or
    /// rewrites the file stays large until the ring has turned over. This ends
    /// the wait at the price of rollback: the dropped roots are gone for good.
    /// The order is what makes it safe: the header without the old roots is
    /// durable first, and only then is anything released, so a crash leaves
    /// either the old ring with its data intact or the short ring.
    pub fn drop_history(&self) -> Result<usize> {
        let mut g = self.lock_writable()?;
        let Some(newest) = g.header.roots.first().copied() else {
            return Ok(0);
        };
        let dropped = g.header.roots.len() - 1;
        if dropped == 0 {
            return Ok(0);
        }
        self.write_header_with(&mut g, VolumeState::Open, |h| h.roots.truncate(1))?;
        // Every pending free up to the newest root was freed by a commit that
        // root includes, so no root left in the ring references it.
        g.alloc.release(newest.seq)?;
        Ok(dropped)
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
        self.write_header_with(g, state, |_| {})
    }

    /// A header-only commit: the newest header with `state`, a new sequence
    /// number and whatever `edit` changes, in the slot the sequence selects.
    fn write_header_with(
        &self,
        g: &mut Inner,
        state: VolumeState,
        edit: impl FnOnce(&mut Header),
    ) -> Result<()> {
        if g.poisoned {
            return Err(StoreError::Poisoned);
        }
        let seq = g.header.sequence + 1;
        let mut header = Header {
            slot: HeaderSlot::for_sequence(seq),
            state,
            sequence: seq,
            writer_version: VERSION.to_owned(),
            ..g.header.clone()
        };
        edit(&mut header);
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

/// Refuses feature bits this build doesn't know: setting one would write an
/// image this build then can't open.
fn check_known(features: &FeatureSet) -> Result<()> {
    if KNOWN_FEATURES.contains(features) {
        Ok(())
    } else {
        Err(StoreError::UnknownFeatureBits {
            unknown: features.difference(&KNOWN_FEATURES),
        })
    }
}

/// Extents are addressed with a u32 length.
fn extent_len(data: &[u8]) -> Result<u64> {
    u32::try_from(data.len())
        .map(u64::from)
        .map_err(|_| StoreError::ExtentTooLarge(data.len()))
}

/// The end of the first extent of `root`'s allocator state or metadata root
/// that doesn't lie inside the extent area ending at `area_end`.
fn root_outside(root: &RootSet, area_end: u64) -> Option<u64> {
    [Some(root.alloc), root.meta]
        .into_iter()
        .flatten()
        .flat_map(|m| m.copies)
        .map(|c| c.offset.saturating_add(u64::from(c.len)))
        .find(|end| *end > area_end)
}

/// `state` without the space at or past `end` (a free or pending range that
/// straddles it is cut at it): the file has no such space.
fn clamp_state(state: AllocState, end: u64) -> AllocState {
    let cut = |r: Range| {
        (r.offset < end).then(|| Range {
            len: r.len.min(end - r.offset),
            ..r
        })
    };
    AllocState {
        free: state.free.into_iter().filter_map(cut).collect(),
        pending: state
            .pending
            .into_iter()
            .filter_map(|p| {
                cut(p.range).map(|range| PendingFree {
                    freed_in: p.freed_in,
                    range,
                })
            })
            .collect(),
    }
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

    /// A second free of a range is refused where it is asked for, so the ring
    /// turns over it: no commit fails, and every open works.
    #[test]
    fn a_refused_double_free_leaves_the_image_writable_through_the_ring() {
        let (disk, store) = new_store();
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.commit(None).unwrap();
        store.free(&e).unwrap();
        assert!(matches!(
            store.free(&e),
            Err(StoreError::AllocatorCorrupt(_))
        ));
        for _ in 0..=ROOT_RING_LEN {
            store.commit(None).unwrap();
        }
        for writable in [false, true] {
            let opts = OpenOptions {
                writable,
                rollback: 0,
            };
            Store::open(SimDisk::from_image(disk.image()), opts).unwrap();
        }
    }

    /// An image that arrives with one range twice in its pending list, and a
    /// commit for every slot of the ring until the second free ripens.
    fn image_with_a_double_free() -> (Vec<u8>, ExtentRef) {
        let (disk, store) = new_store();
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.commit(None).unwrap();
        store.free(&e).unwrap();
        store.free_unchecked(&e).unwrap();
        let mut commits = 0;
        while store.commit(None).is_ok() {
            commits += 1;
            assert!(commits <= ROOT_RING_LEN, "the ring turned, nothing failed");
        }
        (disk.image(), e)
    }

    #[test]
    fn a_double_free_leaves_every_root_open_read_only_and_refuses_writers() {
        let (image, e) = image_with_a_double_free();
        let open = |writable, rollback| {
            Store::open(
                SimDisk::from_image(image.clone()),
                OpenOptions { writable, rollback },
            )
        };
        let (newest, _) = open(false, 0).unwrap();
        let roots = newest.header().unwrap().roots.len();
        assert_eq!(roots, ROOT_RING_LEN, "every root holds the duplicate");
        for rollback in 0..roots {
            let (store, _) = open(false, rollback).unwrap();
            assert_eq!(store.read_extent(&e).unwrap(), vec![1; 5000]);
            let held = store.alloc_state().unwrap().pending;
            assert!(
                held.iter().filter(|p| p.range.offset == e.offset).count() >= 2,
                "root {rollback} doesn't show the duplicate: {held:?}"
            );
        }
        assert!(matches!(
            open(true, 0).map(|_| ()),
            Err(StoreError::AllocatorCorrupt(_))
        ));
    }

    /// What a read-only open reports doesn't depend on the double-free
    /// handling: ripe frees are free, as a writable open has them.
    #[test]
    fn read_only_opens_still_release_ripe_frees() {
        let (disk, store) = new_store();
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        store.commit(None).unwrap();
        store.free(&e).unwrap();
        for _ in 0..=ROOT_RING_LEN {
            store.commit(None).unwrap();
        }
        let free = store.free_bytes().unwrap();
        assert!(free >= 8192, "{free}");
        let image = disk.image();
        let opened = |writable| {
            let (s, _) = Store::open(
                SimDisk::from_image(image.clone()),
                OpenOptions {
                    writable,
                    rollback: 0,
                },
            )
            .unwrap();
            (s.free_bytes().unwrap(), s.alloc_state().unwrap())
        };
        assert_eq!(opened(false), opened(true));
        assert_eq!(opened(false).0, free);
    }

    fn packed() -> FeatureSet {
        chonkfs_format::CREATE_FEATURES
    }

    fn reopen(disk: &Arc<SimDisk>, writable: bool) -> Store {
        Store::open(
            SimDisk::from_image(disk.image()),
            OpenOptions {
                writable,
                rollback: 0,
            },
        )
        .unwrap()
        .0
    }

    #[test]
    fn create_sets_the_requested_features() {
        for features in [FeatureSet::default(), packed()] {
            let disk = SimDisk::new();
            let store = Store::create(
                disk.clone(),
                CreateOptions {
                    features,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
            assert_eq!(store.features().unwrap(), features);
            store.close().unwrap();
            assert_eq!(reopen(&disk, false).features().unwrap(), features);
        }
    }

    #[test]
    fn create_refuses_feature_bits_this_build_doesnt_know() {
        let unknown = FeatureSet {
            incompat: chonkfs_format::INCOMPAT_PACKED | (1 << 5),
            ..FeatureSet::default()
        };
        for features in [
            unknown,
            FeatureSet {
                compat: 1,
                ..FeatureSet::default()
            },
            FeatureSet {
                ro_compat: 1 << 1,
                ..FeatureSet::default()
            },
        ] {
            let disk = SimDisk::new();
            let err = Store::create(
                disk.clone(),
                CreateOptions {
                    features,
                    ..CreateOptions::default()
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, StoreError::UnknownFeatureBits { .. }),
                "{err}"
            );
            assert_eq!(disk.ops(), 0, "nothing may be written");
        }
    }

    /// I-NOUPGRADE at the store: no way of opening or closing, read-only or
    /// writable, with or without a rollback, changes the feature bits.
    #[test]
    fn opening_and_closing_never_change_features() {
        for features in [FeatureSet::default(), packed()] {
            let disk = SimDisk::new();
            let store = Store::create(
                disk.clone(),
                CreateOptions {
                    features,
                    ..CreateOptions::default()
                },
            )
            .unwrap();
            for _ in 0..3 {
                store.commit(None).unwrap();
            }
            store.close().unwrap();
            for writable in [false, true] {
                let store = reopen(&disk, writable);
                assert_eq!(store.features().unwrap(), features);
                store.commit(None).ok();
                store.close().unwrap();
            }
            let (store, _) = Store::open(
                SimDisk::from_image(disk.image()),
                OpenOptions {
                    writable: true,
                    rollback: 2,
                },
            )
            .unwrap();
            assert_eq!(store.features().unwrap(), features);
            store.close().unwrap();
        }
    }

    #[test]
    fn enable_features_is_one_header_only_commit() {
        let (disk, store) = new_store();
        for _ in 0..4 {
            store.commit(None).unwrap();
        }
        let before = store.header().unwrap();
        assert!(before.features.is_empty());
        store.enable_features(packed()).unwrap();
        let after = store.header().unwrap();
        assert_eq!(after.sequence, before.sequence + 1);
        assert_eq!(after.roots, before.roots, "no new root, ring unchanged");
        assert_eq!(after.features, packed());
        assert_eq!(after.settings, before.settings);

        // Already set: nothing is written, not even a sequence number.
        let ops = disk.ops();
        store.enable_features(packed()).unwrap();
        store.enable_features(FeatureSet::default()).unwrap();
        assert_eq!(disk.ops(), ops);
        assert_eq!(store.header().unwrap().sequence, after.sequence);

        store.close().unwrap();
        assert_eq!(reopen(&disk, false).features().unwrap(), packed());
    }

    #[test]
    fn enable_features_refuses_unknown_bits_and_read_only_stores() {
        let (disk, store) = new_store();
        let seq = store.header().unwrap().sequence;
        let ops = disk.ops();
        let unknown = FeatureSet {
            incompat: 1 << 7,
            ..FeatureSet::default()
        };
        assert!(matches!(
            store.enable_features(unknown),
            Err(StoreError::UnknownFeatureBits { .. })
        ));
        // A known bit next to an unknown one sets neither.
        assert!(store.enable_features(packed().union(&unknown)).is_err());
        assert_eq!((store.header().unwrap().sequence, disk.ops()), (seq, ops));
        store.close().unwrap();
        let ro = reopen(&disk, false);
        assert!(matches!(
            ro.enable_features(packed()),
            Err(StoreError::ReadOnly)
        ));
    }

    #[test]
    fn drop_history_keeps_only_the_newest_root_and_releases_what_only_it_held() {
        let (disk, store) = new_store();
        let victim = store.write_extent(&[1; 20_000]).unwrap();
        store.write_extent(&[2; 100]).unwrap();
        store.commit(None).unwrap();
        store.free(&victim).unwrap();
        for _ in 0..3 {
            store.commit(None).unwrap();
        }
        let header = store.header().unwrap();
        assert!(header.roots.len() > 2, "{}", header.roots.len());
        let newest = header.roots[0].seq;
        let state = store.alloc_state().unwrap();
        let held: u64 = state
            .pending
            .iter()
            .filter(|p| p.freed_in <= newest)
            .map(|p| p.range.len)
            .sum();
        assert!(held >= 5 * BLOCK_SIZE, "the victim is pending: {held}");
        let free_before = store.free_bytes().unwrap();

        let dropped = store.drop_history().unwrap();

        assert_eq!(dropped, header.roots.len() - 1);
        let after = store.header().unwrap();
        assert_eq!(after.roots, vec![header.roots[0]]);
        assert_eq!(after.sequence, header.sequence + 1);
        assert_eq!(store.free_bytes().unwrap(), free_before + held);
        let pending_after: Vec<_> = store.alloc_state().unwrap().pending;
        assert!(pending_after.iter().all(|p| p.freed_in > newest));

        // Nothing left to drop: no write.
        let ops = disk.ops();
        assert_eq!(store.drop_history().unwrap(), 0);
        assert_eq!(disk.ops(), ops);

        // The released space is handed out again, and the image carries on.
        let end = store.data_end().unwrap();
        let again = store.write_extent(&[3; 20_000]).unwrap();
        assert!(again.offset + 20_480 <= end, "appended instead of reusing");
        assert_eq!(store.data_end().unwrap(), end);
        store.commit(None).unwrap();
        store.close().unwrap();
        let reopened = reopen(&disk, false);
        assert_eq!(reopened.header().unwrap().roots.len(), 2);
    }

    #[test]
    fn drop_history_on_a_read_only_store_is_refused() {
        let (disk, store) = new_store();
        store.close().unwrap();
        assert!(matches!(
            reopen(&disk, false).drop_history(),
            Err(StoreError::ReadOnly)
        ));
    }

    #[test]
    fn write_extent_below_fills_a_gap_under_the_limit() {
        let (_disk, store) = new_store();
        make_gap(&store);
        let before = snapshot(&store);
        let gap = first_gap(&before);
        // The gap ends too low for the limit: nothing changes.
        assert_eq!(store.write_extent_below(&[7; 4096], gap).unwrap(), None);
        assert_eq!(snapshot(&store), before);
        // Too big for any gap, however high the limit: no append either.
        let too_big = vec![7; 10 * 1024 * 1024];
        assert_eq!(store.write_extent_below(&too_big, u64::MAX).unwrap(), None);
        assert_eq!(snapshot(&store), before);

        let e = store
            .write_extent_below(&[7; 4096], gap + BLOCK_SIZE)
            .unwrap()
            .expect("fits");
        assert_eq!(e.offset, gap);
        assert_eq!(store.read_extent(&e).unwrap(), vec![7; 4096]);
        assert_eq!(store.data_end().unwrap(), before.1);
    }

    #[test]
    fn a_failed_write_below_gives_the_gap_back() {
        let (disk, store) = new_store();
        make_gap(&store);
        let before = snapshot(&store);
        disk.fail_write(0, ErrorKind::Other);
        store.write_extent_below(&[7; 4096], u64::MAX).unwrap_err();
        assert_eq!(snapshot(&store), before);
        assert!(
            store
                .write_extent_below(&[7; 4096], u64::MAX)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn write_mirrored_below_places_both_copies_under_the_limit_or_neither() {
        let (_disk, store) = new_store();
        make_gap(&store);
        let before = snapshot(&store);
        let gap = first_gap(&before);
        // Below the end of the gap (two blocks) there is room for one
        // 5000-byte copy, not two: nothing is written, not even the copy
        // that would fit.
        assert_eq!(
            store
                .write_mirrored_below(&[7; 5000], gap + 2 * BLOCK_SIZE)
                .unwrap(),
            None
        );
        assert_eq!(snapshot(&store), before);
        // Two one-block copies fit, but not below a limit inside the gap.
        assert_eq!(
            store
                .write_mirrored_below(&[7; 4096], gap + BLOCK_SIZE)
                .unwrap(),
            None
        );
        assert_eq!(snapshot(&store), before);

        let m = store
            .write_mirrored_below(&[7; 4096], gap + 2 * BLOCK_SIZE)
            .unwrap()
            .expect("fits");
        assert_eq!(
            m.copies.map(|c| c.offset),
            [gap, gap + BLOCK_SIZE],
            "both in the gap"
        );
        assert_eq!(store.read_mirrored(&m).unwrap(), vec![7; 4096]);
        assert_eq!(store.data_end().unwrap(), before.1, "no append");
    }

    #[test]
    fn a_failed_mirrored_write_below_gives_both_copies_back() {
        for failing in [0, 1] {
            let (disk, store) = new_store();
            make_gap(&store);
            let before = snapshot(&store);
            disk.fail_write(failing, ErrorKind::Other);
            store
                .write_mirrored_below(&[7; 4096], u64::MAX)
                .unwrap_err();
            assert_eq!(snapshot(&store), before, "write {failing} failed");
            assert!(
                store
                    .write_mirrored_below(&[7; 4096], u64::MAX)
                    .unwrap()
                    .is_some()
            );
        }
    }

    #[test]
    fn write_extent_below_on_a_read_only_store_is_refused() {
        let (disk, store) = new_store();
        store.close().unwrap();
        assert!(matches!(
            reopen(&disk, false).write_extent_below(b"x", u64::MAX),
            Err(StoreError::ReadOnly)
        ));
    }

    /// 10 extents of 100 KB written past the first commit and then freed, and
    /// 16 more commits: the freed space is released and the tail trimmed
    /// while older roots, written when the file was longer, are still in the
    /// ring.
    fn shrink_the_tail() -> (Arc<SimDisk>, Store, Vec<usize>) {
        let (disk, store) = new_store();
        store.write_extent(&[9; 100]).unwrap();
        store.commit(None).unwrap();
        let tail: Vec<_> = (0..10)
            .map(|i| store.write_extent(&[i; 100_000]).unwrap())
            .collect();
        store.commit(None).unwrap();
        for e in &tail {
            store.free(e).unwrap();
        }
        let mut lens = Vec::new();
        for _ in 0..16 {
            store.commit(None).unwrap();
            lens.push(disk.image().len());
        }
        (disk, store, lens)
    }

    fn open_root(disk: &Arc<SimDisk>, k: usize, writable: bool) -> Result<Store> {
        Store::open(
            SimDisk::from_image(disk.image()),
            OpenOptions {
                writable,
                rollback: k,
            },
        )
        .map(|(s, _)| s)
    }

    #[test]
    fn every_retained_root_opens_after_the_tail_is_trimmed() {
        let (disk, store, lens) = shrink_the_tail();
        let longest = *lens.iter().max().unwrap();
        assert!(
            lens.last().unwrap() + 1_000_000 <= longest,
            "the file shrank: {lens:?}"
        );
        let ring = store.header().unwrap().roots.len();
        assert_eq!(ring, ROOT_RING_LEN);
        store.close().unwrap();
        let len = disk.image().len() as u64;
        let mut past_the_end = 0;
        for k in 0..ring {
            let s = open_root(&disk, k, false).unwrap_or_else(|e| panic!("rollback {k}: {e}"));
            let root = s.header().unwrap().roots[0];
            past_the_end += usize::from(root.data_end > len);
            // The allocator never hands out or holds space the file lacks.
            assert!(s.data_end().unwrap() <= len);
            let state = s.alloc_state().unwrap();
            for r in state
                .free
                .iter()
                .chain(state.pending.iter().map(|p| &p.range))
            {
                assert!(r.offset + r.len <= s.data_end().unwrap(), "{r:?}");
            }
            // Its own state is readable.
            s.read_mirrored(&root.alloc).unwrap();
        }
        assert_eq!(past_the_end, 0, "open clamps a root's end to the file");
        // Before the clamp, rollback roots from before the trim ended past
        // the file (the case that used to be refused).
        let raw = Header::decode(&disk.image()[..HEADER_SIZE]).unwrap();
        let other = Header::decode(&disk.image()[HEADER_SIZE..2 * HEADER_SIZE]).unwrap();
        let newest = if raw.sequence > other.sequence {
            raw
        } else {
            other
        };
        assert!(
            newest.roots.iter().any(|r| r.data_end > len),
            "the scenario must have a root past the end: {:?}",
            newest.roots
        );
    }

    #[test]
    fn a_writable_rollback_to_such_a_root_appends_inside_the_file() {
        let (disk, store, _) = shrink_the_tail();
        store.close().unwrap();
        let len = disk.image().len() as u64;
        let ring = ROOT_RING_LEN;
        for k in 1..ring {
            let s = open_root(&disk, k, true).unwrap_or_else(|e| panic!("rollback {k}: {e}"));
            assert!(s.data_end().unwrap() <= len);
            let e = s.write_extent(&[5; 3000]).unwrap();
            assert!(e.offset < len, "allocated past the end of the file: {e:?}");
            s.commit(None).unwrap();
            // The header-only commit open wrote and the new commit both leave
            // an image whose newest root opens strictly.
            s.close().unwrap();
        }
        // Independent copies of the image, one rollback each.
        let copy = SimDisk::from_image(disk.image());
        let (s, _) = Store::open(
            copy.clone(),
            OpenOptions {
                writable: true,
                rollback: 3,
            },
        )
        .unwrap();
        s.commit(None).unwrap();
        s.close().unwrap();
        let reopened = reopen(&copy, false);
        assert_eq!(
            reopened.header().unwrap().roots.len(),
            ROOT_RING_LEN - 3 + 1
        );
    }

    #[test]
    fn a_rollback_root_with_an_extent_past_the_end_is_refused() {
        let (disk, store, _) = shrink_the_tail();
        store.close().unwrap();
        let len = disk.image().len() as u64;
        let mut image = disk.image();
        let slots = [&image[..HEADER_SIZE], &image[HEADER_SIZE..2 * HEADER_SIZE]]
            .map(|b| Header::decode(b).unwrap());
        let (at, header) = if slots[0].sequence > slots[1].sequence {
            (0, slots[0].clone())
        } else {
            (HEADER_SIZE, slots[1].clone())
        };
        // Root 3 is past the end; its control opens.
        assert!(header.roots[3].data_end > len);
        open_root(&disk, 3, false).unwrap();
        for which in 0..3 {
            let mut bad = header.clone();
            let root = &mut bad.roots[3];
            let copy = match which {
                0 => &mut root.alloc.copies[1],
                1 => {
                    &mut root
                        .meta
                        .get_or_insert(MirrorRef {
                            copies: [root.alloc.copies[0]; 2],
                        })
                        .copies[0]
                }
                _ => &mut root.alloc.copies[0],
            };
            copy.offset = len;
            image[at..at + HEADER_SIZE].copy_from_slice(&bad.encode().unwrap());
            let err = Store::open(
                SimDisk::from_image(image.clone()),
                OpenOptions {
                    writable: false,
                    rollback: 3,
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, StoreError::Truncated { .. }),
                "{which}: {err}"
            );
            // The newest root and the roots inside the file are unaffected.
            Store::open(SimDisk::from_image(image.clone()), OpenOptions::default()).unwrap();
        }
    }

    #[test]
    fn the_newest_root_must_still_lie_inside_the_file() {
        let (disk, store, _) = shrink_the_tail();
        store.close().unwrap();
        let mut image = disk.image();
        image.truncate(image.len() - HEADER_SIZE - 4096);
        // The tail copy is gone with it, but A and B are intact: the newest
        // root now ends past the file.
        let err = Store::open(SimDisk::from_image(image), OpenOptions::default()).unwrap_err();
        assert!(matches!(err, StoreError::Truncated { .. }), "{err}");
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8 + 1).collect()
    }

    #[test]
    fn blocks_cover_the_extent_and_pad_the_last() {
        let (_, store) = new_store();
        for len in [1usize, 4095, 4096, 4097, 8192, 10_000] {
            let data = pattern(len);
            let r = store.write_extent(&data).unwrap();
            let blocks = store.read_extent_blocks(&r).unwrap();
            assert_eq!(blocks.len(), len.div_ceil(4096), "len {len}");
            let joined: Vec<u8> = blocks
                .iter()
                .flat_map(|b| {
                    let b = b.as_ref().unwrap();
                    assert_eq!(b.len(), 4096);
                    b.iter().copied()
                })
                .collect();
            assert_eq!(&joined[..len], &data[..], "len {len}");
            assert!(joined[len..].iter().all(|&b| b == 0), "len {len}");
        }
    }

    #[test]
    fn the_last_block_is_zero_padded_over_nonzero_disk_bytes() {
        let (disk, store) = new_store();
        let r = store.write_extent(&pattern(4097)).unwrap();
        disk.write_at(r.offset + 4097, &[0xEE; 100]).unwrap();
        let blocks = store.read_extent_blocks(&r).unwrap();
        let last = blocks[1].as_ref().unwrap();
        assert_eq!(last[0], pattern(4097)[4096]);
        assert!(last[1..].iter().all(|&b| b == 0));
    }

    #[test]
    fn an_io_error_blanks_only_its_block() {
        let (disk, store) = new_store();
        let r = store.write_extent(&pattern(3 * 4096 + 7)).unwrap();
        let second = r.offset + 4096;
        disk.fail_reads(second + 10..second + 11, ErrorKind::Other);
        let blocks = store.read_extent_blocks(&r).unwrap();
        let present: Vec<bool> = blocks.iter().map(Option::is_some).collect();
        assert_eq!(present, [true, false, true, true]);
        disk.clear_read_faults();
        assert!(
            store
                .read_extent_blocks(&r)
                .unwrap()
                .iter()
                .all(Option::is_some)
        );
    }

    #[test]
    fn a_short_read_blanks_its_block() {
        let (disk, store) = new_store();
        let r = store.write_extent(&pattern(2 * 4096)).unwrap();
        disk.fail_reads(r.offset + 4096..u64::MAX, ErrorKind::UnexpectedEof);
        let blocks = store.read_extent_blocks(&r).unwrap();
        assert!(blocks[0].is_some() && blocks[1].is_none());
    }

    #[test]
    fn a_corrupt_block_is_returned_as_it_is() {
        let (disk, store) = new_store();
        let data = pattern(2 * 4096);
        let r = store.write_extent(&data).unwrap();
        disk.write_at(r.offset + 5, &[0]).unwrap();
        let blocks = store.read_extent_blocks(&r).unwrap();
        assert_eq!(blocks[0].as_ref().unwrap()[5], 0);
        assert_eq!(blocks[1].as_deref(), Some(&data[4096..]));
        assert!(store.read_extent(&r).is_err());
    }

    #[test]
    fn blocks_refuse_what_read_extent_refuses_with_the_same_message() {
        let (_, store) = new_store();
        let good = store.write_extent(&pattern(5000)).unwrap();
        let image_end = store.backing.len().unwrap();
        let bad = [
            ExtentRef {
                slice_id: 1,
                ..good
            },
            ExtentRef { offset: 0, ..good },
            ExtentRef {
                offset: DATA_START - BLOCK_SIZE,
                ..good
            },
            ExtentRef {
                offset: good.offset + 1,
                ..good
            },
            ExtentRef {
                offset: image_end,
                ..good
            },
            ExtentRef {
                len: u32::MAX,
                ..good
            },
            ExtentRef {
                offset: u64::MAX - 4095,
                ..good
            },
        ];
        for r in bad {
            let a = store.read_extent(&r).unwrap_err().to_string();
            let b = store.read_extent_blocks(&r).unwrap_err().to_string();
            assert_eq!(a, b, "{r:?}");
            assert!(a.contains("extent"), "{a}");
        }
    }
}
