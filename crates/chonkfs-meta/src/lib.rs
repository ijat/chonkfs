//! chonkfs metadata store: a redb database living inside the image.
//!
//! redb is embedded through its public `StorageBackend` trait (see
//! [`backend`]), so the B-tree's pages become mirrored, checksummed extents
//! and each [`Meta::commit`] is one crash-safe store commit. Tables for
//! inodes, directory entries and extent maps arrive with the VFS layer; this
//! crate owns the plumbing and the schema version.

mod backend;
mod error;
mod verify;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use chonkfs_store::Store;
use redb::{Database, Durability, ReadableDatabase, TableDefinition, WriteTransaction};

pub use crate::backend::BLOCK_SIZE;
use crate::backend::{Backend, Pages};
use crate::error::db_err;
pub use crate::error::{MetaError, Result};
pub use crate::verify::VerifyReport;

/// Version of the table layout inside redb. Bumped (with a feature bit and a
/// migration) whenever tables or their encodings change.
pub const SCHEMA_VERSION: u64 = 1;

const SCHEMA: TableDefinition<&str, u64> = TableDefinition::new("chonkfs.schema");

/// Every this-many-th write transaction on a handle is durable inside redb;
/// the others are `Durability::None`.
///
/// A non-durable redb commit skips redb's own durability work (the
/// two-phase header write and the allocator-state record), which is most of
/// a small transaction's cost. Nothing reaches the image before the next
/// [`Meta::commit`] anyway, and that publishes everything first. The periodic
/// durable commit is there so redb can reuse pages freed from its last
/// durable root: until one happens it must keep them, and the metadata (and
/// so the image) would grow by every page a long commit window touches.
/// A counter, not a clock, so image bytes depend only on the operations.
pub const DURABLE_EVERY: u64 = 64;

/// The metadata database of an open image.
#[derive(Debug)]
pub struct Meta {
    db: Database,
    backend: Backend,
    store: Arc<Store>,
    repaired: bool,
    /// Write transactions begun on this handle (aborted ones included).
    begun: AtomicU64,
    /// `begun` at the last boundary commit (see `publish`).
    published: AtomicU64,
    /// [`DURABLE_EVERY`], or what a test set; never 0.
    durable_every: u64,
    /// Serialises [`Meta::commit`]s: one boundary commit and flush at a time.
    commit_lock: Mutex<()>,
}

impl Meta {
    /// Creates an empty metadata store in an image that has none, and
    /// commits it.
    pub fn create(store: Arc<Store>) -> Result<Self> {
        if store.meta_root()?.is_some() {
            return Err(MetaError::AlreadyExists);
        }
        let backend = Backend::new(Pages::empty(store.clone()));
        let db = redb::Builder::new()
            .create_with_backend(backend.clone())
            .map_err(db_err)?;
        let meta = Self::assemble(db, backend, store, false);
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
        let root = store.meta_root()?.ok_or(MetaError::Missing)?;
        let backend = Backend::new(Pages::load(store.clone(), root)?);
        let repaired = Arc::new(AtomicBool::new(false));
        let flag = repaired.clone();
        let db = redb::Builder::new()
            .set_repair_callback(move |_| flag.store(true, Ordering::Relaxed))
            .create_with_backend(backend.clone())
            .map_err(db_err)?;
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
        Ok(Self::assemble(
            db,
            backend,
            store,
            repaired.load(Ordering::Relaxed),
        ))
    }

    fn assemble(db: Database, backend: Backend, store: Arc<Store>, repaired: bool) -> Self {
        Self {
            db,
            backend,
            store,
            repaired,
            begun: AtomicU64::new(0),
            published: AtomicU64::new(0),
            durable_every: DURABLE_EVERY,
            commit_lock: Mutex::new(()),
        }
    }

    /// Makes every `every`-th write transaction durable instead of every
    /// [`DURABLE_EVERY`]-th; 1 makes all of them durable (the behaviour
    /// before batching), for comparison tests.
    #[cfg(feature = "testing")]
    pub fn set_durable_every(&mut self, every: std::num::NonZeroU64) {
        self.durable_every = every.get();
    }

    /// The database, for read transactions and table definitions.
    pub fn db(&self) -> &Database {
        &self.db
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
    /// Every [`DURABLE_EVERY`]-th call on this handle is durable inside redb
    /// (with quick repair, which saves redb's allocator state); the others
    /// are not. That only changes what redb does in memory: [`Meta::commit`]
    /// makes all of them durable before it flushes.
    pub fn begin_write(&self) -> Result<WriteTransaction> {
        let mut txn = self.db.begin_write().map_err(db_err)?;
        // Counted while holding redb's writer slot, so the order is the
        // order the transactions run in (I-DET), whatever the threads.
        let n = self.begun.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(self.durable_every) {
            make_boundary(&mut txn)?;
        } else {
            txn.set_durability(Durability::None).map_err(db_err)?;
        }
        Ok(txn)
    }

    /// Makes every finished write transaction durable as one store commit.
    /// Returns the commit's sequence number.
    pub fn commit(&self) -> Result<u64> {
        self.commit_inner(None)
    }

    /// Like [`commit`](Self::commit), and also rewrites every metadata block
    /// that has a copy at offset `above` or higher, so the allocator can put
    /// them in free gaps lower down (the page table and the allocator state
    /// are placed again by every commit anyway). Used to free the tail of the
    /// image for truncation.
    ///
    /// Nothing guarantees success: copies move only if a gap that ends at or
    /// below `above` fits them, so callers make room first. Whatever is left
    /// at or above `above` stays valid where it is.
    pub fn commit_relocating(&self, above: u64) -> Result<u64> {
        self.commit_inner(Some(above))
    }

    fn commit_inner(&self, relocate_above: Option<u64>) -> Result<u64> {
        let _serial = self.commit_lock.lock().map_err(|_| MetaError::Poisoned)?;
        // Not under the pages mutex: the boundary commit writes pages.
        // Holding redb's single writer slot keeps it from writing pages while
        // they are flushed, so the flush captures the boundary (a durable
        // commit; no other can be in flight).
        let quiesce = self.publish()?;
        let root = tracing::trace_span!("meta.flush").in_scope(|| {
            let mut pages = self.backend.pages()?;
            if let Some(above) = relocate_above {
                let moved = pages.mark_relocating(above)?;
                tracing::debug!(moved, above, "relocating metadata blocks");
            }
            pages.flush()
        })?;
        let seq = self.store.commit(Some(root))?;
        quiesce.abort().map_err(db_err)?;
        Ok(seq)
    }

    /// The boundary before every flush: one empty durable commit with quick
    /// repair. It makes every transaction committed so far durable inside
    /// redb, so our pages hold a complete redb commit that needs no repair
    /// on open. Without it a flush would capture only the last durable
    /// commit and lose the non-durable ones after it.
    ///
    /// Skipped when no write transaction began since the last boundary:
    /// redb is still at that durable commit, and an empty commit would only
    /// rewrite pages (so a commit with nothing to do keeps writing nothing).
    ///
    /// Returns a transaction that holds redb's writer slot; the caller
    /// flushes under it and aborts it.
    fn publish(&self) -> Result<WriteTransaction> {
        let mut txn = self.db.begin_write().map_err(db_err)?;
        // Read under the writer slot, where `begin_write` counts.
        let begun = self.begun.load(Ordering::Relaxed);
        if begun == self.published.load(Ordering::Relaxed) {
            return Ok(txn);
        }
        tracing::trace_span!("meta.publish").in_scope(|| {
            make_boundary(&mut txn)?;
            txn.commit().map_err(db_err)
        })?;
        self.published.store(begun, Ordering::Relaxed);
        self.db.begin_write().map_err(db_err)
    }

    /// Makes the boundary commit, closes redb (which records its allocator
    /// state on the way out) and, if writable, commits that final state.
    /// Returns the store so the caller can close it.
    ///
    /// A failed boundary commit is returned before anything is flushed; the
    /// image keeps its last commit. (redb's own close commit only logs a
    /// failure, so it can't stand in for the boundary.)
    pub fn close(self) -> Result<Arc<Store>> {
        // `self` is owned, so no commit can run alongside: no lock needed.
        if self.store.is_writable() {
            self.publish()?.abort().map_err(db_err)?;
        }
        let Self {
            db, backend, store, ..
        } = self;
        drop(db);
        if store.is_writable() {
            let root = backend.pages()?.flush()?;
            store.commit(Some(root))?;
        }
        Ok(store)
    }
}

/// Makes `txn` durable inside redb, with quick repair: redb then saves its
/// allocator state, so a reopen doesn't rebuild it by walking every tree.
fn make_boundary(txn: &mut WriteTransaction) -> Result<()> {
    txn.set_durability(Durability::Immediate).map_err(db_err)?;
    txn.set_quick_repair(true);
    Ok(())
}
