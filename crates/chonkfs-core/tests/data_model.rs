//! Data model test: random writes, truncates, reads, commits and reopens of
//! one file, run against `Volume` and against a plain `Vec<u8>`. Besides the
//! bytes, every step checks the stored mapping invariants (I-DATA), and the
//! finished image must verify with exact space accounting (I-SPACE).

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use chonkfs_core::testing::{mappings, reopen, verify_image};
use chonkfs_core::{FILE_BLOCK, MAX_IO};
use chonkfs_vfs::{Filesystem, Ino, OpenFlags, SetAttr};
use common::*;
use proptest::prelude::*;

const SPAN: u64 = 2 << 20;

#[derive(Clone, Debug)]
enum Op {
    /// With `fail`, one of the extent writes it needs fails.
    Write {
        off: u64,
        len: usize,
        seed: u8,
        fail: bool,
    },
    Truncate(u64),
    /// `open` with the truncate flag.
    Empty,
    Read {
        off: u64,
        len: usize,
    },
    Commit,
    Reopen,
}

fn op() -> impl Strategy<Value = Op> {
    let len = prop_oneof![1usize..64, 1usize..200_000];
    prop_oneof![
        6 => (0..SPAN, len.clone(), any::<u8>(), 0..6u8).prop_map(|(off, len, seed, fail)| Op::Write {
            off,
            len,
            seed,
            fail: fail == 0,
        }),
        3 => prop_oneof![0..SPAN, 0..2000u64].prop_map(Op::Truncate),
        1 => Just(Op::Empty),
        3 => (0..SPAN, len).prop_map(|(off, len)| Op::Read { off, len }),
        1 => Just(Op::Commit),
        1 => Just(Op::Reopen),
    ]
}

fn expected(model: &[u8], off: u64, len: usize) -> Vec<u8> {
    let start = (off as usize).min(model.len());
    let end = (off as usize + len).min(model.len());
    model[start..end].to_vec()
}

fn read_all(vol: &chonkfs_core::Volume, ino: Ino, size: usize) -> Vec<u8> {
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
/// block-aligned and block-sized (what this writer makes), each no longer than
/// its extent.
fn check_mappings(vol: &chonkfs_core::Volume, ino: Ino, size: u64) {
    let block = u64::from(FILE_BLOCK);
    let mut previous_end = 0;
    for (start, m) in mappings(vol, ino.0) {
        let m = m.direct().unwrap();
        let len = u64::from(m.logical_len);
        assert!(len >= 1 && len <= block, "logical_len {len}");
        assert_eq!(start % block, 0, "unaligned mapping at {start}");
        assert!(start >= previous_end, "overlap at {start}");
        assert!(
            len <= u64::from(m.extent.len),
            "mapping longer than its extent"
        );
        previous_end = start + len;
        assert!(
            previous_end <= size,
            "mapping ends at {previous_end}, size is {size}"
        );
    }
}

fn run(ops: &[Op]) {
    let f = fixture(false);
    let (ino, fh) = create_file(&f.vol, ROOT, "f");
    f.vol.release(ino, fh);
    let mut vol = f.vol;
    let (mut disk, clock) = (f.disk, f.clock);
    let mut model: Vec<u8> = Vec::new();
    for op in ops {
        match op {
            Op::Write {
                off,
                len,
                seed,
                fail: true,
            } => {
                // One extent per block touched; make the (seed % blocks)-th fail.
                let block = u64::from(FILE_BLOCK);
                let blocks = (*off + *len as u64 - 1) / block - *off / block + 1;
                disk.fail_write(u64::from(*seed) % blocks, std::io::ErrorKind::Other);
                err(vol.write(ino, None, *off, &pattern(*seed, *len)));
            }
            Op::Write { off, len, seed, .. } => {
                let data = pattern(*seed, *len);
                assert_eq!(vol.write(ino, None, *off, &data).unwrap() as usize, *len);
                let end = *off as usize + len;
                if model.len() < end {
                    model.resize(end, 0);
                }
                model[*off as usize..end].copy_from_slice(&data);
            }
            Op::Truncate(size) => {
                vol.setattr(
                    &CTX,
                    ino,
                    None,
                    &SetAttr {
                        size: Some(*size),
                        ..Default::default()
                    },
                )
                .unwrap();
                model.resize(*size as usize, 0);
            }
            Op::Empty => {
                let flags = OpenFlags {
                    read: true,
                    write: true,
                    truncate: true,
                    ..OpenFlags::default()
                };
                let fh = vol.open(&CTX, ino, flags).unwrap();
                vol.release(ino, fh);
                model.clear();
            }
            Op::Read { off, len } => {
                assert_eq!(
                    vol.read(ino, None, *off, *len as u32).unwrap(),
                    expected(&model, *off, *len)
                );
            }
            Op::Commit => vol.commit_now().unwrap(),
            Op::Reopen => {
                vol.commit_now().unwrap();
                (disk, vol) = reopen(disk.image(), &clock);
                assert_eq!(read_all(&vol, ino, model.len()), model);
            }
        }
        assert_eq!(attr(&vol, ino).size, model.len() as u64, "after {op:?}");
        check_mappings(&vol, ino, model.len() as u64);
    }
    assert_eq!(read_all(&vol, ino, model.len()), model);
    vol.commit_now().unwrap();
    chonkfs_core::testing::force_commit(&vol);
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
    fn file_data_matches_a_byte_vector(ops in proptest::collection::vec(op(), 1..28)) {
        run(&ops);
    }
}
