use chonkfs_store::StoreError;
use thiserror::Error;

/// Errors from the metadata layer.
#[derive(Debug, Error)]
pub enum MetaError {
    /// The container failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A structure failed to decode.
    #[error(transparent)]
    Format(#[from] chonkfs_format::FormatError),
    /// redb failed.
    #[error("metadata database error")]
    Db(#[from] redb::Error),
    /// `create` was called on an image that already has metadata.
    #[error("image already has a metadata store")]
    AlreadyExists,
    /// `open` was called on an image without metadata.
    #[error("image has no metadata store")]
    Missing,
    /// The metadata schema is newer than this build understands.
    #[error("metadata schema {found} is newer than supported ({supported})")]
    UnsupportedSchema {
        /// Schema version on disk.
        found: u64,
        /// Newest version this build reads.
        supported: u64,
    },
    /// The page table doesn't fit the logical size it claims.
    #[error("metadata page table is inconsistent: {0}")]
    PageTable(String),
    /// A flush failed halfway; reopen the image.
    #[error("metadata layer is unusable after an earlier write failure; reopen the image")]
    Poisoned,
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, MetaError>;

/// Funnels redb's many error types into [`MetaError::Db`].
pub(crate) fn db_err<E: Into<redb::Error>>(e: E) -> MetaError {
    MetaError::Db(e.into())
}
