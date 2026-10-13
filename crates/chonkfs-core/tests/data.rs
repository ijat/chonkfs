//! The data path: read, write, truncate, and what they do to space.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::Duration;

use chonkfs_core::testing::{
    chunk_rows, committed_sequence, extmap_row, fixture_with, force_commit, mappings,
    pack_cache_stats, pack_file, pack_file_as, pack_rows, put_chunk_row, put_mapping_row,
    put_pack_row, remove_chunk_row, reopen, set_extmap_row, verify_image, write_extent,
};
use chonkfs_core::{Clock, FILE_BLOCK, MAX_FILE_SIZE, MAX_IO, Volume};
use chonkfs_format::{
    ChunkId, ChunkMapping, ChunkRecord, CodecId, ExtentMapping, Mapping, PackRecord,
};
use chonkfs_meta::Meta;
use chonkfs_store::Store;
use chonkfs_store::testing::SimDisk;
use chonkfs_vfs::{FileKind, Filesystem, Ino, OpenFlags, SetAttr, VfsError};
use common::*;

const B: usize = FILE_BLOCK as usize;

fn write(f: &Fixture, ino: Ino, off: u64, data: &[u8]) {
    assert_eq!(
        f.vol.write(ino, None, off, data).unwrap() as usize,
        data.len()
    );
}

fn read(f: &Fixture, ino: Ino, off: u64, size: usize) -> Vec<u8> {
    f.vol.read(ino, None, off, size as u32).unwrap()
}

fn truncate(f: &Fixture, ino: Ino, size: u64) -> Result<(), VfsError> {
    f.vol
        .setattr(
            &CTX,
            ino,
            None,
            &SetAttr {
                size: Some(size),
                ..Default::default()
            },
        )
        .map(|_| ())
}

fn now(f: &Fixture) -> chonkfs_vfs::Timestamp {
    f.clock.now()
}

fn tick(f: &Fixture) {
    f.clock.advance(Duration::from_secs(10));
}

/// A file with `len` bytes of `pattern(7)`.
fn filled(f: &Fixture, name: &str, len: usize) -> (Ino, Vec<u8>) {
    let (ino, fh) = create_file(&f.vol, ROOT, name);
    f.vol.release(ino, fh);
    let data = pattern(7, len);
    write(f, ino, 0, &data);
    (ino, data)
}

fn offsets(f: &Fixture, ino: Ino) -> Vec<(u64, u32)> {
    mappings(&f.vol, ino.0)
        .into_iter()
        .map(|(o, m)| (o, m.logical_len()))
        .collect()
}

#[test]
fn bytes_come_back_and_reads_stop_at_the_end() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "f");
    f.vol.release(ino, fh);
    assert_eq!(read(&f, ino, 0, 100), b"");
    write(&f, ino, 0, b"hello");
    write(&f, ino, 5, b" world");
    assert_eq!(read(&f, ino, 0, 100), b"hello world");
    assert_eq!(read(&f, ino, 6, 3), b"wor");
    assert_eq!(read(&f, ino, 6, 100), b"world");
    assert_eq!(read(&f, ino, 11, 10), b"");
    assert_eq!(read(&f, ino, 5000, 10), b"");
    assert_eq!(read(&f, ino, 3, 0), b"");
    assert_eq!(attr(&f.vol, ino).size, 11);
    assert_image_clean(&f, "small file");
}

#[test]
fn overwriting_inside_a_file_keeps_the_rest() {
    let f = fixture(false);
    let (ino, mut model) = filled(&f, "f", 3 * B + 100);
    write(&f, ino, 10, b"XYZ");
    model[10..13].copy_from_slice(b"XYZ");
    write(&f, ino, (B - 2) as u64, b"abcd");
    model[B - 2..B + 2].copy_from_slice(b"abcd");
    assert_eq!(read(&f, ino, 0, 3 * B + 100), model);
    assert_eq!(attr(&f.vol, ino).size, model.len() as u64);
    assert_image_clean(&f, "overwrite");
}

#[test]
fn write_sizes_around_the_block_boundary() {
    let f = fixture(false);
    let block = B as u32;
    // Exactly one block: one mapping, no read-modify-write.
    let (one, _) = filled(&f, "one", B);
    assert_eq!(offsets(&f, one), [(0, block)]);
    // One byte more: a second, one-byte block.
    let (plus, data) = filled(&f, "plus", B + 1);
    assert_eq!(offsets(&f, plus), [(0, block), (B as u64, 1)]);
    assert_eq!(read(&f, plus, 0, B + 10), data);
    // Spanning three blocks from the middle of the first: partial, full, partial.
    let (span, fh) = create_file(&f.vol, ROOT, "span");
    f.vol.release(span, fh);
    let start = (B / 2) as u64;
    let chunk = pattern(3, 2 * B);
    write(&f, span, start, &chunk);
    assert_eq!(
        offsets(&f, span),
        [
            (0, block),
            (B as u64, block),
            (2 * B as u64, (B / 2) as u32)
        ]
    );
    assert_eq!(read(&f, span, start, 2 * B), chunk);
    assert_eq!(read(&f, span, 0, B / 2), vec![0; B / 2]);
    assert_image_clean(&f, "boundaries");
}

#[test]
fn a_write_past_the_end_leaves_a_hole_without_mappings() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "sparse");
    f.vol.release(ino, fh);
    write(&f, ino, 0, b"head");
    let far = 1 << 20;
    write(&f, ino, far, b"tail");
    assert_eq!(attr(&f.vol, ino).size, far + 4);
    assert_eq!(offsets(&f, ino), [(0, 4), (far, 4)]);
    let all = read(&f, ino, 0, MAX_IO);
    assert_eq!(&all[..4], b"head");
    assert!(all[4..].iter().all(|b| *b == 0));
    assert_eq!(read(&f, ino, far - 2, 10), b"\0\0tail");
    // A partial write in the middle of the hole makes one block, zero-padded.
    write(&f, ino, 3 * B as u64 + 5, b"mid");
    assert_eq!(read(&f, ino, 3 * B as u64 + 3, 8), b"\0\0mid\0\0\0");
    assert_image_clean(&f, "sparse");
}

#[test]
fn bytes_cut_off_by_a_truncate_never_come_back() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "f");
    f.vol.release(ino, fh);
    write(&f, ino, 0, &vec![0xAA; B]);
    truncate(&f, ino, 10).unwrap();
    write(&f, ino, 100, b"Z");
    assert_eq!(attr(&f.vol, ino).size, 101);
    let got = read(&f, ino, 0, 200);
    assert_eq!(&got[..10], &[0xAA; 10]);
    assert!(got[10..100].iter().all(|b| *b == 0), "{:?}", &got[10..100]);
    assert_eq!(got[100], b'Z');

    // The same through growing: shrink, then extend with setattr.
    let (g, _) = filled(&f, "g", B + 500);
    truncate(&f, g, 20).unwrap();
    truncate(&f, g, 2 * B as u64).unwrap();
    let got = read(&f, g, 0, MAX_IO);
    assert_eq!(&got[..20], &pattern(7, 20)[..]);
    assert!(got[20..].iter().all(|b| *b == 0));
    assert_image_clean(&f, "stale bytes");
}

#[test]
fn truncate_frees_whole_blocks_and_shortens_the_straddling_one() {
    let f = fixture(false);
    let (ino, data) = filled(&f, "f", 3 * B + 10);
    assert_eq!(offsets(&f, ino).len(), 4);
    truncate(&f, ino, (B + 7) as u64).unwrap();
    assert_eq!(offsets(&f, ino), [(0, B as u32), (B as u64, 7)]);
    assert_eq!(read(&f, ino, 0, MAX_IO), data[..B + 7]);
    assert_image_clean(&f, "shrink");
    truncate(&f, ino, 0).unwrap();
    assert!(offsets(&f, ino).is_empty());
    assert_eq!(attr(&f.vol, ino).size, 0);
    assert_image_clean(&f, "empty");
}

#[test]
fn truncate_to_the_same_size_changes_nothing() {
    let f = fixture(false);
    let (ino, _) = filled(&f, "f", 1000);
    f.vol.commit_now().unwrap();
    tick(&f);
    let before = attr(&f.vol, ino);
    let seq = committed_sequence(&f.vol);
    truncate(&f, ino, 1000).unwrap();
    f.vol.commit_now().unwrap();
    let after = attr(&f.vol, ino);
    assert_eq!((after.mtime, after.ctime), (before.mtime, before.ctime));
    assert_eq!(committed_sequence(&f.vol), seq, "a no-op must not commit");

    truncate(&f, ino, 500).unwrap();
    let shrunk = attr(&f.vol, ino);
    assert_eq!(
        (shrunk.size, shrunk.mtime, shrunk.ctime),
        (500, now(&f), now(&f))
    );
    tick(&f);
    truncate(&f, ino, 900).unwrap();
    assert_eq!(
        attr(&f.vol, ino).mtime,
        now(&f),
        "growing changes times too"
    );
}

#[test]
fn a_write_stamps_mtime_and_ctime_only_and_a_read_stamps_nothing() {
    let f = fixture(false);
    let (ino, _) = filled(&f, "f", 10);
    f.vol.commit_now().unwrap();
    tick(&f);
    let before = attr(&f.vol, ino);
    let seq = committed_sequence(&f.vol);
    read(&f, ino, 0, 10);
    f.vol.commit_now().unwrap();
    assert_eq!(attr(&f.vol, ino), before, "reads change no attribute");
    assert_eq!(
        committed_sequence(&f.vol),
        seq,
        "reads leave the volume clean"
    );

    write(&f, ino, 2, b"xy");
    let after = attr(&f.vol, ino);
    assert_eq!((after.mtime, after.ctime), (now(&f), now(&f)));
    assert_eq!((after.atime, after.btime), (before.atime, before.btime));
    assert_eq!(after.size, 10);
}

#[test]
fn an_empty_write_changes_nothing() {
    let f = fixture(false);
    let (ino, _) = filled(&f, "f", 10);
    f.vol.commit_now().unwrap();
    tick(&f);
    let before = attr(&f.vol, ino);
    let seq = committed_sequence(&f.vol);
    assert_eq!(f.vol.write(ino, None, 5000, b"").unwrap(), 0);
    f.vol.commit_now().unwrap();
    assert_eq!(attr(&f.vol, ino), before);
    assert_eq!(committed_sequence(&f.vol), seq);
}

#[test]
fn only_regular_files_have_data() {
    let f = fixture(false);
    let dir = mkdir(&f.vol, ROOT, "d");
    assert_eq!(err(f.vol.read(dir, None, 0, 10)), VfsError::IsDir);
    assert_eq!(err(f.vol.write(dir, None, 0, b"x")), VfsError::IsDir);
    assert_eq!(err(truncate(&f, dir, 0).map(|_| ())), VfsError::IsDir);
    let link = f.vol.symlink(&CTX, ROOT, b"s", b"t").unwrap().attr.ino;
    let fifo = f
        .vol
        .mknod(&CTX, ROOT, b"p", FileKind::Fifo, 0o600, 0)
        .unwrap()
        .attr
        .ino;
    for ino in [link, fifo] {
        assert_eq!(err(f.vol.read(ino, None, 0, 10)), VfsError::InvalidArgument);
        assert_eq!(
            err(f.vol.write(ino, None, 0, b"x")),
            VfsError::InvalidArgument
        );
        assert_eq!(err(truncate(&f, ino, 0)), VfsError::InvalidArgument);
    }
    assert_eq!(err(f.vol.read(Ino(999), None, 0, 1)), VfsError::NotFound);
}

#[test]
fn size_limits() {
    let f = fixture(false);
    let (ino, _) = filled(&f, "f", 10);
    assert_eq!(
        err(f.vol.write(ino, None, MAX_FILE_SIZE, b"x")),
        VfsError::FileTooLarge
    );
    assert_eq!(
        err(f.vol.write(ino, None, u64::MAX, b"x")),
        VfsError::FileTooLarge
    );
    assert_eq!(
        err(truncate(&f, ino, MAX_FILE_SIZE + 1)),
        VfsError::FileTooLarge
    );
    assert_eq!(attr(&f.vol, ino).size, 10);
    assert_eq!(
        err(f.vol.read(ino, None, 0, (MAX_IO + 1) as u32)),
        VfsError::InvalidArgument
    );
    assert_eq!(
        err(f.vol.write(ino, None, 0, &vec![0; MAX_IO + 1])),
        VfsError::InvalidArgument
    );
    // A sparse extension to the largest size is fine: no data is stored.
    truncate(&f, ino, MAX_FILE_SIZE).unwrap();
    assert_eq!(attr(&f.vol, ino).size, MAX_FILE_SIZE);
    assert_eq!(read(&f, ino, MAX_FILE_SIZE - 3, 10), vec![0; 3]);
    assert_eq!(read(&f, ino, MAX_FILE_SIZE, 10), b"");
    // The last byte can be written.
    write(&f, ino, MAX_FILE_SIZE - 1, b"!");
    assert_eq!(read(&f, ino, MAX_FILE_SIZE - 2, 10), b"\0!");
    assert_image_clean(&f, "size limits");
}

#[test]
fn a_one_mib_write_is_sixteen_blocks() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "big");
    f.vol.release(ino, fh);
    let data = pattern(9, MAX_IO);
    write(&f, ino, 0, &data);
    assert_eq!(offsets(&f, ino).len(), 16);
    assert_eq!(read(&f, ino, 0, MAX_IO), data);
    assert_image_clean(&f, "1 MiB");
}

#[test]
fn append_handles_write_at_the_end_whatever_the_offset() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "log");
    f.vol.release(ino, fh);
    let append = OpenFlags {
        read: true,
        write: true,
        append: true,
        ..OpenFlags::default()
    };
    let a = f.vol.open(&CTX, ino, append).unwrap();
    let b = f.vol.open(&CTX, ino, append).unwrap();
    let plain = f.vol.open(&CTX, ino, rw()).unwrap();
    let mut model = Vec::new();
    for round in 0..40u8 {
        let (fh, tag) = if round % 2 == 0 { (a, b'a') } else { (b, b'b') };
        let line = vec![tag; 1 + round as usize * 3];
        // The offset is ignored: appends go to the end the inode lock sees.
        assert_eq!(
            f.vol.write(ino, Some(fh), 7, &line).unwrap() as usize,
            line.len()
        );
        model.extend_from_slice(&line);
    }
    // A non-append handle still writes where it is told.
    f.vol.write(ino, Some(plain), 1, b"##").unwrap();
    model[1..3].copy_from_slice(b"##");
    assert_eq!(read(&f, ino, 0, MAX_IO), model);
    assert_eq!(attr(&f.vol, ino).size, model.len() as u64);
    for fh in [a, b, plain] {
        f.vol.release(ino, fh);
    }
    assert_image_clean(&f, "append");
}

#[test]
fn concurrent_writes_to_one_block_lose_no_update() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "shared");
    f.vol.release(ino, fh);
    write(&f, ino, 0, &vec![0; 4096]);
    let vol = &f.vol;
    std::thread::scope(|s| {
        for t in 0..8u8 {
            s.spawn(move || {
                // Each thread owns 512 bytes of the same block and rewrites
                // them many times: every call is a read-modify-write of it.
                for round in 0..30u8 {
                    let chunk = vec![t * 30 + round + 1; 512];
                    vol.write(ino, None, u64::from(t) * 512, &chunk).unwrap();
                }
            });
        }
    });
    let got = read(&f, ino, 0, 4096);
    for t in 0..8usize {
        assert_eq!(
            got[t * 512..(t + 1) * 512],
            vec![t as u8 * 30 + 30; 512],
            "thread {t}'s last write is missing"
        );
    }
    assert_image_clean(&f, "concurrent");
}

#[test]
fn writers_truncators_and_readers_of_one_file_never_corrupt_space() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "contended");
    f.vol.release(ino, fh);
    let vol = &f.vol;
    std::thread::scope(|s| {
        for t in 0..3u8 {
            s.spawn(move || {
                for round in 0..400u64 {
                    let off = (round % 4) * B as u64 / 2 + u64::from(t);
                    vol.write(ino, None, off, &pattern(t, B / 2 + 10)).unwrap();
                }
            });
        }
        s.spawn(move || {
            for round in 0..400u64 {
                let size = if round % 2 == 0 {
                    0
                } else {
                    2 * B as u64 + 100
                };
                vol.setattr(
                    &CTX,
                    ino,
                    None,
                    &SetAttr {
                        size: Some(size),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
        });
        s.spawn(move || {
            for round in 0..800u64 {
                // Only the call's success matters here; contents race.
                vol.read(ino, None, round * 1000 % (3 * B as u64), B as u32)
                    .unwrap();
            }
        });
    });
    // Whatever the interleaving, a double free or a lost extent would show up here.
    assert_image_clean(&f, "contended file");
}

#[test]
fn writes_to_different_files_run_side_by_side() {
    let f = fixture(false);
    let files: Vec<Ino> = (0..6)
        .map(|i| {
            let (ino, fh) = create_file(&f.vol, ROOT, &format!("f{i}"));
            f.vol.release(ino, fh);
            ino
        })
        .collect();
    let vol = &f.vol;
    std::thread::scope(|s| {
        for (i, ino) in files.iter().enumerate() {
            s.spawn(move || {
                for k in 0..10u64 {
                    let data = pattern(i as u8, 3000);
                    vol.write(*ino, None, k * 3000, &data).unwrap();
                }
                if i % 2 == 0 {
                    vol.setattr(
                        &CTX,
                        *ino,
                        None,
                        &SetAttr {
                            size: Some(15_000),
                            ..Default::default()
                        },
                    )
                    .unwrap();
                }
            });
        }
    });
    for (i, ino) in files.iter().enumerate() {
        let len = if i % 2 == 0 { 15_000 } else { 30_000 };
        let want: Vec<u8> = (0..len).map(|k| pattern(i as u8, 3000)[k % 3000]).collect();
        assert_eq!(read(&f, *ino, 0, MAX_IO), want, "file {i}");
    }
    assert_image_clean(&f, "side by side");
}

#[test]
fn unlinked_but_open_files_keep_working_and_free_their_space_at_the_end() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "tmp");
    write(&f, ino, 0, &pattern(1, 3 * B));
    f.vol.unlink(&CTX, ROOT, b"tmp").unwrap();
    assert_eq!(attr(&f.vol, ino).nlink, 0);
    // Still readable and writable through the open handle.
    write(&f, ino, B as u64, b"after unlink");
    assert_eq!(read(&f, ino, B as u64, 12), b"after unlink");
    truncate(&f, ino, (2 * B) as u64).unwrap();
    f.vol.write(ino, Some(fh), 0, b"fh").unwrap();
    f.vol.commit_now().unwrap();
    f.vol.release(ino, fh);
    f.vol.forget(ino, 1);
    let Fixture { disk, vol, .. } = f;
    vol.close().unwrap();
    let report = chonkfs_core::testing::verify_image(disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
    // Control: the same image with the file still linked has the data live.
    let g = fixture(false);
    filled(&g, "kept", 3 * B);
    assert_image_clean(&g, "control");
}

#[test]
fn open_with_truncate_empties_the_file_and_frees_its_blocks() {
    let f = fixture(false);
    let (ino, _) = filled(&f, "f", 2 * B + 3);
    f.vol.commit_now().unwrap();
    tick(&f);
    let trunc = OpenFlags {
        read: true,
        write: true,
        truncate: true,
        ..OpenFlags::default()
    };
    let fh = f.vol.open(&CTX, ino, trunc).unwrap();
    f.vol.release(ino, fh);
    let a = attr(&f.vol, ino);
    assert_eq!((a.size, a.mtime, a.ctime), (0, now(&f), now(&f)));
    assert!(offsets(&f, ino).is_empty());
    assert_image_clean(&f, "open truncate");

    // Truncating an already empty file is not a change.
    f.vol.commit_now().unwrap();
    let seq = committed_sequence(&f.vol);
    let fh = f.vol.open(&CTX, ino, trunc).unwrap();
    f.vol.release(ino, fh);
    f.vol.commit_now().unwrap();
    assert_eq!(committed_sequence(&f.vol), seq);
}

#[test]
fn create_without_exclusive_truncates_an_existing_file_on_request() {
    let f = fixture(false);
    let (ino, _) = filled(&f, "f", B + 9);
    tick(&f);
    let flags = OpenFlags {
        read: true,
        write: true,
        truncate: true,
        ..OpenFlags::default()
    };
    let (entry, fh) = f.vol.create(&CTX, ROOT, b"F", 0o644, flags, false).unwrap();
    assert_eq!(entry.attr.ino, ino);
    assert_eq!(entry.attr.size, 0, "the reply shows the truncated file");
    assert_eq!(entry.attr.mtime, now(&f));
    assert_eq!(read(&f, ino, 0, 100), b"");
    f.vol.release(ino, fh);
    // Without the flag the data stays.
    write(&f, ino, 0, b"keep");
    let plain = OpenFlags {
        truncate: false,
        ..flags
    };
    let (entry, fh) = f.vol.create(&CTX, ROOT, b"f", 0o644, plain, false).unwrap();
    assert_eq!(entry.attr.size, 4);
    f.vol.release(ino, fh);
    assert_image_clean(&f, "create truncate");
}

#[test]
fn read_only_volumes_read_but_never_write() {
    let f = fixture(false);
    let (ino, data) = filled(&f, "f", B + 5);
    f.vol.commit_now().unwrap();
    let Fixture { disk, vol, .. } = f;
    vol.close().unwrap();
    let (store, _) = Store::open(
        SimDisk::from_image(disk.image()),
        chonkfs_store::OpenOptions::default(),
    )
    .unwrap();
    let ro = Volume::open(Meta::open(Arc::new(store)).unwrap(), Default::default()).unwrap();
    assert_eq!(ro.read(ino, None, 0, MAX_IO as u32).unwrap(), data);
    assert_eq!(err(ro.write(ino, None, 0, b"x")), VfsError::ReadOnly);
    assert_eq!(
        err(ro
            .setattr(
                &CTX,
                ino,
                None,
                &SetAttr {
                    size: Some(0),
                    ..Default::default()
                }
            )
            .map(|_| ())),
        VfsError::ReadOnly
    );
    let trunc = OpenFlags {
        read: true,
        truncate: true,
        ..OpenFlags::default()
    };
    assert_eq!(err(ro.open(&CTX, ino, trunc)), VfsError::ReadOnly);
    assert_eq!(ro.read(ino, None, 0, 5).unwrap(), data[..5]);
}

#[test]
fn data_survives_commit_and_reopen() {
    let f = fixture(false);
    let (ino, data) = filled(&f, "f", 2 * B + 77);
    truncate(&f, ino, (2 * B + 40) as u64).unwrap();
    f.vol.commit_now().unwrap();
    let (disk, again) = reopen(f.disk.image(), &f.clock);
    assert_eq!(
        again.read(ino, None, 0, MAX_IO as u32).unwrap(),
        data[..2 * B + 40]
    );
    again.close().unwrap();
    let report = chonkfs_core::testing::verify_image(disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
}

// ---- failure paths: nothing leaks, nothing referenced is freed ----

/// A file of three full blocks (three extents), committed.
fn three_blocks(f: &Fixture) -> (Ino, Vec<u8>) {
    let (ino, data) = filled(f, "f", 3 * B);
    f.vol.commit_now().unwrap();
    (ino, data)
}

#[test]
fn a_write_that_fails_halfway_changes_nothing_and_leaks_nothing() {
    for (kind, expect_full) in [(ErrorKind::Other, false), (ErrorKind::StorageFull, true)] {
        // `skip` extent writes succeed first: the failure lands on the 1st,
        // 2nd and 3rd (last) new block.
        for skip in 0..3u64 {
            let f = fixture(false);
            let (ino, data) = three_blocks(&f);
            let before = attr(&f.vol, ino);
            tick(&f);
            f.disk.fail_write(skip, kind);
            let e = err(f.vol.write(ino, None, 0, &pattern(99, 3 * B)));
            if expect_full {
                assert_eq!(e, VfsError::NoSpace, "skip {skip}");
            } else {
                assert!(matches!(e, VfsError::Io(_)), "skip {skip}: {e:?}");
            }
            assert_eq!(attr(&f.vol, ino), before, "skip {skip}");
            assert_eq!(read(&f, ino, 0, MAX_IO), data, "skip {skip}");
            // Both the abandoned new extents and the (still referenced) old
            // ones must be accounted exactly.
            assert_image_clean(&f, &format!("failed write, skip {skip}"));
            // The volume is not damaged: the same write now succeeds.
            let again = pattern(98, 3 * B);
            write(&f, ino, 0, &again);
            assert_eq!(read(&f, ino, 0, MAX_IO), again);
            assert_image_clean(&f, &format!("retry after failure, skip {skip}"));
        }
    }
}

#[test]
fn a_failed_partial_write_in_a_new_file_leaks_nothing() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "f");
    f.vol.release(ino, fh);
    f.disk.fail_write(1, ErrorKind::Other);
    // A span of three blocks: the second extent write fails.
    err(f.vol.write(ino, None, (B / 2) as u64, &pattern(5, 2 * B)));
    assert_eq!(attr(&f.vol, ino).size, 0);
    assert!(offsets(&f, ino).is_empty());
    assert_image_clean(&f, "failed span");
}

#[test]
fn a_truncate_that_fails_inside_its_transaction_frees_nothing() {
    let f = fixture(false);
    let (ino, data) = three_blocks(&f);
    let seq = committed_sequence(&f.vol);
    // Make the last mapping row undecodable: the truncate deletes the first
    // two mappings, then trips over the third, and aborts. Their extents are
    // still referenced and must not be freed.
    let good = extmap_row(&f.vol, ino.0, 2 * B as u64).unwrap();
    set_extmap_row(&f.vol, ino.0, 2 * B as u64, &good[..5]);
    assert!(matches!(err(truncate(&f, ino, 0)), VfsError::Io(_)));
    assert_eq!(attr(&f.vol, ino).size, (3 * B) as u64);
    set_extmap_row(&f.vol, ino.0, 2 * B as u64, &good);
    assert_eq!(read(&f, ino, 0, MAX_IO), data);
    assert_image_clean(&f, "failed truncate");
    assert!(committed_sequence(&f.vol) > seq);
}

#[test]
fn replaced_blocks_return_to_the_allocator() {
    let f = fixture(false);
    let (ino, _) = three_blocks(&f);
    // Rewrite everything many times: space must not grow without bound.
    for round in 0..20u8 {
        write(&f, ino, 0, &pattern(round, 3 * B));
        f.vol.commit_now().unwrap();
    }
    let used = f.disk.image().len();
    for round in 20..40u8 {
        write(&f, ino, 0, &pattern(round, 3 * B));
        f.vol.commit_now().unwrap();
    }
    assert!(
        f.disk.image().len() <= used + 2 * 3 * B,
        "image kept growing: {used} -> {}",
        f.disk.image().len()
    );
    assert_image_clean(&f, "rewrites");
}

// ---- layouts the writer does not produce ----

/// A 300-byte file that also has a copy of its mapping at offset 1000 (the
/// same extent, so the same bytes), and a size covering both.
fn odd_layout(f: &Fixture) -> (Ino, Vec<u8>) {
    let (ino, data) = filled(f, "f", 300);
    let row = extmap_row(&f.vol, ino.0, 0).unwrap();
    set_extmap_row(&f.vol, ino.0, 1000, &row);
    chonkfs_core::testing::edit_inode(&f.vol, ino.0, |r| r.size = 1300);
    (ino, data)
}

#[test]
fn the_reader_honours_offsets_and_lengths_not_block_alignment() {
    let f = fixture(false);
    let (ino, data) = odd_layout(&f);
    let all = read(&f, ino, 0, 1300);
    assert_eq!(&all[..300], &data[..]);
    assert!(all[300..1000].iter().all(|b| *b == 0));
    assert_eq!(&all[1000..], &data[..]);
    assert_eq!(
        read(&f, ino, 250, 100),
        [&data[250..], &[0; 50][..]].concat()
    );
    assert_eq!(read(&f, ino, 1100, 50), data[100..150]);
    assert_eq!(read(&f, ino, 1290, 100), data[290..]);
}

#[test]
fn the_writer_refuses_blocks_it_would_have_to_split() {
    let f = fixture(false);
    let (ino, _) = odd_layout(&f);
    assert_eq!(
        err(f.vol.write(ino, None, 1100, b"zz")),
        VfsError::Unsupported
    );
    assert_eq!(err(f.vol.write(ino, None, 0, b"zz")), VfsError::Unsupported);
    // A mapping from an earlier block reaching into the written one.
    let long = {
        let row = extmap_row(&f.vol, ino.0, 0).unwrap();
        let mut m = ExtentMapping::decode(&row).unwrap();
        m.logical_len = 100;
        m
    };
    set_extmap_row(&f.vol, ino.0, (B - 50) as u64, &long.encode());
    chonkfs_core::testing::edit_inode(&f.vol, ino.0, |r| r.size = (B + 100) as u64);
    assert_eq!(
        err(f.vol.write(ino, None, (B + 10) as u64, b"zz")),
        VfsError::Unsupported
    );
    assert_eq!(attr(&f.vol, ino).size, (B + 100) as u64);
}

#[test]
fn mappings_from_a_newer_chonkfs_are_refused_not_misread() {
    for name in ["codec", "transform"] {
        let f = fixture(false);
        let (ino, _) = filled(&f, "f", 100);
        let good = ExtentMapping::decode(&extmap_row(&f.vol, ino.0, 0).unwrap()).unwrap();
        let bad = match name {
            "codec" => ExtentMapping {
                codec: chonkfs_format::CodecId(9),
                ..good
            },
            _ => ExtentMapping {
                transform: chonkfs_format::TransformId(4),
                ..good
            },
        };
        set_extmap_row(&f.vol, ino.0, 0, &bad.encode());
        let e = err(f.vol.read(ino, None, 0, 10));
        assert!(
            matches!(&e, VfsError::Io(m) if m.contains("newer chonkfs")),
            "{name}: {e:?}"
        );
        // A partial rewrite needs the old bytes and is refused too...
        assert!(matches!(
            err(f.vol.write(ino, None, 5, b"x")),
            VfsError::Io(_)
        ));
        // ...while a full-block write replaces the mapping outright.
        write(&f, ino, 0, &pattern(1, B));
        assert_eq!(read(&f, ino, 0, 4), pattern(1, 4), "{name}");
        assert_image_clean(&f, name);
    }
}

#[test]
fn a_mapping_longer_than_its_extent_is_damage() {
    let f = fixture(false);
    let (ino, _) = filled(&f, "f", 100);
    let row = ExtentMapping::decode(&extmap_row(&f.vol, ino.0, 0).unwrap()).unwrap();
    let bad = ExtentMapping {
        logical_len: row.extent.len + 1,
        ..row
    };
    set_extmap_row(&f.vol, ino.0, 0, &bad.encode());
    chonkfs_core::testing::edit_inode(&f.vol, ino.0, |r| r.size = 101);
    assert!(matches!(err(f.vol.read(ino, None, 0, 10)), VfsError::Io(_)));
}

// ---- kind-2 reads and the decoded-pack cache ----

const MIB: usize = 1 << 20;

/// A file of `len` bytes of `pattern(seed)` made into raw packs on the grid.
fn packed_raw(f: &Fixture, name: &str, seed: u8, len: usize) -> (Ino, Vec<u8>) {
    let (ino, fh) = create_file(&f.vol, ROOT, name);
    f.vol.release(ino, fh);
    let data = pattern(seed, len);
    for (i, part) in data.chunks(MIB).enumerate() {
        write(f, ino, (i * MIB) as u64, part);
    }
    pack_file_as(&f.vol, ino.0, Some(CodecId::RAW));
    (ino, data)
}

#[test]
fn a_packed_file_reads_back_and_the_second_read_is_a_cache_hit() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "f");
    f.vol.release(ino, fh);
    let data = pattern(3, 2 * MIB + 777);
    for (i, part) in data.chunks(MIB).enumerate() {
        write(&f, ino, (i * MIB) as u64, part);
    }
    pack_file(&f.vol, ino.0);
    force_commit(&f.vol);
    assert!(
        mappings(&f.vol, ino.0)
            .iter()
            .all(|(_, m)| matches!(m, Mapping::Chunk(_)))
    );
    // Across the grid, inside a cell, past the end, at the very end.
    for (off, len) in [
        (0, 100),
        (MIB as u64 - 10, 20),
        (2 * MIB as u64, 5000),
        (2 * MIB as u64 + 777, 5),
    ] {
        let want = data
            .get(off as usize..)
            .map_or(&[][..], |d| &d[..d.len().min(len)]);
        assert_eq!(read(&f, ino, off, len), want, "{off}+{len}");
    }
    let before = pack_cache_stats(&f.vol);
    assert_eq!(read(&f, ino, 0, 100), data[..100]);
    let after = pack_cache_stats(&f.vol);
    assert_eq!(
        after.decode_bytes, before.decode_bytes,
        "served from the cache"
    );
    assert_eq!(after.hits, before.hits + 1);
    assert_eq!(after.misses, before.misses);
    assert_eq!(read_all_of(&f, ino, data.len()), data);
}

fn read_all_of(f: &Fixture, ino: Ino, len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < len {
        let part = read(f, ino, out.len() as u64, MIB);
        assert!(!part.is_empty());
        out.extend(part);
    }
    out
}

/// The cache is keyed by the stored bytes' checksum, not the pack id: a pack
/// id reused for other bytes after the old ones are gone reads the new bytes.
#[test]
fn a_reused_pack_id_never_serves_stale_bytes() {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "f");
    f.vol.release(ino, fh);
    write(&f, ino, 0, &pattern(1, 3000));
    pack_file_as(&f.vol, ino.0, Some(CodecId::RAW));
    force_commit(&f.vol);
    assert_eq!(read(&f, ino, 0, 3000), pattern(1, 3000), "fills the cache");

    // Pack 1 and its chunk are replaced by other bytes of the same length.
    let new = pattern(2, 3000);
    let (old_chunk, _) = chunk_rows(&f.vol)[0];
    let old_pack = pack_rows(&f.vol)[0].1;
    let new_chunk = ChunkId::of(&new);
    put_pack_row(
        &f.vol,
        1,
        &PackRecord {
            extent: write_extent(&f.vol, &new),
            ..old_pack
        },
    );
    put_chunk_row(
        &f.vol,
        &new_chunk,
        &ChunkRecord {
            pack: 1,
            skip: 0,
            len: 3000,
            refcount: 1,
        },
    );
    remove_chunk_row(&f.vol, &old_chunk);
    put_mapping_row(
        &f.vol,
        ino.0,
        0,
        &Mapping::Chunk(ChunkMapping {
            chunk: new_chunk,
            skip: 0,
            logical_len: 3000,
        }),
    );
    force_commit(&f.vol);
    assert_eq!(read(&f, ino, 0, 3000), new);
    let report = verify_image(f.disk.image());
    assert!(
        report
            .problems
            .iter()
            .all(|p| p.contains("referenced by nothing")),
        "only the old extent is left over: {:#?}",
        report.problems
    );
}

#[test]
fn the_cache_evicts_above_its_budget_and_is_off_at_zero() {
    let f = fixture_with(false, |o| o.pack_cache_bytes = 5 * MIB as u64 / 2);
    let files: Vec<_> = (0..3u8)
        .map(|i| packed_raw(&f, &format!("f{i}"), i, MIB))
        .collect();
    for (ino, data) in &files {
        assert!(read(&f, *ino, 0, MIB) == *data);
    }
    let s = pack_cache_stats(&f.vol);
    assert_eq!(
        (s.entries, s.cached_bytes, s.misses),
        (2, 2 * MIB as u64, 3)
    );
    assert!(read(&f, files[2].0, 0, MIB) == files[2].1);
    assert_eq!(pack_cache_stats(&f.vol).hits, 1, "the newest is cached");
    assert!(read(&f, files[0].0, 0, MIB) == files[0].1);
    assert_eq!(pack_cache_stats(&f.vol).misses, 4, "the oldest was evicted");

    let off = fixture_with(false, |o| o.pack_cache_bytes = 0);
    let (ino, data) = packed_raw(&off, "f", 9, 5000);
    for _ in 0..3 {
        assert_eq!(read(&off, ino, 0, 5000), data);
    }
    let s = pack_cache_stats(&off.vol);
    assert_eq!(
        (s.hits, s.misses, s.entries, s.decode_bytes),
        (0, 3, 0, 15_000)
    );
}

#[test]
fn concurrent_reads_of_packed_files_agree_with_the_data() {
    let f = fixture_with(false, |o| o.pack_cache_bytes = 2 * MIB as u64);
    let files: Vec<_> = (0..4u8)
        .map(|i| packed_raw(&f, &format!("f{i}"), i, MIB + 4000))
        .collect();
    force_commit(&f.vol);
    let vol = &f.vol;
    std::thread::scope(|scope| {
        for t in 0..6usize {
            let files = &files;
            scope.spawn(move || {
                for i in 0..80usize {
                    let (ino, data) = &files[(t + i) % files.len()];
                    let off = (i * 37_171 + t * 1009) % data.len();
                    let len = 1 + (i * 7919) % 100_000;
                    let end = (off + len).min(data.len());
                    let got = vol.read(*ino, None, off as u64, len as u32).unwrap();
                    assert!(got == data[off..end], "thread {t} read {off}+{len}");
                }
            });
        }
    });
    let s = pack_cache_stats(vol);
    assert!(s.hits > 0 && s.cached_bytes <= 2 * MIB as u64, "{s:?}");
}

mod model {
    use proptest::prelude::*;

    use super::*;

    /// F4 class: every image `check` accepts reads without error and equals
    /// the model. Random files are built by ordinary writes and a truncate,
    /// made into packed form on the grid, and then re-sliced into several
    /// kind-2 mappings per chunk (the densest spacing the format allows,
    /// `skip` ≠ 0) before the check and the reads.
    fn run(
        writes: &[(u64, usize, u8)],
        truncate: Option<u64>,
        pieces: &[u8],
        reads: &[(u64, usize)],
    ) {
        let f = fixture(true);
        let (ino, fh) = create_file(&f.vol, ROOT, "f");
        f.vol.release(ino, fh);
        let mut model: Vec<u8> = Vec::new();
        for &(off, len, seed) in writes {
            let data = pattern(seed, len);
            write(&f, ino, off, &data);
            let end = off as usize + len;
            model.resize(model.len().max(end), 0);
            model[off as usize..end].copy_from_slice(&data);
        }
        if let Some(size) = truncate {
            f.vol
                .setattr(
                    &CTX,
                    ino,
                    None,
                    &SetAttr {
                        size: Some(size),
                        ..SetAttr::default()
                    },
                )
                .unwrap();
            model.resize(size as usize, 0);
        }
        pack_file_as(&f.vol, ino.0, Some(CodecId::RAW));

        const STEP: u64 = 262_144;
        let packed = mappings(&f.vol, ino.0);
        assert_eq!(
            packed.len(),
            model.len().div_ceil(MIB),
            "one mapping per cell"
        );
        for (cell, (offset, m)) in packed.into_iter().enumerate() {
            let Mapping::Chunk(c) = m else {
                panic!("{m:?}")
            };
            let len = u64::from(c.logical_len);
            let pieces = u64::from(pieces[cell % pieces.len()]).min(len.div_ceil(STEP));
            let (_, row) = chunk_rows(&f.vol)
                .into_iter()
                .find(|(k, _)| *k == c.chunk)
                .unwrap();
            put_chunk_row(
                &f.vol,
                &c.chunk,
                &ChunkRecord {
                    refcount: row.refcount + pieces - 1,
                    ..row
                },
            );
            for j in 0..pieces {
                let piece_len = if j + 1 == pieces {
                    len - j * STEP
                } else {
                    STEP
                };
                put_mapping_row(
                    &f.vol,
                    ino.0,
                    offset + j * STEP,
                    &Mapping::Chunk(ChunkMapping {
                        chunk: c.chunk,
                        skip: (j * STEP) as u32,
                        logical_len: piece_len as u32,
                    }),
                );
            }
        }
        force_commit(&f.vol);
        let report = verify_image(f.disk.image());
        assert!(report.is_ok(), "{:#?}", report.problems);

        assert!(read_all_of(&f, ino, model.len()) == model);
        for &(off, len) in reads {
            let got = f.vol.read(ino, None, off, len as u32).unwrap();
            let lo = (off as usize).min(model.len());
            let hi = (off as usize + len).min(model.len());
            assert!(got == model[lo..hi], "read {off}+{len}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(40))]

        #[test]
        fn what_check_accepts_reads_like_the_model(
            writes in proptest::collection::vec((0u64..3 << 20, 1usize..70_000, any::<u8>()), 1..5),
            truncate in proptest::option::of(0u64..(3 << 20) + 70_000),
            pieces in proptest::collection::vec(1u8..=4, 1..4),
            reads in proptest::collection::vec((0u64..(3 << 20) + 100_000, 0usize..400_000), 1..6),
        ) {
            run(&writes, truncate, &pieces, &reads);
        }
    }
}

/// Until kind-2 data can be rewritten, a write or a shrinking truncate that
/// reaches it fails without changing anything.
#[test]
fn changing_packed_data_fails_safe() {
    let f = fixture(false);
    let (ino, data) = packed_raw(&f, "f", 6, 2 * MIB);
    force_commit(&f.vol);
    let before = mappings(&f.vol, ino.0);
    assert!(f.vol.write(ino, None, 100, b"xyz").is_err());
    assert!(truncate(&f, ino, 10).is_err());
    assert!(truncate(&f, ino, MIB as u64).is_err());
    assert_eq!(mappings(&f.vol, ino.0), before);
    assert_eq!(attr(&f.vol, ino).size, 2 * MIB as u64);
    assert!(read_all_of(&f, ino, 2 * MIB) == data);
}
