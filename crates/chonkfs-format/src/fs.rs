//! File-system tables and their row encodings (FORMAT.md → File system).
//!
//! The file system lives in redb tables inside the metadata store. Keys are in
//! [`keys`](crate::keys); this module names the tables and encodes the values.
//! Values are little-endian and decoders ignore trailing bytes, so a later
//! version can append fields (FORMAT.md → Conventions).

use crate::error::{FormatError, Result};
use crate::extent::ExtentRef;
use crate::names::{NameError, validate_name};
use crate::packed::{ChunkId, MAX_PACK_RAW_LEN, within_pack};
use crate::wire::{Reader, Writer};

/// `&str → u64`; row [`NEXT_INO_KEY`] holds the next inode number to hand out.
pub const SUPER_TABLE: &str = "fs.super";
/// inode key → [`InodeRecord`].
pub const INODE_TABLE: &str = "fs.inode";
/// dirent key → [`DirentRecord`].
pub const DIRENT_TABLE: &str = "fs.dirent";
/// extmap key → [`ExtentMapping`].
pub const EXTMAP_TABLE: &str = "fs.extmap";
/// xattr key → [`XattrValue`].
pub const XATTR_TABLE: &str = "fs.xattr";
/// inode key → the symlink target's bytes.
pub const SYMLINK_TABLE: &str = "fs.symlink";
/// inode key → empty; the unlinked inodes that still await purging.
pub const ORPHAN_TABLE: &str = "fs.orphan";

/// Row of [`SUPER_TABLE`] with the next inode number. Monotonic; numbers are
/// never reused.
pub const NEXT_INO_KEY: &str = "next_ino";
/// The root directory's inode number. It has no directory entry.
pub const ROOT_INO: u64 = 1;
/// The first inode number handed to anything but the root.
pub const FIRST_INO: u64 = 2;
/// The largest valid inode number. Larger ones are invalid wherever they
/// appear (a directory entry, an inode's `parent`), so a FUSE adapter can add
/// a small constant to any inode number without overflow (macOS FSKit shows
/// FUSE inode `n` as `n + 2`).
pub const MAX_INO: u64 = 1 << 63;
/// The largest valid `size` of an inode: sizes and offsets must fit the
/// signed 64-bit `off_t` the OS uses.
pub const MAX_FILE_SIZE: u64 = i64::MAX as u64;

/// The most file bytes one extent mapping may cover (`logical_len`).
///
/// With [`MAX_MAPPED_EXTENT_LEN`] and [`MIN_MAPPING_SPACING`] this bounds what
/// a reader must load and hash per byte requested, whatever an image claims:
/// a crafted image can't make a small read touch gigabytes. Writers must stay
/// under it; a larger chunk size needs an `incompat` feature bit. The stored
/// length limit applies to direct mappings (kind 1, the only kind so far);
/// a later kind (pack references) must bring its own bounded limit.
pub const MAX_MAPPING_LEN: u32 = 64 * 1024;
/// The most stored bytes a direct mapping's extent may hold: [`MAX_MAPPING_LEN`]
/// plus 4 KiB of room for a block transform's per-extent overhead (a nonce
/// and tag, later), so encryption needs no new limit.
pub const MAX_MAPPED_EXTENT_LEN: u32 = MAX_MAPPING_LEN + 4096;
/// Within one file, consecutive mappings start at least this many bytes apart
/// (the last one may be shorter: it has no successor). Readers may refuse a
/// read that meets more mappings than this allows (FORMAT.md → Extent
/// mapping).
pub const MIN_MAPPING_SPACING: u64 = 4096;

/// What an inode is. Codes are assigned once and never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link.
    Symlink,
    /// Named pipe.
    Fifo,
    /// Unix-domain socket.
    Socket,
    /// Character device.
    CharDevice,
    /// Block device.
    BlockDevice,
}

impl FileKind {
    /// The on-disk code.
    pub fn code(self) -> u8 {
        match self {
            Self::File => 1,
            Self::Dir => 2,
            Self::Symlink => 3,
            Self::Fifo => 4,
            Self::Socket => 5,
            Self::CharDevice => 6,
            Self::BlockDevice => 7,
        }
    }

    /// The kind for an on-disk code; `None` for codes this version doesn't define.
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::File,
            2 => Self::Dir,
            3 => Self::Symlink,
            4 => Self::Fifo,
            5 => Self::Socket,
            6 => Self::CharDevice,
            7 => Self::BlockDevice,
            _ => return None,
        })
    }

    fn decode(r: &mut Reader<'_>, what: &'static str) -> Result<Self> {
        let code = r.u8()?;
        Self::from_code(code).ok_or(FormatError::UnknownKind { what, kind: code })
    }
}

/// A point in time: seconds since the Unix epoch plus nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp {
    /// Seconds since 1970-01-01T00:00:00Z; negative before.
    pub secs: i64,
    /// Nanoseconds past `secs`, below 1,000,000,000.
    pub nanos: u32,
}

impl Timestamp {
    const ENCODED_LEN: usize = 12;

    fn encode(&self, w: &mut Writer) {
        w.u64(self.secs as u64);
        w.u32(self.nanos);
    }

    fn decode(r: &mut Reader<'_>) -> Result<Self> {
        let secs = r.u64()? as i64;
        let nanos = r.u32()?;
        if nanos >= 1_000_000_000 {
            return Err(r.invalid(format!("nanoseconds {nanos} out of range")));
        }
        Ok(Self { secs, nanos })
    }
}

/// Highest permission value: the 12 mode bits (setuid, setgid, sticky, rwx x3).
const PERM_MAX: u16 = 0o7777;

/// The value of an `fs.inode` row: everything `stat` reports except the inode
/// number, which is the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InodeRecord {
    /// What the inode is.
    pub kind: FileKind,
    /// Permission bits, at most `0o7777`.
    pub perm: u16,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Hard-link count (directories: 2 + child directories).
    pub nlink: u32,
    /// BSD file flags, opaque to the format.
    pub flags: u32,
    /// Size in bytes (directories: number of entries; symlinks: target
    /// length); at most [`MAX_FILE_SIZE`].
    pub size: u64,
    /// Device number for character and block devices; else 0.
    pub rdev: u64,
    /// Parent directory, for directories; else 0. At most [`MAX_INO`].
    pub parent: u64,
    /// Last access.
    pub atime: Timestamp,
    /// Last content change.
    pub mtime: Timestamp,
    /// Last inode change.
    pub ctime: Timestamp,
    /// Creation ("birth") time.
    pub btime: Timestamp,
}

impl InodeRecord {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = 1 + 1 + 2 + 4 * 5 + 8 * 3 + 4 * Timestamp::ENCODED_LEN;

    /// Serialises the record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(self.kind.code());
        w.u8(0);
        w.u16(self.perm);
        w.u32(self.uid);
        w.u32(self.gid);
        w.u32(self.nlink);
        w.u32(self.flags);
        w.u32(0);
        w.u64(self.size);
        w.u64(self.rdev);
        w.u64(self.parent);
        for t in [self.atime, self.mtime, self.ctime, self.btime] {
            t.encode(&mut w);
        }
        w.into_inner()
    }

    /// Parses a record; bytes after the known fields are ignored.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        const WHAT: &str = "inode record";
        let mut r = Reader::new(buf, WHAT);
        let kind = FileKind::decode(&mut r, WHAT)?;
        r.u8()?;
        let perm = r.u16()?;
        if perm > PERM_MAX {
            return Err(r.invalid(format!("permission bits {perm:#o} out of range")));
        }
        let uid = r.u32()?;
        let gid = r.u32()?;
        let nlink = r.u32()?;
        let flags = r.u32()?;
        r.u32()?;
        let size = r.u64()?;
        if size > MAX_FILE_SIZE {
            return Err(r.invalid(format!("size {size} above the maximum {MAX_FILE_SIZE}")));
        }
        let rdev = r.u64()?;
        let parent = r.u64()?;
        if parent > MAX_INO {
            return Err(r.invalid(format!("parent inode {parent} above the maximum {MAX_INO}")));
        }
        Ok(Self {
            kind,
            perm,
            uid,
            gid,
            nlink,
            flags,
            size,
            rdev,
            parent,
            atime: Timestamp::decode(&mut r)?,
            mtime: Timestamp::decode(&mut r)?,
            ctime: Timestamp::decode(&mut r)?,
            btime: Timestamp::decode(&mut r)?,
        })
    }
}

/// The value of an `fs.dirent` row: which inode the entry names, and the name
/// as the user wrote it (the row's key holds only the name *key*).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirentRecord {
    /// The entry's inode, in `FIRST_INO..=MAX_INO`.
    pub ino: u64,
    /// Kind of that inode, cached so a listing needs no inode lookups.
    pub kind: FileKind,
    /// The original name; callers validate it with [`validate_name`] before storing.
    pub name: String,
}

impl DirentRecord {
    /// Serialises the record. A name over `u16::MAX` bytes saturates its length
    /// field; such a name never gets here because [`validate_name`] caps it at 255.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u64(self.ino);
        w.u8(self.kind.code());
        w.u16(u16::try_from(self.name.len()).unwrap_or(u16::MAX));
        w.bytes(self.name.as_bytes());
        w.into_inner()
    }

    /// Parses a record, re-validating the name; bytes after it are ignored.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        const WHAT: &str = "directory entry";
        let mut r = Reader::new(buf, WHAT);
        let ino = r.u64()?;
        if !(FIRST_INO..=MAX_INO).contains(&ino) {
            return Err(r.invalid(format!("inode {ino} can't have a directory entry")));
        }
        let kind = FileKind::decode(&mut r, WHAT)?;
        let len = usize::from(r.u16()?);
        let name = validate_name(r.take(len)?).map_err(|e: NameError| r.invalid(e.to_string()))?;
        Ok(Self {
            ino,
            kind,
            name: name.to_owned(),
        })
    }
}

/// Identifies how an extent's bytes were compressed. Assigned once, never
/// reused. Unknown ids decode fine; the reader rejects them when it needs the
/// data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CodecId(pub u16);

impl CodecId {
    /// Stored as-is.
    pub const RAW: Self = Self(0);
    /// One or more zstd frames, no dictionary. Only in packs of images with the
    /// `packed` feature.
    pub const ZSTD: Self = Self(1);
    /// One xz stream. Only in packs of images with the `packed` feature.
    pub const XZ: Self = Self(2);
}

/// Identifies a block transform applied after the codec (encryption later).
/// Assigned once, never reused. Unknown ids decode fine and are rejected at
/// use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransformId(pub u16);

impl TransformId {
    /// No transform.
    pub const NONE: Self = Self(0);
    /// A sealed, padded AEAD box (feature `encrypted`).
    pub const SEALED: Self = Self(1);
}

/// Kind 1 of an `fs.extmap` row: where file bytes `[offset, offset +
/// logical_len)` are stored (the offset is in the key), in one checksummed
/// extent.
///
/// [`Mapping`] dispatches over all kinds. This type's own decoder still
/// refuses every kind but 1 with [`FormatError::UnknownKind`], so code that
/// only understands direct mappings can't misread a chunk reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtentMapping {
    /// How the extent's bytes are compressed.
    pub codec: CodecId,
    /// Transform applied to the compressed bytes.
    pub transform: TransformId,
    /// Bytes of file data this mapping covers, `1..=MAX_MAPPING_LEN`.
    pub logical_len: u32,
    /// Where the stored bytes are; at most [`MAX_MAPPED_EXTENT_LEN`] of them.
    pub extent: ExtentRef,
}

impl ExtentMapping {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = 1 + 2 + 2 + 4 + ExtentRef::ENCODED_LEN;

    const KIND_DIRECT: u8 = 1;

    /// Serialises the record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(Self::KIND_DIRECT);
        w.u16(self.codec.0);
        w.u16(self.transform.0);
        w.u32(self.logical_len);
        self.extent.encode(&mut w);
        w.into_inner()
    }

    /// Parses a record; bytes after it are ignored.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        const WHAT: &str = "extent mapping";
        let mut r = Reader::new(buf, WHAT);
        let kind = r.u8()?;
        if kind != Self::KIND_DIRECT {
            return Err(FormatError::UnknownKind { what: WHAT, kind });
        }
        let codec = CodecId(r.u16()?);
        let transform = TransformId(r.u16()?);
        let logical_len = r.u32()?;
        if !(1..=MAX_MAPPING_LEN).contains(&logical_len) {
            return Err(r.invalid(format!(
                "logical length {logical_len} outside 1..={MAX_MAPPING_LEN}"
            )));
        }
        let extent = ExtentRef::decode(&mut r)?;
        if extent.len > MAX_MAPPED_EXTENT_LEN {
            return Err(r.invalid(format!(
                "extent of {} bytes above the maximum {MAX_MAPPED_EXTENT_LEN}",
                extent.len
            )));
        }
        Ok(Self {
            codec,
            transform,
            logical_len,
            extent,
        })
    }
}

/// Kind 2 of an `fs.extmap` row (images with the `packed` feature): file bytes
/// `[offset, offset + logical_len)` are `logical_len` bytes at `skip` inside
/// the chunk named `chunk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkMapping {
    /// The chunk holding the bytes.
    pub chunk: ChunkId,
    /// Offset of the first byte inside the chunk's bytes.
    pub skip: u32,
    /// Bytes of file data covered, `1..=MAX_PACK_RAW_LEN`;
    /// `skip + logical_len ≤ MAX_PACK_RAW_LEN`.
    pub logical_len: u32,
}

impl ChunkMapping {
    /// Encoded size in bytes.
    pub const ENCODED_LEN: usize = 1 + 32 + 4 + 4;

    const KIND_CHUNK: u8 = 2;

    /// Serialises the record.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u8(Self::KIND_CHUNK);
        w.bytes(&self.chunk.0);
        w.u32(self.skip);
        w.u32(self.logical_len);
        w.into_inner()
    }

    /// Parses a record; bytes after it are ignored.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        const WHAT: &str = "chunk mapping";
        let mut r = Reader::new(buf, WHAT);
        let kind = r.u8()?;
        if kind != Self::KIND_CHUNK {
            return Err(FormatError::UnknownKind { what: WHAT, kind });
        }
        let chunk = ChunkId(r.array()?);
        let skip = r.u32()?;
        let logical_len = r.u32()?;
        if !(1..=MAX_PACK_RAW_LEN).contains(&logical_len) {
            return Err(r.invalid(format!(
                "logical length {logical_len} outside 1..={MAX_PACK_RAW_LEN}"
            )));
        }
        if !within_pack(skip, logical_len) {
            return Err(r.invalid(format!(
                "bytes {skip}+{logical_len} beyond the pack limit {MAX_PACK_RAW_LEN}"
            )));
        }
        Ok(Self {
            chunk,
            skip,
            logical_len,
        })
    }
}

/// The value of an `fs.extmap` row, whatever its kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapping {
    /// Kind 1: one checksummed extent holds the bytes.
    Direct(ExtentMapping),
    /// Kind 2: the bytes are inside a chunk of a pack.
    Chunk(ChunkMapping),
}

impl Mapping {
    /// Serialises the record.
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Direct(m) => m.encode(),
            Self::Chunk(m) => m.encode(),
        }
    }

    /// Parses a record by its kind byte; an unknown kind is
    /// [`FormatError::UnknownKind`], an empty buffer is truncated.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        match buf.first() {
            None => Err(FormatError::Truncated {
                what: "extent mapping",
                needed: 1,
            }),
            Some(&ExtentMapping::KIND_DIRECT) => ExtentMapping::decode(buf).map(Self::Direct),
            Some(&ChunkMapping::KIND_CHUNK) => ChunkMapping::decode(buf).map(Self::Chunk),
            Some(&kind) => Err(FormatError::UnknownKind {
                what: "extent mapping",
                kind,
            }),
        }
    }

    /// The mapping if it is kind 1.
    pub fn direct(&self) -> Option<ExtentMapping> {
        match self {
            Self::Direct(m) => Some(*m),
            Self::Chunk(_) => None,
        }
    }

    /// Bytes of file data the mapping covers.
    pub fn logical_len(&self) -> u32 {
        match self {
            Self::Direct(m) => m.logical_len,
            Self::Chunk(m) => m.logical_len,
        }
    }
}

/// The value of an `fs.xattr` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XattrValue {
    /// Kind 1: the value's bytes, stored in the row.
    Inline(Vec<u8>),
}

impl XattrValue {
    const KIND_INLINE: u8 = 1;

    /// Serialises the value.
    pub fn encode(&self) -> Vec<u8> {
        let Self::Inline(bytes) = self;
        let mut w = Writer::new();
        w.u8(Self::KIND_INLINE);
        w.bytes(bytes);
        w.into_inner()
    }

    /// Parses a value. The inline bytes run to the end of the row.
    pub fn decode(buf: &[u8]) -> Result<Self> {
        const WHAT: &str = "extended attribute";
        let mut r = Reader::new(buf, WHAT);
        let kind = r.u8()?;
        if kind != Self::KIND_INLINE {
            return Err(FormatError::UnknownKind { what: WHAT, kind });
        }
        let rest = r.remaining();
        Ok(Self::Inline(r.take(rest)?.to_vec()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extent::Checksum;
    use proptest::prelude::*;

    fn kind_strategy() -> impl Strategy<Value = FileKind> {
        (1u8..=7).prop_map(|c| FileKind::from_code(c).expect("1..=7 are all defined"))
    }

    fn timestamp() -> impl Strategy<Value = Timestamp> {
        (any::<i64>(), 0u32..1_000_000_000).prop_map(|(secs, nanos)| Timestamp { secs, nanos })
    }

    fn inode() -> impl Strategy<Value = InodeRecord> {
        (
            (kind_strategy(), 0u16..=0o7777, any::<u32>(), any::<u32>()),
            (any::<u32>(), any::<u32>(), 0..=MAX_FILE_SIZE, any::<u64>()),
            0..=MAX_INO,
            (timestamp(), timestamp(), timestamp(), timestamp()),
        )
            .prop_map(
                |((kind, perm, uid, gid), (nlink, flags, size, rdev), parent, (a, m, c, b))| {
                    InodeRecord {
                        kind,
                        perm,
                        uid,
                        gid,
                        nlink,
                        flags,
                        size,
                        rdev,
                        parent,
                        atime: a,
                        mtime: m,
                        ctime: c,
                        btime: b,
                    }
                },
            )
    }

    fn sample_inode() -> InodeRecord {
        InodeRecord {
            kind: FileKind::File,
            perm: 0o644,
            uid: 501,
            gid: 20,
            nlink: 1,
            flags: 0,
            size: 12345,
            rdev: 0,
            parent: 0,
            atime: Timestamp { secs: 1, nanos: 2 },
            mtime: Timestamp { secs: -3, nanos: 4 },
            ctime: Timestamp { secs: 5, nanos: 6 },
            btime: Timestamp { secs: 7, nanos: 8 },
        }
    }

    fn sample_extent() -> ExtentRef {
        ExtentRef {
            slice_id: 0,
            len: 65536,
            offset: 8192,
            checksum: Checksum::of(b"x"),
        }
    }

    fn sample_mapping() -> ExtentMapping {
        ExtentMapping {
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            logical_len: 65536,
            extent: sample_extent(),
        }
    }

    #[test]
    fn table_names_are_the_documented_ones() {
        assert_eq!(
            [
                SUPER_TABLE,
                INODE_TABLE,
                DIRENT_TABLE,
                EXTMAP_TABLE,
                XATTR_TABLE,
                SYMLINK_TABLE,
                ORPHAN_TABLE
            ],
            [
                "fs.super",
                "fs.inode",
                "fs.dirent",
                "fs.extmap",
                "fs.xattr",
                "fs.symlink",
                "fs.orphan"
            ]
        );
    }

    #[test]
    fn file_kind_codes_are_stable() {
        let all = [
            (FileKind::File, 1),
            (FileKind::Dir, 2),
            (FileKind::Symlink, 3),
            (FileKind::Fifo, 4),
            (FileKind::Socket, 5),
            (FileKind::CharDevice, 6),
            (FileKind::BlockDevice, 7),
        ];
        for (kind, code) in all {
            assert_eq!(kind.code(), code);
            assert_eq!(FileKind::from_code(code), Some(kind));
        }
        assert_eq!(FileKind::from_code(0), None);
        assert_eq!(FileKind::from_code(8), None);
    }

    #[test]
    fn inode_record_has_its_documented_size_and_layout() {
        let bytes = sample_inode().encode();
        assert_eq!(bytes.len(), InodeRecord::ENCODED_LEN);
        assert_eq!(InodeRecord::ENCODED_LEN, 96);
        assert_eq!(bytes[0], 1); // kind
        assert_eq!(bytes[1], 0); // reserved
        assert_eq!(&bytes[2..4], &0o644u16.to_le_bytes());
        assert_eq!(&bytes[4..8], &501u32.to_le_bytes());
        assert_eq!(&bytes[24..32], &12345u64.to_le_bytes());
        assert_eq!(&bytes[48..56], &1i64.to_le_bytes());
        assert_eq!(&bytes[56..60], &2u32.to_le_bytes());
    }

    #[test]
    fn inode_decode_rejects_bad_fields() {
        let good = sample_inode().encode();
        for bad_kind in [0u8, 8, 255] {
            let mut b = good.clone();
            b[0] = bad_kind;
            assert!(matches!(
                InodeRecord::decode(&b),
                Err(FormatError::UnknownKind { .. })
            ));
        }
        let mut b = good.clone();
        b[2..4].copy_from_slice(&0o10000u16.to_le_bytes());
        assert!(matches!(
            InodeRecord::decode(&b),
            Err(FormatError::Invalid { .. })
        ));
        let mut b = good.clone();
        b[56..60].copy_from_slice(&1_000_000_000u32.to_le_bytes());
        assert!(matches!(
            InodeRecord::decode(&b),
            Err(FormatError::Invalid { .. })
        ));
        for len in 0..good.len() {
            assert!(matches!(
                InodeRecord::decode(&good[..len]),
                Err(FormatError::Truncated { .. })
            ));
        }
    }

    /// S3: values the kernel can't take (a negative `off_t`, an inode number
    /// the adapter's `+ 2` mapping overflows) are invalid on decode.
    #[test]
    fn inode_decode_rejects_sizes_and_parents_beyond_the_limits() {
        let at_limit = InodeRecord {
            size: MAX_FILE_SIZE,
            parent: MAX_INO,
            ..sample_inode()
        };
        assert_eq!(InodeRecord::decode(&at_limit.encode()).unwrap(), at_limit);
        for (size, parent) in [
            (MAX_FILE_SIZE + 1, 0),
            (u64::MAX, 0),
            (0, MAX_INO + 1),
            (0, u64::MAX),
        ] {
            let rec = InodeRecord {
                size,
                parent,
                ..sample_inode()
            };
            assert!(
                matches!(
                    InodeRecord::decode(&rec.encode()),
                    Err(FormatError::Invalid { .. })
                ),
                "size {size}, parent {parent}"
            );
        }
    }

    #[test]
    fn inode_decode_ignores_trailing_bytes_and_reserved_fields() {
        let want = sample_inode();
        let mut b = want.encode();
        b[1] = 9;
        b[20..24].copy_from_slice(&7u32.to_le_bytes());
        b.extend_from_slice(b"future fields");
        assert_eq!(InodeRecord::decode(&b).unwrap(), want);
    }

    #[test]
    fn dirent_record_round_trips() {
        let d = DirentRecord {
            ino: 42,
            kind: FileKind::Dir,
            name: "caf\u{e9}".to_owned(),
        };
        let mut b = d.encode();
        assert_eq!(DirentRecord::decode(&b).unwrap(), d);
        b.extend_from_slice(b"more");
        assert_eq!(DirentRecord::decode(&b).unwrap(), d);
    }

    #[test]
    fn dirent_decode_rejects_bad_records() {
        let good = DirentRecord {
            ino: 2,
            kind: FileKind::File,
            name: "a".into(),
        };
        // Inodes 0 and 1 never have entries, and none above MAX_INO exist (S3).
        for ino in [0u64, 1, MAX_INO + 1, u64::MAX] {
            let mut b = good.encode();
            b[..8].copy_from_slice(&ino.to_le_bytes());
            assert!(DirentRecord::decode(&b).is_err());
        }
        let mut b = good.encode();
        b[8] = 0;
        assert!(DirentRecord::decode(&b).is_err());
        // name_len longer than the data.
        let mut b = good.encode();
        b[9..11].copy_from_slice(&5u16.to_le_bytes());
        assert!(matches!(
            DirentRecord::decode(&b),
            Err(FormatError::Truncated { .. })
        ));
        // Names the volume would never store.
        for name in [&b""[..], b"a/b", b"..", b"a\0", &[0xff]] {
            let mut b = good.encode()[..11].to_vec();
            b[9..11].copy_from_slice(&(name.len() as u16).to_le_bytes());
            b.extend_from_slice(name);
            assert!(DirentRecord::decode(&b).is_err(), "{name:?}");
        }
    }

    #[test]
    fn extent_mapping_layout() {
        let m = sample_mapping();
        let b = m.encode();
        assert_eq!(b.len(), ExtentMapping::ENCODED_LEN);
        assert_eq!(ExtentMapping::ENCODED_LEN, 57);
        assert_eq!(b[0], 1);
        assert_eq!(ExtentMapping::decode(&b).unwrap(), m);
    }

    #[test]
    fn extent_mapping_unknown_ids_decode_but_unknown_kinds_do_not() {
        let m = ExtentMapping {
            codec: CodecId(60000),
            transform: TransformId(7),
            ..sample_mapping()
        };
        assert_eq!(ExtentMapping::decode(&m.encode()).unwrap(), m);
        let mut b = sample_mapping().encode();
        b[0] = 2;
        assert_eq!(
            ExtentMapping::decode(&b),
            Err(FormatError::UnknownKind {
                what: "extent mapping",
                kind: 2
            })
        );
    }

    /// S1: a mapping can't claim more than the format's per-mapping limits,
    /// so a reader never loads more than a bounded extent per mapping.
    #[test]
    fn extent_mapping_rejects_lengths_beyond_the_limits() {
        let at_limit = ExtentMapping {
            logical_len: MAX_MAPPING_LEN,
            extent: ExtentRef {
                len: MAX_MAPPED_EXTENT_LEN,
                ..sample_extent()
            },
            ..sample_mapping()
        };
        assert_eq!(ExtentMapping::decode(&at_limit.encode()).unwrap(), at_limit);
        for (logical_len, len) in [
            (MAX_MAPPING_LEN + 1, MAX_MAPPED_EXTENT_LEN),
            (u32::MAX, MAX_MAPPED_EXTENT_LEN),
            (1, MAX_MAPPED_EXTENT_LEN + 1),
            (1, u32::MAX),
        ] {
            let m = ExtentMapping {
                logical_len,
                extent: ExtentRef {
                    len,
                    ..sample_extent()
                },
                ..sample_mapping()
            };
            assert!(
                matches!(
                    ExtentMapping::decode(&m.encode()),
                    Err(FormatError::Invalid { .. })
                ),
                "logical {logical_len}, stored {len}"
            );
        }
    }

    #[test]
    fn extent_mapping_rejects_zero_length_and_truncation() {
        let mut b = sample_mapping().encode();
        b[5..9].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            ExtentMapping::decode(&b),
            Err(FormatError::Invalid { .. })
        ));
        let good = sample_mapping().encode();
        for len in 0..good.len() {
            assert!(ExtentMapping::decode(&good[..len]).is_err());
        }
    }

    fn sample_chunk_mapping() -> ChunkMapping {
        ChunkMapping {
            chunk: ChunkId::of(b"chunk"),
            skip: 100,
            logical_len: 5000,
        }
    }

    fn is_invalid<T: std::fmt::Debug>(r: Result<T>) -> bool {
        matches!(r, Err(FormatError::Invalid { .. }))
    }

    #[test]
    fn codec_ids_are_pinned_forever() {
        assert_eq!([CodecId::RAW.0, CodecId::ZSTD.0, CodecId::XZ.0], [0, 1, 2]);
        assert_eq!(ChunkMapping::KIND_CHUNK, 2);
        assert_eq!(ExtentMapping::KIND_DIRECT, 1);
    }

    #[test]
    fn chunk_mapping_layout() {
        let m = sample_chunk_mapping();
        let b = m.encode();
        assert_eq!(b.len(), ChunkMapping::ENCODED_LEN);
        assert_eq!(ChunkMapping::ENCODED_LEN, 41);
        assert_eq!(b[0], 2);
        assert_eq!(&b[1..33], &m.chunk.0);
        assert_eq!(&b[33..37], &100u32.to_le_bytes());
        assert_eq!(&b[37..41], &5000u32.to_le_bytes());
        assert_eq!(ChunkMapping::decode(&b).unwrap(), m);
        let mut longer = b.clone();
        longer.extend_from_slice(b"future");
        assert_eq!(ChunkMapping::decode(&longer).unwrap(), m);
    }

    #[test]
    fn chunk_mapping_limits() {
        let at = |skip: u32, logical_len: u32| ChunkMapping {
            skip,
            logical_len,
            ..sample_chunk_mapping()
        };
        for ok in [
            at(0, 1),
            at(0, MAX_PACK_RAW_LEN),
            at(MAX_PACK_RAW_LEN - 1, 1),
        ] {
            assert_eq!(ChunkMapping::decode(&ok.encode()).unwrap(), ok);
        }
        for bad in [
            at(0, 0),
            at(0, MAX_PACK_RAW_LEN + 1),
            at(1, MAX_PACK_RAW_LEN),
            at(MAX_PACK_RAW_LEN, 1),
            at(u32::MAX, u32::MAX),
            at(u32::MAX, 1),
            at(0, u32::MAX),
        ] {
            assert!(is_invalid(ChunkMapping::decode(&bad.encode())), "{bad:?}");
        }
    }

    #[test]
    fn chunk_mapping_rejects_truncation_and_other_kinds() {
        let good = sample_chunk_mapping().encode();
        for len in 0..good.len() {
            assert!(matches!(
                ChunkMapping::decode(&good[..len]),
                Err(FormatError::Truncated { .. })
            ));
        }
        let mut b = good;
        for kind in [0u8, 1, 3, 255] {
            b[0] = kind;
            assert_eq!(
                ChunkMapping::decode(&b),
                Err(FormatError::UnknownKind {
                    what: "chunk mapping",
                    kind
                })
            );
        }
    }

    #[test]
    fn mapping_dispatches_on_the_kind_byte() {
        let direct = Mapping::Direct(sample_mapping());
        let chunk = Mapping::Chunk(sample_chunk_mapping());
        assert_eq!(Mapping::decode(&direct.encode()).unwrap(), direct);
        assert_eq!(Mapping::decode(&chunk.encode()).unwrap(), chunk);
        assert_eq!(
            Mapping::decode(&sample_mapping().encode()).unwrap(),
            Mapping::Direct(ExtentMapping::decode(&sample_mapping().encode()).unwrap())
        );
        assert_eq!(direct.logical_len(), 65536);
        assert_eq!(chunk.logical_len(), 5000);
        assert_eq!(direct.direct(), Some(sample_mapping()));
        assert_eq!(chunk.direct(), None);
        // Every kind byte but 1 and 2 is unknown, whatever follows.
        let mut b = sample_mapping().encode();
        for kind in (0..=255u8).filter(|k| !matches!(k, 1 | 2)) {
            b[0] = kind;
            assert_eq!(
                Mapping::decode(&b),
                Err(FormatError::UnknownKind {
                    what: "extent mapping",
                    kind
                })
            );
        }
        assert!(matches!(
            Mapping::decode(&[]),
            Err(FormatError::Truncated { .. })
        ));
    }

    /// The per-kind caps apply through the dispatcher too.
    #[test]
    fn mapping_applies_each_kinds_caps() {
        let mut direct = sample_mapping().encode();
        direct[5..9].copy_from_slice(&(MAX_MAPPING_LEN + 1).to_le_bytes());
        assert!(is_invalid(Mapping::decode(&direct)));
        let mut chunk = sample_chunk_mapping().encode();
        chunk[37..41].copy_from_slice(&(MAX_PACK_RAW_LEN + 1).to_le_bytes());
        assert!(is_invalid(Mapping::decode(&chunk)));
        for len in 0..ExtentMapping::ENCODED_LEN {
            assert!(Mapping::decode(&sample_mapping().encode()[..len]).is_err());
        }
        for len in 0..ChunkMapping::ENCODED_LEN {
            assert!(Mapping::decode(&sample_chunk_mapping().encode()[..len]).is_err());
        }
    }

    #[test]
    fn xattr_values() {
        for v in [vec![], b"x".to_vec(), vec![0; 1000]] {
            let x = XattrValue::Inline(v);
            assert_eq!(XattrValue::decode(&x.encode()).unwrap(), x);
        }
        assert!(XattrValue::decode(&[]).is_err());
        assert_eq!(
            XattrValue::decode(&[2, 1]),
            Err(FormatError::UnknownKind {
                what: "extended attribute",
                kind: 2
            })
        );
    }

    proptest! {
        #[test]
        fn inode_records_round_trip(rec in inode()) {
            prop_assert_eq!(InodeRecord::decode(&rec.encode()).unwrap(), rec);
        }

        #[test]
        fn dirent_records_round_trip(
            ino in FIRST_INO..=MAX_INO,
            kind in kind_strategy(),
            name in "[^/\0]{1,60}",
        ) {
            prop_assume!(name != "." && name != "..");
            let d = DirentRecord { ino, kind, name };
            prop_assert_eq!(DirentRecord::decode(&d.encode()).unwrap(), d);
        }

        #[test]
        fn mappings_round_trip(
            codec in any::<u16>(),
            transform in any::<u16>(),
            logical_len in 1..=MAX_MAPPING_LEN,
            slice_id in any::<u32>(),
            len in 0..=MAX_MAPPED_EXTENT_LEN,
            offset in any::<u64>(),
            sum in any::<[u8; 32]>(),
        ) {
            let m = ExtentMapping {
                codec: CodecId(codec),
                transform: TransformId(transform),
                logical_len,
                extent: ExtentRef { slice_id, len, offset, checksum: Checksum(sum) },
            };
            prop_assert_eq!(ExtentMapping::decode(&m.encode()).unwrap(), m);
        }

        #[test]
        fn chunk_mappings_round_trip(
            sum in any::<[u8; 32]>(),
            (skip, logical_len) in (0..MAX_PACK_RAW_LEN)
                .prop_flat_map(|s| (Just(s), 1..=MAX_PACK_RAW_LEN - s)),
        ) {
            let m = ChunkMapping { chunk: ChunkId(sum), skip, logical_len };
            prop_assert_eq!(ChunkMapping::decode(&m.encode()).unwrap(), m);
            prop_assert_eq!(
                Mapping::decode(&m.encode()).unwrap(),
                Mapping::Chunk(m)
            );
        }

        #[test]
        fn xattr_values_round_trip(v in proptest::collection::vec(any::<u8>(), 0..300)) {
            let x = XattrValue::Inline(v);
            prop_assert_eq!(XattrValue::decode(&x.encode()).unwrap(), x);
        }

        #[test]
        fn decoders_never_panic(buf in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = InodeRecord::decode(&buf);
            let _ = DirentRecord::decode(&buf);
            let _ = ExtentMapping::decode(&buf);
            let _ = ChunkMapping::decode(&buf);
            let _ = Mapping::decode(&buf);
            let _ = XattrValue::decode(&buf);
        }
    }
}
