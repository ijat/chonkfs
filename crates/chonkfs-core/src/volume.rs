//! The volume: ownership of the metadata store, the epoch lock every mutation
//! runs under, and format/open/init/destroy/close. Commits are in `commit.rs`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use chonkfs_format::{
    Checksum, FIRST_INO, FileKind, InodeRecord, MAX_NAME_LEN, NEXT_INO_KEY, ROOT_INO, SUPER_TABLE,
    Timestamp, inode_key,
};
use chonkfs_meta::Meta;
use chonkfs_store::ReadPin;
use chonkfs_vfs::{StatFs, VfsError};
use redb::{ReadTransaction, ReadableDatabase, ReadableTableMetadata, TableError};

use crate::cache::PackCache;
use crate::clock::{Clock, SystemClock};
use crate::commit::{Committer, Tickets, Window};
use crate::error::{CoreError, Result, vfs};
use crate::handles::Handles;
use crate::inode::ts_in;
use crate::locks::InodeLocks;
use crate::pipeline::Pipeline;
use crate::refs::Refs;
use crate::schema::{SUPER, Tables, View};
use crate::squeeze::{Activity, BackgroundSqueeze, BackgroundStatus, Memo, Squeezer};

/// Who owns the root directory of a new volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    /// User id.
    pub uid: u32,
    /// Group id.
    pub gid: u32,
}

/// Settings for [`Volume::open`].
#[derive(Debug, Clone)]
pub struct VolumeOptions {
    /// Where timestamps come from.
    pub clock: Arc<dyn Clock>,
    /// Longest time a changed volume goes without a commit while it is busy
    /// (from its first uncommitted change). Used by the committer `init`
    /// starts.
    pub commit_interval: Duration,
    /// How long the volume must be quiet after a change before the committer
    /// commits it: short enough that a saved file is durable soon after the
    /// save, long enough that a burst of writes shares one commit.
    pub settle: Duration,
    /// Commit before every mutating call returns (`chonkfs mount --sync`):
    /// durable on return, at the cost of one commit per mutation, shared by
    /// concurrent callers.
    pub sync: bool,
    /// Bytes of decoded packs kept in memory (least recently used out first);
    /// 0 turns the cache off.
    pub pack_cache_bytes: u64,
    /// Squeeze in the background while the mounted volume is idle (started
    /// by `init`); `None`, the default, never does. `chonkfs mount` turns it
    /// on unless given `--no-squeeze`.
    pub background_squeeze: Option<BackgroundSqueeze>,
}

impl Default for VolumeOptions {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            commit_interval: Duration::from_secs(5),
            settle: Duration::from_secs(1),
            sync: false,
            pack_cache_bytes: 32 << 20,
            background_squeeze: None,
        }
    }
}

/// What a mutation's closure reports back to [`Shared::mutate_if`].
pub(crate) enum Outcome<T> {
    /// The transaction changed something: commit it.
    Changed(T),
    /// Nothing changed: abort the transaction, leave the volume clean.
    Unchanged(T),
}

/// State shared by every call, and (later) by the background committer.
pub(crate) struct Shared {
    pub meta: Meta,
    pub clock: Arc<dyn Clock>,
    pub case_sensitive: bool,
    pub read_only: bool,
    /// The image has the `packed` feature (read from the header at open; only
    /// `chonkfs upgrade` changes it, on an unmounted image).
    pub packed: bool,
    /// The image has the `recovery` feature and `packed` (the rows describe
    /// packs): `fs.recovery` is opened and kept. Set at open, like `packed`.
    pub recovery: bool,
    /// How much parity each pack gets, as a percentage of its blocks: the
    /// header's value when `recovery`, else 0. Settings never change after
    /// `create`.
    pub recovery_percent: u8,
    /// Packs repack left alone because moving them would make them bigger,
    /// and their live bytes then: the next passes skip them until those
    /// change. For this open only; the format doesn't record it.
    pub repack_left_alone: Mutex<Memo<u64, u32>>,
    /// Squeeze units left alone because their pack would have grown the image,
    /// by file and offset, with what they were known by then: the next passes
    /// skip them until that changes. For this open only; the format doesn't
    /// record it. Only the squeeze engine touches it, one pass at a time.
    pub units_left_alone: Mutex<Memo<(u64, u64), Checksum>>,
    /// The image's codecs and transforms.
    pub pipeline: Pipeline,
    /// Decoded packs, so small reads inside one pack decode it once.
    pub cache: PackCache,
    /// Damaged packs a read rebuilt from their recovery data since open (one
    /// per decode; a healed pack stays cached and isn't counted again).
    pub healed: AtomicU64,
    /// Read side: held by every mutation for its whole body. Write side: held
    /// by commits, so a commit never captures half an operation.
    pub epoch: RwLock<()>,
    /// Something changed since the last commit. Set inside the epoch section
    /// right after each transaction commits; cleared under the write lock.
    pub dirty: AtomicBool,
    /// Squeeze changed something since the last commit. Like `dirty`, but it
    /// never arms the committer (I-RING): the squeeze engine commits its own
    /// changes, and any commit captures them (see `commit_exclusive`).
    pub bg_dirty: AtomicBool,
    /// Held by the one squeeze engine running on this volume.
    pub squeeze_lock: Mutex<()>,
    /// When the last request but `statfs` arrived (background squeeze).
    pub activity: Activity,
    /// Change times since the last commit, for the committer's deadlines.
    pub window: Window,
    /// An orphan may have become purgeable since the last commit.
    pub purge_pending: AtomicBool,
    /// Serialises commits; see `commit_now`.
    pub commit_mutex: Mutex<()>,
    pub tickets: Mutex<Tickets>,
    /// Set once a commit failed: the store is poisoned, mutations fail.
    pub failed: OnceLock<String>,
    pub settle: Duration,
    pub interval: Duration,
    pub sync: bool,
    pub refs: Refs,
    pub handles: Handles,
    /// Serialises writes and truncates per file (data path only).
    pub locks: InodeLocks,
    #[cfg(any(test, feature = "testing"))]
    pub race_hook: Mutex<Option<crate::commit::RaceHook>>,
    /// Second read attempts (a stale snapshot met a reused extent), counted
    /// so tests can show the read pin keeps them at zero.
    #[cfg(any(test, feature = "testing"))]
    pub stale_reads: AtomicU64,
}

/// A redb read snapshot together with the store read pin taken before it
/// opened. It dereferences to [`ReadTransaction`]; fields drop in order, so
/// the transaction closes before the pin releases what it held.
pub struct ReadSnapshot {
    txn: ReadTransaction,
    _pin: ReadPin,
}

impl std::ops::Deref for ReadSnapshot {
    type Target = ReadTransaction;

    fn deref(&self) -> &ReadTransaction {
        &self.txn
    }
}

impl Shared {
    pub fn now(&self) -> Result<Timestamp> {
        ts_in(self.clock.now())
    }

    /// Opens a lock-free metadata snapshot that holds a store read pin.
    ///
    /// The pin is taken first, so every extent the snapshot maps was either
    /// live when the pin opened or freed after it, and a fresh range freed
    /// meanwhile stays in the store's limbo until the snapshot drops. This is
    /// the only way core opens a snapshot that can map extents (`fsck` opens
    /// its own on `&mut Meta`, with no writer beside it).
    pub fn read_txn(&self) -> Result<ReadSnapshot> {
        let _span = tracing::trace_span!("redb.begin_read").entered();
        let pin = self.meta.store().pin();
        let txn = self.meta.db()?.begin_read()?;
        Ok(ReadSnapshot { txn, _pin: pin })
    }

    /// Runs `op` as one mutation: the epoch read lock, then exactly one redb
    /// write transaction (I-ATOMIC). The transaction commits if `op` returns
    /// `Ok` and aborts if it returns an error, so a failed call changes nothing.
    ///
    /// `op` must not call `mutate` itself: a second epoch read lock would
    /// deadlock behind a waiting commit (I-EPOCH). Helpers take the tables.
    pub fn mutate<T>(&self, op: impl FnOnce(&mut Tables<'_>) -> Result<T>) -> Result<T> {
        self.mutate_if(|t| op(t).map(Outcome::Changed))
    }

    /// Like [`mutate`](Self::mutate), but `op` may report that it changed nothing.
    pub fn mutate_if<T>(
        &self,
        op: impl FnOnce(&mut Tables<'_>) -> Result<Outcome<T>>,
    ) -> Result<T> {
        self.epoch_section(|| self.run_txn(op))
    }

    /// Runs `body` holding the epoch read lock: no commit can start until it
    /// returns. This is the only place the read lock is taken.
    ///
    /// Operations that must do work before their transaction (the data path
    /// writes extents first, under an inode lock) use it directly and call
    /// [`run_txn`](Self::run_txn) once inside; everything else uses
    /// [`mutate`](Self::mutate). `body` must not call back into either, nor
    /// commit; both return [`CoreError::LockOrder`] instead of deadlocking.
    ///
    /// Once a commit has failed, fails with [`CoreError::Failed`] without
    /// waiting for anything.
    pub fn epoch_section<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        if self.read_only {
            return vfs(VfsError::ReadOnly);
        }
        self.check_failed()?;
        let _epoch = self.enter_epoch()?;
        // The commit this call may have waited for can have failed.
        self.check_failed()?;
        body()
    }

    /// The one write transaction of an operation; see [`mutate_if`](Self::mutate_if).
    /// Must run inside [`epoch_section`](Self::epoch_section).
    pub fn run_txn<T>(&self, op: impl FnOnce(&mut Tables<'_>) -> Result<Outcome<T>>) -> Result<T> {
        self.run_txn_noting(op, Self::note_change)
    }

    /// Like [`run_txn`](Self::run_txn), for squeeze: a committed change sets
    /// `bg_dirty` instead of arming the committer (I-RING).
    pub fn run_background_txn<T>(
        &self,
        op: impl FnOnce(&mut Tables<'_>) -> Result<Outcome<T>>,
    ) -> Result<T> {
        self.run_txn_noting(op, Self::note_background_change)
    }

    /// The transaction of `run_txn`; `note` records a committed change.
    fn run_txn_noting<T>(
        &self,
        op: impl FnOnce(&mut Tables<'_>) -> Result<Outcome<T>>,
        note: fn(&Self),
    ) -> Result<T> {
        let _span = tracing::trace_span!("core.write_txn").entered();
        let txn = tracing::trace_span!("redb.begin_write").in_scope(|| self.meta.begin_write())?;
        let outcome = {
            let mut tables = Tables::open(&txn, self.packed, self.recovery)?;
            op(&mut tables)
        };
        match outcome {
            Ok(Outcome::Changed(v)) => {
                tracing::trace_span!("redb.commit").in_scope(|| txn.commit())?;
                // Inside the epoch section, so a commit can't slip in between
                // and miss this change.
                note(self);
                Ok(v)
            }
            Ok(Outcome::Unchanged(v)) => {
                txn.abort()?;
                Ok(v)
            }
            Err(e) => {
                if let Err(abort) = txn.abort() {
                    tracing::warn!(error = %abort, "aborting a failed transaction failed");
                }
                Err(e)
            }
        }
    }

    /// Volume-wide space and limits.
    pub fn statfs(&self) -> Result<StatFs> {
        const BLOCK: u64 = 4096;
        /// Inodes the volume could still name; the count is not a real limit.
        const FILES_FREE: u64 = 1 << 32;
        let store = self.meta.store();
        let (free, avail) = match store.host_space()? {
            Some(h) => (h.free / BLOCK, h.avail / BLOCK),
            None => {
                let free = store.free_bytes()? / BLOCK;
                (free, free)
            }
        };
        let txn = self.read_txn()?;
        let v = View::open(&txn)?;
        Ok(StatFs {
            block_size: BLOCK as u32,
            blocks: store.data_end()? / BLOCK + free,
            blocks_free: free,
            blocks_avail: avail,
            files: v.inode.len()? + FILES_FREE,
            files_free: FILES_FREE,
            name_max: MAX_NAME_LEN as u32,
            read_only: self.read_only,
        })
    }
}

/// An open chonkfs file system. Implements [`chonkfs_vfs::Filesystem`].
///
/// Dropping a volume without [`close`](Self::close) stops its committer and
/// commits nothing more, like a crash: the image keeps its last commit.
pub struct Volume {
    /// Declared first so it is stopped (its thread joined) before the
    /// committer: a pass may still commit, and its thread holds `shared`.
    pub(crate) squeezer: Squeezer,
    /// Declared before `shared` so it is dropped (and its thread, which holds
    /// a reference to `shared`, joined) before `shared`.
    pub(crate) committer: Committer,
    pub(crate) shared: Arc<Shared>,
}

impl std::fmt::Debug for Volume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Volume")
            .field("case_sensitive", &self.shared.case_sensitive)
            .field("read_only", &self.shared.read_only)
            .finish_non_exhaustive()
    }
}

impl Volume {
    /// Creates the file-system tables and the root directory in a metadata
    /// store that has none, and commits.
    pub fn format(meta: &Meta, owner: Owner, clock: &dyn Clock) -> Result<()> {
        if !meta.store().is_writable() {
            return vfs(VfsError::ReadOnly);
        }
        let now = ts_in(clock.now())?;
        let txn = meta.begin_write()?;
        if txn
            .list_tables()?
            .any(|t| redb::TableHandle::name(&t) == SUPER_TABLE)
        {
            txn.abort()?;
            return Err(CoreError::AlreadyFormatted);
        }
        {
            let features = meta.store().features()?;
            let mut t = Tables::open(&txn, features.is_packed(), features.has_recovery())?;
            let root = InodeRecord {
                kind: FileKind::Dir,
                perm: 0o755,
                uid: owner.uid,
                gid: owner.gid,
                nlink: 2,
                flags: 0,
                size: 0,
                rdev: 0,
                parent: ROOT_INO,
                atime: now,
                mtime: now,
                ctime: now,
                btime: now,
            };
            t.inode
                .insert(inode_key(ROOT_INO).as_slice(), root.encode().as_slice())?;
            t.sup.insert(NEXT_INO_KEY, FIRST_INO)?;
        }
        txn.commit()?;
        meta.commit()?;
        Ok(())
    }

    /// Opens the file system of `meta`.
    ///
    /// Reads whether names are case-sensitive from the image header, and (if
    /// the store is writable) purges every inode that was unlinked but not yet
    /// deleted when the image was last open, committing if there were any.
    /// Starts no threads.
    pub fn open(meta: Meta, opts: VolumeOptions) -> Result<Self> {
        // No read pin: the volume is not built yet, so nothing runs beside
        // this read of one table, and no extent is mapped.
        match meta.db()?.begin_read()?.open_table(SUPER) {
            Ok(_) => {}
            Err(TableError::TableDoesNotExist(_)) => return Err(CoreError::NoFileSystem),
            Err(e) => return Err(e.into()),
        }
        let case_sensitive = meta.store().header()?.settings.case_sensitive;
        let read_only = !meta.store().is_writable();
        let features = meta.store().features()?;
        let packed = features.is_packed();
        let recovery = packed && features.has_recovery();
        let recovery_percent = if recovery {
            meta.store().header()?.settings.recovery_percent
        } else {
            0
        };
        let pipeline = Pipeline::for_store(meta.store());
        let shared = Arc::new(Shared {
            meta,
            clock: opts.clock,
            case_sensitive,
            read_only,
            packed,
            recovery,
            recovery_percent,
            repack_left_alone: Mutex::default(),
            units_left_alone: Mutex::default(),
            pipeline,
            cache: PackCache::new(opts.pack_cache_bytes),
            healed: AtomicU64::new(0),
            epoch: RwLock::new(()),
            dirty: AtomicBool::new(false),
            bg_dirty: AtomicBool::new(false),
            squeeze_lock: Mutex::new(()),
            activity: Activity::default(),
            window: Window::default(),
            purge_pending: AtomicBool::new(false),
            commit_mutex: Mutex::new(()),
            tickets: Mutex::new(Tickets::default()),
            failed: OnceLock::new(),
            settle: opts.settle,
            interval: opts.commit_interval,
            sync: opts.sync,
            refs: Refs::default(),
            handles: Handles::default(),
            locks: InodeLocks::default(),
            #[cfg(any(test, feature = "testing"))]
            race_hook: Mutex::new(None),
            #[cfg(any(test, feature = "testing"))]
            stale_reads: AtomicU64::new(0),
        });
        if !read_only && shared.purge_orphans()? > 0 {
            shared.meta.commit()?;
        }
        Ok(Self {
            squeezer: Squeezer::new(opts.background_squeeze),
            committer: Committer::default(),
            shared,
        })
    }

    /// Makes every change so far durable: returns after a commit that began
    /// after this call (or nothing, if the volume is clean). Concurrent
    /// callers share commits.
    pub fn commit_now(&self) -> Result<()> {
        self.shared.commit_now()
    }

    /// Starts the background committer and, if enabled, the background
    /// squeeze service (`Filesystem::init`). A read-only volume needs
    /// neither.
    pub(crate) fn start(&self) -> Result<()> {
        if !self.shared.read_only {
            self.committer.start(self.shared.clone())?;
        }
        // On a read-only volume this only records why it isn't running.
        self.squeezer.start(self.shared.clone())
    }

    /// What the background squeeze service is doing, for a status display.
    pub fn background_squeeze(&self) -> BackgroundStatus {
        self.squeezer.status(&self.shared.activity)
    }

    /// How many times a read served a damaged pack from its recovery data
    /// since this volume opened, for a status display: anything above 0
    /// means the image needs `chonkfs scrub`.
    pub fn healed_reads(&self) -> u64 {
        self.shared.healed.load(Ordering::Relaxed)
    }

    /// How many metadata reads the store served from a mirror's second copy
    /// since this volume opened, for a status display: anything above 0 means
    /// the image needs `chonkfs scrub`.
    ///
    /// # Errors
    ///
    /// If the store is poisoned.
    pub fn degraded_reads(&self) -> Result<u64> {
        Ok(self.shared.meta.store().degraded_reads()?)
    }

    /// The image's latest commit number and where its data ends (the file
    /// is about that long), for a status display.
    pub fn image_position(&self) -> Result<(u64, u64)> {
        let store = self.shared.meta.store();
        Ok((store.header()?.sequence, store.data_end()?))
    }

    /// Ends the session (`Filesystem::destroy`): stops the background
    /// squeeze service, then the committer, and forgets every reference and
    /// handle, since a forced unmount sends no `release` (P11). The next
    /// commit or `close` purges every orphan.
    pub(crate) fn end_session(&self) {
        self.squeezer.stop();
        self.committer.stop();
        self.shared.refs.clear();
        self.shared.handles.clear();
        if !self.shared.read_only {
            self.shared.hint_purge();
        }
    }

    /// Closes the volume: stops the background squeeze service and the
    /// committer (in that order), releases every reference and
    /// handle, deletes the unlinked inodes, commits and marks the image
    /// cleanly closed.
    ///
    /// Fails with [`CoreError::InUse`] while another owner (a running mount)
    /// still holds the volume. After a failed commit it commits nothing and
    /// returns that failure: the image keeps its last good commit.
    pub fn close(self) -> Result<()> {
        let Self {
            squeezer,
            committer,
            shared,
        } = self;
        drop(squeezer);
        drop(committer);
        let shared = Arc::try_unwrap(shared).map_err(|_| CoreError::InUse)?;
        shared.check_failed()?;
        shared.refs.clear();
        shared.handles.clear();
        if !shared.read_only {
            shared.purge_orphans()?;
        }
        let store = shared.meta.close()?;
        Arc::into_inner(store).ok_or(CoreError::InUse)?.close()?;
        Ok(())
    }
}
