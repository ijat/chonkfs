//! chonkfs on-disk format: types and their (de)serialization.
//!
//! This crate does no I/O. It defines every structure that reaches the disk,
//! how it is encoded, and which feature bits gate it. FORMAT.md is the
//! prose spec; keep the two in sync in the same change.

mod error;
mod extent;
mod features;
mod fs;
mod header;
mod keys;
mod names;
mod packed;
mod record;
mod recovery;
mod wire;

pub use error::{FormatError, Result};
pub use extent::{Checksum, ExtentRef, MirrorRef};
pub use features::{
    Access, CREATE_FEATURES, FeatureSet, INCOMPAT_COMPRESSED_META, INCOMPAT_ENCRYPTED,
    INCOMPAT_PACKED, KNOWN as KNOWN_FEATURES, RO_COMPAT_RECOVERY, create_features,
};
pub use fs::{
    ChunkMapping, CodecId, DIRENT_TABLE, DirentRecord, EXTMAP_TABLE, ExtentMapping, FIRST_INO,
    FileKind, INODE_TABLE, InodeRecord, MAX_FILE_SIZE, MAX_INO, MAX_MAPPED_EXTENT_LEN,
    MAX_MAPPING_LEN, MIN_MAPPING_SPACING, Mapping, NEXT_INO_KEY, ORPHAN_TABLE, ROOT_INO,
    SUPER_TABLE, SYMLINK_TABLE, Timestamp, TransformId, XATTR_TABLE, XattrValue,
};
pub use header::{
    CRYPT_ID_LEN, Encryption, EncryptionInfo, HEADER_CHECK_LEN, HEADER_SIZE, Header, HeaderCheck,
    HeaderSlot, Level, MAGIC, ROOT_RING_LEN, RootSet, Settings, UnknownRecord, VolumeState,
};
pub use keys::{
    InodeRange, decode_chunk_key, decode_dirent_key, decode_extmap_key, decode_inode_key,
    decode_pack_key, decode_xattr_key, dirent_key, extmap_key, inode_key, inode_range, pack_key,
    xattr_key,
};
pub use names::{MAX_NAME_LEN, NameError, name_key, validate_name};
pub use packed::{
    CHUNK_TABLE, ChunkId, ChunkRecord, FIRST_PACK_ID, MAX_PACK_RAW_LEN, MAX_PACK_STORED_LEN,
    MAX_XZ_DECODER_MEMORY, MIN_CHUNK_MAPPING_SPACING, NEXT_PACK_KEY, PACK_TABLE, PackRecord,
};
pub use record::{
    AllocState, MAX_META_STORED_LEN, MetaBlock, MetaPageTable, PendingFree, Range, RecordKind,
    SEALED_RECORD_OUTER, decode_sealed_record, encode_sealed_record,
};
pub use recovery::{
    MAX_RECOVERY_DATA_SHARDS, RECOVERY_SCHEME, RECOVERY_SHARD_LEN, RECOVERY_TABLE, RecoveryRecord,
    block_hash, data_shards, parity_shards,
};

/// Allocation unit for extents. Every extent starts on a block boundary.
pub const BLOCK_SIZE: u64 = 4096;

/// Where the extent area begins in a single-file image: after headers A and B.
pub const DATA_START: u64 = 2 * HEADER_SIZE as u64;
