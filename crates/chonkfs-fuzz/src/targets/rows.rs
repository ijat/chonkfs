//! Target `rows`: the values and keys of the file-system tables.

use chonkfs_format::{
    ChunkMapping, ChunkRecord, DirentRecord, ExtentMapping, InodeRecord, Mapping, PackRecord,
    RecoveryRecord, Result, XattrValue, decode_chunk_key, decode_dirent_key, decode_extmap_key,
    decode_inode_key, decode_pack_key, decode_xattr_key, name_key, validate_name,
};

/// An operation: its name and a run over the bytes that says whether they
/// decoded (so tests can tell a seed that reaches the decoder from one that
/// bounces off the first check).
type Op = (&'static str, fn(&[u8]) -> bool);

/// The operations the selector byte picks from (modulo their number). The
/// order is part of the seeds: [`sel`] names each position.
const OPS: &[Op] = &[
    ("inode value", |b| {
        round_trip("inode record", b, InodeRecord::decode, InodeRecord::encode)
    }),
    ("dirent value", |b| {
        round_trip(
            "directory entry",
            b,
            DirentRecord::decode,
            DirentRecord::encode,
        )
    }),
    ("direct mapping", |b| {
        round_trip(
            "direct mapping",
            b,
            ExtentMapping::decode,
            ExtentMapping::encode,
        )
    }),
    ("chunk mapping", |b| {
        round_trip(
            "chunk mapping",
            b,
            ChunkMapping::decode,
            ChunkMapping::encode,
        )
    }),
    ("mapping", |b| {
        round_trip("mapping", b, Mapping::decode, Mapping::encode)
    }),
    ("xattr value", |b| {
        round_trip("xattr value", b, XattrValue::decode, XattrValue::encode)
    }),
    ("pack record", |b| {
        round_trip("pack record", b, PackRecord::decode, PackRecord::encode)
    }),
    ("chunk record", |b| {
        round_trip("chunk record", b, ChunkRecord::decode, ChunkRecord::encode)
    }),
    ("inode key", |b| decode_inode_key(b).is_ok()),
    ("extmap key", |b| decode_extmap_key(b).is_ok()),
    ("pack key", |b| decode_pack_key(b).is_ok()),
    ("chunk key", |b| decode_chunk_key(b).is_ok()),
    ("dirent key", |b| decode_dirent_key(b).is_ok()),
    ("xattr key", |b| decode_xattr_key(b).is_ok()),
    ("name", name),
    ("recovery record", |b| {
        round_trip(
            "recovery record",
            b,
            RecoveryRecord::decode,
            RecoveryRecord::encode,
        )
    }),
];

/// Positions in [`OPS`], for the seeds.
pub(crate) mod sel {
    pub const INODE_VALUE: u8 = 0;
    pub const DIRENT_VALUE: u8 = 1;
    pub const DIRECT_MAPPING: u8 = 2;
    pub const CHUNK_MAPPING: u8 = 3;
    pub const MAPPING: u8 = 4;
    pub const XATTR_VALUE: u8 = 5;
    pub const PACK_RECORD: u8 = 6;
    pub const CHUNK_RECORD: u8 = 7;
    pub const INODE_KEY: u8 = 8;
    pub const EXTMAP_KEY: u8 = 9;
    pub const PACK_KEY: u8 = 10;
    pub const CHUNK_KEY: u8 = 11;
    pub const DIRENT_KEY: u8 = 12;
    pub const XATTR_KEY: u8 = 13;
    pub const NAME: u8 = 14;
    pub const RECOVERY_RECORD: u8 = 15;
}

/// `[selector][bytes]`: one row decoder or key decoder, or the name checks.
/// Wherever a type has `encode` and equality, what decodes must encode and
/// decode to an equal value; if not, the process aborts, which a fuzzer
/// reports as a crash.
pub fn rows(data: &[u8]) {
    if let Some((&sel, bytes)) = data.split_first() {
        rows_op(sel, bytes);
    }
}

/// Runs the operation `sel` selects on `bytes`; whether they decoded.
pub fn rows_op(sel: u8, bytes: &[u8]) -> bool {
    OPS.get(usize::from(sel) % OPS.len())
        .is_some_and(|(_, run)| run(bytes))
}

/// Decodes, encodes and decodes again.
fn round_trip<T: PartialEq>(
    what: &str,
    bytes: &[u8],
    decode: fn(&[u8]) -> Result<T>,
    encode: fn(&T) -> Vec<u8>,
) -> bool {
    let Ok(first) = decode(bytes) else {
        return false;
    };
    match decode(&encode(&first)) {
        Ok(second) if second == first => true,
        _ => asymmetric(what),
    }
}

/// Ends the process on a record that doesn't survive its own encoding. This
/// is the one deliberate failure of a target, written as an abort because a
/// library may not `panic!`; the message on stderr names the type, since an
/// abort carries nothing else.
fn asymmetric(what: &str) -> ! {
    eprintln!("chonkfs-fuzz: {what} changed in decode, encode, decode");
    std::process::abort()
}

/// A name as a directory entry may carry it, and the key it gets under both
/// case modes.
fn name(bytes: &[u8]) -> bool {
    let Ok(name) = validate_name(bytes) else {
        return false;
    };
    std::hint::black_box((name_key(name, true), name_key(name, false)));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_name_their_positions() {
        assert_eq!(OPS.len(), 16);
        for (sel, name) in [
            (sel::INODE_VALUE, "inode value"),
            (sel::DIRENT_VALUE, "dirent value"),
            (sel::DIRECT_MAPPING, "direct mapping"),
            (sel::CHUNK_MAPPING, "chunk mapping"),
            (sel::MAPPING, "mapping"),
            (sel::XATTR_VALUE, "xattr value"),
            (sel::PACK_RECORD, "pack record"),
            (sel::CHUNK_RECORD, "chunk record"),
            (sel::INODE_KEY, "inode key"),
            (sel::EXTMAP_KEY, "extmap key"),
            (sel::PACK_KEY, "pack key"),
            (sel::CHUNK_KEY, "chunk key"),
            (sel::DIRENT_KEY, "dirent key"),
            (sel::XATTR_KEY, "xattr key"),
            (sel::NAME, "name"),
            (sel::RECOVERY_RECORD, "recovery record"),
        ] {
            assert_eq!(OPS.get(usize::from(sel)).map(|op| op.0), Some(name));
        }
    }
}
