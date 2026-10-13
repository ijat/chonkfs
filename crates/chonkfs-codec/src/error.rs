use thiserror::Error;

/// Why a codec, transform or the compression policy failed.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CodecError {
    /// The image names a codec this build doesn't have ("needs a newer chonkfs").
    #[error("unknown codec id {0}")]
    UnknownCodec(u16),
    /// The image names a block transform this build doesn't have.
    #[error("unknown transform id {0}")]
    UnknownTransform(u16),
    /// A length is above what the format allows; nothing was allocated for it.
    #[error("length above the format's limit")]
    TooLarge,
    /// The stored bytes are not a valid stream for their codec or transform, or
    /// don't decode to exactly the claimed length.
    #[error("corrupt data: {0}")]
    Corrupt(String),
    /// A codec failed to compress (out of memory, an invalid parameter).
    #[error("compression failed: {0}")]
    Compress(String),
    /// Freshly compressed bytes didn't decode back to the input; they were not used.
    #[error("compressed bytes failed the round-trip check")]
    VerifyFailed,
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, CodecError>;
