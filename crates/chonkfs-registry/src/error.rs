//! The crate's error type.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Why a registry, status or `key=value` operation failed.
#[derive(Debug, Error)]
pub enum Error {
    /// `HOME` is unset or empty, so the per-user directories can't be named.
    #[error("HOME is not set")]
    HomeNotSet,
    /// Windows: the variable naming the per-user local data folder is unset,
    /// empty or not an absolute path, so the per-user directories can't be
    /// named (no fallback, plan D4). `variable` is its name, which only the
    /// `platform` module knows.
    #[error("{variable} is not set to an absolute path")]
    StateRootNotSet {
        /// The variable.
        variable: &'static str,
    },
    /// This process's id doesn't fit an entry's `pid` field; it is never
    /// truncated or wrapped.
    #[error("process id {pid} doesn't fit in the mount registry")]
    PidOutOfRange {
        /// The process id.
        pid: u32,
    },
    /// A file operation failed; `what` is the verb (`create`, `write`,
    /// `remove`, `read`, `resolve`).
    #[error("can't {what} {}", .path.display())]
    Io {
        /// What was being done to `path`.
        what: &'static str,
        /// The path acted on.
        path: PathBuf,
        /// The underlying failure.
        #[source]
        source: io::Error,
    },
    /// A key is empty or holds `=`, `\n` or `\r`.
    #[error("key {key:?} can't be written: it is empty or holds `=` or a line break")]
    BadKey {
        /// The offending key.
        key: String,
    },
    /// A value holds `\n` or `\r`.
    #[error("the value of {key:?} can't be written: it holds a line break")]
    BadValue {
        /// The key whose value it is.
        key: String,
    },
    /// A key occurs twice in one record.
    #[error("key {key:?} occurs twice")]
    DuplicateKey {
        /// The repeated key.
        key: String,
    },
    /// A record has no pairs; it would read back as an empty line.
    #[error("a record needs at least one pair")]
    EmptyRecord,
    /// A path holds a line break, which a `key=value` file can't store.
    #[error("path {path:?} holds a line break, which the mount registry can't store")]
    PathLineBreak {
        /// The offending path.
        path: PathBuf,
    },
    /// A path is not UTF-8, which a `key=value` file can't store.
    #[error("path {path:?} is not UTF-8, which the mount registry can't store")]
    PathNotUtf8 {
        /// The offending path.
        path: PathBuf,
    },
    /// A file is not in the `key=value` format.
    #[error("{} is malformed: {source}", .path.display())]
    Malformed {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        #[source]
        source: crate::kv::Malformed,
    },
    /// A file is not UTF-8.
    #[error("{} is not UTF-8", .path.display())]
    NotUtf8 {
        /// The file.
        path: PathBuf,
    },
    /// A file is larger than the reader accepts.
    #[error("{} is larger than {limit} bytes", .path.display())]
    TooLarge {
        /// The file.
        path: PathBuf,
        /// The reader's limit in bytes.
        limit: usize,
    },
}

impl Error {
    pub(crate) fn io(what: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            what,
            path: path.into(),
            source,
        }
    }
}
