//! Byte keys of the file-system tables (FORMAT.md → File system → Keys).
//!
//! redb orders `&[u8]` keys bytewise, so every integer in a key is
//! **big-endian**: byte order equals numeric order, and all rows of one inode
//! (or one directory) are adjacent and sorted by offset (or name key).

use crate::error::{FormatError, Result};
use crate::packed::ChunkId;

const INO_LEN: usize = 8;

/// Key of an `fs.inode`, `fs.symlink` or `fs.orphan` row.
pub fn inode_key(ino: u64) -> [u8; INO_LEN] {
    ino.to_be_bytes()
}

/// Parses an [`inode_key`].
pub fn decode_inode_key(key: &[u8]) -> Result<u64> {
    let key: [u8; INO_LEN] = key
        .try_into()
        .map_err(|_| bad_len("inode key", key.len(), "8"))?;
    Ok(u64::from_be_bytes(key))
}

/// Key of an `fs.extmap` row: the file's inode, then the mapping's byte
/// offset within the file.
pub fn extmap_key(ino: u64, offset: u64) -> [u8; 2 * INO_LEN] {
    let mut k = [0u8; 2 * INO_LEN];
    k[..INO_LEN].copy_from_slice(&ino.to_be_bytes());
    k[INO_LEN..].copy_from_slice(&offset.to_be_bytes());
    k
}

/// Parses an [`extmap_key`] into `(ino, offset)`.
pub fn decode_extmap_key(key: &[u8]) -> Result<(u64, u64)> {
    let key: [u8; 2 * INO_LEN] = key
        .try_into()
        .map_err(|_| bad_len("extent map key", key.len(), "16"))?;
    let (ino, offset) = key.split_at(INO_LEN);
    Ok((be(ino), be(offset)))
}

/// Key of an `fs.pack` row: the pack id.
pub fn pack_key(id: u64) -> [u8; INO_LEN] {
    id.to_be_bytes()
}

/// Parses a [`pack_key`].
pub fn decode_pack_key(key: &[u8]) -> Result<u64> {
    let key: [u8; INO_LEN] = key
        .try_into()
        .map_err(|_| bad_len("pack key", key.len(), "8"))?;
    Ok(u64::from_be_bytes(key))
}

/// Parses an `fs.chunk` key, which is the chunk's [`ChunkId`] as it is.
pub fn decode_chunk_key(key: &[u8]) -> Result<ChunkId> {
    let key: [u8; 32] = key
        .try_into()
        .map_err(|_| bad_len("chunk key", key.len(), "32"))?;
    Ok(ChunkId(key))
}

/// Key of an `fs.dirent` row: the parent directory's inode, then the entry's
/// name key ([`name_key`](crate::name_key)).
pub fn dirent_key(parent: u64, name_key: &[u8]) -> Vec<u8> {
    prefixed(parent, name_key)
}

/// Parses a [`dirent_key`] into `(parent, name key)`. The name key can't be empty.
pub fn decode_dirent_key(key: &[u8]) -> Result<(u64, &[u8])> {
    split_prefixed(key, "directory entry key")
}

/// Key of an `fs.xattr` row: the inode, then the attribute name's bytes.
pub fn xattr_key(ino: u64, name: &[u8]) -> Vec<u8> {
    prefixed(ino, name)
}

/// Parses an [`xattr_key`] into `(ino, name)`. The name can't be empty.
pub fn decode_xattr_key(key: &[u8]) -> Result<(u64, &[u8])> {
    split_prefixed(key, "extended attribute key")
}

/// The half-open key range `[start, end)` that holds every row whose key
/// begins with `ino` in `fs.dirent`, `fs.extmap` or `fs.xattr`.
///
/// `end` is `None` for the largest inode number, where no larger prefix exists.
/// Both bounds are 8-byte keys: a shorter key sorts before every longer key it
/// is a prefix of, so no row of `ino` is below `start` and none of a later
/// inode is below `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InodeRange {
    /// Inclusive lower bound.
    pub start: [u8; INO_LEN],
    /// Exclusive upper bound; `None` = unbounded.
    pub end: Option<[u8; INO_LEN]>,
}

/// The [`InodeRange`] of `ino`.
pub fn inode_range(ino: u64) -> InodeRange {
    InodeRange {
        start: inode_key(ino),
        end: ino.checked_add(1).map(inode_key),
    }
}

fn prefixed(ino: u64, tail: &[u8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(INO_LEN + tail.len());
    k.extend_from_slice(&ino.to_be_bytes());
    k.extend_from_slice(tail);
    k
}

fn split_prefixed<'a>(key: &'a [u8], what: &'static str) -> Result<(u64, &'a [u8])> {
    match key.split_at_checked(INO_LEN) {
        Some((ino, tail)) if !tail.is_empty() => Ok((be(ino), tail)),
        _ => Err(bad_len(what, key.len(), "at least 9")),
    }
}

/// `bytes` must be exactly 8 long; callers split with fixed-size arrays or `split_at(8)`.
fn be(bytes: &[u8]) -> u64 {
    let mut a = [0u8; INO_LEN];
    a.copy_from_slice(&bytes[..INO_LEN]);
    u64::from_be_bytes(a)
}

fn bad_len(what: &'static str, got: usize, want: &str) -> FormatError {
    FormatError::Invalid {
        what,
        detail: format!("{got} bytes, expected {want}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn keys_round_trip() {
        assert_eq!(decode_inode_key(&inode_key(7)), Ok(7));
        assert_eq!(decode_extmap_key(&extmap_key(7, 65536)), Ok((7, 65536)));
        let k = dirent_key(2, b"abc");
        assert_eq!(decode_dirent_key(&k), Ok((2, &b"abc"[..])));
        let k = xattr_key(9, b"user.x");
        assert_eq!(decode_xattr_key(&k), Ok((9, &b"user.x"[..])));
        assert_eq!(decode_pack_key(&pack_key(11)), Ok(11));
        let id = ChunkId::of(b"x");
        assert_eq!(decode_chunk_key(&id.0), Ok(id));
    }

    #[test]
    fn integers_are_big_endian() {
        assert_eq!(inode_key(1), [0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(&extmap_key(1, 0x0102)[8..], &[0, 0, 0, 0, 0, 0, 1, 2]);
        assert_eq!(pack_key(0x0102), [0, 0, 0, 0, 0, 0, 1, 2]);
    }

    #[test]
    fn decoders_reject_wrong_lengths() {
        assert!(decode_inode_key(&[0; 7]).is_err());
        assert!(decode_inode_key(&[0; 9]).is_err());
        assert!(decode_extmap_key(&[0; 15]).is_err());
        assert!(decode_extmap_key(&[0; 17]).is_err());
        assert!(decode_dirent_key(&[0; 8]).is_err());
        assert!(decode_dirent_key(&[0; 3]).is_err());
        assert!(decode_xattr_key(&[0; 8]).is_err());
        assert!(decode_dirent_key(&[0; 9]).is_ok());
        assert!(decode_pack_key(&[0; 7]).is_err());
        assert!(decode_pack_key(&[0; 9]).is_err());
        for len in (0..64).filter(|&l| l != 32) {
            assert!(decode_chunk_key(&vec![0; len]).is_err(), "{len}");
        }
    }

    #[test]
    fn range_bounds() {
        let r = inode_range(5);
        assert_eq!(r.start, inode_key(5));
        assert_eq!(r.end, Some(inode_key(6)));
        assert_eq!(inode_range(u64::MAX).end, None);
    }

    #[test]
    fn range_contains_exactly_the_rows_of_one_inode() {
        let r = inode_range(5);
        let end = r.end.expect("bounded");
        let inside = [
            extmap_key(5, 0).to_vec(),
            extmap_key(5, u64::MAX).to_vec(),
            dirent_key(5, b"\xff\xff"),
            xattr_key(5, b"a"),
        ];
        for k in &inside {
            assert!(r.start.as_slice() <= k.as_slice() && k.as_slice() < end.as_slice());
        }
        let outside = [
            extmap_key(4, u64::MAX).to_vec(),
            dirent_key(4, b"\xff\xff"),
            extmap_key(6, 0).to_vec(),
            dirent_key(6, b"a"),
        ];
        for k in &outside {
            assert!(!(r.start.as_slice() <= k.as_slice() && k.as_slice() < end.as_slice()));
        }
    }

    proptest! {
        #[test]
        fn extmap_order_is_tuple_order(a in any::<(u64, u64)>(), b in any::<(u64, u64)>()) {
            prop_assert_eq!(
                extmap_key(a.0, a.1).cmp(&extmap_key(b.0, b.1)),
                a.cmp(&b)
            );
        }

        #[test]
        fn dirent_order_is_tuple_order(
            a in (any::<u64>(), proptest::collection::vec(any::<u8>(), 1..20)),
            b in (any::<u64>(), proptest::collection::vec(any::<u8>(), 1..20)),
        ) {
            prop_assert_eq!(
                dirent_key(a.0, &a.1).cmp(&dirent_key(b.0, &b.1)),
                a.cmp(&b)
            );
        }

        #[test]
        fn prefixed_keys_round_trip(
            ino in any::<u64>(),
            name in proptest::collection::vec(any::<u8>(), 1..40),
        ) {
            let dk = dirent_key(ino, &name);
            prop_assert_eq!(decode_dirent_key(&dk), Ok((ino, name.as_slice())));
            let xk = xattr_key(ino, &name);
            prop_assert_eq!(decode_xattr_key(&xk), Ok((ino, name.as_slice())));
        }

        #[test]
        fn pack_order_is_numeric_order(a in any::<u64>(), b in any::<u64>()) {
            prop_assert_eq!(pack_key(a).cmp(&pack_key(b)), a.cmp(&b));
        }

        #[test]
        fn key_decoders_never_panic(buf in proptest::collection::vec(any::<u8>(), 0..40)) {
            let _ = decode_pack_key(&buf);
            let _ = decode_chunk_key(&buf);
            let _ = decode_inode_key(&buf);
            let _ = decode_extmap_key(&buf);
            let _ = decode_dirent_key(&buf);
            let _ = decode_xattr_key(&buf);
        }
    }
}
