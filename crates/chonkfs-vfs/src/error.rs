//! What a [`Filesystem`](crate::Filesystem) call can fail with.

use thiserror::Error;

/// Result alias for [`Filesystem`](crate::Filesystem) calls.
pub type Result<T> = std::result::Result<T, VfsError>;

/// Why a file-system call failed.
///
/// The variants name POSIX-style conditions without carrying numbers: each
/// adapter maps them to its operating system's error codes (the FUSE adapter
/// to errno), so the core never needs to know what a number means.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum VfsError {
    /// The inode or name doesn't exist.
    #[error("no such file or directory")]
    NotFound,
    /// The name already exists.
    #[error("file exists")]
    Exists,
    /// A directory was needed.
    #[error("not a directory")]
    NotDir,
    /// A non-directory was needed.
    #[error("is a directory")]
    IsDir,
    /// The directory still has entries.
    #[error("directory not empty")]
    NotEmpty,
    /// The name (or symlink target) is too long.
    #[error("name too long")]
    NameTooLong,
    /// The name isn't valid UTF-8, which the volume requires.
    #[error("name is not valid UTF-8")]
    InvalidName,
    /// An argument is malformed or the request makes no sense.
    #[error("invalid argument")]
    InvalidArgument,
    /// The volume or the disk under it is full.
    #[error("no space left on volume")]
    NoSpace,
    /// The volume is mounted read-only.
    #[error("read-only volume")]
    ReadOnly,
    /// The caller may not do this.
    #[error("permission denied")]
    PermissionDenied,
    /// The operation is never allowed on this object (e.g. hard-linking a directory).
    #[error("operation not permitted")]
    NotPermitted,
    /// The extended attribute doesn't exist.
    #[error("no such attribute")]
    NoAttribute,
    /// The extended attribute's value is larger than the volume stores.
    #[error("attribute value too large")]
    AttributeTooLarge,
    /// The hard-link or subdirectory count is at its limit.
    #[error("too many links")]
    TooManyLinks,
    /// The file would grow past the largest supported size.
    #[error("file too large")]
    FileTooLarge,
    /// The volume doesn't implement this operation.
    #[error("operation not supported")]
    Unsupported,
    /// The object is in use (e.g. the root directory).
    #[error("resource busy")]
    Busy,
    /// The handle or inode refers to something that no longer exists.
    #[error("stale handle")]
    Stale,
    /// The file handle wasn't issued by this volume or was already released.
    #[error("bad file handle")]
    BadHandle,
    /// The storage failed or the volume is damaged; the text is for logs.
    #[error("I/O error: {0}")]
    Io(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_texts_are_stable() {
        let cases = [
            (VfsError::NotFound, "no such file or directory"),
            (VfsError::Exists, "file exists"),
            (VfsError::NotEmpty, "directory not empty"),
            (VfsError::InvalidName, "name is not valid UTF-8"),
            (VfsError::NoSpace, "no space left on volume"),
            (VfsError::NoAttribute, "no such attribute"),
            (
                VfsError::Io("disk on fire".into()),
                "I/O error: disk on fire",
            ),
        ];
        for (err, text) in cases {
            assert_eq!(err.to_string(), text);
        }
    }

    #[test]
    fn errors_compare_by_value() {
        assert_eq!(VfsError::Io("a".into()), VfsError::Io("a".into()));
        assert_ne!(VfsError::Io("a".into()), VfsError::Io("b".into()));
    }
}
