use chonkfs_crypt::CryptError;
use chonkfs_format::{FeatureSet, FormatError};
use thiserror::Error;

/// Errors from the container layer.
#[derive(Debug, Error)]
pub enum StoreError {
    /// The backing file failed.
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    /// A structure failed to decode.
    #[error(transparent)]
    Format(#[from] FormatError),
    /// A key operation failed: usually
    /// [`CannotUnlock`](CryptError::CannotUnlock), the wrong key.
    #[error(transparent)]
    Crypt(#[from] CryptError),
    /// The image is encrypted and was opened without a key.
    #[error("the volume is encrypted: a key file or recovery code is needed")]
    KeyNeeded,
    /// A key was given for an image that isn't encrypted. Refused, because the
    /// caller believes its data is protected.
    #[error("a key was given, but the volume is not encrypted")]
    NotEncrypted,
    /// The key is right, but the header isn't what the volume's keys signed:
    /// it was altered, or put together from pieces.
    #[error("the volume's header was altered by something that doesn't have its key")]
    HeaderTampered,
    /// A header copy holds other key slots than the newest header: a change of
    /// the slots was interrupted. Changing them again, or a scrub, finishes it.
    #[error("holds an outdated set of key slots")]
    OutdatedSlots,
    /// The key slots can't be changed that way; nothing was written.
    #[error("can't change the volume's keys: {0}")]
    SlotsRefused(&'static str),
    /// The `encrypted` feature was asked for without keys, or on an image that
    /// exists already.
    #[error("only creating a volume with keys can make it encrypted")]
    EncryptionNeedsKeys,
    /// [`Store::create_from`](crate::Store::create_from) was given a header
    /// with records this build doesn't know, which it would lose.
    #[error("the volume's header holds records only a newer chonkfs knows")]
    UnknownHeaderRecords,
    /// None of the header copies is valid: not a chonkfs image, or destroyed.
    #[error("no valid chonkfs header found")]
    NoValidHeader,
    /// The image uses features this build doesn't know and must refuse.
    #[error("image needs a newer chonkfs (unknown incompat features {unknown:#x})")]
    UnsupportedFeatures {
        /// Unknown `incompat` bits.
        unknown: u64,
    },
    /// The image uses features this build may only read.
    #[error(
        "image can only be opened read-only by this chonkfs (unknown ro_compat features {unknown:#x})"
    )]
    ReadOnlyFeatures {
        /// Unknown `ro_compat` bits.
        unknown: u64,
    },
    /// A caller asked to set feature bits this build doesn't know.
    #[error("can't set feature bits this build doesn't know ({})", .unknown.describe())]
    UnknownFeatureBits {
        /// The requested bits that aren't in `KNOWN_FEATURES`.
        unknown: FeatureSet,
    },
    /// A write was attempted on a read-only store.
    #[error("image is open read-only")]
    ReadOnly,
    /// Another process holds the image.
    #[error("image is in use by another process")]
    Locked,
    /// `create` was pointed at something that isn't empty.
    #[error("refusing to create an image over existing data")]
    NotEmpty,
    /// An extent's bytes don't match its pointer, or it lies outside the image.
    #[error("extent {offset}+{len} in slice {slice_id}: {problem}")]
    CorruptExtent {
        /// Slice of the extent.
        slice_id: u32,
        /// Offset of the extent.
        offset: u64,
        /// Length of the extent.
        len: u32,
        /// What is wrong.
        problem: &'static str,
    },
    /// Both copies of a mirrored structure are unreadable.
    #[error("both copies of mirrored extent at {offset_a}/{offset_b} are unreadable")]
    MirrorLost {
        /// Offset of copy A.
        offset_a: u64,
        /// Offset of copy B.
        offset_b: u64,
    },
    /// The allocator state contradicts itself (double free, overlap, …).
    #[error("inconsistent allocator state: {0}")]
    AllocatorCorrupt(String),
    /// The file ends before the extent area recorded in the header: a
    /// truncated copy or transfer.
    #[error("image is truncated: {actual} bytes, but extents reach {expected}")]
    Truncated {
        /// Length the header implies.
        expected: u64,
        /// Actual length.
        actual: u64,
    },
    /// A single extent can hold at most `u32::MAX` bytes.
    #[error("extent of {0} bytes is too large")]
    ExtentTooLarge(usize),
    /// The requested rollback root isn't in the ring.
    #[error("rollback {requested} not available: the image keeps {available} roots")]
    NoSuchRoot {
        /// Requested ring index.
        requested: usize,
        /// Roots in the ring.
        available: usize,
    },
    /// An in-place restore ([`Store::restore_extents`](crate::Store::restore_extents))
    /// was refused before anything was written: one item doesn't meet the
    /// conditions under which overwriting it is sound.
    #[error("restore of extent {offset}+{len} refused: {reason}")]
    RestoreRefused {
        /// Offset of the refused item.
        offset: u64,
        /// Length of the refused item.
        len: u32,
        /// Which condition failed.
        reason: &'static str,
    },
    /// An earlier write failed mid-commit; the in-memory state can't be
    /// trusted any more, but the image on disk is still at its last commit.
    #[error("store is unusable after an earlier write failure; reopen the image")]
    Poisoned,
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, StoreError>;
