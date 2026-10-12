//! chonkfs on-disk format: types and their (de)serialization.
//!
//! This crate does no I/O. It defines every structure that reaches the disk,
//! how it is encoded, and which feature bits gate it. FORMAT.md is the
//! prose spec; keep the two in sync in the same change.

mod error;
mod extent;
mod features;
mod header;
mod record;
mod wire;

pub use error::{FormatError, Result};
pub use extent::{Checksum, ExtentRef, MirrorRef};
pub use features::{Access, FeatureSet, KNOWN as KNOWN_FEATURES};
pub use header::{
    HEADER_SIZE, Header, HeaderSlot, Level, MAGIC, ROOT_RING_LEN, RootSet, Settings, UnknownRecord,
    VolumeState,
};
pub use record::{AllocState, MetaPageTable, PendingFree, Range, RecordKind};

/// Allocation unit for extents. Every extent starts on a block boundary.
pub const BLOCK_SIZE: u64 = 4096;

/// Where the extent area begins in a single-file image: after headers A and B.
pub const DATA_START: u64 = 2 * HEADER_SIZE as u64;
