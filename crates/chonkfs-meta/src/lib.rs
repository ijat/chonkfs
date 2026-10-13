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

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

/// The metadata database of an open image.
#[derive(Debug)]
pub struct Meta {
    db: Database,
    backend: Backend,
    store: Arc<Store>,
    repaired: bool,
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
        let meta = Self {
            db,
            backend,
            store,
            repaired: false,
        };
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
        Ok(Self {
            db,
            backend,
            store,
            repaired: repaired.load(Ordering::Relaxed),
        })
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
    pub fn begin_write(&self) -> Result<WriteTransaction> {
        let mut txn = self.db.begin_write().map_err(db_err)?;
        txn.set_durability(Durability::Immediate).map_err(db_err)?;
        // Saves redb's allocator state with every commit, so a reopen
        // doesn't have to rebuild it by walking every tree.
        txn.set_quick_repair(true);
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
        // Holding redb's single writer slot keeps it from writing pages while
        // they are flushed, so the flush captures a transaction boundary.
        let quiesce = self.db.begin_write().map_err(db_err)?;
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

    /// Closes redb (which records its allocator state on the way out) and,
    /// if writable, commits that final state. Returns the store so the caller
    /// can close it.
    pub fn close(self) -> Result<Arc<Store>> {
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
