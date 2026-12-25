//! chonkfs metadata store: a redb database living inside the image.
//!
//! redb is embedded through its public `StorageBackend` trait (see
//! [`backend`]), so the B-tree's pages become mirrored, checksummed extents
//! and each [`Meta::commit`] is one crash-safe store commit. Tables for
//! inodes, directory entries and extent maps arrive with the VFS layer; this
//! crate owns the plumbing and the schema version.

mod backend;
mod coding;
mod error;
mod verify;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chonkfs_format::MirrorRef;
use chonkfs_store::Store;
use redb::{
    CompactionError, Database, Durability, ReadableDatabase, TableDefinition, WriteTransaction,
};

pub use crate::backend::BLOCK_SIZE;
use crate::backend::{Backend, Pages};
use crate::error::db_err;
pub use crate::error::{MetaError, Result};
#[cfg(feature = "testing")]
pub use crate::testing::{coded_blocks, decode_coded_block, logical_bytes, seal_logical};
pub use crate::verify::{
    DamageSource, Damaged, ExtraExtents, RootMirrors, VerifyReport, root_mirrors,
};

/// Version of the table layout inside redb. Bumped (with a feature bit and a
/// migration) only when a table every image has changes its encoding. A new
/// table gated by a feature bit joins v1 without a bump: the bit says whether
/// it exists, and a bump would make older builds refuse the image outright,
/// even read-only (FORMAT.md → Metadata).
pub const SCHEMA_VERSION: u64 = 1;

/// Name of the table [`Meta`] keeps its schema version in: one row, `version`.
pub const SCHEMA_TABLE: &str = "chonkfs.schema";

const SCHEMA: TableDefinition<&str, u64> = TableDefinition::new(SCHEMA_TABLE);

/// Bytes of pages redb caches for a [`Meta`] opened to walk an image once from
/// end to end (a conversion and its check): plenty for that, and the same
/// whatever the image's size. redb's own default, 1 GiB, stays for volumes.
pub const WALK_CACHE_BYTES: usize = 4 << 20;

/// The metadata database of an open image.
#[derive(Debug)]
pub struct Meta {
    /// `None` only after [`compact`](Self::compact) closed redb and could
    /// not open it again; every call then fails with
    /// [`MetaError::Poisoned`] and nothing more is flushed.
    db: Option<Database>,
    backend: Backend,
    store: Arc<Store>,
    /// Bytes redb may cache; `None` is redb's default.
    cache: Option<usize>,
    repaired: bool,
    /// Write transactions begun on this handle (aborted ones included),
    /// counted under redb's writer slot. Only `publish` reads it.
    begun: AtomicU64,
    /// `begun` as read under the writer slot of the last boundary commit.
    /// `u64::MAX` (never equal to `begun`) after an open that repaired redb:
    /// the repair commit has no allocator state, so it isn't a boundary.
    published: AtomicU64,
    /// Serialises [`Meta::commit`]s: one boundary commit and flush at a time.
    commit_lock: Mutex<()>,
    #[cfg(feature = "testing")]
    hooks: testing::Hooks,
}

impl Meta {
    /// Creates an empty metadata store in an image that has none, and
    /// commits it.
    pub fn create(store: Arc<Store>) -> Result<Self> {
        Self::create_as(store, None)
    }

    /// [`create`](Self::create), with redb's page cache held to `cache` bytes.
    pub fn create_with_cache(store: Arc<Store>, cache: usize) -> Result<Self> {
        Self::create_as(store, Some(cache))
    }

    fn create_as(store: Arc<Store>, cache: Option<usize>) -> Result<Self> {
        if store.meta_root()?.is_some() {
            return Err(MetaError::AlreadyExists);
        }
        let backend = Backend::new(pages_for(Pages::empty(store.clone()), cache));
        let db = builder(cache)
            .create_with_backend(backend.clone())
            .map_err(db_err)?;
        let meta = Self::assemble(db, backend, store, cache, false);
        let txn = meta.begin_write()?;
        txn.open_table(SCHEMA)
            .map_err(db_err)?
            .insert("version", SCHEMA_VERSION)
            .map_err(db_err)?;
        txn.commit().map_err(db_err)?;
        meta.commit()?;
        Ok(meta)
    }

    /// Opens the metadata store of the image's current root.
    ///
    /// On a read-only store, redb may still write (e.g. repair after a
    /// crash); those writes stay in memory and never reach the image.
    pub fn open(store: Arc<Store>) -> Result<Self> {
        Self::open_as(store, None)
    }

    /// [`open`](Self::open), with redb's page cache held to `cache` bytes
    /// (see [`WALK_CACHE_BYTES`]).
    pub fn open_with_cache(store: Arc<Store>, cache: usize) -> Result<Self> {
        Self::open_as(store, Some(cache))
    }

    fn open_as(store: Arc<Store>, cache: Option<usize>) -> Result<Self> {
        let root = store.meta_root()?.ok_or(MetaError::Missing)?;
        let backend = Backend::new(pages_for(Pages::load(store.clone(), root)?, cache));
        let (db, repaired) = open_db(&backend, cache)?;
        let found = db
            .begin_read()
            .map_err(db_err)?
            .open_table(SCHEMA)
            .map_err(db_err)?
            .get("version")
            .map_err(db_err)?
            .map_or(0, |v| v.value());
        if found > SCHEMA_VERSION {
            return Err(MetaError::UnsupportedSchema {
                found,
                supported: SCHEMA_VERSION,
            });
        }
        Ok(Self::assemble(db, backend, store, cache, repaired))
    }

    fn assemble(
        db: Database,
        backend: Backend,
        store: Arc<Store>,
        cache: Option<usize>,
        repaired: bool,
    ) -> Self {
        Self {
            db: Some(db),
            backend,
            store,
            cache,
            repaired,
            begun: AtomicU64::new(0),
            published: AtomicU64::new(if repaired { u64::MAX } else { 0 }),
            commit_lock: Mutex::new(()),
            #[cfg(feature = "testing")]
            hooks: testing::Hooks::default(),
        }
    }

    /// The database, for read transactions and table definitions.
    /// Fails only after a [`compact`](Self::compact) that couldn't reopen
    /// redb.
    pub fn db(&self) -> Result<&Database> {
        self.db.as_ref().ok_or(MetaError::Poisoned)
    }

    /// The image this metadata lives in.
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Whether redb had to repair itself while opening. Expected to stay
    /// false; true means the last commit captured redb mid-transaction.
    pub fn repaired_on_open(&self) -> bool {
        self.repaired
    }

    /// Starts a write transaction. Its commit is atomic inside redb but
    /// reaches the image only with the next [`Meta::commit`].
    ///
    /// The transaction is durable inside redb with a one-phase commit and
    /// no quick repair: redb skips the allocator-state record and the
    /// second header flush, which is most of a small transaction's cost,
    /// yet pages it frees are reusable by the next transaction, so the
    /// metadata doesn't grow. The allocator state comes back with the
    /// quick-repair boundary [`Meta::commit`] makes before every flush.
    ///
    /// Not `Durability::None`: redb can't reuse pages a non-durable commit
    /// frees from its last durable root until the next durable one, and a
    /// window of them leaves its file (and the stored metadata) larger for
    /// good (DECISIONS.md → Follow-ups — metadata transactions).
    pub fn begin_write(&self) -> Result<WriteTransaction> {
        let mut txn = self.db()?.begin_write().map_err(db_err)?;
        // Counted while holding redb's writer slot, so `publish` reading it
        // under the slot knows exactly whether anything began since its
        // boundary.
        self.begun.fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "testing")]
        if self.hooks.quick_repair_each {
            make_boundary(&mut txn)?;
            return Ok(txn);
        }
        // redb's default, said explicitly so nobody "optimises" it to None.
        txn.set_durability(Durability::Immediate).map_err(db_err)?;
        Ok(txn)
    }

    /// Makes every finished write transaction durable as one store commit.
    /// Returns the commit's sequence number.
    pub fn commit(&self) -> Result<u64> {
        self.commit_inner(None)
    }

    /// Like [`commit`](Self::commit), and also moves every metadata block
    /// that has a copy at offset `above` or higher into free gaps that end
    /// at or below `above` (the page table and the allocator state are
    /// placed again by every commit anyway). Used to free the tail of the
    /// image for truncation.
    ///
    /// A block moves only if the gaps below `above` have room for both its
    /// copies, and its stored bytes are copied as they are; otherwise it
    /// stays, valid, where it is. So no block's copies ever end up higher
    /// than its highest copy was (I-DOWN), whatever their sizes; callers
    /// make room first and pick `above` so that most blocks fit.
    pub fn commit_relocating(&self, above: u64) -> Result<u64> {
        self.commit_inner(Some(above))
    }

    fn commit_inner(&self, relocate_above: Option<u64>) -> Result<u64> {
        let _serial = self.commit_lock.lock().map_err(|_| MetaError::Poisoned)?;
        // Not under the pages mutex: the boundary commit writes pages.
        // Holding redb's single writer slot keeps it from writing pages while
        // they are flushed, so the flush captures the boundary (I-CAPTURE).
        let quiesce = self.publish()?;
        #[cfg(feature = "testing")]
        self.hooks.call("meta:before-flush");
        let root = tracing::trace_span!("meta.flush").in_scope(|| {
            let mut pages = self.backend.pages()?;
            if let Some(above) = relocate_above {
                let marked = pages.mark_relocating(above);
                tracing::debug!(marked, above, "relocating metadata blocks");
            }
            pages.flush()
        })?;
        let seq = self.store.commit(Some(root))?;
        quiesce.abort().map_err(db_err)?;
        Ok(seq)
    }

    /// Returns a transaction holding redb's writer slot, taken while redb's
    /// last commit is a quick-repair boundary with nothing begun after it.
    /// The caller flushes under it and aborts it.
    ///
    /// The boundary is one empty durable commit with quick repair: it
    /// records redb's allocator state, which the one-phase commits of
    /// [`begin_write`](Self::begin_write) delete, so the flushed pages are a
    /// complete redb commit that needs no repair on open.
    ///
    /// Committing the boundary releases the writer slot, and a writer's
    /// one-phase commit can land before it is taken again; flushing then
    /// would capture a commit without allocator state. So it loops until
    /// the slot it takes has seen no `begin_write` since the boundary. No
    /// cap: inside core no writer can run during a commit (the epoch lock),
    /// and a cap could only fail the commit.
    ///
    /// No boundary at all when nothing began since the last one: redb is
    /// still at it, and an empty commit would only rewrite pages (so a
    /// commit with nothing to do keeps writing nothing). After an open that
    /// repaired redb there is no last boundary (the repair commit has no
    /// allocator state), so the first publish always makes one.
    fn publish(&self) -> Result<WriteTransaction> {
        loop {
            let mut txn = self.db()?.begin_write().map_err(db_err)?;
            // Read under the writer slot, where `begin_write` counts: exact.
            let begun = self.begun.load(Ordering::Relaxed);
            if begun == self.published.load(Ordering::Relaxed) {
                return Ok(txn);
            }
            tracing::trace_span!("meta.publish").in_scope(|| {
                make_boundary(&mut txn)?;
                txn.commit().map_err(db_err)
            })?;
            // The `begun` read under this boundary's slot, not an earlier
            // one: a transaction that slipped in before it is covered.
            self.published.store(begun, Ordering::Relaxed);
            #[cfg(feature = "testing")]
            self.hooks.after_boundary();
        }
    }

    /// Logical length of redb's file: what redb has allocated, holes and
    /// its own free pages included (not what the image stores).
    pub fn logical_len(&self) -> Result<u64> {
        Ok(self.backend.pages()?.len_for_verify())
    }

    /// Locations of the metadata blocks as of the last flush, by block
    /// index (`None` = a hole), for callers that plan where blocks can move
    /// ([`commit_relocating`](Self::commit_relocating)) or measure the space
    /// metadata takes. Entries passed the page-table limits when they were
    /// loaded or written.
    pub fn block_mirrors(&self) -> Result<Vec<Option<MirrorRef>>> {
        Ok(self
            .backend
            .pages()?
            .blocks()
            .iter()
            .map(|b| b.map(|b| b.mirror))
            .collect())
    }

    /// Where the page table of the last flush (or of the loaded root) lives.
    pub fn page_table(&self) -> Result<Option<MirrorRef>> {
        Ok(self.backend.pages()?.root())
    }

    /// Makes the next commit store compressed every metadata block that is
    /// stored raw but compresses by at least one 4 KiB extent block, so one
    /// `squeeze --compact` converts an upgraded image fully. Does nothing on
    /// an image without `compressed-meta` or at level `none` (I-NOUPGRADE).
    /// Returns how many blocks the commit will rewrite. Offline only (it
    /// needs `&mut`): the rewritten blocks land wherever the allocator puts
    /// them, so the caller relocates afterwards.
    pub fn recompress(&mut self) -> Result<usize> {
        self.backend.pages()?.mark_recompressing()
    }

    /// Runs redb's own compaction, which moves its pages down and shrinks
    /// its file, then closes redb and opens it again. Returns whether redb
    /// moved anything. Offline only (it needs `&mut`); the store commit is
    /// the caller's.
    ///
    /// The close is the boundary. redb's compaction commits bypass
    /// [`begin_write`](Self::begin_write) (so `publish`'s skip guard would
    /// see nothing new) and record no allocator state
    /// (`redb-4.3.0/src/db.rs`, `Database::compact`), so a flush right
    /// after them would capture an image that needs repair on open.
    /// redb's close records the allocator state in a quick-repair commit
    /// that places its pages lowest-first and trims the file
    /// (`ensure_allocator_state_table_and_trim`), which no public
    /// transaction can do. An ordinary boundary instead finds no free page
    /// (compaction leaves none), so redb doubles its file and lands the
    /// boundary's pages near the new end, where they pin the doubled
    /// length: measured 33.7 MB → 16.1 MB → 32.2 MB, kept through later
    /// commits and the close. The close only logs a failure, so the reopen
    /// checks for it: a reopen that had to repair leaves no last boundary,
    /// and the next publish makes one.
    ///
    /// The next write transaction finds no free page either and grows the
    /// file again (holes, mostly), so a caller that writes after this and
    /// wants the closed image small compacts again just before
    /// [`close`](Self::close), as `squeeze --compact` does.
    ///
    /// Refused, with nothing changed, on a read-only store, and by redb
    /// while a read transaction or a savepoint lives; `Poisoned` after a
    /// failed flush. If redb can't be opened again, every later call fails
    /// with [`MetaError::Poisoned`] and the image keeps its last commit.
    pub fn compact(&mut self) -> Result<bool> {
        if !self.store.is_writable() {
            return Err(MetaError::Store(chonkfs_store::StoreError::ReadOnly));
        }
        // The reopen below would read the table a failed flush left half
        // rewritten, and nothing can be flushed anyway.
        if self.backend.pages()?.is_poisoned() {
            return Err(MetaError::Poisoned);
        }
        let db = self.db.as_mut().ok_or(MetaError::Poisoned)?;
        let compacted = match db.compact() {
            Ok(c) => c,
            // Refusals: redb checks these before it writes anything.
            Err(
                e @ (CompactionError::PersistentSavepointExists
                | CompactionError::EphemeralSavepointExists
                | CompactionError::TransactionInProgress),
            ) => return Err(db_err(e)),
            Err(e) => {
                // redb may have committed some compaction transactions (no
                // allocator state): there is no last boundary any more, so
                // the next publish (a commit or the close) must make one.
                // After an I/O error redb fails every later call (it
                // latches the error), so that publish fails before anything
                // is flushed anyway. This matters for the errors that don't
                // latch (`StorageError::Corrupted`, say a B-tree cycle found
                // by compaction's tree walk): redb keeps working, and a
                // commit without this flag would flush its file as the
                // compaction left it. No test produces one: a page crafted
                // to be invalid makes redb's debug build fail or panic
                // while opening, before any compaction (tests/compact.rs,
                // `a_failed_compaction_…`, covers the I/O case).
                self.published.store(u64::MAX, Ordering::Relaxed);
                return Err(db_err(e));
            }
        };
        // Until the reopen below proves the close's commit landed, the same
        // holds.
        self.published.store(u64::MAX, Ordering::Relaxed);
        tracing::trace_span!("meta.reopen").in_scope(|| {
            drop(self.db.take());
            let (db, repaired) = open_db(&self.backend, self.cache)?;
            self.db = Some(db);
            if repaired {
                tracing::warn!("redb's close after compaction didn't record its state");
            } else {
                // Nothing can begin while `&mut self` is held.
                self.published
                    .store(self.begun.load(Ordering::Relaxed), Ordering::Relaxed);
                #[cfg(feature = "testing")]
                self.hooks.after_boundary();
            }
            Ok(compacted)
        })
    }

    /// Makes the boundary commit, closes redb (which records its allocator
    /// state on the way out) and, if writable, commits that final state.
    /// Returns the store so the caller can close it.
    ///
    /// A failed boundary commit is returned before anything is flushed; the
    /// image keeps its last commit. (redb's own close commit only logs a
    /// failure, so it can't stand in for the boundary.)
    pub fn close(self) -> Result<Arc<Store>> {
        self.close_with_len().map(|(store, _)| store)
    }

    /// [`close`](Self::close), also returning the logical length of redb's
    /// file as closed (what the image's page table describes), for callers
    /// that report it.
    pub fn close_with_len(self) -> Result<(Arc<Store>, u64)> {
        // `self` is owned, so no commit can run alongside: no lock needed.
        if self.store.is_writable() {
            self.publish()?.abort().map_err(db_err)?;
        }
        let Self {
            db, backend, store, ..
        } = self;
        drop(db);
        let len = backend.pages()?.len_for_verify();
        if store.is_writable() {
            let root = backend.pages()?.flush()?;
            store.commit(Some(root))?;
        }
        Ok((store, len))
    }
}

/// A redb builder with its page cache held to `cache` bytes, if given.
fn builder(cache: Option<usize>) -> redb::Builder {
    let mut builder = redb::Builder::new();
    if let Some(bytes) = cache {
        builder.set_cache_size(bytes);
    }
    builder
}

/// `pages` for a redb that caches at most `cache` bytes, if given.
fn pages_for(pages: Pages, cache: Option<usize>) -> Pages {
    if cache.is_some() {
        pages.keep_recent()
    } else {
        pages
    }
}

/// Opens redb on `backend`; also returns whether it had to repair the file
/// (its last commit recorded no allocator state).
fn open_db(backend: &Backend, cache: Option<usize>) -> Result<(Database, bool)> {
    let repaired = Arc::new(AtomicBool::new(false));
    let flag = repaired.clone();
    let db = builder(cache)
        .set_repair_callback(move |_| flag.store(true, Ordering::Relaxed))
        .create_with_backend(backend.clone())
        .map_err(db_err)?;
    Ok((db, repaired.load(Ordering::Relaxed)))
}

/// Makes `txn` durable inside redb, with quick repair: redb then saves its
/// allocator state, so a reopen doesn't rebuild it by walking every tree.
fn make_boundary(txn: &mut WriteTransaction) -> Result<()> {
    txn.set_durability(Durability::Immediate).map_err(db_err)?;
    txn.set_quick_repair(true);
    Ok(())
}

/// Test hooks, compiled only with the `testing` feature.
#[cfg(feature = "testing")]
mod testing {
    use std::fmt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use std::sync::Arc;

    use chonkfs_format::MirrorRef;
    use chonkfs_store::Store;

    use super::Meta;
    use crate::backend::Pages;
    use crate::coding;
    use crate::error::Result;

    /// A test's callback at a named point in `Meta`'s commit protocol.
    pub type RaceHook = Box<dyn Fn(&'static str) + Send + Sync>;

    #[derive(Default)]
    pub(crate) struct Hooks {
        /// Every write transaction is Immediate + quick repair (the
        /// behaviour before one-phase commits), for comparison tests.
        pub(crate) quick_repair_each: bool,
        race_hook: Option<RaceHook>,
        boundaries: AtomicU64,
    }

    impl Hooks {
        /// Counts a boundary commit, then calls the race hook in the gap
        /// between it and the next `begin_write` of `publish`.
        pub(crate) fn after_boundary(&self) {
            self.boundaries.fetch_add(1, Ordering::Relaxed);
            self.call("meta:after-boundary");
        }

        /// Calls the race hook, if any, at the named point.
        pub(crate) fn call(&self, point: &'static str) {
            if let Some(hook) = &self.race_hook {
                hook(point);
            }
        }
    }

    impl fmt::Debug for Hooks {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Hooks")
                .field("quick_repair_each", &self.quick_repair_each)
                .field("race_hook", &self.race_hook.is_some())
                .field("boundaries", &self.boundaries)
                .finish()
        }
    }

    impl Meta {
        /// Makes every write transaction Immediate with quick repair, the
        /// behaviour before one-phase commits, so tests can compare.
        pub fn set_quick_repair_each(&mut self, on: bool) {
            self.hooks.quick_repair_each = on;
        }

        /// Calls `hook` at the points where `Meta` must hold redb's writer
        /// slot or race for it, so a test can widen the window there:
        /// `"meta:after-boundary"` is right after a boundary commit, in the
        /// gap before `publish` takes the slot again; `"meta:before-flush"`
        /// is with the slot held, just before the pages are flushed.
        pub fn set_race_hook(&mut self, hook: impl Fn(&'static str) + Send + Sync + 'static) {
            self.hooks.race_hook = Some(Box::new(hook));
        }

        /// Flushes the pages and commits the store without the boundary
        /// commit, capturing whatever redb last committed (a one-phase commit
        /// has no allocator state), so tests can make an image that needs
        /// redb repair. Never safe beside writers.
        pub fn commit_without_boundary(&self) -> crate::Result<u64> {
            let _serial = self
                .commit_lock
                .lock()
                .map_err(|_| crate::MetaError::Poisoned)?;
            let root = self.backend.pages()?.flush()?;
            Ok(self.store.commit(Some(root))?)
        }

        /// Boundary commits made on this handle so far.
        pub fn boundaries(&self) -> u64 {
            self.hooks.boundaries.load(Ordering::Relaxed)
        }
    }

    /// Seals `logical` as redb's whole file into fresh pages of `store` and
    /// commits their page table as the image's metadata root; returns it.
    /// Lets a fuzzer build an image around arbitrary redb bytes.
    pub fn seal_logical(store: Arc<Store>, logical: &[u8]) -> Result<MirrorRef> {
        Pages::seal(store, logical)
    }

    /// Redb's whole logical file as `meta` reads it, for seeding a fuzzer
    /// from a real image.
    pub fn logical_bytes(meta: &Meta) -> Result<Vec<u8>> {
        meta.backend.pages()?.logical_bytes()
    }

    /// Decodes one metadata block from its codec id, transform id and stored
    /// bytes, with the page-table limits check first and the read-time decode
    /// after, exactly as a load and a page read do.
    pub fn decode_coded_block(codec: u16, transform: u16, stored: &[u8]) -> Result<Vec<u8>> {
        coding::decode_block(codec, transform, stored)
    }

    /// Every committed metadata block of `meta` as (codec id, transform id,
    /// stored bytes), for seeding a fuzzer from a real image.
    pub fn coded_blocks(meta: &Meta) -> Result<Vec<(u16, u16, Vec<u8>)>> {
        meta.backend.pages()?.coded_blocks()
    }
}
