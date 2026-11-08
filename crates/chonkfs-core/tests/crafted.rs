//! Crafted (hostile) images through the `Filesystem` trait: the work and
//! memory one call costs stay bounded by what it asked for, whatever the
//! image claims (security review S1), and values the kernel can't take never
//! reach it (S3).
//!
//! Work is counted, not timed: the simulated disk counts the bytes each call
//! asks it for. Every extent a read loads is read (into a buffer of that
//! size) and hashed in full, so those bytes are the read's I/O, hashing and
//! buffer memory alike.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::Read;
use std::sync::Arc;

use chonkfs_core::testing::{
    Fixture, START, edit_inode, fixture, fixture_with, force_commit, pack_cache_stats, pack_rows,
    put_chunk_row, put_mapping_row, put_pack_row, put_recovery_row, recovery_row_for, reopen,
    reopen_with, set_next_pack, verify_image, write_extent,
};
use chonkfs_core::{ManualClock, Volume};
use chonkfs_format::{
    ChunkId, ChunkMapping, ChunkRecord, CodecId, DATA_START, DIRENT_TABLE, DirentRecord,
    EXTMAP_TABLE, ExtentMapping, ExtentRef, FileKind, INODE_TABLE, InodeRecord, MAX_INO,
    MAX_MAPPED_EXTENT_LEN, MAX_PACK_STORED_LEN, MIN_CHUNK_MAPPING_SPACING, MIN_MAPPING_SPACING,
    Mapping, PackRecord, ROOT_INO, TransformId, dirent_key, extmap_key, inode_key, name_key,
};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags, VfsError, XattrMode};
use redb::{ReadableTable, TableDefinition};

/// Runs `f` and returns its result with the bytes it asked `disk` for.
fn read_during<T>(disk: &SimDisk, f: impl FnOnce() -> T) -> (T, u64) {
    let before = disk.read_bytes();
    let out = f();
    (out, disk.read_bytes() - before)
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

const CTX: Ctx = Ctx {
    uid: 501,
    gid: 20,
    pid: 0,
};

type Raw = TableDefinition<'static, &'static [u8], &'static [u8]>;
const INODE: Raw = TableDefinition::new(INODE_TABLE);
const DIRENT: Raw = TableDefinition::new(DIRENT_TABLE);
const EXTMAP: Raw = TableDefinition::new(EXTMAP_TABLE);

/// An image with one 64 KiB file (one mapping), and that file's inode.
struct Base {
    image: Vec<u8>,
    ino: u64,
    mapping: ExtentMapping,
}

fn base() -> Base {
    let f = fixture(true);
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let (e, fh) = f
        .vol
        .create(&CTX, Ino::ROOT, b"f", 0o644, flags, false)
        .unwrap();
    let ino = e.attr.ino;
    f.vol.write(ino, Some(fh), 0, &vec![0xab; 65536]).unwrap();
    f.vol.release(ino, fh);
    let mapping = chonkfs_core::testing::mappings(&f.vol, ino.0)[0]
        .1
        .direct()
        .unwrap();
    f.vol.close().unwrap();
    Base {
        image: f.disk.image(),
        ino: ino.0,
        mapping,
    }
}

/// Applies `f` to a write transaction on `image` and returns the result.
fn edit(image: &[u8], f: impl FnOnce(&redb::WriteTransaction)) -> Vec<u8> {
    let disk = SimDisk::from_image(image.to_vec());
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let txn = meta.begin_write().unwrap();
    f(&txn);
    txn.commit().unwrap();
    meta.commit().unwrap();
    disk.image()
}

fn open(image: Vec<u8>) -> (Arc<SimDisk>, Volume) {
    reopen(image, &Arc::new(ManualClock::new(START)))
}

fn set_inode(t: &redb::WriteTransaction, ino: u64, f: impl FnOnce(&mut InodeRecord)) {
    let mut table = t.open_table(INODE).unwrap();
    let mut rec = InodeRecord::decode(
        table
            .get(inode_key(ino).as_slice())
            .unwrap()
            .unwrap()
            .value(),
    )
    .unwrap();
    f(&mut rec);
    table
        .insert(inode_key(ino).as_slice(), rec.encode().as_slice())
        .unwrap();
}

fn is_io<T>(r: &Result<T, VfsError>) -> bool {
    matches!(r, Err(VfsError::Io(_)))
}

/// The instrument on a known answer: reading one extent costs exactly its
/// length.
#[test]
fn the_instrument_counts_the_bytes_read() {
    let b = base();
    let disk = SimDisk::from_image(b.image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let (r, n) = read_during(&disk, || store.read_extent(&b.mapping.extent));
    assert_eq!(r.unwrap(), vec![0xab; 65536]);
    assert_eq!(n, 65536);
    let (_, n) = read_during(&disk, || ());
    assert_eq!(n, 0);
}

#[test]
fn a_normal_read_is_the_baseline() {
    let b = base();
    let (disk, vol) = open(b.image);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, 4096));
    assert_eq!(r.unwrap(), vec![0xab; 4096]);
    // One 64 KiB extent plus a few metadata pages.
    assert!((64 * KIB..MIB).contains(&n), "{n}");
}

/// The security reviewer's case A: 4096 one-byte mappings that all point at
/// one 64 KiB extent. Before the fix a 4 KiB read loaded and hashed that
/// extent 4096 times (256 MiB).
#[test]
fn many_mappings_in_a_small_read_fail_without_loading_them() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut x = t.open_table(EXTMAP).unwrap();
        for off in 0..4096u64 {
            let m = ExtentMapping {
                logical_len: 1,
                ..b.mapping
            };
            x.insert(extmap_key(b.ino, off).as_slice(), m.encode().as_slice())
                .unwrap();
        }
    });
    let (disk, vol) = open(img);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, 4096));
    assert!(is_io(&r), "{r:?}");
    // Refused on the mapping count, before loading even one extent.
    assert!(n < 64 * KIB, "a 4 KiB read read {n} bytes");
}

/// The most bytes a read of `len` file bytes may ask the disk for: the
/// format's limits alone allow `1 + ⌈(len − 1) / 4096⌉` mappings, each with
/// an extent of at most 69,632 bytes (about 17 × `len`), plus `slack` for
/// metadata pages.
fn read_bound(len: u64, slack: u64) -> u64 {
    (1 + (len - 1).div_ceil(MIN_MAPPING_SPACING)) * u64::from(MAX_MAPPED_EXTENT_LEN) + slack
}

/// Review F4, the reviewer's example: mappings 4096 bytes apart, each over its
/// own 64 KiB extent. Every limit holds and `check` passes, so the read must
/// succeed; it is also the costliest layout the limits allow, and stays
/// within the count-derived bound.
#[test]
fn a_check_clean_layout_of_dense_mappings_reads_within_the_bound() {
    let f = fixture(true);
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let (e, fh) = f
        .vol
        .create(&CTX, Ino::ROOT, b"dense", 0o644, flags, false)
        .unwrap();
    let ino = e.attr.ino;
    // 256 blocks of 64 KiB, block `i` filled with byte `i`: one extent each.
    for chunk in 0..16u64 {
        let data: Vec<u8> = (0..16u64)
            .flat_map(|j| vec![(chunk * 16 + j) as u8; 65536])
            .collect();
        f.vol.write(ino, Some(fh), chunk * MIB, &data).unwrap();
    }
    f.vol.release(ino, fh);
    let blocks: Vec<(u64, ExtentMapping)> = chonkfs_core::testing::mappings(&f.vol, ino.0)
        .into_iter()
        .map(|(off, m)| (off, m.direct().unwrap()))
        .collect();
    assert_eq!(blocks.len(), 256);
    f.vol.close().unwrap();
    let img = edit(&f.disk.image(), |t| {
        let mut x = t.open_table(EXTMAP).unwrap();
        for (i, (off, m)) in (0u64..).zip(&blocks) {
            assert_eq!(m.extent.len, 65536);
            x.remove(extmap_key(ino.0, *off).as_slice()).unwrap();
            let dense = ExtentMapping {
                logical_len: 4096,
                ..*m
            };
            x.insert(
                extmap_key(ino.0, i * 4096).as_slice(),
                dense.encode().as_slice(),
            )
            .unwrap();
        }
        drop(x);
        set_inode(t, ino.0, |r| r.size = MIB);
    });
    let report = verify_image(img.clone());
    assert!(report.is_ok(), "{:#?}", report.problems);

    let (disk, vol) = open(img);
    let (r, n) = read_during(&disk, || vol.read(ino, None, 0, MIB as u32));
    let want: Vec<u8> = (0..256u64).flat_map(|i| vec![i as u8; 4096]).collect();
    assert!(r.unwrap() == want, "content differs");
    assert!(n >= 256 * 64 * KIB, "loads every extent whole: {n}");
    assert!(n <= read_bound(MIB, MIB), "a 1 MiB read read {n} bytes");
}

/// Mappings far enough apart, all pointing at one 64 KiB extent for one byte
/// each (`check` would refuse the sharing; the reader doesn't need to): each
/// allowed mapping costs one extent load, so the read stays within the
/// count-derived bound, where an unbounded count would load without limit.
#[test]
fn a_read_loads_at_most_one_extent_per_allowed_mapping() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut x = t.open_table(EXTMAP).unwrap();
        for i in 0..256u64 {
            let m = ExtentMapping {
                logical_len: 1,
                ..b.mapping
            };
            x.insert(
                extmap_key(b.ino, i * 4096).as_slice(),
                m.encode().as_slice(),
            )
            .unwrap();
        }
        drop(x);
        set_inode(t, b.ino, |r| r.size = MIB);
    });
    let (disk, vol) = open(img);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, MIB as u32));
    let got = r.unwrap();
    assert!((0..256).all(|i| got[i * 4096] == 0xab && got[i * 4096 + 1] == 0));
    assert!(n <= read_bound(MIB, MIB), "a 1 MiB read read {n} bytes");
}

#[test]
fn an_oversized_extent_pointer_fails_before_allocating() {
    let b = base();
    let img = edit(&b.image, |t| {
        let mut x = t.open_table(EXTMAP).unwrap();
        let mut m = b.mapping;
        m.extent.len = u32::MAX;
        x.insert(extmap_key(b.ino, 0).as_slice(), m.encode().as_slice())
            .unwrap();
    });
    let (disk, vol) = open(img);
    let (r, n) = read_during(&disk, || vol.read(Ino(b.ino), None, 0, 4096));
    assert!(is_io(&r), "{r:?}");
    assert!(n < MIB, "{n}");
}

/// The store checks an extent pointer against the image's end before it
/// allocates the buffer (pointers to metadata aren't capped by the mapping
/// decoder).
#[test]
fn the_store_checks_the_image_end_before_allocating() {
    let b = base();
    let disk = SimDisk::from_image(b.image);
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let past_end = ExtentRef {
        offset: DATA_START,
        len: u32::MAX,
        ..b.mapping.extent
    };
    let (r, n) = read_during(&disk, || store.read_extent(&past_end));
    assert!(
        matches!(&r, Err(chonkfs_store::StoreError::CorruptExtent { problem, .. }) if problem.contains("end of the image")),
        "{r:?}"
    );
    assert_eq!(
        n, 0,
        "nothing read (or allocated) for a pointer past the end"
    );
}

/// The security reviewer's case B: directory entries naming inodes the FUSE
/// adapter's `+ 2` mapping would overflow.
#[test]
fn an_entry_naming_an_inode_above_the_maximum_is_an_io_error() {
    let b = base();
    for big in [u64::MAX, MAX_INO + 1] {
        let img = edit(&b.image, |t| {
            let mut d = t.open_table(DIRENT).unwrap();
            let rec = DirentRecord {
                ino: big,
                kind: FileKind::File,
                name: "big".into(),
            };
            d.insert(
                dirent_key(ROOT_INO, &name_key("big", true)).as_slice(),
                rec.encode().as_slice(),
            )
            .unwrap();
        });
        let (_disk, vol) = open(img);
        assert!(is_io(&vol.lookup(Ino::ROOT, b"big")), "lookup of {big:#x}");
        let fh = vol.opendir(&CTX, Ino::ROOT).unwrap();
        let mut listed = Vec::new();
        let r = vol.readdir(Ino::ROOT, Some(fh), 0, &mut |e| {
            listed.push(e.ino.0);
            true
        });
        assert!(is_io(&r), "readdir with {big:#x}");
        assert!(!listed.contains(&big), "{listed:x?}");
    }
}

/// Adds a second entry "g" to the root of the base image and sets the root's
/// `size` (its entry count) to `size`.
fn root_with_two_rows(b: &Base, size: u64) -> Vec<u8> {
    edit(&b.image, |t| {
        let mut d = t.open_table(DIRENT).unwrap();
        let rec = DirentRecord {
            ino: b.ino,
            kind: FileKind::File,
            name: "g".into(),
        };
        d.insert(
            dirent_key(ROOT_INO, &name_key("g", true)).as_slice(),
            rec.encode().as_slice(),
        )
        .unwrap();
        drop(d);
        set_inode(t, ROOT_INO, |r| r.size = size);
    })
}

fn list_root(vol: &Volume) -> Result<Vec<Vec<u8>>, VfsError> {
    let fh = vol.opendir(&CTX, Ino::ROOT)?;
    let mut names = Vec::new();
    vol.readdir(Ino::ROOT, Some(fh), 0, &mut |e| {
        names.push(e.name.clone());
        true
    })?;
    Ok(names)
}

/// A directory holds `size` entries; a listing never collects more rows than
/// that, whatever the tree claims.
#[test]
fn a_directory_with_more_rows_than_its_size_fails_to_list() {
    let b = base();
    let (_disk, vol) = open(root_with_two_rows(&b, 1));
    assert!(is_io(&list_root(&vol)));
}

#[test]
fn a_directory_whose_size_matches_its_rows_lists_them() {
    let b = base();
    let (_disk, vol) = open(root_with_two_rows(&b, 2));
    let names = list_root(&vol).unwrap();
    assert_eq!(
        names,
        [b".".to_vec(), b"..".to_vec(), b"f".to_vec(), b"g".to_vec()]
    );
}

/// The security reviewer's case C, and a directory whose parent is out of
/// range: nothing above the limits reaches `getattr`.
#[test]
fn sizes_and_parents_above_the_maximum_are_io_errors() {
    let b = base();
    let img = edit(&b.image, |t| set_inode(t, b.ino, |r| r.size = u64::MAX));
    let (_disk, vol) = open(img);
    assert!(is_io(&vol.getattr(Ino(b.ino), None)));
    assert!(is_io(&vol.read(Ino(b.ino), None, 0, 10)));

    let img = edit(&b.image, |t| {
        set_inode(t, ROOT_INO, |r| r.parent = MAX_INO + 1);
    });
    let (_disk, vol) = open(img);
    assert!(is_io(&vol.getattr(Ino::ROOT, None)));
}

// ---- kind 2: pack references (feature `packed`) ----
//
// The per-kind read bound (FORMAT.md → Limits that bound a read): a read of
// `L` bytes meets `N = 1 + ⌈(L − 1) / 4096⌉` mappings, `N₂ = 1 +
// ⌈(L − 1) / 262,144⌉` of them kind 2, loads at most `N × 69,632 +
// N₂ × 1,052,672` stored bytes and decodes at most `N₂ × 1 MiB`. Loads are
// counted with `SimDisk::read_bytes` (cache off), decodes with the cache's
// `decode_bytes` (the sum of `raw_len` handed to decoders, each capped at it).

/// The bounds `(stored bytes loaded, bytes decoded)` for a read of `len`.
fn chunk_read_bound(len: u64) -> (u64, u64) {
    let n = 1 + (len - 1).div_ceil(MIN_MAPPING_SPACING);
    let n2 = 1 + (len - 1).div_ceil(MIN_CHUNK_MAPPING_SPACING);
    (
        n * u64::from(MAX_MAPPED_EXTENT_LEN) + n2 * u64::from(MAX_PACK_STORED_LEN),
        n2 * MIB,
    )
}

/// Incompressible, distinct per seed (xorshift).
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A volume with the pack cache off (so every read decodes and is counted).
fn uncached() -> Fixture {
    fixture_with(true, |o| o.pack_cache_bytes = 0)
}

fn empty_file(vol: &Volume, name: &[u8]) -> u64 {
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let (e, fh) = vol
        .create(&CTX, Ino::ROOT, name, 0o644, flags, false)
        .unwrap();
    vol.release(e.attr.ino, fh);
    e.attr.ino.0
}

/// Pack `id` holding `raw` stored as it is (codec raw); returns its chunk,
/// which covers all of it and is named `refs` times.
fn plant_raw_pack(vol: &Volume, id: u64, raw: &[u8], refs: u64) -> ChunkId {
    let chunk = ChunkId::of(raw);
    put_pack_row(
        vol,
        id,
        &PackRecord {
            extent: write_extent(vol, raw),
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            raw_len: raw.len() as u32,
            live_bytes: raw.len() as u32,
        },
    );
    put_chunk_row(
        vol,
        &chunk,
        &ChunkRecord {
            pack: id,
            skip: 0,
            len: raw.len() as u32,
            refcount: refs,
        },
    );
    chunk
}

fn chunk_mapping(chunk: ChunkId, skip: u32, logical_len: u32) -> Mapping {
    Mapping::Chunk(ChunkMapping {
        chunk,
        skip,
        logical_len,
    })
}

/// One file of `size` bytes holding a single kind-2 mapping at 0 over a raw
/// pack of `raw`; returns the volume, the file and the pack.
fn one_packed_file(raw: &[u8], size: u64) -> (Fixture, u64) {
    let f = uncached();
    let ino = empty_file(&f.vol, b"p");
    let chunk = plant_raw_pack(&f.vol, 1, raw, 1);
    put_mapping_row(&f.vol, ino, 0, &chunk_mapping(chunk, 0, size as u32));
    set_next_pack(&f.vol, Some(2));
    edit_inode(&f.vol, ino, |r| r.size = size);
    force_commit(&f.vol);
    (f, ino)
}

/// Reads and returns the result with the disk bytes it cost and the bytes it
/// handed to decoders.
fn read_costs(
    f: &Fixture,
    ino: u64,
    offset: u64,
    len: u32,
) -> (Result<Vec<u8>, VfsError>, u64, u64) {
    let decoded = pack_cache_stats(&f.vol).decode_bytes;
    let (r, n) = read_during(&f.disk, || f.vol.read(Ino(ino), None, offset, len));
    (r, n, pack_cache_stats(&f.vol).decode_bytes - decoded)
}

/// The instruments on known answers: loading a pack costs its stored length,
/// decoding it counts its `raw_len`, and with the cache off every read does both.
#[test]
fn the_pack_instruments_count_a_load_and_a_decode() {
    let raw = noise(1, 100_000);
    let (f, ino) = one_packed_file(&raw, 100_000);
    let extent = chonkfs_core::testing::pack_rows(&f.vol)[0].1.extent;
    assert_eq!(extent.len, 100_000);

    // A store on a copy of the image: one extent read = its length.
    let disk = SimDisk::from_image(f.disk.image());
    let (store, _) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .unwrap();
    let (r, n) = read_during(&disk, || store.read_extent(&extent));
    assert_eq!(r.unwrap(), raw);
    assert_eq!(n, 100_000);

    let (r, n, decoded) = read_costs(&f, ino, 0, 4096);
    assert_eq!(r.unwrap(), raw[..4096]);
    assert!((100_000..100_000 + MIB).contains(&n), "{n}");
    assert_eq!(decoded, 100_000);
    let (_, _, decoded) = read_costs(&f, ino, 0, 4096);
    assert_eq!(decoded, 100_000, "cache off: decoded again");
    let (_, _, decoded) = read_costs(&f, ino, 100_000, 10);
    assert_eq!(decoded, 0, "past the end of the file: nothing to load");
}

/// (1) The densest layout `check` accepts: kind-2 mappings every 256 KiB, each
/// over its own distinct incompressible 1 MiB pack. A 1 MiB read starting one
/// byte in meets N₂ = 5 of them, reads the right bytes, and sits exactly at
/// the decode bound.
#[test]
fn the_densest_check_clean_kind_2_layout_reads_within_the_bound() {
    let f = uncached();
    let ino = empty_file(&f.vol, b"dense");
    let step = MIN_CHUNK_MAPPING_SPACING;
    let mut want = Vec::new();
    for i in 0..5u64 {
        let raw = noise(10 + i, MIB as usize);
        let chunk = plant_raw_pack(&f.vol, i + 1, &raw, 1);
        let skip = (i % 4) * step;
        put_mapping_row(
            &f.vol,
            ino,
            i * step,
            &chunk_mapping(chunk, skip as u32, step as u32),
        );
        want.extend_from_slice(&raw[skip as usize..(skip + step) as usize]);
    }
    set_next_pack(&f.vol, Some(6));
    edit_inode(&f.vol, ino, |r| r.size = 5 * step);
    force_commit(&f.vol);
    let report = verify_image(f.disk.image());
    assert!(report.is_ok(), "{:#?}", report.problems);

    let (stored_bound, decode_bound) = chunk_read_bound(MIB);
    assert_eq!(decode_bound, 5 * MIB);
    let (r, n, decoded) = read_costs(&f, ino, 1, MIB as u32);
    assert!(r.unwrap() == want[1..=MIB as usize], "content differs");
    assert!(n >= 5 * MIB, "loads every pack whole: {n}");
    assert!(n <= stored_bound, "a 1 MiB read read {n} bytes");
    assert_eq!(decoded, decode_bound, "five packs, and no more");
}

/// The degraded bound (FORMAT.md → Limits that bound a read): a read that
/// heals every pack it meets loads at most each pack's parity on top, so
/// `N × 69,632 + N₂ × 2 × 1,052,672` stored bytes.
fn degraded_read_bound(len: u64) -> u64 {
    let n = 1 + (len - 1).div_ceil(MIN_MAPPING_SPACING);
    let n2 = 1 + (len - 1).div_ceil(MIN_CHUNK_MAPPING_SPACING);
    n * u64::from(MAX_MAPPED_EXTENT_LEN) + n2 * 2 * u64::from(MAX_PACK_STORED_LEN)
}

/// `image` with one byte flipped in each of the first `blocks` blocks of `e`.
fn flip_blocks(mut image: Vec<u8>, e: &ExtentRef, blocks: u64) -> Vec<u8> {
    for i in 0..blocks {
        image[(e.offset + i * 4096 + 5) as usize] ^= 0x10;
    }
    image
}

/// Reopens `image` writable with the pack cache off.
fn open_uncached(image: Vec<u8>) -> (Arc<SimDisk>, Volume) {
    reopen_with(image, &Arc::new(ManualClock::new(START)), |o| {
        o.pack_cache_bytes = 0
    })
}

/// (1′) Degraded: the densest check-clean kind-2 layout, every pack
/// protected with as much parity as a row can name (m = k) and every data
/// block of every pack damaged. The 1 MiB read heals all five packs from
/// parity alone, reads the right bytes, and stays within the doubled bound.
#[test]
fn the_densest_kind_2_layout_with_every_pack_damaged_heals_within_the_doubled_bound() {
    let f = uncached();
    let ino = empty_file(&f.vol, b"dense");
    let step = MIN_CHUNK_MAPPING_SPACING;
    let mut want = Vec::new();
    for i in 0..5u64 {
        let raw = noise(10 + i, MIB as usize);
        let chunk = plant_raw_pack(&f.vol, i + 1, &raw, 1);
        put_recovery_row(&f.vol, i + 1, &recovery_row_for(&f.vol, i + 1, 256));
        let skip = (i % 4) * step;
        put_mapping_row(
            &f.vol,
            ino,
            i * step,
            &chunk_mapping(chunk, skip as u32, step as u32),
        );
        want.extend_from_slice(&raw[skip as usize..(skip + step) as usize]);
    }
    set_next_pack(&f.vol, Some(6));
    edit_inode(&f.vol, ino, |r| r.size = 5 * step);
    force_commit(&f.vol);
    let report = verify_image(f.disk.image());
    assert!(report.is_ok(), "{:#?}", report.problems);

    let mut image = f.disk.image();
    for (_, p) in pack_rows(&f.vol) {
        image = flip_blocks(image, &p.extent, 256);
    }
    let (disk, vol) = open_uncached(image);
    let (r, n) = read_during(&disk, || vol.read(Ino(ino), None, 1, MIB as u32));
    assert!(r.unwrap() == want[1..=MIB as usize], "content differs");
    assert_eq!(vol.healed_reads(), 5);
    assert!(n >= 10 * MIB, "every pack and its parity whole: {n}");
    let bound = degraded_read_bound(MIB);
    assert_eq!(bound, 28_422_144);
    assert!(n <= bound, "a 1 MiB read read {n} bytes");
    assert_eq!(degraded_read_bound(4 * KIB), 4_349_952);
}

/// A crafted row whose parity extent lies past the image end: the parity is
/// refused before any of it is read, so the damaged pack costs what it costs
/// without a row, and fails the same way.
#[test]
fn a_row_whose_parity_lies_past_the_image_end_costs_no_parity_read() {
    let raw = noise(6, 200_000);
    let mut costs = Vec::new();
    for plant in [false, true] {
        let (f, ino) = one_packed_file(&raw, 200_000);
        let (_, pack) = pack_rows(&f.vol)[0];
        let mut parity_len = 0;
        if plant {
            let mut row = recovery_row_for(&f.vol, 1, 49);
            row.parity.offset = f.disk.image().len() as u64 + 64 * MIB;
            parity_len = u64::from(row.parity.len);
            put_recovery_row(&f.vol, 1, &row);
            force_commit(&f.vol);
        }
        let (disk, vol) = open_uncached(flip_blocks(f.disk.image(), &pack.extent, 1));
        let (r, n) = read_during(&disk, || vol.read(Ino(ino), None, 0, 4096));
        assert!(is_io(&r), "{r:?}");
        assert_eq!(vol.healed_reads(), 0);
        costs.push((r, n, parity_len));
    }
    let (r0, n0, _) = &costs[0];
    let (r1, n1, parity_len) = &costs[1];
    assert_eq!(r1, r0, "the read's own error");
    assert_eq!(*parity_len, 49 * 4096);
    // The retry reads the pack twice either way; the row lookup costs at
    // most a few metadata pages, never the parity.
    assert!(*n0 >= 2 * 200_000, "{n0}");
    assert!(n1.abs_diff(*n0) < 64 * KIB, "{n0} vs {n1}");
}

/// (2) Kind-2 mappings 4096 apart: the layout `check` refuses (so the reader
/// may too), refused before any pack is loaded.
#[test]
fn kind_2_mappings_closer_than_the_spacing_fail_before_any_pack_load() {
    for (count, len) in [(64u64, 256 * KIB as u32), (256, MIB as u32)] {
        let f = uncached();
        let ino = empty_file(&f.vol, b"close");
        let raw = noise(3, MIB as usize);
        let chunk = plant_raw_pack(&f.vol, 1, &raw, count);
        for i in 0..count {
            put_mapping_row(&f.vol, ino, i * 4096, &chunk_mapping(chunk, 0, 4096));
        }
        set_next_pack(&f.vol, Some(2));
        edit_inode(&f.vol, ino, |r| r.size = count * 4096);
        force_commit(&f.vol);

        let (stored_bound, decode_bound) = chunk_read_bound(u64::from(len));
        let (r, n, decoded) = read_costs(&f, ino, 0, len);
        assert!(is_io(&r), "{r:?}");
        assert!(
            n <= stored_bound && decoded <= decode_bound,
            "{n} {decoded}"
        );
        assert_eq!(decoded, 0, "no pack was decoded");
        assert!(n < MIB, "no pack was loaded: {n}");

        // And check says so too (reader refuses => check reports).
        let report = verify_image(f.disk.image());
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("previous kind-2 mapping")),
            "{:#?}",
            report.problems
        );
    }
}

/// (3) A zstd frame of 1 GiB of zeros claimed to hold 4 KiB: refused, and the
/// decoder is only ever handed `raw_len`.
#[test]
fn a_zstd_bomb_is_refused_at_its_claimed_length() {
    let mut frame = Vec::new();
    {
        let mut enc = zstd::stream::write::Encoder::new(&mut frame, 1).unwrap();
        std::io::copy(&mut std::io::repeat(0).take(1 << 30), &mut enc).unwrap();
        enc.finish().unwrap();
    }
    assert!(frame.len() < 200_000, "{}", frame.len());
    // The instrument: the frame really does expand to 1 GiB.
    let expanded = std::io::copy(
        &mut zstd::stream::read::Decoder::new(&frame[..]).unwrap(),
        &mut std::io::sink(),
    )
    .unwrap();
    assert_eq!(expanded, 1 << 30);

    let f = uncached();
    let ino = empty_file(&f.vol, b"bomb");
    let chunk = ChunkId::of(b"bomb");
    put_pack_row(
        &f.vol,
        1,
        &PackRecord {
            extent: write_extent(&f.vol, &frame),
            codec: CodecId::ZSTD,
            transform: TransformId::NONE,
            raw_len: 4096,
            live_bytes: 4096,
        },
    );
    put_chunk_row(
        &f.vol,
        &chunk,
        &ChunkRecord {
            pack: 1,
            skip: 0,
            len: 4096,
            refcount: 1,
        },
    );
    put_mapping_row(&f.vol, ino, 0, &chunk_mapping(chunk, 0, 4096));
    set_next_pack(&f.vol, Some(2));
    edit_inode(&f.vol, ino, |r| r.size = 4096);
    force_commit(&f.vol);
    let (r, n, decoded) = read_costs(&f, ino, 0, 4096);
    assert!(is_io(&r), "{r:?}");
    assert_eq!(decoded, 4096, "the decoder's output cap is raw_len");
    assert!(n < MIB, "{n}");
}

/// (4) An xz stream whose dictionary needs 64 MiB is refused by the decoder's
/// memory limit.
#[test]
fn an_xz_pack_with_a_64_mib_dictionary_is_refused() {
    use liblzma::stream::{Action, Check, Filters, LzmaOptions, Status, Stream};

    let data = noise(4, 4096);
    let mut options = LzmaOptions::new_preset(1).unwrap();
    options.dict_size(64 << 20);
    let mut filters = Filters::new();
    filters.lzma2(&options);
    let mut stream = Stream::new_stream_encoder(&filters, Check::None).unwrap();
    let mut stored = Vec::with_capacity(8192);
    loop {
        let done = stream.total_in() as usize;
        match stream
            .process_vec(&data[done..], &mut stored, Action::Finish)
            .unwrap()
        {
            Status::StreamEnd => break,
            _ => stored.reserve(4096),
        }
    }
    let f = uncached();
    let ino = empty_file(&f.vol, b"xz");
    let chunk = ChunkId::of(&data);
    put_pack_row(
        &f.vol,
        1,
        &PackRecord {
            extent: write_extent(&f.vol, &stored),
            codec: CodecId::XZ,
            transform: TransformId::NONE,
            raw_len: 4096,
            live_bytes: 4096,
        },
    );
    put_chunk_row(
        &f.vol,
        &chunk,
        &ChunkRecord {
            pack: 1,
            skip: 0,
            len: 4096,
            refcount: 1,
        },
    );
    put_mapping_row(&f.vol, ino, 0, &chunk_mapping(chunk, 0, 4096));
    set_next_pack(&f.vol, Some(2));
    edit_inode(&f.vol, ino, |r| r.size = 4096);
    force_commit(&f.vol);
    let (r, _, _) = read_costs(&f, ino, 0, 4096);
    match r {
        Err(VfsError::Io(msg)) => assert!(msg.contains("memory"), "{msg}"),
        other => panic!("{other:?}"),
    }
}

/// The remaining crafted rows: each reads as EIO, decodes nothing and loads
/// no pack (cross-record bounds and ids are checked before any pack I/O).
#[test]
fn inconsistent_pack_records_fail_before_any_pack_io() {
    let raw = noise(5, 200_000);
    let rows = |f: &Fixture| {
        (
            chonkfs_core::testing::pack_rows(&f.vol)[0].1,
            chonkfs_core::testing::chunk_rows(&f.vol)[0],
        )
    };
    type Plant = Box<dyn Fn(&Fixture, u64)>;
    let cases: Vec<(&str, Plant, Option<&str>)> = vec![
        (
            "(5) chunk bytes past the pack's raw length",
            Box::new(move |f, _| {
                let (_, (id, c)) = rows(f);
                put_chunk_row(&f.vol, &id, &ChunkRecord { len: 200_001, ..c });
            }),
            None,
        ),
        (
            "(6) mapping bytes past the chunk",
            Box::new(move |f, ino| {
                let (_, (id, _)) = rows(f);
                put_mapping_row(&f.vol, ino, 0, &chunk_mapping(id, 100, 200_000));
            }),
            None,
        ),
        (
            "(7) unknown codec id",
            Box::new(move |f, _| {
                let (p, _) = rows(f);
                put_pack_row(
                    &f.vol,
                    1,
                    &PackRecord {
                        codec: CodecId(9),
                        ..p
                    },
                );
            }),
            Some("codec 9"),
        ),
        (
            "(8) pack extent over the stored cap",
            Box::new(move |f, _| {
                let (mut p, _) = rows(f);
                p.extent.len = MAX_PACK_STORED_LEN + 1;
                put_pack_row(&f.vol, 1, &p);
            }),
            None,
        ),
        (
            "(9) chunk naming a missing pack",
            Box::new(move |f, _| {
                let (_, (id, c)) = rows(f);
                put_chunk_row(&f.vol, &id, &ChunkRecord { pack: 77, ..c });
            }),
            Some("missing pack 77"),
        ),
        (
            "unknown transform id",
            Box::new(move |f, _| {
                let (p, _) = rows(f);
                put_pack_row(
                    &f.vol,
                    1,
                    &PackRecord {
                        transform: TransformId(4),
                        ..p
                    },
                );
            }),
            Some("transform 4"),
        ),
    ];
    for (name, plant, needle) in cases {
        let (f, ino) = one_packed_file(&raw, 200_000);
        let control = read_costs(&f, ino, 0, 4096);
        assert_eq!(control.0.unwrap(), raw[..4096], "control before {name}");
        plant(&f, ino);
        let (r, n, decoded) = read_costs(&f, ino, 0, 4096);
        match (&r, needle) {
            (Err(VfsError::Io(msg)), Some(needle)) => {
                assert!(msg.contains(needle), "{name}: {msg}")
            }
            (Err(VfsError::Io(_)), None) => {}
            _ => panic!("{name}: {r:?}"),
        }
        assert_eq!(decoded, 0, "{name}: decoded something");
        assert!(n < 100_000, "{name}: read {n} bytes, the pack is 200,000");
        force_commit(&f.vol);
        assert!(
            !verify_image(f.disk.image()).is_ok(),
            "{name}: check accepts it"
        );
    }
}

/// A write of `L` bytes decodes at most `2 + ⌈L / 262,144⌉` packs: the kind-2
/// mapping reaching into its first block from before, plus those starting in
/// the blocks it touches (at most one per 256 KiB, as for reads). Measured on
/// the densest layout `check` accepts (kind-2 mappings every 256 KiB, each over
/// its own distinct pack, cache off), for writes starting on and off the
/// mappings' boundaries; each write must also leave the image clean.
#[test]
fn a_write_into_dense_kind_2_data_decodes_within_the_bound() {
    let step = MIN_CHUNK_MAPPING_SPACING;
    for (offset, len) in [
        (0, 1),
        (1, MIB),
        (step - 1, 2),
        (step + 64 * KIB + 7, MIB),
        (3 * step + 1, 300 * KIB),
        (5 * step - 10, 20),
    ] {
        let f = uncached();
        let ino = empty_file(&f.vol, b"dense");
        let count = 9u64;
        let mut model = Vec::new();
        for i in 0..count {
            let raw = noise(40 + i, MIB as usize);
            let chunk = plant_raw_pack(&f.vol, i + 1, &raw, 1);
            put_mapping_row(&f.vol, ino, i * step, &chunk_mapping(chunk, 0, step as u32));
            model.extend_from_slice(&raw[..step as usize]);
        }
        set_next_pack(&f.vol, Some(count + 1));
        edit_inode(&f.vol, ino, |r| r.size = count * step);
        force_commit(&f.vol);

        let data = noise(99, len as usize);
        let decoded = pack_cache_stats(&f.vol).decode_bytes;
        f.vol.write(Ino(ino), None, offset, &data).unwrap();
        let packs = (pack_cache_stats(&f.vol).decode_bytes - decoded) / MIB;
        let bound = 2 + len.div_ceil(step);
        assert!(
            packs >= 1 && packs <= bound,
            "{offset}+{len}: {packs} > {bound}"
        );

        let end = (offset + len) as usize;
        model.resize(model.len().max(end), 0);
        model[offset as usize..end].copy_from_slice(&data);
        let mut got = Vec::new();
        while got.len() < model.len() {
            let part = f
                .vol
                .read(Ino(ino), None, got.len() as u64, MIB as u32)
                .unwrap();
            got.extend(part);
        }
        assert!(got == model, "{offset}+{len}: content differs");
        force_commit(&f.vol);
        let report = verify_image(f.disk.image());
        assert!(report.is_ok(), "{offset}+{len}: {:#?}", report.problems);
    }
}

// ---- Write-side drains: truncate and the orphan purge (M1 step 2) ----

fn rw() -> OpenFlags {
    OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    }
}

/// A file named `name` holding `len` bytes written through the VFS; every
/// handle closed, one lookup reference left.
fn written_file(vol: &Volume, name: &[u8], len: usize) -> u64 {
    let (e, fh) = vol
        .create(&CTX, Ino::ROOT, name, 0o644, rw(), false)
        .unwrap();
    vol.write(e.attr.ino, Some(fh), 0, &vec![0x5a; len])
        .unwrap();
    vol.release(e.attr.ino, fh);
    e.attr.ino.0
}

/// A kind-1 mapping of `len` fresh bytes.
fn fresh_mapping(vol: &Volume, len: u32) -> Mapping {
    Mapping::Direct(ExtentMapping {
        codec: CodecId::RAW,
        transform: TransformId::NONE,
        logical_len: len,
        extent: write_extent(vol, &vec![0x77; len as usize]),
    })
}

fn truncate(vol: &Volume, ino: u64, size: u64) -> Result<chonkfs_vfs::Attr, VfsError> {
    let set = chonkfs_vfs::SetAttr {
        size: Some(size),
        ..chonkfs_vfs::SetAttr::default()
    };
    vol.setattr(&CTX, Ino(ino), None, &set)
}

/// Opens `image` as a volume, writable or not, returning the open's error.
fn try_open(image: Vec<u8>, writable: bool) -> chonkfs_core::Result<Volume> {
    let disk = SimDisk::from_image(image);
    let (store, _) = Store::open(
        disk,
        OpenOptions {
            writable,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let opts = chonkfs_core::VolumeOptions {
        clock: Arc::new(ManualClock::new(START)),
        ..chonkfs_core::VolumeOptions::default()
    };
    Volume::open(meta, opts)
}

/// (a) A mapping past the file's size fails the truncate as corrupt; the
/// transaction aborts, so the rows the drain had already removed come back
/// and the image is as it was.
#[test]
fn truncate_refuses_a_mapping_past_the_size_and_changes_nothing() {
    let f = fixture(true);
    let ino = written_file(&f.vol, b"f", 8192);
    let planted = fresh_mapping(&f.vol, 4096);
    put_mapping_row(&f.vol, ino, 16384, &planted);
    force_commit(&f.vol);
    let before = verify_image(f.disk.image()).problems;
    assert!(!before.is_empty(), "the planted row is a problem fsck sees");

    let r = truncate(&f.vol, ino, 0);
    assert!(is_io(&r), "{r:?}");
    assert!(chonkfs_core::testing::extmap_row(&f.vol, ino, 0).is_some());
    assert!(chonkfs_core::testing::extmap_row(&f.vol, ino, 16384).is_some());
    force_commit(&f.vol);
    assert_eq!(verify_image(f.disk.image()).problems, before);
}

/// (b) Kind-2 mappings closer than their spacing: within the kind-1 cap, past
/// the kind-2 one.
#[test]
fn truncate_refuses_kind_2_mappings_closer_than_their_spacing() {
    let f = uncached();
    let ino = empty_file(&f.vol, b"close");
    let raw = noise(5, 8192);
    let chunk = plant_raw_pack(&f.vol, 1, &raw, 2);
    for at in [0, 4096] {
        put_mapping_row(&f.vol, ino, at, &chunk_mapping(chunk, 0, 4096));
    }
    set_next_pack(&f.vol, Some(2));
    edit_inode(&f.vol, ino, |r| r.size = 8192);
    force_commit(&f.vol);

    let r = truncate(&f.vol, ino, 0);
    assert!(is_io(&r), "{r:?}");
    assert_eq!(chonkfs_core::testing::mappings(&f.vol, ino).len(), 2);
}

/// Unlinks `name` (which keeps the lookup reference `written_file` left, so
/// the inode stays an orphan) and returns the committed image.
fn orphaned_image(f: &Fixture, name: &[u8]) -> Vec<u8> {
    f.vol.unlink(&CTX, Ino::ROOT, name).unwrap();
    f.vol.commit_now().unwrap();
    f.disk.image()
}

/// (c) An orphan with a mapping past its size: the purge at a writable open
/// fails as corrupt (D3), a read-only open still works.
#[test]
fn an_orphan_with_a_mapping_past_its_size_fails_a_writable_open() {
    let f = fixture(true);
    let ino = written_file(&f.vol, b"f", 4096);
    let planted = fresh_mapping(&f.vol, 4096);
    put_mapping_row(&f.vol, ino, 8192, &planted);
    let image = orphaned_image(&f, b"f");

    let r = try_open(image.clone(), true);
    assert!(
        matches!(r, Err(chonkfs_core::CoreError::Corrupt(_))),
        "{r:?}"
    );
    let ro = try_open(image, false).unwrap();
    assert!(chonkfs_core::testing::orphans(&ro).contains(&ino));
}

/// (d) An orphan whose inode row is gone but which still has an extended
/// attribute: corrupt, so a writable open fails.
#[test]
fn an_xattr_of_a_missing_orphan_fails_a_writable_open() {
    let f = fixture(true);
    let ino = written_file(&f.vol, b"f", 0);
    f.vol
        .setxattr(&CTX, Ino(ino), b"user.a", b"1", XattrMode::Upsert)
        .unwrap();
    let image = edit(&orphaned_image(&f, b"f"), |t| {
        let mut inodes = t.open_table(INODE).unwrap();
        inodes.remove(inode_key(ino).as_slice()).unwrap();
    });

    let r = try_open(image.clone(), true);
    assert!(
        matches!(r, Err(chonkfs_core::CoreError::Corrupt(_))),
        "{r:?}"
    );
    try_open(image, false).unwrap();
}

/// (e) A valid orphan with several mappings and attributes is purged whole.
#[test]
fn a_valid_orphan_with_mappings_and_xattrs_is_purged_clean() {
    let f = fixture(true);
    let ino = written_file(&f.vol, b"f", 3 * 65536);
    assert_eq!(chonkfs_core::testing::mappings(&f.vol, ino).len(), 3);
    for name in [&b"user.a"[..], b"user.b"] {
        f.vol
            .setxattr(&CTX, Ino(ino), name, b"v", XattrMode::Upsert)
            .unwrap();
    }
    let image = orphaned_image(&f, b"f");

    let (disk, vol) = open(image);
    assert!(chonkfs_core::testing::orphans(&vol).is_empty());
    assert!(chonkfs_core::testing::mappings(&vol, ino).is_empty());
    vol.close().unwrap();
    let report = verify_image(disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
}

// ---- Whole-table and background scans (M1 step 3) ----

/// A kind-1 mapping starting past its file's size is corruption the squeeze
/// scan refuses; the pass fails and writes nothing.
#[test]
fn squeeze_refuses_a_mapping_past_the_size_and_changes_nothing() {
    let f = fixture(true);
    let ino = written_file(&f.vol, b"f", 4096);
    let planted = fresh_mapping(&f.vol, 4096);
    put_mapping_row(&f.vol, ino, 8192, &planted);
    force_commit(&f.vol);
    let before = f.disk.image();

    let r = f.vol.squeeze(&chonkfs_core::SqueezeOptions::default());
    assert!(
        matches!(r, Err(chonkfs_core::CoreError::Corrupt(_))),
        "{r:?}"
    );
    assert_eq!(f.disk.image(), before);
}
