use thiserror::Error;

/// Why an on-disk structure could not be decoded.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FormatError {
    /// The input ended before the structure did.
    #[error("{what}: truncated (needed {needed} more bytes)")]
    Truncated {
        /// Structure being decoded.
        what: &'static str,
        /// Bytes missing.
        needed: usize,
    },
    /// The magic bytes don't match: not a chonkfs structure at all.
    #[error("{what}: bad magic")]
    BadMagic {
        /// Structure being decoded.
        what: &'static str,
    },
    /// The stored checksum doesn't match the contents.
    #[error("{what}: checksum mismatch")]
    ChecksumMismatch {
        /// Structure being decoded.
        what: &'static str,
    },
    /// A structural record has a different kind than the caller expected.
    #[error("expected a {expected} record, found kind {found}")]
    WrongRecordKind {
        /// Kind the caller asked for.
        expected: &'static str,
        /// Kind tag found on disk.
        found: u16,
    },
    /// A tagged value carries a kind tag this version doesn't know.
    #[error("{what}: unknown kind {kind}")]
    UnknownKind {
        /// Structure being decoded.
        what: &'static str,
        /// Kind tag found on disk.
        kind: u8,
    },
    /// A field holds a value that no version of the format allows.
    #[error("{what}: invalid value: {detail}")]
    Invalid {
        /// Structure being decoded.
        what: &'static str,
        /// Human-readable explanation.
        detail: String,
    },
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, FormatError>;
