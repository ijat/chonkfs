//! Starting inputs for every target, derived from the golden images.
//!
//! Nothing here is checked in as bytes: the goldens under
//! `tests/fixtures/images/` are the single source, and a seed is cut out of
//! them when asked for, in the layout its target reads. A fuzzer that starts
//! from valid structures mutates its way to the interesting invalid ones far
//! faster than from nothing.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use chonkfs_format::{
    CHUNK_TABLE, CREATE_FEATURES, DIRENT_TABLE, DirentRecord, EXTMAP_TABLE, ExtentRef, HEADER_SIZE,
    INODE_TABLE, Mapping, ORPHAN_TABLE, PACK_TABLE, PackRecord, RECOVERY_SHARD_LEN, RECOVERY_TABLE,
    RO_COMPAT_RECOVERY, RecoveryRecord, SYMLINK_TABLE, XATTR_TABLE,
};
use chonkfs_meta::{Meta, coded_blocks, logical_bytes, root_mirrors};
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, PublicHeader, Store, read_header_copies};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

use crate::targets::sim::{open_meta, open_store};
use crate::targets::{
    CHECKSUM_OF_BLOCKS, HASHES_OF_BLOCKS, REPAIR_WHOLE_IMAGE, key_way, seal_volume_image, sel,
    volume,
};

/// Most rows taken from any one table of an image.
const ROWS_PER_TABLE: usize = 64;
/// Most metadata blocks taken from any one image.
const BLOCKS_PER_IMAGE: usize = 64;

/// The golden images as `(version/file name, bytes)`, in name order; empty if
/// the fixtures can't be read (tests that need them assert it isn't).
pub fn golden_images() -> &'static [(String, Vec<u8>)] {
    static GOLDENS: OnceLock<Vec<(String, Vec<u8>)>> = OnceLock::new();
    GOLDENS.get_or_init(load_goldens)
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/images")
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = read.flatten().map(|e| e.path()).collect();
    paths.sort();
    paths
}

fn load_goldens() -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for version in sorted_entries(&fixtures()) {
        for file in sorted_entries(&version) {
            if file.extension().is_none_or(|e| e != "chonk") {
                continue;
            }
            if let (Some(v), Some(f), Ok(bytes)) =
                (version.file_name(), file.file_name(), std::fs::read(&file))
            {
                out.push((
                    format!("{}/{}", v.to_string_lossy(), f.to_string_lossy()),
                    bytes,
                ));
            }
        }
    }
    out
}

/// The golden images that open without a key, which is what every target but
/// `header`, `key_file` and `sealed` can use.
pub fn plain_images() -> impl Iterator<Item = &'static (String, Vec<u8>)> {
    golden_images().iter().filter(|(_, i)| !is_encrypted(i))
}

fn public_header(image: &[u8]) -> Option<PublicHeader> {
    let copies = read_header_copies(&*SimDisk::from_image(image.to_vec())).ok()?;
    PublicHeader::from_copies(&copies).ok()
}

fn is_encrypted(image: &[u8]) -> bool {
    public_header(image).is_some_and(|h| h.is_encrypted())
}

/// The seeds of `target` (one of [`crate::TARGETS`]'s names), without
/// duplicates; empty for an unknown name.
pub fn seeds(target: &str) -> Vec<Vec<u8>> {
    let all = match target {
        "header" => header(),
        "records" => records(),
        "rows" => rows(),
        "pack" => pack(),
        "recovery" => recovery(),
        "meta_block" => meta_block(),
        "volume" => volume_seeds(),
        "image" => image(),
        "repair" => repair(),
        "key_file" => key_file(),
        "sealed" => sealed(),
        _ => Vec::new(),
    };
    let mut seen = HashSet::new();
    all.into_iter().filter(|s| seen.insert(s.clone())).collect()
}

fn tagged(prefix: &[u8], bytes: &[u8]) -> Vec<u8> {
    [prefix, bytes].concat()
}

/// Header slots A and B and the tail copy of each image.
fn header() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let tail = image.len().saturating_sub(HEADER_SIZE);
        for at in [0, HEADER_SIZE, tail] {
            if let Some(copy) = image.get(at..at + HEADER_SIZE) {
                out.push(copy.to_vec());
            }
        }
    }
    out
}

/// The allocator state and metadata page table of every root in every ring.
fn records() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some((_, store)) = open_store(image.clone(), false, 0) else {
            continue;
        };
        let Ok(header) = store.header() else {
            continue;
        };
        for root in &header.roots {
            if let Ok(alloc) = store.read_mirrored(&root.alloc) {
                out.push(tagged(&[0], &alloc));
            }
            if let Some(Ok(table)) = root.meta.as_ref().map(|m| store.read_mirrored(m)) {
                out.push(tagged(&[1], &table));
            }
        }
    }
    out
}

/// Up to [`ROWS_PER_TABLE`] `(key, value)` rows of `table`; none if the image
/// lacks it.
fn table_rows(db: &Database, table: &'static str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Ok(txn) = db.begin_read() else {
        return Vec::new();
    };
    let Ok(table) = txn.open_table(TableDefinition::<&[u8], &[u8]>::new(table)) else {
        return Vec::new();
    };
    let Ok(iter) = table.iter() else {
        return Vec::new();
    };
    iter.take(ROWS_PER_TABLE)
        .flatten()
        .map(|(k, v)| (k.value().to_vec(), v.value().to_vec()))
        .collect()
}

/// A sample of every table: each key and each value under the selector of the
/// decoder for it, plus the names of directory entries.
fn rows() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some((_, meta)) = open_meta(image.clone(), false) else {
            continue;
        };
        let Ok(db) = meta.db() else {
            continue;
        };
        // (table, key selector, value selector; none for rows that are not
        // records of their own)
        let tables = [
            (INODE_TABLE, sel::INODE_KEY, Some(sel::INODE_VALUE)),
            (DIRENT_TABLE, sel::DIRENT_KEY, Some(sel::DIRENT_VALUE)),
            (EXTMAP_TABLE, sel::EXTMAP_KEY, Some(sel::MAPPING)),
            (XATTR_TABLE, sel::XATTR_KEY, Some(sel::XATTR_VALUE)),
            (SYMLINK_TABLE, sel::INODE_KEY, None),
            (ORPHAN_TABLE, sel::INODE_KEY, None),
            (CHUNK_TABLE, sel::CHUNK_KEY, Some(sel::CHUNK_RECORD)),
            (PACK_TABLE, sel::PACK_KEY, Some(sel::PACK_RECORD)),
            (RECOVERY_TABLE, sel::PACK_KEY, Some(sel::RECOVERY_RECORD)),
        ];
        for (table, key_sel, value_sel) in tables {
            for (key, value) in table_rows(db, table) {
                out.push(tagged(&[key_sel], &key));
                if let Some(value_sel) = value_sel {
                    out.push(tagged(&[value_sel], &value));
                }
                if table == EXTMAP_TABLE {
                    match Mapping::decode(&value) {
                        Ok(Mapping::Direct(_)) => out.push(tagged(&[sel::DIRECT_MAPPING], &value)),
                        Ok(Mapping::Chunk(_)) => out.push(tagged(&[sel::CHUNK_MAPPING], &value)),
                        Err(_) => {}
                    }
                }
                if table == DIRENT_TABLE
                    && let Ok(dirent) = DirentRecord::decode(&value)
                {
                    out.push(tagged(&[sel::NAME], dirent.name.as_bytes()));
                }
            }
        }
    }
    out
}

/// Every pack record in an image's `fs.pack` with the extent it names.
fn pack() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some((_, meta)) = open_meta(image.clone(), false) else {
            continue;
        };
        let Ok(db) = meta.db() else {
            continue;
        };
        for (_, value) in table_rows(db, PACK_TABLE) {
            if let Ok(rec) = PackRecord::decode(&value)
                && let Ok(stored) = meta.store().read_extent(&rec.extent)
            {
                out.push(tagged(&rec.encode(), &stored));
            }
        }
    }
    out
}

/// For every pack with a recovery row that binds to it, the real writer's
/// stored bytes and parity in the layouts of both modes of the target: round
/// trips with no damage, one lost block and one flipped parity block, and
/// crafted inputs with the row's own hashes and checksum, and with both taken
/// from the blocks as given.
fn recovery() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some((_, meta)) = open_meta(image.clone(), false) else {
            continue;
        };
        let Ok(db) = meta.db() else {
            continue;
        };
        let packs: HashMap<_, _> = table_rows(db, PACK_TABLE)
            .into_iter()
            .filter_map(|(k, v)| Some((k, PackRecord::decode(&v).ok()?)))
            .collect();
        for (key, value) in table_rows(db, RECOVERY_TABLE) {
            let (Ok(row), Some(pack)) = (RecoveryRecord::decode(&value), packs.get(&key)) else {
                continue;
            };
            let store = meta.store();
            if let (true, Ok(stored), Ok(parity)) = (
                row.binds(&pack.extent),
                store.read_extent(&pack.extent),
                store.read_extent(&row.parity),
            ) {
                out.extend(recovery_seeds(&row, &pack.extent, &stored, &parity));
            }
        }
    }
    out
}

fn recovery_seeds(
    row: &RecoveryRecord,
    pack: &ExtentRef,
    stored: &[u8],
    parity: &[u8],
) -> Vec<Vec<u8>> {
    // `m` is `1 + field % k`, so the field is `m - 1`.
    let field = (row.parity_shards - 1).to_le_bytes();
    let round_trip = |damage: &[(u16, u8)]| {
        let mut seed = vec![
            0,
            field[0],
            field[1],
            u8::try_from(damage.len()).unwrap_or_default(),
        ];
        for (block, kind) in damage {
            seed.extend_from_slice(&block.to_le_bytes());
            seed.push(*kind);
        }
        seed.extend_from_slice(stored);
        seed
    };
    let mut padded = stored.to_vec();
    padded.resize(usize::from(row.data) * RECOVERY_SHARD_LEN as usize, 0);
    let header = |flags: u8| {
        let mut seed = vec![1, flags];
        seed.extend_from_slice(&pack.len.to_le_bytes());
        seed.extend_from_slice(&row.data.to_le_bytes());
        seed.extend_from_slice(&row.parity_shards.to_le_bytes());
        seed.extend_from_slice(&pack.checksum.0);
        seed
    };
    let mut explicit = header(0);
    for hash in &row.hashes {
        explicit.extend_from_slice(hash);
    }
    let mut of_blocks = header(HASHES_OF_BLOCKS | CHECKSUM_OF_BLOCKS);
    for seed in [&mut explicit, &mut of_blocks] {
        seed.extend_from_slice(&padded);
        seed.extend_from_slice(parity);
    }
    vec![
        round_trip(&[]),
        round_trip(&[(0, 1)]),
        // The first parity block, flipped.
        round_trip(&[(row.data, 0)]),
        explicit,
        of_blocks,
    ]
}

/// An even spread of up to [`BLOCKS_PER_IMAGE`] committed metadata blocks of
/// each image.
fn meta_block() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some((_, meta)) = open_meta(image.clone(), false) else {
            continue;
        };
        let Ok(blocks) = coded_blocks(&meta) else {
            continue;
        };
        let step = blocks.len().div_ceil(BLOCKS_PER_IMAGE).max(1);
        for (codec, transform, stored) in blocks.into_iter().step_by(step) {
            let head = [codec.to_le_bytes(), transform.to_le_bytes()].concat();
            out.push(tagged(&head, &stored));
        }
    }
    out
}

/// The redb bytes of each image with its features, once for a plain run and
/// once with squeeze and compaction on.
fn volume_seeds() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some((_, meta)) = open_meta(image.clone(), false) else {
            continue;
        };
        let (Ok(header), Ok(logical)) = (meta.store().header(), logical_bytes(&meta)) else {
            continue;
        };
        let mut features =
            u8::try_from(header.features.incompat & CREATE_FEATURES.incompat).unwrap_or_default();
        if header.features.ro_compat & RO_COMPAT_RECOVERY != 0 {
            features |= volume::RECOVERY;
        }
        let case = if header.settings.case_sensitive {
            volume::CASE_SENSITIVE
        } else {
            0
        };
        for flags in [case, case | volume::SQUEEZE | volume::COMPACT] {
            out.push(tagged(&[flags, features], &logical));
        }
    }
    out
}

/// Each whole image, opened read-only at its newest root.
fn image() -> Vec<Vec<u8>> {
    plain_images()
        .map(|(_, image)| tagged(&[0], image))
        .collect()
}

/// The key file and the recovery code of each golden that has them: the key
/// file's content, and the first line of the code's file.
fn key_file() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for version in sorted_entries(&fixtures()) {
        if let Ok(key) = std::fs::read(version.join("test.key")) {
            out.push(key);
        }
        if let Ok(text) = std::fs::read(version.join("recovery-code.txt")) {
            out.extend(text.split(|&b| b == b'\n').next().map(<[u8]>::to_vec));
        }
    }
    out
}

/// From each encrypted golden: its key slot records, the sealed allocator
/// state and page table of every root, its sealed packs and an even spread of
/// its sealed metadata blocks, each under the selector of `targets::sealed`.
fn sealed() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some(public) = public_header(image) else {
            continue;
        };
        out.extend(public.slots().iter().map(|s| tagged(&[0], s.as_bytes())));
        let disk = SimDisk::from_image(image.clone());
        let Ok((store, _)) = Store::open_with(disk, OpenOptions::default(), &key_way()) else {
            continue;
        };
        for root in &public.header().roots {
            let mirrors = std::iter::once(&root.alloc).chain(&root.meta);
            out.extend(
                mirrors
                    .filter_map(|m| store.read_mirrored(m).ok())
                    .map(|r| tagged(&[1], &r)),
            );
        }
        let Ok(meta) = Meta::open(Arc::new(store)) else {
            continue;
        };
        if let Ok(db) = meta.db() {
            for (_, value) in table_rows(db, PACK_TABLE) {
                if let Ok(rec) = PackRecord::decode(&value)
                    && let Ok(stored) = meta.store().read_extent(&rec.extent)
                {
                    out.push(tagged(&[2], &stored));
                }
            }
        }
        if let Ok(blocks) = coded_blocks(&meta) {
            let step = blocks.len().div_ceil(BLOCKS_PER_IMAGE).max(1);
            out.extend(
                blocks
                    .into_iter()
                    .step_by(step)
                    .map(|(_, _, stored)| tagged(&[3], &stored)),
            );
        }
    }
    out
}

/// Packs per image that get their own damage seeds.
const PACKS_PER_IMAGE: usize = 2;

/// Damage kinds of the `repair` target: flip the first byte of the block, or
/// make it and the next one unreadable.
const FLIP: u8 = 0;
const FAIL_TWO: u8 = 3;

/// The block number of the first block of `e`, as `repair` selectors name it.
fn block_of(e: &ExtentRef) -> Option<u16> {
    u16::try_from(e.offset / chonkfs_format::BLOCK_SIZE).ok()
}

/// The `repair` selectors for the first `count` blocks of `e`.
fn blocks_of(e: &ExtentRef, count: usize, kind: u8) -> Vec<(u16, u8)> {
    let blocks = (e.len as usize).div_ceil(RECOVERY_SHARD_LEN as usize);
    block_of(e)
        .into_iter()
        .flat_map(|first| (0..blocks.min(count)).map(move |i| (first + i as u16, kind)))
        .collect()
}

fn repair_input(flags: u8, damage: &[(u16, u8)], rest: &[u8]) -> Vec<u8> {
    let mut out = vec![flags, u8::try_from(damage.len()).unwrap_or_default()];
    for (block, kind) in damage {
        out.extend_from_slice(&block.to_le_bytes());
        out.push(*kind);
    }
    out.extend_from_slice(rest);
    out
}

/// Whole images and sealed volumes with damage the repair code is meant to
/// meet: a copy of each kind of mirrored metadata structure, a header slot,
/// the tail copy, a kind-1 extent, and, for packs with a recovery row, a
/// block, m blocks, m + 1 blocks and an unreadable span of the pack, a block
/// of its parity, and both.
fn repair() -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (_, image) in golden_images() {
        let Some((_, store)) = open_store(image.clone(), false, 0) else {
            continue;
        };
        let Ok(header) = store.header() else {
            continue;
        };
        let whole = |damage: &[(u16, u8)]| repair_input(REPAIR_WHOLE_IMAGE, damage, image);
        out.push(whole(&[]));
        let mut meta_copies = Vec::new();
        let mut table_copy = None;
        if let Some(root) = header.roots.first() {
            meta_copies.extend(block_of(&root.alloc.copies[0]).map(|b| (b, FLIP)));
            table_copy = root.meta.as_ref().and_then(|m| block_of(&m.copies[0]));
            if let Ok(mirrors) = root_mirrors(&store, root)
                && let Some(block) = mirrors.blocks.first()
            {
                meta_copies.extend(block_of(&block.copies[1]).map(|b| (b, FLIP)));
            }
            out.push(whole(&meta_copies));
            let tail = root.data_end / chonkfs_format::BLOCK_SIZE;
            out.push(whole(&[
                (0, FLIP),
                (u16::try_from(tail).unwrap_or(0), FLIP),
            ]));
        }
        let older_alloc = header
            .roots
            .get(1)
            .and_then(|r| block_of(&r.alloc.copies[0]));
        for block in table_copy.into_iter().chain(older_alloc) {
            out.push(whole(&[(block, FLIP)]));
        }
        out.extend(sealed_repair_seed(image));
        out.extend(pack_damage(image).iter().map(|damage| whole(damage)));
    }
    out
}

/// The redb bytes of `image` sealed into a fresh image, with an allocator
/// copy and a metadata block copy of that image damaged.
fn sealed_repair_seed(image: &[u8]) -> Option<Vec<u8>> {
    let (_, meta) = open_meta(image.to_vec(), false)?;
    let header = meta.store().header().ok()?;
    let logical = logical_bytes(&meta).ok()?;
    let mut features =
        u8::try_from(header.features.incompat & CREATE_FEATURES.incompat).unwrap_or_default();
    if header.features.ro_compat & RO_COMPAT_RECOVERY != 0 {
        features |= volume::RECOVERY;
    }
    let flags = u8::from(header.settings.case_sensitive);
    let sealed = seal_volume_image(flags, features, &logical)?;
    let (_, store) = open_store(sealed, false, 0)?;
    let root = store.header().ok()?.roots.first().copied()?;
    let mut damage: Vec<(u16, u8)> = block_of(&root.alloc.copies[0])
        .map(|b| (b, FLIP))
        .into_iter()
        .collect();
    let mirrors = root_mirrors(&store, &root).ok()?;
    damage.extend(
        mirrors
            .blocks
            .first()
            .and_then(|b| block_of(&b.copies[0]))
            .map(|b| (b, FLIP)),
    );
    let mut rest = vec![features];
    rest.extend_from_slice(&logical);
    Some(repair_input(flags, &damage, &rest))
}

/// Damage lists for the first [`PACKS_PER_IMAGE`] packs of `image` that have a
/// bound recovery row, and for its first kind-1 extent.
fn pack_damage(image: &[u8]) -> Vec<Vec<(u16, u8)>> {
    let mut out = Vec::new();
    let Some((_, meta)) = open_meta(image.to_vec(), false) else {
        return out;
    };
    let Ok(db) = meta.db() else {
        return out;
    };
    let kind_one =
        table_rows(db, EXTMAP_TABLE)
            .into_iter()
            .find_map(|(_, v)| match Mapping::decode(&v) {
                Ok(Mapping::Direct(m)) => Some(m.extent),
                _ => None,
            });
    if let Some(extent) = kind_one {
        out.push(blocks_of(&extent, 1, FLIP));
    }
    let packs: HashMap<_, _> = table_rows(db, PACK_TABLE)
        .into_iter()
        .filter_map(|(k, v)| Some((k, PackRecord::decode(&v).ok()?)))
        .collect();
    let mut taken = 0;
    for (key, value) in table_rows(db, RECOVERY_TABLE) {
        let (Ok(row), Some(pack)) = (RecoveryRecord::decode(&value), packs.get(&key)) else {
            continue;
        };
        if !row.binds(&pack.extent) || taken == PACKS_PER_IMAGE {
            continue;
        }
        taken += 1;
        let m = usize::from(row.parity_shards);
        // The pack's blocks, then its parity's: m of them are repairable,
        // m + 1 are not.
        let mut shards = blocks_of(&pack.extent, usize::MAX, FLIP);
        shards.extend(blocks_of(&row.parity, usize::MAX, FLIP));
        out.push(blocks_of(&pack.extent, 1, FLIP));
        out.push(shards[..m.min(shards.len())].to_vec());
        out.push(shards[..(m + 1).min(shards.len())].to_vec());
        out.push(blocks_of(&pack.extent, 1, FAIL_TWO));
        out.push(blocks_of(&row.parity, 1, FLIP));
        let mut both = blocks_of(&pack.extent, 1, FLIP);
        both.extend(blocks_of(&row.parity, 1, FLIP));
        out.push(both);
    }
    out
}
