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
//!
//! The one exception to step 1 is repair: [`Store::restore_extents`] writes
//! an extent's exact checksummed bytes back over itself, which every root
//! referencing those blocks agrees on.
//!
//! On an encrypted image every header copy carries a keyed check (see
//! [`crate::header`]) and the allocator state is sealed. The checksums do the
//! rest: a checked header names every extent by its hash.

use std::sync::{Arc, Mutex, MutexGuard};

use chonkfs_crypt::{NewKeys, Purpose, Slot, Unlock, VolumeKeys, sealed_len};
use chonkfs_format::{
    Access, AllocState, BLOCK_SIZE, Checksum, DATA_START, Encryption, EncryptionInfo, ExtentRef,
    FeatureSet, HEADER_SIZE, Header, HeaderSlot, INCOMPAT_ENCRYPTED, KNOWN_FEATURES, MirrorRef,
    PendingFree, ROOT_RING_LEN, Range, RootSet, SEALED_RECORD_OUTER, Settings, VolumeState,
    decode_sealed_record, encode_sealed_record,
};
use tracing::{debug, warn};

use crate::alloc::{Allocator, SLICE_ID, blocks_for};
use crate::backing::{Backing, HostSpace};
use crate::error::{Result, StoreError};
use crate::header::{PublicHeader, decode_slots, encode_copy, read_copy, verify_copy, with_slots};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Options for [`Store::create`].
#[derive(Debug, Clone, Default)]
pub struct CreateOptions {
    /// Volume settings recorded in the header.
    pub settings: Settings,
    /// Feature bits to set on the new image; must be ones this build knows
    /// (`KNOWN_FEATURES`), without `encrypted`, which
    /// [`Store::create_encrypted`] sets. Empty makes a format-v1 image
    /// without any.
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

/// What [`Store::read_extent_or_blocks`] found.
#[derive(Debug)]
pub enum ExtentRead {
    /// The extent's bytes, checksum verified.
    Verified(Vec<u8>),
    /// The extent didn't verify. `blocks` is what
    /// [`read_extent_blocks`](Store::read_extent_blocks) returns for it
    /// (`⌈len/4096⌉` entries, the last zero-padded, `None` where a block
    /// couldn't be read); `error` is exactly what
    /// [`read_extent`](Store::read_extent) returns for it, so a caller that
    /// can't rebuild the extent hands that back unchanged.
    Damaged {
        /// The extent's blocks, unverified.
        blocks: Vec<Option<Vec<u8>>>,
        /// Why the extent didn't verify.
        error: StoreError,
    },
}

/// An open image.
#[derive(Debug)]
pub struct Store {
    backing: Box<dyn Backing>,
    writable: bool,
    /// The keys of an encrypted image; `None` for one that isn't.
    keys: Option<VolumeKeys>,
    /// The state the image had when this store opened it, for
    /// [`close_keeping_state`](Self::close_keeping_state).
    opened_state: VolumeState,
    /// Shared with the [`ReadPin`]s, which may outlive a borrow of the store.
    inner: Arc<Mutex<Inner>>,
}

/// A read pin: while it is open, no fresh extent freed after it was taken
/// is reused. Lock-free readers take one before they open a metadata
/// snapshot, because the snapshot can map extents written since the last
/// commit, which a free gives back at once (see the allocator). Committed
/// space is not held: it waits for the root ring anyway, so a pin held
/// across [`ROOT_RING_LEN`] commits sees today's guarantee for that space
/// and no more.
///
/// Dropping it closes the pin and makes reusable what only it held. On a
/// poisoned store both ends do nothing.
#[must_use = "a pin protects reads only while it is held"]
pub struct ReadPin {
    inner: Arc<Mutex<Inner>>,
    /// `None`: the store was poisoned when the pin was taken.
    generation: Option<u64>,
}

impl std::fmt::Debug for ReadPin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadPin")
            .field("generation", &self.generation)
            .finish()
    }
}

impl Drop for ReadPin {
    fn drop(&mut self) {
        let Some(generation) = self.generation else {
            return;
        };
        // Never panic in drop: a poisoned store is finished, its pins moot.
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        if g.poisoned {
            return;
        }
        if let Err(e) = g.alloc.unpin(generation) {
            warn!(error = %e, "couldn't release the limbo a read pin held");
        }
    }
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
    /// Ranges (offset, length) of failed writes since the last commit, kept on
    /// an encrypted image only: they may still show an old tail header copy.
    unwritten: Vec<(u64, u64)>,
}

impl Inner {
    /// `header` with an empty allocator, which an open then fills.
    fn new(header: Header) -> Self {
        Self {
            header,
            alloc: Allocator::empty(),
            poisoned: false,
            degraded_reads: 0,
            unwritten: Vec::new(),
        }
    }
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
        Self::create_new(backing, new_header(opts), None)
    }

    /// Like [`create`](Self::create), but encrypted: sets the `encrypted`
    /// feature, which needs `packed` and `compressed-meta` among
    /// `opts.features`. `keys` must hold a key file or recovery code.
    pub fn create_encrypted(
        backing: impl Backing + 'static,
        opts: CreateOptions,
        keys: NewKeys,
    ) -> Result<Self> {
        Self::create_new(backing, new_header(opts), Some(keys))
    }

    /// Creates an image that takes the place of the one `source` is the header
    /// of: same volume id, settings and creator version, no history. Encrypted
    /// if `keys` are given, whatever `source` was; `features` are as in
    /// [`create_encrypted`](Self::create_encrypted) then, as in
    /// [`create`](Self::create) otherwise.
    ///
    /// Refuses a `source` with feature bits or header records this build
    /// doesn't know: the new image would lose what they mean. Key slots of
    /// unknown kinds don't count, as no slot is taken over.
    pub fn create_from(
        backing: impl Backing + 'static,
        source: &Header,
        features: FeatureSet,
        keys: Option<NewKeys>,
    ) -> Result<Self> {
        check_known(&source.features)?;
        source.encryption_info()?;
        if !source.unknown_records.is_empty() {
            return Err(StoreError::UnknownHeaderRecords);
        }
        let header = Header {
            creator_version: source.creator_version.clone(),
            ..new_header(CreateOptions {
                settings: source.settings,
                features,
                image_uuid: Some(source.image_uuid),
            })
        };
        Self::create_new(backing, header, keys)
    }

    fn create_new(
        backing: impl Backing + 'static,
        mut header: Header,
        new_keys: Option<NewKeys>,
    ) -> Result<Self> {
        check_known(&header.features)?;
        let keys = match new_keys {
            None if header.features.is_encrypted() => return Err(StoreError::EncryptionNeedsKeys),
            None => None,
            Some(new) => {
                header.features.incompat |= INCOMPAT_ENCRYPTED;
                let info = EncryptionInfo {
                    crypt_id: *new.keys().crypt_id(),
                    slots: Vec::new(),
                };
                let slots = new.slots(&header.image_uuid)?;
                header = with_slots(&header, info, &slots)?;
                Some(new.keys().clone())
            }
        };
        if !backing.is_empty()? {
            return Err(StoreError::NotEmpty);
        }
        // Slots A and B start zeroed (invalid) until commits fill them.
        backing.set_len(DATA_START)?;
        let store = Self {
            backing: Box::new(backing),
            writable: true,
            keys,
            opened_state: VolumeState::Open,
            inner: Arc::new(Mutex::new(Inner::new(header))),
        };
        store.commit(None)?;
        Ok(store)
    }

    /// Opens an image at its newest valid header (or an older root with
    /// `opts.rollback`). An encrypted one is refused with
    /// [`StoreError::KeyNeeded`].
    pub fn open(backing: impl Backing + 'static, opts: OpenOptions) -> Result<(Self, OpenReport)> {
        Self::open_as(backing, opts, None)
    }

    /// Opens an encrypted image with a key. One that isn't encrypted is
    /// refused with [`StoreError::NotEncrypted`]: whoever has a key expects
    /// the volume to be protected, and someone may have swapped the file.
    pub fn open_with(
        backing: impl Backing + 'static,
        opts: OpenOptions,
        way: &Unlock,
    ) -> Result<(Self, OpenReport)> {
        Self::open_as(backing, opts, Some(way))
    }

    fn open_as(
        backing: impl Backing + 'static,
        opts: OpenOptions,
        way: Option<&Unlock>,
    ) -> Result<(Self, OpenReport)> {
        let len = backing.len()?;
        let public = PublicHeader::read(&backing, len)?;
        if let Access::ReadOnly { unknown_ro_compat } =
            public.header().features.access(&KNOWN_FEATURES)
            && opts.writable
        {
            return Err(StoreError::ReadOnlyFeatures {
                unknown: unknown_ro_compat,
            });
        }
        // Before anything the header points at is followed.
        let keys = match way {
            Some(way) => Some(public.try_unlock(way)?.keys),
            None if public.is_encrypted() => return Err(StoreError::KeyNeeded),
            None => None,
        };
        let (mut header, bad_slots) = public.into_parts();

        let available = header.roots.len();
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
            // space in its free list, and space enters the free list only
            // when no durable root references it: either every root in the
            // ring is newer than the commit that freed it, or it was
            // allocated and freed between two commits and no root ever
            // referenced it. So no root still retained references anything
            // the trim cut off, and such a root's own `data_end` is just a
            // stale upper bound. It opens if everything it points at
            // directly (its allocator state and metadata root, both copies)
            // lies inside the file; what they point at in turn is checked
            // when it is read (`read_extent` refuses extents past the end)
            // and by `verify`. Failing that, the image really is truncated.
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
        let opened_state = header.state;
        let store = Self {
            backing: Box::new(backing),
            writable: opts.writable,
            keys,
            opened_state,
            inner: Arc::new(Mutex::new(Inner::new(header))),
        };
        let mut state = AllocState::decode(&store.read_record(&root.alloc)?)?;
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

    /// Like [`close`](Self::close), but the closing header-only commit
    /// records the state the image had when this store opened it (open or
    /// clean), not "closed cleanly". For repairs (`scrub`, `rollback`): they
    /// aren't the writer whose crash the marker reports, and clearing it would
    /// hide that crash from `check`, the one place that shows it. A read-only
    /// store writes nothing.
    pub fn close_keeping_state(self) -> Result<()> {
        if self.writable {
            let mut g = self.lock()?;
            self.write_header_only(&mut g, self.opened_state)?;
        }
        Ok(())
    }

    /// Gives up the store and returns its backing, so another store can be
    /// opened on it without letting go of the file: a [`FileBacking`]
    /// keeps its lock for as long as it lives. A repair checks an image
    /// read-only, then reopens the same backing writable, and nobody can
    /// change the image in between.
    ///
    /// A read-only store has written nothing. A writable one is left as a
    /// crash leaves it (marked open), so close it instead unless that is meant.
    ///
    /// [`FileBacking`]: crate::FileBacking
    pub fn into_backing(self) -> Box<dyn Backing> {
        self.backing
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

    /// The keys of an encrypted image, for the layers that seal what they
    /// store; `None` if it isn't encrypted.
    pub fn keys(&self) -> Option<&VolumeKeys> {
        self.keys.as_ref()
    }

    /// The key slots of an encrypted image, unknown kinds included; none if it
    /// isn't encrypted.
    pub fn slots(&self) -> Result<Vec<Slot>> {
        match self.lock()?.header.encryption_info()? {
            Some(info) => decode_slots(info),
            None => Ok(Vec::new()),
        }
    }

    /// Changes the key slots of an encrypted image. Returns once slot A, slot
    /// B and the tail copy all hold the new set durably, so a removed slot is
    /// nowhere in the file any more.
    ///
    /// Refused, with nothing written, if no key file or recovery code would
    /// remain, if a slot is added beyond [`MAX_KEY_SLOTS`] or the room in the
    /// header, or while uncommitted extents exist
    /// ([`StoreError::RestoreRefused`]: commit first).
    ///
    /// Each copy is durable before the next is touched, so a power cut leaves
    /// an image that opens with every slot in both the old and the new set. It
    /// may leave an old copy behind ([`header_copies`](Self::header_copies)
    /// reports it); running the same edit again finishes the change, also when
    /// `edit` finds nothing left to do.
    pub fn edit_slots(&self, edit: impl FnOnce(&mut Vec<Slot>)) -> Result<()> {
        let mut g = self.lock_writable()?;
        let Some(info) = g.header.encryption_info()?.cloned() else {
            return Err(StoreError::NotEncrypted);
        };
        tail_position(&g)?;
        let mut slots = decode_slots(&info)?;
        edit(&mut slots);
        let writer = Header {
            writer_version: VERSION.to_owned(),
            ..g.header.clone()
        };
        let next = with_slots(&writer, info, &slots)?.encryption;
        // Two header-only commits: consecutive sequence numbers, so A and B.
        for _ in 0..2 {
            let encryption = next.clone();
            self.write_header_with(&mut g, VolumeState::Open, |h| h.encryption = encryption)?;
        }
        self.rewrite_tail_locked(&mut g)
    }

    /// The metadata root of the newest commit.
    pub fn meta_root(&self) -> Result<Option<MirrorRef>> {
        Ok(self.lock()?.header.current_root().and_then(|r| r.meta))
    }

    /// The allocator state as it would be committed now: fresh extents freed
    /// while a read pin held them count as pending frees of the next commit.
    pub fn alloc_state(&self) -> Result<AllocState> {
        let g = self.lock()?;
        Ok(g.alloc.state_as_of(g.header.sequence + 1))
    }

    /// Opens a [`ReadPin`]. Takes the store's lock briefly, so it is cheap
    /// enough for every snapshot. Works on a read-only store, where nothing
    /// is ever freed, so it holds nothing there.
    pub fn pin(&self) -> ReadPin {
        let generation = match self.inner.lock() {
            Ok(mut g) if !g.poisoned => Some(g.alloc.pin()),
            _ => None,
        };
        ReadPin {
            inner: Arc::clone(&self.inner),
            generation,
        }
    }

    /// How many bytes the image occupies on the host: the length of its
    /// backing, which is the one image file today (every file of a split
    /// image in M2). Unlike [`data_end`](Self::data_end) it counts the
    /// headers and any slack after the extent area, so it is what a copy or
    /// a sync of the image moves.
    pub fn image_bytes(&self) -> Result<u64> {
        Ok(self.backing.len()?)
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
    /// unusable. On an encrypted image every copy must also pass its keyed
    /// check and hold the current key slots; opening looks at one copy only.
    pub fn header_copies(&self) -> Result<Vec<(HeaderSlot, std::result::Result<u64, String>)>> {
        let len = self.backing.len()?;
        let current = match self.keys {
            Some(_) => self.lock()?.header.encryption_info()?.cloned(),
            None => None,
        };
        let read = |at| self.read_trusted(at, len, current.as_ref());
        let start: Vec<_> = [HeaderSlot::A, HeaderSlot::B]
            .into_iter()
            .map(|slot| (slot, read(slot_offset(slot))))
            .collect();
        let newest_end = start
            .iter()
            .filter_map(|(_, h)| h.as_ref().ok())
            .max_by_key(|h| h.sequence)
            .and_then(|h| h.current_root().map(|r| r.data_end));
        let tail = match newest_end {
            Some(at) => read(at),
            None => Err(StoreError::NoValidHeader),
        };
        Ok(start
            .into_iter()
            .chain([(HeaderSlot::Tail, tail)])
            .map(|(slot, h)| (slot, h.map(|h| h.sequence).map_err(|e| e.to_string())))
            .collect())
    }

    /// Reads and decodes the header copy at `at`, holding it to this image's
    /// keys and, if it is encrypted, to its `current` slots.
    fn read_trusted(&self, at: u64, len: u64, current: Option<&EncryptionInfo>) -> Result<Header> {
        let copy = read_copy(&*self.backing, at, len)?;
        let header = Header::decode(&copy)?;
        match (&self.keys, header.encryption_info()?) {
            (None, None) => {}
            (Some(keys), Some(info)) => {
                verify_copy(&copy, keys)?;
                if Some(info) != current {
                    return Err(StoreError::OutdatedSlots);
                }
            }
            (Some(_), None) => return Err(StoreError::HeaderTampered),
            (None, Some(_)) => return Err(StoreError::KeyNeeded),
        }
        Ok(header)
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
        let buf = self.read_unverified(r)?;
        if Checksum::of(&buf) != r.checksum {
            return Err(corrupt_extent(r, "checksum mismatch"));
        }
        Ok(buf)
    }

    /// Reads an extent once, for a reader that can repair it: verified
    /// bytes, or the extent's blocks and the error [`read_extent`](Self::read_extent)
    /// gives. Bounds failures are `Err`, as for `read_extent`.
    ///
    /// On a checksum mismatch the blocks are cut from the buffer already read,
    /// so a damaged extent costs one read, not two (a self-healing reader's
    /// bytes per extent stay bounded). Only after a read error are the blocks
    /// read one by one, to get past the bad one.
    pub fn read_extent_or_blocks(&self, r: &ExtentRef) -> Result<ExtentRead> {
        let _span = tracing::trace_span!("store.read_extent_or_blocks").entered();
        self.check_extent(r)?;
        match self.read_unverified(r) {
            Ok(buf) if Checksum::of(&buf) == r.checksum => Ok(ExtentRead::Verified(buf)),
            Ok(buf) => {
                let block = BLOCK_SIZE as usize;
                let blocks = buf
                    .chunks(block)
                    .map(|c| {
                        let mut b = c.to_vec();
                        b.resize(block, 0);
                        Some(b)
                    })
                    .collect();
                Ok(ExtentRead::Damaged {
                    blocks,
                    error: corrupt_extent(r, "checksum mismatch"),
                })
            }
            Err(error) => Ok(ExtentRead::Damaged {
                blocks: self.read_extent_blocks(r)?,
                error,
            }),
        }
    }

    /// The `len` bytes of an extent that passed [`check_extent`](Self::check_extent),
    /// unverified.
    fn read_unverified(&self, r: &ExtentRef) -> Result<Vec<u8>> {
        let mut buf = vec![0; r.len as usize];
        self.backing.read_at(r.offset, &mut buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                corrupt_extent(r, "beyond the end of the image")
            } else {
                e.into()
            }
        })?;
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

    /// Writes an enveloped structural record as a mirrored extent, sealed if
    /// the image is encrypted. Both copies hold the same bytes.
    pub fn write_record(&self, record: &[u8]) -> Result<MirrorRef> {
        match &self.keys {
            None => self.write_mirrored(record),
            Some(keys) => self.write_mirrored(&seal_record(keys, record)?),
        }
    }

    /// Reads what [`write_record`](Self::write_record) wrote. On an encrypted
    /// image a record that isn't sealed is refused.
    pub fn read_record(&self, m: &MirrorRef) -> Result<Vec<u8>> {
        let stored = self.read_mirrored(m)?;
        let Some(keys) = &self.keys else {
            return Ok(stored);
        };
        let boxed = decode_sealed_record(&stored)?;
        // The box's own length bounds what comes out of it.
        Ok(keys.open(Purpose::Records, SEALED_RECORD_OUTER, boxed, boxed.len())?)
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
                if self.keys.is_some() {
                    g.unwritten.push((offset, blocks_for(len)));
                }
            }
            Err(e) => debug!(error = %e, "store poisoned, not returning a failed write's range"),
        }
    }

    /// Releases an extent. Committed space (written before the last full
    /// commit) is reused only after every root that may still reference it
    /// has left the rollback ring. An extent written since that commit is in
    /// no root, so its space is reusable at once, or as soon as the
    /// [`ReadPin`]s opened before this free are closed.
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
        if add.is_encrypted() && !g.header.features.is_encrypted() {
            return Err(StoreError::EncryptionNeedsKeys);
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

    /// Writes the exact bytes of existing extents back in place: the one
    /// overwrite in the format, for repairing a damaged copy from a good one
    /// or from recovery data.
    ///
    /// Sound because a range is reused only once no root in the ring
    /// references it any more (deferred frees, FORMAT.md → Commit): every root
    /// that references a block references the same extent there, so writing
    /// bytes that match that extent's checksum is right for all of them, and
    /// a power cut mid-write leaves each block old or new, never anything a
    /// root doesn't expect. The caller must have established that `r` is an
    /// extent some root references and that no other live extent overlaps it;
    /// the store can't see which extents are live.
    ///
    /// Before writing anything, every item is checked: the store is writable
    /// and not poisoned, the ref passes the readers' bounds check, `data` has
    /// the ref's length (at least 1) and checksum, the extent's whole blocks
    /// lie below `data_end` and over no free range (pending ranges are
    /// allowed: older roots' structures live there), and no two items' blocks
    /// overlap. Any failure is [`StoreError::RestoreRefused`] (or `ReadOnly`
    /// / `Poisoned`) and nothing is written. Then each item is written,
    /// zero-padded to its block end as its writer wrote it, and one barrier
    /// makes the batch durable. A failed write or barrier poisons the store;
    /// the image is then as a power cut would leave it, which is safe for the
    /// reason above. Callers bound a batch's size.
    pub fn restore_extents(&self, items: &[(ExtentRef, Vec<u8>)]) -> Result<()> {
        let _span = tracing::trace_span!("store.restore_extents").entered();
        // Held to the end of the writes, so nothing allocates over a checked range.
        let mut g = self.lock_writable()?;
        let data_end = g.alloc.data_end();
        let mut spans = Vec::with_capacity(items.len());
        for (r, data) in items {
            let refuse = |reason| StoreError::RestoreRefused {
                offset: r.offset,
                len: r.len,
                reason,
            };
            self.check_extent(r).map_err(|e| match e {
                StoreError::CorruptExtent { problem, .. } => refuse(problem),
                other => other,
            })?;
            if r.len == 0 {
                return Err(refuse("empty extent"));
            }
            if data.len() != r.len as usize {
                return Err(refuse("data length differs from the extent's"));
            }
            if Checksum::of(data) != r.checksum {
                return Err(refuse("data doesn't match the extent's checksum"));
            }
            let end = r
                .offset
                .checked_add(blocks_for(u64::from(r.len)))
                .filter(|&end| end <= data_end)
                .ok_or_else(|| refuse("extent reaches past the extent area"))?;
            if g.alloc.overlaps_free(r.offset, end) {
                return Err(refuse("extent lies over free space"));
            }
            spans.push((r.offset, end, r.len));
        }
        spans.sort_unstable();
        if let Some(w) = spans.windows(2).find(|w| w[1].0 < w[0].1) {
            return Err(StoreError::RestoreRefused {
                offset: w[1].0,
                len: w[1].2,
                reason: "overlaps another extent of the batch",
            });
        }
        if items.is_empty() {
            return Ok(());
        }
        let res = items
            .iter()
            .try_for_each(|(r, data)| self.write_at_padded(r.offset, data).map(|_| ()))
            .and_then(|()| Ok(self.backing.sync()?));
        if res.is_err() {
            g.poisoned = true;
        } else {
            debug!(items = items.len(), "restored extents in place");
        }
        res
    }

    /// Writes the current header as the tail copy at the newest root's
    /// `data_end`, makes it durable, then trims the file to just past it.
    ///
    /// For repairs: the tail copy is the last resort when both start slots are
    /// lost, so one that doesn't decode is rewritten, and after a writable
    /// rollback the dropped commits' tail (and the space past the root) must
    /// go, or losing A and B later would bring those roots back. With no root
    /// there is nothing to describe and nothing is written. Refused while
    /// uncommitted extents lie past the root's `data_end`: the tail would
    /// overwrite them.
    pub fn rewrite_tail(&self) -> Result<()> {
        self.rewrite_tail_locked(&mut *self.lock_writable()?)
    }

    fn rewrite_tail_locked(&self, g: &mut Inner) -> Result<()> {
        let Some(at) = tail_position(g)? else {
            return Ok(());
        };
        let mut header = g.header.clone();
        header.slot = HeaderSlot::Tail;
        let bytes = encode_copy(&header, self.keys.as_ref())?;
        let file_end = at + HEADER_SIZE as u64;
        let res = (|| -> std::io::Result<()> {
            self.backing.write_at(at, &bytes)?;
            self.backing.sync()?;
            // Only now: until the new tail is durable, the old one is the
            // last resort. Durable too: what is cut off may hold a copy with
            // a removed key slot.
            if self.backing.len()? > file_end {
                self.backing.set_len(file_end)?;
                self.backing.sync()?;
            }
            Ok(())
        })();
        if res.is_err() {
            g.poisoned = true;
        }
        Ok(res?)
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
        // Before anything reads the state: limbo is written as pending.
        g.alloc.retire_limbo(seq);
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
        // So what is stored fills its reservation exactly, and freeing the
        // extent gives every reserved block back.
        let bound = g.alloc.to_state().encode().len();
        let (reserved, padded) = match &self.keys {
            None => {
                let whole = usize::try_from(blocks_for(bound as u64))
                    .map_err(|_| StoreError::ExtentTooLarge(bound))?;
                (whole, whole)
            }
            Some(_) => {
                let sealed = sealed_len(SEALED_RECORD_OUTER, bound)
                    .ok_or(StoreError::ExtentTooLarge(bound))?;
                (SEALED_RECORD_OUTER + sealed, bound)
            }
        };
        let a = g.alloc.alloc(reserved as u64);
        let b = g.alloc.alloc(reserved as u64);
        let mut state = g.alloc.to_state().encode();
        if state.len() > padded {
            return Err(StoreError::AllocatorCorrupt(format!(
                "allocator state grew from {padded} to {} bytes while placing it",
                state.len()
            )));
        }
        state.resize(padded, 0);
        if let Some(keys) = &self.keys {
            state = seal_record(keys, &state)?;
        }
        debug_assert_eq!(state.len(), reserved);
        let alloc = MirrorRef {
            copies: [
                self.write_at_padded(a, &state)?,
                self.write_at_padded(b, &state)?,
            ],
        };

        let data_end = g.alloc.data_end();
        self.blank_unwritten(g)?;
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
        self.backing
            .write_at(data_end, &encode_copy(&header, self.keys.as_ref())?)?;
        self.backing.sync()?;
        header.slot = HeaderSlot::for_sequence(seq);
        self.backing.write_at(
            slot_offset(header.slot),
            &encode_copy(&header, self.keys.as_ref())?,
        )?;
        self.backing.sync()?;
        debug!(seq, data_end, "committed");
        // Only now does a durable root reference what was fresh.
        g.alloc.forget_fresh();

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

    /// Zeroes the blocks that failed writes left in free gaps. The extent area
    /// grows over the old tail copy, and normally whatever is allocated there
    /// overwrites it; a write that failed there leaves the copy, key slots
    /// included, in a gap where [`edit_slots`](Self::edit_slots) would not
    /// find it. With this, no committed gap ever holds a header copy.
    fn blank_unwritten(&self, g: &mut Inner) -> Result<()> {
        for (offset, len) in std::mem::take(&mut g.unwritten) {
            for at in (offset..offset + len).step_by(BLOCK_SIZE as usize) {
                if g.alloc.overlaps_free(at, at + BLOCK_SIZE) {
                    self.backing.write_at(at, &[0; BLOCK_SIZE as usize])?;
                }
            }
        }
        Ok(())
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
        let copy = encode_copy(&header, self.keys.as_ref())?;
        let res = self
            .backing
            .write_at(slot_offset(header.slot), &copy)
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

/// The header a new image starts from, before its first commit.
fn new_header(opts: CreateOptions) -> Header {
    Header {
        slot: HeaderSlot::A,
        state: VolumeState::Open,
        features: opts.features,
        image_uuid: opts
            .image_uuid
            .unwrap_or_else(|| *uuid::Uuid::new_v4().as_bytes()),
        sequence: 0,
        roots: Vec::new(),
        settings: opts.settings,
        creator_version: VERSION.to_owned(),
        writer_version: VERSION.to_owned(),
        encryption: Encryption::Off,
        unknown_records: Vec::new(),
    }
}

/// Where the tail copy of the newest root goes, `None` without a root. Refused
/// while uncommitted extents lie there.
fn tail_position(g: &Inner) -> Result<Option<u64>> {
    let Some(root) = g.header.current_root() else {
        return Ok(None);
    };
    if g.alloc.data_end() != root.data_end {
        return Err(StoreError::RestoreRefused {
            offset: root.data_end,
            len: HEADER_SIZE as u32,
            reason: "uncommitted extents past the newest root",
        });
    }
    Ok(Some(root.data_end))
}

/// An enveloped record sealed in a kind-4 envelope; a multiple of the block
/// size long.
fn seal_record(keys: &VolumeKeys, record: &[u8]) -> Result<Vec<u8>> {
    let boxed = keys.seal(Purpose::Records, SEALED_RECORD_OUTER, record)?;
    Ok(encode_sealed_record(&boxed))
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

    #[test]
    fn image_bytes_is_the_length_of_the_image_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.chonk");
        let store = Store::create(
            FileBacking::create(&path).unwrap(),
            CreateOptions::default(),
        )
        .unwrap();
        store.write_extent(&[3; 70_000]).unwrap();
        store.commit(None).unwrap();
        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert_eq!(store.image_bytes().unwrap(), on_disk);
        assert!(store.image_bytes().unwrap() >= store.data_end().unwrap());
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

    fn encrypted_store() -> (Arc<SimDisk>, Store) {
        let mut keys = NewKeys::seeded([4; 32]).unwrap();
        let label = chonkfs_crypt::Label::new("key", 0).unwrap();
        keys.add(a_key(), label);
        let opts = CreateOptions {
            features: chonkfs_format::CREATE_FEATURES,
            ..CreateOptions::default()
        };
        let disk = SimDisk::new();
        let store = Store::create_encrypted(disk.clone(), opts, keys).unwrap();
        (disk, store)
    }

    fn a_key() -> Unlock {
        Unlock::from_secret(chonkfs_crypt::SlotKind::KEY_FILE, &[1; 32]).unwrap()
    }

    /// Every block of the extent area is live, free or pending, and no two of
    /// those share one.
    fn assert_no_block_leaks(store: &Store, live: &[ExtentRef]) {
        let state = store.alloc_state().unwrap();
        let root = store.header().unwrap().roots[0];
        let mut spans: Vec<(u64, u64)> = live
            .iter()
            .chain(&root.alloc.copies)
            .map(|e| (e.offset, blocks_for(e.len.into())))
            .chain(state.free.iter().map(|r| (r.offset, r.len)))
            .chain(state.pending.iter().map(|p| (p.range.offset, p.range.len)))
            .collect();
        spans.sort_unstable();
        let mut at = DATA_START;
        for (offset, len) in spans {
            assert_eq!(offset, at, "blocks {at}..{offset} are leaked or shared");
            at = offset + len;
        }
        assert_eq!(at, store.data_end().unwrap());
    }

    /// The allocator state is measured, then placed, which can shorten it
    /// (a gap used up is an entry less) to a length that needs a block less.
    /// Stored at its shorter length, the extent would name fewer blocks than
    /// were taken, and the difference would leak at the next commit.
    #[test]
    fn sealed_allocator_state_fills_its_reservation() {
        // The longest record a one-block box holds.
        const ONE_BLOCK: usize = 4096 - 8 - 43 - 4;
        let mut crossed = 0;
        for gaps in 100..200 {
            let (disk, store) = encrypted_store();
            // One-block gaps no two-block state fits in, and two-block gaps
            // that placing the state's copies uses up whole.
            let mut live = Vec::new();
            let mut holes = Vec::new();
            for i in 0..gaps {
                let len = if i < 24 { 8192 } else { 4096 };
                holes.push(store.write_extent(&vec![1; len]).unwrap());
                live.push(store.write_extent(&[2; 4096]).unwrap());
            }
            store.commit(None).unwrap();
            for h in &holes {
                store.free(h).unwrap();
            }
            for _ in 0..ROOT_RING_LEN {
                store.commit(None).unwrap();
            }
            for _ in 0..4 {
                // What the next commit will measure and then store.
                let (bound, placed) = {
                    let g = store.lock().unwrap();
                    let mut a = g.alloc.clone();
                    let seq = g.header.sequence + 1;
                    for c in &g.header.roots[0].alloc.copies {
                        a.free(c.offset, c.len.into(), seq).unwrap();
                    }
                    a.trim_tail();
                    let bound = a.to_state().encode().len();
                    let reserved = blocks_for((bound + 8 + 43 + 4) as u64);
                    a.alloc(reserved);
                    a.alloc(reserved);
                    (bound, a.to_state().encode().len())
                };
                crossed += usize::from(bound > ONE_BLOCK && placed <= ONE_BLOCK);
                store.commit(None).unwrap();
                let reserved = blocks_for((bound + 8 + 43 + 4) as u64);
                for c in &store.header().unwrap().roots[0].alloc.copies {
                    assert_eq!(u64::from(c.len), reserved, "{gaps} gaps");
                }
                assert_no_block_leaks(&store, &live);
            }
            for _ in 0..=ROOT_RING_LEN {
                store.commit(None).unwrap();
                assert_no_block_leaks(&store, &live);
            }
            // The record reads back.
            let state = store.alloc_state().unwrap();
            store.close().unwrap();
            let opts = OpenOptions::default();
            let disk = SimDisk::from_image(disk.image());
            let (store, _) = Store::open_with(disk, opts, &a_key()).unwrap();
            assert_eq!(store.alloc_state().unwrap(), state);
        }
        assert!(crossed > 0, "no record shrank across the block edge");
    }

    /// The extent area grew over the tail copy, but the write that would have
    /// replaced it failed, and a later one keeps the space from going back to
    /// the end of the file. The copy must not stay in the gap: it holds the
    /// key slots of that time.
    #[test]
    fn a_failed_write_over_the_tail_copy_leaves_no_header_in_the_gap() {
        let headers = |image: &[u8]| -> Vec<usize> {
            (0..image.len())
                .step_by(BLOCK_SIZE as usize)
                .filter(|&at| image[at..].starts_with(&chonkfs_format::MAGIC))
                .collect()
        };
        const LEN: u64 = 65_536;
        let (disk, store) = encrypted_store();
        // A lower gap takes the next allocator state, which would otherwise
        // land on the old copy.
        make_gap(&store);
        let old_tail = store.data_end().unwrap();
        // As two threads would: the first allocates, the second allocates and
        // writes, then the first one's write fails.
        let failed = store.lock().unwrap().alloc.alloc(LEN);
        assert_eq!(failed, old_tail);
        store.write_extent(&[7; LEN as usize]).unwrap();
        store.give_back(failed, LEN);
        assert!(headers(&disk.image()).contains(&(old_tail as usize)));
        store.commit(None).unwrap();
        let image = disk.image();
        let tail = image.len() - HEADER_SIZE;
        assert_eq!(headers(&image), [0, HEADER_SIZE, tail]);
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

    /// Commits until the root ring is full, so a free of committed space
    /// waits the whole ring from here on.
    fn fill_ring(store: &Store) {
        for _ in 0..ROOT_RING_LEN {
            store.write_extent(&[9; 10]).unwrap();
            store.commit(None).unwrap();
        }
    }

    fn pending_at(store: &Store, offset: u64) -> Option<u64> {
        let state = store.alloc_state().unwrap();
        state
            .pending
            .iter()
            .find(|p| p.range.offset == offset)
            .map(|p| p.freed_in)
    }

    /// No root references an extent written since the last commit, so its
    /// space is written again by the very next extent.
    #[test]
    fn a_fresh_extent_freed_with_no_pin_is_reused_at_once() {
        let (_disk, store) = new_store();
        fill_ring(&store);
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        store.free(&e).unwrap();
        assert_eq!(pending_at(&store, e.offset), None);
        assert_eq!(store.write_extent(&[3; 5000]).unwrap().offset, e.offset);
    }

    /// Committed space keeps today's rule: it waits until every root in the
    /// ring is at least the freeing commit, `ROOT_RING_LEN` commits.
    #[test]
    fn a_committed_extent_freed_waits_for_the_ring() {
        let (_disk, store) = new_store();
        fill_ring(&store);
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        store.commit(None).unwrap();
        store.free(&e).unwrap();
        let freed_in = store.header().unwrap().sequence + 1;
        for k in 0..ROOT_RING_LEN {
            assert_eq!(pending_at(&store, e.offset), Some(freed_in), "commit {k}");
            assert_ne!(store.write_extent(&[3; 5000]).unwrap().offset, e.offset);
            store.commit(None).unwrap();
        }
        assert_eq!(pending_at(&store, e.offset), None);
        assert_eq!(store.write_extent(&[3; 5000]).unwrap().offset, e.offset);
    }

    /// A header-only commit adds no root, so what was fresh stays fresh.
    #[test]
    fn a_header_only_commit_leaves_fresh_extents_fresh() {
        let (_disk, store) = new_store();
        fill_ring(&store);
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        assert_eq!(store.drop_history().unwrap(), ROOT_RING_LEN - 1);
        store.free(&e).unwrap();
        assert_eq!(pending_at(&store, e.offset), None);
        assert_eq!(store.write_extent(&[3; 5000]).unwrap().offset, e.offset);
    }

    #[test]
    fn a_pin_holds_a_fresh_free_until_it_is_dropped() {
        let (_disk, store) = new_store();
        let pin = store.pin();
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        store.free(&e).unwrap();
        assert_ne!(store.write_extent(&[3; 5000]).unwrap().offset, e.offset);
        drop(pin);
        assert_eq!(store.write_extent(&[3; 5000]).unwrap().offset, e.offset);
    }

    #[test]
    fn a_pin_taken_after_the_free_does_not_hold_it() {
        let (_disk, store) = new_store();
        let early = store.pin();
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        store.free(&e).unwrap();
        let late = store.pin();
        drop(early);
        assert_eq!(store.write_extent(&[3; 5000]).unwrap().offset, e.offset);
        drop(late);
    }

    /// Limbo at a commit is written as that commit's pending frees, read back
    /// by an open; the pin closing afterwards frees nothing early.
    #[test]
    fn limbo_at_a_commit_is_written_as_pending_of_that_commit() {
        let (disk, store) = new_store();
        let pin = store.pin();
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        store.free(&e).unwrap();
        let seq = store.header().unwrap().sequence + 1;
        assert_eq!(pending_at(&store, e.offset), Some(seq));
        assert_eq!(store.commit(None).unwrap(), seq);
        assert_eq!(pending_at(&reopen(&disk, false), e.offset), Some(seq));
        let before = snapshot(&store);
        drop(pin);
        assert_eq!(snapshot(&store), before);
        assert_eq!(pending_at(&store, e.offset), Some(seq));
    }

    #[test]
    fn a_double_free_against_limbo_is_refused_and_changes_nothing() {
        let (_disk, store) = new_store();
        let _pin = store.pin();
        let e = store.write_extent(&[1; 5000]).unwrap();
        store.write_extent(&[2; 10]).unwrap();
        store.free(&e).unwrap();
        let before = snapshot(&store);
        let err = store.free(&e).unwrap_err();
        assert!(
            matches!(&err, StoreError::AllocatorCorrupt(m) if m.contains("limbo")),
            "{err}"
        );
        assert_eq!(snapshot(&store), before);
    }

    /// Pins outlive borrows and threads; on a read-only or poisoned store
    /// they do nothing, and dropping one never panics.
    #[test]
    fn pins_on_read_only_and_poisoned_stores_are_harmless() {
        fn send<T: Send>(_: &T) {}
        let (disk, store) = new_store();
        let ro = reopen(&disk, false);
        let pin = ro.pin();
        send(&pin);
        assert!(
            ro.read_mirrored(&ro.header().unwrap().roots[0].alloc)
                .is_ok()
        );
        drop(pin);

        let held = store.pin();
        store.write_extent(&[1; 10]).unwrap();
        disk.fail_write(0, ErrorKind::Other);
        store.commit(None).unwrap_err();
        assert!(matches!(store.free_bytes(), Err(StoreError::Poisoned)));
        let late = store.pin();
        drop(held);
        drop(late);
        // A pin may outlive its store.
        let orphan = reopen(&disk, false).pin();
        drop(orphan);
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

    mod repair {
        use super::*;

        /// Items for one `restore_extents` call.
        type Batch = Vec<(ExtentRef, Vec<u8>)>;

        fn payload(n: usize) -> Vec<u8> {
            (0..n).map(|i| (i * 31 % 251) as u8).collect()
        }

        /// A closed image with a 5000-byte extent and a mirrored metadata
        /// root, committed twice so the ring holds an older root.
        fn image() -> (Vec<u8>, ExtentRef, MirrorRef) {
            let (disk, store) = new_store();
            let e = store.write_extent(&payload(5000)).unwrap();
            let m = store.write_mirrored(&payload(300)).unwrap();
            store.commit(Some(m)).unwrap();
            store.commit(Some(m)).unwrap();
            store.close().unwrap();
            (disk.image(), e, m)
        }

        fn open(image: Vec<u8>, writable: bool, rollback: usize) -> (Arc<SimDisk>, Store) {
            let disk = SimDisk::from_image(image);
            let (store, _) = Store::open(disk.clone(), OpenOptions { writable, rollback }).unwrap();
            (disk, store)
        }

        fn flipped(image: &[u8], at: u64) -> Vec<u8> {
            let mut img = image.to_vec();
            img[at as usize] ^= 0xff;
            img
        }

        /// `restore_extents` fails with `RestoreRefused` naming `reason`, and
        /// the disk sees no mutating call.
        fn assert_refused(
            disk: &SimDisk,
            store: &Store,
            items: &[(ExtentRef, Vec<u8>)],
            reason: &str,
        ) {
            let (ops, bytes) = (disk.ops(), disk.image());
            match store.restore_extents(items) {
                Err(StoreError::RestoreRefused { reason: got, .. }) => {
                    assert!(got.contains(reason), "{got:?} doesn't say {reason:?}")
                }
                other => panic!("expected a refusal ({reason}), got {other:?}"),
            }
            assert_eq!(disk.ops(), ops);
            assert_eq!(disk.image(), bytes);
        }

        #[test]
        fn a_restored_extent_is_byte_identical_whole_blocks_included() {
            let (good, e, _) = image();
            // One byte of data and one of the padding behind it.
            let bad = flipped(&flipped(&good, e.offset + 1234), e.offset + 5000 + 10);
            let (disk, store) = open(bad, true, 0);
            assert!(store.read_extent(&e).is_err());
            store.restore_extents(&[(e, payload(5000))]).unwrap();
            assert_eq!(store.read_extent(&e).unwrap(), payload(5000));
            // Only the header slots differ: the writable open's own commit.
            assert_eq!(
                disk.image()[DATA_START as usize..],
                good[DATA_START as usize..]
            );
        }

        #[test]
        fn each_refusal_writes_nothing() {
            let (good, e, m) = image();
            let (disk, store) = open(good, true, 0);
            let data = payload(5000);
            let end = store.data_end().unwrap();
            let mut wrong = data.clone();
            wrong[7] ^= 1;
            let cases: Vec<(Batch, &str)> = vec![
                (
                    vec![(
                        ExtentRef {
                            offset: e.offset + 1,
                            ..e
                        },
                        data.clone(),
                    )],
                    "misaligned",
                ),
                (
                    vec![(ExtentRef { offset: 0, ..e }, data.clone())],
                    "header area",
                ),
                (
                    vec![(
                        ExtentRef {
                            offset: u64::MAX - 4095,
                            ..e
                        },
                        data.clone(),
                    )],
                    "beyond the end",
                ),
                (
                    vec![(ExtentRef { slice_id: 1, ..e }, data.clone())],
                    "unknown slice",
                ),
                (
                    vec![(
                        ExtentRef {
                            len: 0,
                            checksum: Checksum::of(&[]),
                            ..e
                        },
                        Vec::new(),
                    )],
                    "empty",
                ),
                (vec![(e, data[..4999].to_vec())], "length"),
                (vec![(e, wrong)], "checksum"),
                (
                    // Inside the file (the tail copy), but past the extent area.
                    vec![(
                        ExtentRef {
                            offset: end,
                            len: 100,
                            checksum: Checksum::of(&data[..100]),
                            ..e
                        },
                        data[..100].to_vec(),
                    )],
                    "past the extent area",
                ),
                (
                    vec![(e, data.clone()), (e, data.clone())],
                    "overlaps another",
                ),
                (
                    // A good item first: the whole batch is refused.
                    vec![(e, data.clone()), (m.copies[0], payload(299))],
                    "length",
                ),
            ];
            for (items, reason) in &cases {
                assert_refused(&disk, &store, items, reason);
            }
        }

        #[test]
        fn read_only_and_poisoned_stores_refuse() {
            let (good, e, _) = image();
            let (disk, store) = open(good.clone(), false, 0);
            assert!(matches!(
                store.restore_extents(&[(e, payload(5000))]),
                Err(StoreError::ReadOnly)
            ));
            assert!(matches!(store.rewrite_tail(), Err(StoreError::ReadOnly)));
            assert_eq!(disk.ops(), 0);

            let (disk, store) = open(good, true, 0);
            disk.fail_write(0, ErrorKind::Other);
            store.commit(None).unwrap_err();
            let ops = disk.ops();
            assert!(matches!(
                store.restore_extents(&[(e, payload(5000))]),
                Err(StoreError::Poisoned)
            ));
            assert_eq!(disk.ops(), ops);
        }

        #[test]
        fn a_failed_restore_write_poisons_the_store() {
            let (good, e, _) = image();
            let (disk, store) = open(good, true, 0);
            disk.fail_write(0, ErrorKind::Other);
            store.restore_extents(&[(e, payload(5000))]).unwrap_err();
            assert!(matches!(store.commit(None), Err(StoreError::Poisoned)));
        }

        /// An older root's allocator copy lies in pending space: restoring it
        /// is what keeps rollback roots repairable.
        #[test]
        fn a_pending_range_restores() {
            let (good, _, _) = image();
            let (_, newest) = open(good.clone(), false, 0);
            let older = newest.header().unwrap().roots[1].alloc;
            let [a, b] = older.copies;
            let bad = flipped(&good, a.offset + 3);
            let (disk, store) = open(bad, true, 0);
            let pending = store.alloc_state().unwrap().pending;
            assert!(
                pending.iter().any(|p| p.range.offset == a.offset),
                "{pending:?}"
            );
            let data = store.read_extent(&b).unwrap();
            store.restore_extents(&[(a, data)]).unwrap();
            store.close().unwrap();
            let (_, old) = open(disk.image(), false, 1);
            assert_eq!(old.read_extent(&a).unwrap(), old.read_extent(&b).unwrap());
        }

        #[test]
        fn a_free_range_is_refused() {
            let (disk, store) = new_store();
            let hole = store.write_extent(&payload(50_000)).unwrap();
            store.write_extent(&[2; 100]).unwrap();
            store.commit(None).unwrap();
            store.free(&hole).unwrap();
            for _ in 0..=ROOT_RING_LEN {
                store.commit(None).unwrap();
            }
            store.close().unwrap();
            let (disk2, store) = open(disk.image(), true, 0);
            let gap = store.alloc_state().unwrap().free[0];
            // A ref that would pass every other check, over the gap's last block.
            let data = payload(100);
            let r = ExtentRef {
                slice_id: SLICE_ID,
                offset: gap.offset + gap.len - BLOCK_SIZE,
                len: 100,
                checksum: Checksum::of(&data),
            };
            assert_refused(&disk2, &store, &[(r, data)], "free space");
        }

        #[test]
        fn read_extent_or_blocks_reads_a_damaged_extent_once() {
            let (good, e, _) = image();
            let (disk, store) = open(good.clone(), false, 0);
            assert!(matches!(
                store.read_extent_or_blocks(&e).unwrap(),
                ExtentRead::Verified(d) if d == payload(5000)
            ));

            let bad = flipped(&good, e.offset + 4100);
            let (disk2, store2) = open(bad.clone(), false, 0);
            let before = disk2.read_bytes();
            let ExtentRead::Damaged { blocks, error } = store2.read_extent_or_blocks(&e).unwrap()
            else {
                panic!("damage not seen")
            };
            assert_eq!(disk2.read_bytes() - before, u64::from(e.len), "one read");
            let at = e.offset as usize;
            let mut second = bad[at + 4096..at + 5000].to_vec();
            second.resize(4096, 0);
            assert_eq!(
                blocks,
                vec![Some(bad[at..at + 4096].to_vec()), Some(second)]
            );
            assert_eq!(
                error.to_string(),
                store2.read_extent(&e).unwrap_err().to_string()
            );
            assert!(matches!(error, StoreError::CorruptExtent { .. }));

            // A bad sector: the blocks are read one by one around it.
            disk.fail_reads(e.offset + 4096..e.offset + 4097, ErrorKind::Other);
            let ExtentRead::Damaged { blocks, error } = store.read_extent_or_blocks(&e).unwrap()
            else {
                panic!("read error not seen")
            };
            assert_eq!(blocks.len(), 2);
            assert_eq!(blocks[0].as_deref(), Some(&good[at..at + 4096]));
            assert_eq!(blocks[1], None);
            assert!(matches!(error, StoreError::Io(_)));
            assert_eq!(
                error.to_string(),
                store.read_extent(&e).unwrap_err().to_string()
            );

            // Bounds failures stay errors.
            let past = ExtentRef {
                offset: u64::MAX - 4095,
                ..e
            };
            assert!(store.read_extent_or_blocks(&past).is_err());
        }

        #[test]
        fn rewrite_tail_after_a_writable_rollback_drops_the_newer_tail() {
            let (disk, store) = new_store();
            store.commit(None).unwrap();
            for i in 0..3u8 {
                store.write_extent(&[i; 50_000]).unwrap();
                store.commit(None).unwrap();
            }
            store.close().unwrap();
            let long = disk.image().len() as u64;
            let (disk, store) = open(disk.image(), true, 2);
            let end = store.data_end().unwrap();
            assert!(end + (HEADER_SIZE as u64) < long, "{end} {long}");
            store.rewrite_tail().unwrap();
            let seq = store.header().unwrap().sequence;
            let copies = store.header_copies().unwrap();
            assert_eq!(copies[2], (HeaderSlot::Tail, Ok(seq)), "{copies:?}");
            assert_eq!(disk.image().len() as u64, end + HEADER_SIZE as u64);
            store.close_keeping_state().unwrap();
            let (_, reopened) = open(disk.image(), false, 0);
            assert_eq!(reopened.data_end().unwrap(), end);
        }

        #[test]
        fn rewrite_tail_refuses_over_uncommitted_extents() {
            let (good, _, _) = image();
            let (disk, store) = open(good, true, 0);
            store.write_extent(&[1; 10]).unwrap();
            let ops = disk.ops();
            assert!(matches!(
                store.rewrite_tail(),
                Err(StoreError::RestoreRefused { .. })
            ));
            assert_eq!(disk.ops(), ops);
        }

        #[test]
        fn close_keeping_state_keeps_open_and_clean() {
            // Open: a writer that never closed.
            let (disk, store) = new_store();
            store.commit(None).unwrap();
            drop(store);
            let (crashed, report) = open_report(disk.image(), true);
            assert!(!report.was_clean);
            let crashed_disk = crashed.0;
            crashed.1.close_keeping_state().unwrap();
            assert!(!open_report(crashed_disk.image(), false).1.was_clean);

            let (good, _, _) = image();
            let ((disk, store), report) = open_report(good.clone(), true);
            assert!(report.was_clean);
            store.close_keeping_state().unwrap();
            assert!(open_report(disk.image(), false).1.was_clean);

            let (disk, store) = open(good, false, 0);
            store.close_keeping_state().unwrap();
            assert_eq!(disk.ops(), 0);
        }

        fn open_report(image: Vec<u8>, writable: bool) -> ((Arc<SimDisk>, Store), OpenReport) {
            let disk = SimDisk::from_image(image);
            let (store, report) = Store::open(
                disk.clone(),
                OpenOptions {
                    writable,
                    rollback: 0,
                },
            )
            .unwrap();
            ((disk, store), report)
        }

        /// The repair hand-over: the exclusive lock of the first open is held
        /// through a read-only pass and the writable reopen, and the read-only
        /// pass writes nothing.
        #[test]
        fn a_handed_over_backing_keeps_the_lock_and_the_bytes() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.chonk");
            let store = Store::create(
                FileBacking::create(&path).unwrap(),
                CreateOptions::default(),
            )
            .unwrap();
            store.write_extent(&payload(9000)).unwrap();
            store.commit(None).unwrap();
            store.close().unwrap();
            let before = std::fs::read(&path).unwrap();
            let locked = || matches!(FileBacking::open(&path, false), Err(StoreError::Locked));

            let backing = FileBacking::open(&path, true).unwrap();
            let (ro, _) = Store::open(backing, OpenOptions::default()).unwrap();
            ro.header_copies().unwrap();
            assert!(locked());
            let backing = ro.into_backing();
            // Through the holder: Windows' lock forbids a second handle's read.
            let mut now = vec![0u8; backing.len().unwrap() as usize];
            backing.read_at(0, &mut now).unwrap();
            assert_eq!(now, before, "read-only wrote");
            assert!(locked());
            let (rw, _) = Store::open(
                backing,
                OpenOptions {
                    writable: true,
                    rollback: 0,
                },
            )
            .unwrap();
            assert!(locked());
            rw.close_keeping_state().unwrap();
            assert!(!locked());
        }
    }
}
