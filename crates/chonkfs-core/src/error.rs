//! Errors inside the core, and the single place they become [`VfsError`]s.

use std::io::ErrorKind;

use chonkfs_codec::CodecError;
use chonkfs_format::FormatError;
use chonkfs_meta::MetaError;
use chonkfs_store::StoreError;
use chonkfs_vfs::VfsError;
use redb::{CommitError, StorageError, TableError, TransactionError};
use thiserror::Error;

/// What can go wrong below the [`Filesystem`](chonkfs_vfs::Filesystem) trait.
///
/// File-system conditions a caller can act on travel as [`CoreError::Vfs`]
/// and pass through unchanged; everything else is infrastructure failing and
/// reaches the adapter as an I/O error (see the `VfsError` conversion).
#[derive(Debug, Error)]
pub enum CoreError {
    /// A POSIX-style condition: the request itself was wrong.
    #[error(transparent)]
    Vfs(#[from] VfsError),
    /// The container failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The metadata layer failed.
    #[error(transparent)]
    Meta(#[from] MetaError),
    /// A stored record failed to decode.
    #[error(transparent)]
    Format(#[from] FormatError),
    /// redb failed.
    #[error("metadata database error")]
    Db(#[from] redb::Error),
    /// The image has no file-system tables.
    #[error("the image has no file system (created before the file system existed); recreate it")]
    NoFileSystem,
    /// `format` was called on an image that already has a file system.
    #[error("the image already has a file system")]
    AlreadyFormatted,
    /// The tables contradict each other.
    #[error("file system is damaged: {0}")]
    Corrupt(String),
    /// An extent was stored with a codec this build doesn't know.
    #[error("an extent uses codec {0}, which needs a newer chonkfs")]
    UnsupportedCodec(u16),
    /// An extent was stored with a transform this build doesn't know.
    #[error("an extent uses transform {0}, which needs a newer chonkfs")]
    UnsupportedTransform(u16),
    /// The volume is still shared; it can only be closed by its last owner.
    #[error("the volume is still in use")]
    InUse,
    /// A commit failed earlier: the volume accepts no more changes until it
    /// is reopened, which rolls it back to its last good commit.
    #[error("an earlier commit failed ({0}); remount to continue")]
    Failed(String),
    /// A bug: a lock was requested in an order that would deadlock (a nested
    /// epoch section, or a commit from inside one). Refused instead.
    #[error("internal lock-order violation: {0}")]
    LockOrder(&'static str),
    /// The operation needs the `packed` feature, which the image lacks.
    #[error("the image doesn't have the packed feature; run `chonkfs upgrade` first")]
    NeedsUpgrade,
    /// A background squeeze pass ended early: a request arrived, or the
    /// volume is shutting down. What it applied so far stays (each apply is
    /// whole); the next pass picks up the rest.
    #[error("the background pass was interrupted")]
    Interrupted,
    /// A scrub's writable reopen didn't find the image its read-only pass
    /// planned from (another ring or sequence): nothing was restored.
    #[error("the image changed while it was being scrubbed; nothing was repaired")]
    ImageChanged,
    /// A volume thread (the committer, a squeeze worker) could not be started.
    #[error("starting a volume thread failed")]
    Thread(#[source] std::io::Error),
}

impl From<CodecError> for CoreError {
    /// An unknown id is a typed "needs a newer chonkfs"; every other failure
    /// means the stored bytes aren't what the record claims.
    fn from(e: CodecError) -> Self {
        match e {
            CodecError::UnknownCodec(id) => Self::UnsupportedCodec(id),
            CodecError::UnknownTransform(id) => Self::UnsupportedTransform(id),
            e @ CodecError::WrongTransform(_) => Self::Corrupt(e.to_string()),
            other => Self::Corrupt(format!("pack: {other}")),
        }
    }
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, CoreError>;

/// Funnels redb's per-operation error types into [`CoreError::Db`].
macro_rules! from_redb {
    ($($ty:ty),+) => {$(
        impl From<$ty> for CoreError {
            fn from(e: $ty) -> Self {
                Self::Db(e.into())
            }
        }
    )+};
}
from_redb!(TableError, StorageError, TransactionError, CommitError);

/// Shorthand for the many `Err(VfsError::X.into())` returns.
pub(crate) fn vfs<T>(e: VfsError) -> Result<T> {
    Err(CoreError::Vfs(e))
}

fn is_full(e: &std::io::Error) -> bool {
    e.kind() == ErrorKind::StorageFull
}

fn store_is_full(e: &StoreError) -> bool {
    matches!(e, StoreError::Io(io) if is_full(io))
}

impl From<CoreError> for VfsError {
    /// The one place core errors become adapter-facing ones. Semantic errors
    /// map one to one, a full disk becomes `NoSpace`, a read-only store
    /// `ReadOnly`; everything else is logged and reported as `Io`.
    fn from(e: CoreError) -> Self {
        match e {
            CoreError::Vfs(v) => v,
            CoreError::Store(StoreError::ReadOnly)
            | CoreError::Meta(MetaError::Store(StoreError::ReadOnly)) => Self::ReadOnly,
            CoreError::Store(ref s) | CoreError::Meta(MetaError::Store(ref s))
                if store_is_full(s) =>
            {
                Self::NoSpace
            }
            CoreError::Db(redb::Error::Io(ref io)) if is_full(io) => Self::NoSpace,
            other => {
                tracing::error!(error = ?other, "file-system call failed");
                Self::Io(other.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    fn full() -> io::Error {
        io::Error::from(ErrorKind::StorageFull)
    }

    #[test]
    fn semantic_errors_pass_through() {
        for v in [VfsError::NotFound, VfsError::Exists, VfsError::NotEmpty] {
            assert_eq!(VfsError::from(CoreError::Vfs(v.clone())), v);
        }
    }

    #[test]
    fn full_disk_is_no_space_at_every_layer() {
        let cases = [
            CoreError::Store(StoreError::Io(full())),
            CoreError::Meta(MetaError::Store(StoreError::Io(full()))),
            CoreError::Db(redb::Error::Io(full())),
        ];
        for c in cases {
            assert_eq!(VfsError::from(c), VfsError::NoSpace);
        }
    }

    #[test]
    fn read_only_store_is_read_only() {
        assert_eq!(
            VfsError::from(CoreError::Store(StoreError::ReadOnly)),
            VfsError::ReadOnly
        );
        assert_eq!(
            VfsError::from(CoreError::Meta(MetaError::Store(StoreError::ReadOnly))),
            VfsError::ReadOnly
        );
    }

    #[test]
    fn codec_errors_keep_unknown_ids_typed() {
        assert!(matches!(
            CoreError::from(CodecError::UnknownCodec(9)),
            CoreError::UnsupportedCodec(9)
        ));
        assert!(matches!(
            CoreError::from(CodecError::UnknownTransform(4)),
            CoreError::UnsupportedTransform(4)
        ));
        for e in [
            CodecError::TooLarge,
            CodecError::Corrupt("x".into()),
            CodecError::VerifyFailed,
        ] {
            assert!(matches!(CoreError::from(e), CoreError::Corrupt(_)));
        }
    }

    #[test]
    fn everything_else_is_io() {
        assert!(matches!(
            VfsError::from(CoreError::Corrupt("x".into())),
            VfsError::Io(_)
        ));
        assert!(matches!(
            VfsError::from(CoreError::Store(StoreError::Poisoned)),
            VfsError::Io(_)
        ));
        assert!(matches!(
            VfsError::from(CoreError::Store(StoreError::Io(io::Error::other("x")))),
            VfsError::Io(_)
        ));
    }
}
