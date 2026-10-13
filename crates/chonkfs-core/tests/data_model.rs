//! Data model test: random writes, truncates, reads, packs, copies, unlinks,
//! commits and reopens of two files, run against `Volume` and against plain
//! `Vec<u8>`s. Besides the bytes, every step checks the stored mapping
//! invariants (I-DATA) and recounts chunk refcounts and pack live bytes
//! (I-REF); every commit and the finished image must verify with exact space
//! accounting (I-SPACE).
//!
//! `Pack` turns one file into kind-2 form cell by cell (a test helper),
//! `Squeeze` runs the real squeeze engine over the whole volume, and `Copy`
//! gives the other file the same bytes, so packing or squeezing both shares
//! chunks: the writes, truncates and purges that follow exercise every member
//! of the mapping-release class over packed and shared data.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use chonkfs_core::testing::{
    force_commit, mappings, pack_file_as, ref_problems, reopen, verify_image,
};
use chonkfs_core::{FILE_BLOCK, MAX_IO, SqueezeOptions, Volume};
use chonkfs_format::{CodecId, Level, MAX_PACK_RAW_LEN, Mapping};
use chonkfs_vfs::{Filesystem, Ino, OpenFlags, SetAttr};
use common::*;
use proptest::prelude::*;

const SPAN: u64 = 2 << 20;
const FILES: usize = 2;
const NAMES: [&str; FILES] = ["f0", "f1"];

#[derive(Clone, Debug)]
enum Op {
    /// With `fail`, one of the extent writes it needs fails.
    Write {
        file: usize,
        off: u64,
        len: usize,
        seed: u8,
        fail: bool,
    },
    Truncate {
        file: usize,
        size: u64,
    },
    /// `open` with the truncate flag.
    Empty {
        file: usize,
    },
    Read {
        file: usize,
        off: u64,
        len: usize,
    },
    /// Turns the file's data into chunks and packs (shared with identical
    /// cells of the other file).
    Pack {
        file: usize,
    },
    /// A squeeze pass over the volume (level none, for speed).
    Squeeze,
    /// Makes `to` a copy of `from` (empty it, then write `from`'s bytes).
    Copy {
        from: usize,
        to: usize,
    },
    /// Unlinks the file (purged at the next commit) and creates a new empty
    /// one under the same name.
    Unlink {
        file: usize,
    },
    Commit,
    Reopen,
}

fn op() -> impl Strategy<Value = Op> {
    let len = prop_oneof![1usize..64, 1usize..200_000];
    let file = 0..FILES;
    prop_oneof![
        6 => (file.clone(), 0..SPAN, len.clone(), any::<u8>(), 0..6u8).prop_map(
            |(file, off, len, seed, fail)| Op::Write {
                file,
                off,
                len,
                seed,
                fail: fail == 0,
            }
        ),
        3 => (file.clone(), prop_oneof![0..SPAN, 0..2000u64])
            .prop_map(|(file, size)| Op::Truncate { file, size }),
        1 => file.clone().prop_map(|file| Op::Empty { file }),
        2 => (file.clone(), 0..SPAN, len).prop_map(|(file, off, len)| Op::Read { file, off, len }),
        3 => file.clone().prop_map(|file| Op::Pack { file }),
        2 => Just(Op::Squeeze),
        1 => (file.clone(), file.clone()).prop_map(|(from, to)| Op::Copy { from, to }),
        1 => file.prop_map(|file| Op::Unlink { file }),
        1 => Just(Op::Commit),
        1 => Just(Op::Reopen),
    ]
}

fn expected(model: &[u8], off: u64, len: usize) -> Vec<u8> {
    let start = (off as usize).min(model.len());
    let end = (off as usize + len).min(model.len());
    model[start..end].to_vec()
}

fn read_all(vol: &Volume, ino: Ino, size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < size {
        let part = vol
            .read(ino, None, out.len() as u64, MAX_IO as u32)
            .unwrap();
        if part.is_empty() {
            break;
        }
        out.extend(part);
    }
    out
}

/// I-DATA for one file: mappings sorted, non-overlapping, inside the file,
/// and of the shapes the writers make: kind 1 block-aligned and at most a
/// block, no longer than its extent; kind 2 on the 1 MiB grid and at most
/// 1 MiB.
fn check_mappings(vol: &Volume, ino: Ino, size: u64) {
    let block = u64::from(FILE_BLOCK);
    let mut previous_end = 0;
    for (start, m) in mappings(vol, ino.0) {
        let len = u64::from(m.logical_len());
        match m {
            Mapping::Direct(d) => {
                assert!(len >= 1 && len <= block, "logical_len {len}");
                assert_eq!(start % block, 0, "unaligned mapping at {start}");
                assert!(len <= u64::from(d.extent.len), "longer than its extent");
            }
            Mapping::Chunk(_) => {
                let cell = u64::from(MAX_PACK_RAW_LEN);
                assert!(len >= 1 && len <= cell, "kind-2 logical_len {len}");
                assert_eq!(start % cell, 0, "kind-2 mapping off the grid at {start}");
            }
        }
        assert!(start >= previous_end, "overlap at {start}");
        previous_end = start + len;
        assert!(
            previous_end <= size,
            "mapping ends at {previous_end}, size is {size}"
        );
    }
}

fn write_all(vol: &Volume, ino: Ino, data: &[u8]) {
    for (i, part) in data.chunks(MAX_IO).enumerate() {
        assert_eq!(
            vol.write(ino, None, (i * MAX_IO) as u64, part).unwrap() as usize,
            part.len()
        );
    }
}

fn empty(vol: &Volume, ino: Ino) {
    let flags = OpenFlags {
        read: true,
        write: true,
        truncate: true,
        ..OpenFlags::default()
    };
    let fh = vol.open(&CTX, ino, flags).unwrap();
    vol.release(ino, fh);
}

fn new_file(vol: &Volume, name: &str) -> Ino {
    let (ino, fh) = create_file(vol, ROOT, name);
    vol.release(ino, fh);
    ino
}

fn run(ops: &[Op]) {
    let f = fixture(false);
    let mut inos: Vec<Ino> = NAMES.iter().map(|n| new_file(&f.vol, n)).collect();
    let mut vol = f.vol;
    let (mut disk, clock) = (f.disk, f.clock);
    let mut models: Vec<Vec<u8>> = vec![Vec::new(); FILES];
    for op in ops {
        match *op {
            Op::Write {
                file,
                off,
                len,
                seed,
                fail: true,
            } => {
                // At least one extent per block touched (more when the write
                // rewrites a whole chunk); make the (seed % blocks)-th fail.
                let block = u64::from(FILE_BLOCK);
                let blocks = (off + len as u64 - 1) / block - off / block + 1;
                disk.fail_write(u64::from(seed) % blocks, std::io::ErrorKind::Other);
                err(vol.write(inos[file], None, off, &pattern(seed, len)));
            }
            Op::Write {
                file,
                off,
                len,
                seed,
                ..
            } => {
                let data = pattern(seed, len);
                assert_eq!(
                    vol.write(inos[file], None, off, &data).unwrap() as usize,
                    len
                );
                let model = &mut models[file];
                let end = off as usize + len;
                if model.len() < end {
                    model.resize(end, 0);
                }
                model[off as usize..end].copy_from_slice(&data);
            }
            Op::Truncate { file, size } => {
                vol.setattr(
                    &CTX,
                    inos[file],
                    None,
                    &SetAttr {
                        size: Some(size),
                        ..Default::default()
                    },
                )
                .unwrap();
                models[file].resize(size as usize, 0);
            }
            Op::Empty { file } => {
                empty(&vol, inos[file]);
                models[file].clear();
            }
            Op::Read { file, off, len } => {
                assert_eq!(
                    vol.read(inos[file], None, off, len as u32).unwrap(),
                    expected(&models[file], off, len)
                );
            }
            Op::Pack { file } => {
                pack_file_as(&vol, inos[file].0, Some(CodecId::RAW));
                force_commit(&vol);
            }
            Op::Squeeze => {
                vol.squeeze(&SqueezeOptions {
                    threads: 2,
                    level: Some(Level::None),
                    ..SqueezeOptions::default()
                })
                .unwrap();
            }
            Op::Copy { from, to } => {
                if from != to {
                    empty(&vol, inos[to]);
                    write_all(&vol, inos[to], &models[from]);
                    models[to] = models[from].clone();
                }
            }
            Op::Unlink { file } => {
                vol.unlink(&CTX, ROOT, NAMES[file].as_bytes()).unwrap();
                // The create's lookup reference (none left after a reopen;
                // forgetting saturates).
                vol.forget(inos[file], 1);
                inos[file] = new_file(&vol, NAMES[file]);
                models[file].clear();
            }
            Op::Commit => {
                vol.commit_now().unwrap();
                force_commit(&vol);
                let report = verify_image(disk.image());
                assert!(report.is_ok(), "after commit: {:?}", report.problems);
            }
            Op::Reopen => {
                vol.commit_now().unwrap();
                (disk, vol) = reopen(disk.image(), &clock);
                for (ino, model) in inos.iter().zip(&models) {
                    assert_eq!(read_all(&vol, *ino, model.len()), *model);
                }
            }
        }
        for (ino, model) in inos.iter().zip(&models) {
            assert_eq!(attr(&vol, *ino).size, model.len() as u64, "after {op:?}");
            check_mappings(&vol, *ino, model.len() as u64);
        }
        let problems = ref_problems(&vol);
        assert!(problems.is_empty(), "after {op:?}: {problems:#?}");
    }
    for (ino, model) in inos.iter().zip(&models) {
        assert_eq!(read_all(&vol, *ino, model.len()), *model);
    }
    vol.commit_now().unwrap();
    force_commit(&vol);
    let report = verify_image(disk.image());
    assert!(report.is_ok(), "{:?}", report.problems);
    // And after a clean close: purge and the final commit leave nothing behind.
    vol.close().unwrap();
    let report = verify_image(disk.image());
    assert!(report.is_ok(), "after close: {:?}", report.problems);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn file_data_matches_byte_vectors(ops in proptest::collection::vec(op(), 1..28)) {
        run(&ops);
    }
}

/// A fixed run through every member of the class over shared packed data,
/// so a regression shows up without depending on what proptest draws.
#[test]
fn shared_packed_files_through_every_release_path() {
    use Op::*;
    run(&[
        Write {
            file: 0,
            off: 0,
            len: 199_999,
            seed: 1,
            fail: false,
        },
        Write {
            file: 0,
            off: 1_500_000,
            len: 100_000,
            seed: 2,
            fail: false,
        },
        Copy { from: 0, to: 1 },
        Pack { file: 0 },
        Pack { file: 1 },
        Squeeze,
        Write {
            file: 0,
            off: 1_048_000,
            len: 1000,
            seed: 3,
            fail: true,
        },
        Write {
            file: 0,
            off: 1_048_000,
            len: 1000,
            seed: 3,
            fail: false,
        },
        Truncate {
            file: 1,
            size: 1_200_000,
        },
        Reopen,
        Truncate { file: 1, size: 10 },
        Squeeze,
        Pack { file: 0 },
        Unlink { file: 0 },
        Commit,
        Empty { file: 1 },
        Reopen,
    ]);
}
