//! Squeeze: packing, dedup, holes, the codec policy, and the guarantees the
//! engine gives while the volume is in use: no visible change (I-COHERENT),
//! exact refcounts (I-REF), no lost update or error for a concurrent writer
//! (C-CAS, stripe locks), at most the commits it is allowed (I-RING),
//! fail-closed ids (I-ID), verified dedup (I-DEDUP-TRUST) and output that
//! doesn't depend on the thread count (I-DETERMINISTIC).

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chonkfs_codec::{Class, Codec, CodecError, CodecRegistry};
use chonkfs_core::testing::{
    chunk_rows, committed_sequence, extmap_row, fixture_v1, force_commit, is_bg_dirty, is_dirty,
    mappings, namespace_rows, next_pack, pack_file_as, pack_rows, put_chunk_row, put_mapping_row,
    put_pack_row, ref_problems, reopen, set_next_pack, set_race_hook, squeeze_with_codecs,
    verify_image, while_squeezing, write_extent,
};
use chonkfs_core::{CoreError, SqueezeOptions, SqueezeReport, Volume};
use chonkfs_format::{
    ChunkId, ChunkMapping, ChunkRecord, CodecId, Level, Mapping, PackRecord, TransformId,
};
use chonkfs_vfs::{Filesystem, Ino, OpenFlags, SetAttr, VfsError};
use common::*;

const MIB: usize = 1 << 20;

fn opts(level: Level) -> SqueezeOptions {
    SqueezeOptions {
        threads: 2,
        level: Some(level),
        ..SqueezeOptions::default()
    }
}

/// Writes `data` (any length) at 0 of a new file `name`.
fn file(v: &Volume, parent: Ino, name: &str, data: &[u8]) -> Ino {
    let ino = touch(v, parent, name);
    for (i, part) in data.chunks(MIB).enumerate() {
        put(v, ino, (i * MIB) as u64, part);
    }
    ino
}

fn content(v: &Volume, ino: Ino) -> Vec<u8> {
    read_all(v, ino, attr(v, ino).size)
}

fn kinds(v: &Volume, ino: Ino) -> Vec<(u64, bool)> {
    mappings(v, ino.0)
        .into_iter()
        .map(|(at, m)| (at, matches!(m, Mapping::Chunk(_))))
        .collect()
}

fn assert_consistent(f: &Fixture, what: &str) {
    let problems = ref_problems(&f.vol);
    assert!(problems.is_empty(), "{what}: {problems:#?}");
    assert_image_clean(f, what);
}

// ---- what squeeze does ----

#[test]
fn squeeze_changes_no_visible_attribute_row_or_byte() {
    let f = fixture(false);
    let v = &f.vol;
    golden_tree(v);
    let more = mkdir(v, ROOT, "more");
    for i in 0..6 {
        file(v, more, &format!("t{i}"), &text(i % 3, 3000));
    }
    file(
        v,
        more,
        "big",
        &[text(9, MIB), vec![0; MIB], noise(1, 300_000)].concat(),
    );
    v.commit_now().unwrap();

    let (rows, tree, stats) = (namespace_rows(v), snapshot(v), attrs(v));
    let report = v.squeeze(&opts(Level::Balanced)).unwrap();
    assert!(report.units > 0 && report.packs > 0, "{report:?}");
    assert!(report.dedup_hits >= 3, "{report:?}");
    assert_eq!(report.zero_units, 1, "{report:?}");
    assert_eq!(
        namespace_rows(v),
        rows,
        "an inode, dirent, xattr or symlink row changed"
    );
    assert_eq!(snapshot(v), tree);
    assert_eq!(attrs(v), stats, "a getattr result changed");
    assert_consistent(&f, "after squeeze");

    // Nothing kind 1 is left in a file squeeze could take.
    let big = find(v, more, "big").unwrap().ino;
    assert_eq!(
        kinds(v, big),
        [(0, true), (MIB as u64 * 2, true)],
        "the zero cell is a hole"
    );
    // And again from the image: reopened, the same tree.
    v.commit_now().unwrap();
    let (_, again) = reopen(f.disk.image(), &f.clock);
    assert_eq!(snapshot(&again), tree);
}

#[test]
fn identical_small_files_share_one_chunk_and_identical_cells_share_too() {
    let f = fixture(false);
    let v = &f.vol;
    let small = text(1, 5000);
    let copies: Vec<Ino> = (0..5)
        .map(|i| file(v, ROOT, &format!("s{i}"), &small))
        .collect();
    let cell = noise(7, MIB);
    let a = file(v, ROOT, "a", &[cell.clone(), noise(8, 1000)].concat());
    let b = file(v, ROOT, "b", &[noise(9, MIB), cell.clone()].concat());
    let report = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(report.dedup_hits, 4 + 1, "{report:?}");
    assert_eq!(report.dedup_bytes, 4 * 5000 + MIB as u64, "{report:?}");

    let rows = chunk_rows(v);
    let id = ChunkId::of(&small);
    let rec = rows.iter().find(|(k, _)| *k == id).unwrap().1;
    assert_eq!(rec.refcount, 5);
    let shared = rows
        .iter()
        .find(|(k, _)| *k == ChunkId::of(&cell))
        .unwrap()
        .1;
    assert_eq!(shared.refcount, 2);
    for ino in copies {
        assert_eq!(content(v, ino), small);
    }
    assert_eq!(content(v, a)[..MIB], cell[..]);
    assert_eq!(content(v, b)[MIB..], cell[..]);
    assert_consistent(&f, "dedup");
}

/// The trap of releasing before adding: a unit whose replaced rows hold the
/// last reference to the very chunk its bytes hash to.
#[test]
fn a_unit_that_names_the_chunk_it_replaces_keeps_it() {
    let f = fixture(false);
    let v = &f.vol;
    let data = noise(4, MIB);
    let ino = file(v, ROOT, "f", &data);
    pack_file_as(v, ino.0, Some(CodecId::RAW));
    force_commit(v);
    let half = MIB as u64 / 2;
    v.setattr(
        &CTX,
        ino,
        None,
        &SetAttr {
            size: Some(half),
            ..SetAttr::default()
        },
    )
    .unwrap();
    put(v, ino, half, &data[MIB / 2..]);
    assert_eq!(
        kinds(v, ino).len(),
        9,
        "a shortened chunk row and eight blocks"
    );
    let packs = pack_rows(v);
    let report = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((report.units, report.dedup_hits, report.packs), (1, 1, 0));
    assert_eq!(kinds(v, ino), [(0, true)]);
    assert_eq!(pack_rows(v), packs, "the pack is untouched");
    assert_eq!(chunk_rows(v)[0].1.refcount, 1);
    assert_eq!(content(v, ino), data);
    assert_consistent(&f, "same chunk");
}

#[test]
fn zero_units_become_holes_and_read_as_zeros() {
    let f = fixture(false);
    let v = &f.vol;
    let zeros = file(v, ROOT, "zeros", &vec![0; 3 * MIB + 10]);
    let small = file(v, ROOT, "small-zeros", &[0; 100]);
    let report = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(report.zero_units, 5, "{report:?}");
    assert_eq!(report.packs, 0);
    assert!(mappings(v, zeros.0).is_empty() && mappings(v, small.0).is_empty());
    assert_eq!(attr(v, zeros).size, 3 * MIB as u64 + 10);
    assert_eq!(content(v, zeros), vec![0; 3 * MIB + 10]);
    assert_eq!(content(v, small), vec![0; 100]);
    assert_consistent(&f, "holes");
}

#[test]
fn small_files_fill_solid_packs_per_class() {
    let f = fixture(false);
    let v = &f.vol;
    let mut files = Vec::new();
    for i in 0..12 {
        files.push((
            file(v, ROOT, &format!("t{i}"), &text(i, 60_000)),
            text(i, 60_000),
        ));
        files.push((
            file(v, ROOT, &format!("n{i}"), &noise(i, 50_000)),
            noise(i, 50_000),
        ));
    }
    let report = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(report.units, 24);
    let packs = pack_rows(v);
    // 12 × 60,000 text bytes: two packs of five files reach 256 KiB, the
    // last two close the pass; 12 × 50,000 incompressible: two of six.
    assert_eq!(packs.len(), 5, "{packs:?}");
    for (_, p) in &packs {
        assert_eq!(p.codec, CodecId::RAW);
        assert_eq!(p.live_bytes, p.raw_len);
    }
    assert!(
        packs
            .iter()
            .filter(|(_, p)| p.raw_len >= 256 * 1024)
            .count()
            >= 4
    );
    for (ino, data) in files {
        assert_eq!(content(v, ino), data);
        assert_eq!(kinds(v, ino), [(0, true)]);
    }
    assert_consistent(&f, "solid packs");
}

/// A pack of tiny files closes at 1024 files, so one apply stays short.
#[test]
fn a_solid_pack_holds_at_most_1024_files() {
    let f = fixture(false);
    let v = &f.vol;
    let dir = mkdir(v, ROOT, "d");
    for i in 0..1500u32 {
        file(
            v,
            dir,
            &format!("f{i}"),
            format!("tiny file {i}\n").as_bytes(),
        );
    }
    let report = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((report.units, report.packs), (1500, 2), "{report:?}");
    let refs: Vec<u64> = pack_rows(v)
        .iter()
        .map(|(id, _)| chunk_rows(v).iter().filter(|(_, c)| c.pack == *id).count() as u64)
        .collect();
    assert_eq!(refs, [1024, 476]);
    assert_consistent(&f, "tiny files");
}

#[test]
fn the_codec_policy_holds_end_to_end() {
    let compressible = text(3, 200_000);
    let random = noise(3, 200_000);
    let pack_of = |level: Level, data: &[u8]| {
        let f = fixture(false);
        let ino = file(&f.vol, ROOT, "f", data);
        f.vol.squeeze(&opts(level)).unwrap();
        assert_eq!(content(&f.vol, ino), data);
        assert_consistent(&f, "codec");
        pack_rows(&f.vol)[0].1
    };
    assert_eq!(pack_of(Level::None, &compressible).codec, CodecId::RAW);
    assert_eq!(pack_of(Level::Balanced, &compressible).codec, CodecId::ZSTD);
    assert_eq!(pack_of(Level::Balanced, &random).codec, CodecId::RAW);
    let max = pack_of(Level::Max, &compressible);
    let reg = CodecRegistry::builtin();
    let size = |id| {
        reg.get(id)
            .unwrap()
            .compress(&compressible, Level::Max, Class::Text)
            .unwrap()
            .len()
    };
    let smaller = if size(CodecId::XZ) < size(CodecId::ZSTD) {
        CodecId::XZ
    } else {
        CodecId::ZSTD
    };
    assert_eq!(max.codec, smaller);
    assert_eq!(max.extent.len as usize, size(smaller));
}

/// A codec whose output doesn't decode back (posing as zstd).
struct Faulty;

impl Codec for Faulty {
    fn id(&self) -> CodecId {
        CodecId::ZSTD
    }
    fn name(&self) -> &'static str {
        "faulty"
    }
    fn score(&self, _: Class, _: Level) -> Option<u8> {
        Some(99)
    }
    fn compress(&self, raw: &[u8], _: Level, _: Class) -> Result<Vec<u8>, CodecError> {
        Ok(raw[..raw.len() / 2].to_vec())
    }
    fn decompress(&self, stored: &[u8], _: usize) -> Result<Vec<u8>, CodecError> {
        Ok(stored.to_vec())
    }
}

#[test]
fn a_pack_that_fails_its_round_trip_is_discarded_and_nothing_applies() {
    let f = fixture(false);
    let v = &f.vol;
    let data = text(5, 100_000);
    let ino = file(v, ROOT, "f", &data);
    v.commit_now().unwrap();
    let before = mappings(v, ino.0);
    let seq = committed_sequence(v);
    let codecs = CodecRegistry::builtin().with(Arc::new(Faulty));
    let report = squeeze_with_codecs(v, &opts(Level::Balanced), &codecs).unwrap();
    assert_eq!(
        (report.failed_packs, report.units, report.commits),
        (1, 0, 0)
    );
    assert_eq!(mappings(v, ino.0), before);
    assert!(pack_rows(v).is_empty() && chunk_rows(v).is_empty());
    assert_eq!(committed_sequence(v), seq);
    assert_eq!(content(v, ino), data);
    assert_consistent(&f, "faulty codec");
}

// ---- refusals and fail-closed ids ----

#[test]
fn squeeze_refuses_old_images_read_only_volumes_and_a_second_pass() {
    let old = fixture_v1(false);
    assert!(matches!(
        old.vol.squeeze(&SqueezeOptions::default()),
        Err(CoreError::NeedsUpgrade)
    ));
    let f = fixture(false);
    file(&f.vol, ROOT, "f", b"data");
    f.vol.commit_now().unwrap();
    let ro = open_read_only(f.disk.image());
    assert!(matches!(
        ro.squeeze(&SqueezeOptions::default()),
        Err(CoreError::Vfs(VfsError::ReadOnly))
    ));
    let busy = while_squeezing(&f.vol, || f.vol.squeeze(&SqueezeOptions::default()));
    assert!(
        matches!(busy, Err(CoreError::Vfs(VfsError::Busy))),
        "{busy:?}"
    );
}

#[test]
fn a_planted_next_pack_fails_the_apply_closed() {
    let f = fixture(false);
    let v = &f.vol;
    file(v, ROOT, "a", &text(1, 10_000));
    v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(next_pack(v), Some(2));
    let b = file(v, ROOT, "b", &text(2, 10_000));
    v.commit_now().unwrap();
    set_next_pack(v, Some(1));
    let (rows, packs, chunks) = (mappings(v, b.0), pack_rows(v), chunk_rows(v));
    let r = v.squeeze(&opts(Level::None));
    assert!(matches!(r, Err(CoreError::Corrupt(_))), "{r:?}");
    assert_eq!(mappings(v, b.0), rows);
    assert_eq!(pack_rows(v), packs, "pack 1 was overwritten");
    assert_eq!(chunk_rows(v), chunks);
    assert_eq!(next_pack(v), Some(1));
    assert!(!is_bg_dirty(v));
    // The pack extent written for the failed apply was returned.
    set_next_pack(v, Some(2));
    assert_consistent(&f, "after the refused apply");
}

#[test]
fn a_poisoned_chunk_is_never_deduplicated_against() {
    let f = fixture(false);
    let v = &f.vol;
    let (x, y) = (text(1, 4000), text(2, 4000));
    // A chunk keyed by y's hash whose bytes are x, named by file c.
    let extent = write_extent(v, &x);
    let pack = PackRecord {
        extent,
        codec: CodecId::RAW,
        transform: TransformId::NONE,
        raw_len: 4000,
        live_bytes: 4000,
    };
    put_pack_row(v, 1, &pack);
    set_next_pack(v, Some(2));
    let id_y = ChunkId::of(&y);
    put_chunk_row(
        v,
        &id_y,
        &ChunkRecord {
            pack: 1,
            skip: 0,
            len: 4000,
            refcount: 1,
        },
    );
    let c = touch(v, ROOT, "c");
    v.setattr(
        &CTX,
        c,
        None,
        &SetAttr {
            size: Some(4000),
            ..SetAttr::default()
        },
    )
    .unwrap();
    put_mapping_row(
        v,
        c.0,
        0,
        &Mapping::Chunk(ChunkMapping {
            chunk: id_y,
            skip: 0,
            logical_len: 4000,
        }),
    );
    // File b really holds y.
    let b = file(v, ROOT, "b", &y);
    let report = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(report.poisoned_chunks, 1, "{report:?}");
    assert_eq!(report.units, 0);
    assert_eq!(kinds(v, b), [(0, false)], "b keeps its own data");
    assert_eq!(content(v, b), y);
    assert_eq!(chunk_rows(v)[0].1.refcount, 1);
    assert!(ref_problems(v).is_empty());
}

// ---- commits (I-RING) and determinism ----

#[test]
fn squeeze_commits_only_at_its_boundaries_and_never_arms_the_committer() {
    let f = fixture(false);
    let v = &f.vol;
    for i in 0..3 {
        file(v, ROOT, &format!("f{i}"), &noise(i, MIB + 5));
    }
    v.commit_now().unwrap();
    let seq = committed_sequence(v);

    // While the pass runs: changes are noted for squeeze only.
    let mut seen = Vec::new();
    let report = squeeze_pausing(v, &opts(Level::None), "squeeze:before-apply", |v, n| {
        seen.push((n, is_dirty(v), is_bg_dirty(v)));
    });
    assert_eq!(report.commits, 1);
    assert_eq!(committed_sequence(v), seq + 1, "one commit for the pass");
    assert!(!is_dirty(v) && !is_bg_dirty(v));
    assert_eq!(seen.len(), 6, "{seen:?}");
    assert_eq!(seen[0], (0, false, false));
    assert!(
        seen[1..].iter().all(|&(_, dirty, bg)| !dirty && bg),
        "{seen:?}"
    );

    // Nothing left to do: no commit at all (I-IDLE).
    let again = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((again.units, again.commits), (0, 0));
    assert_eq!(committed_sequence(v), seq + 1);

    // `commit_every` boundaries: one commit per 1 MiB unit here, none extra.
    for i in 0..3 {
        file(v, ROOT, &format!("g{i}"), &noise(10 + i, MIB));
    }
    v.commit_now().unwrap();
    let seq = committed_sequence(v);
    let every = SqueezeOptions {
        commit_every: MIB as u64,
        ..opts(Level::None)
    };
    let report = v.squeeze(&every).unwrap();
    assert_eq!((report.units, report.commits), (3, 3));
    assert_eq!(committed_sequence(v), seq + 3);
    assert_consistent(&f, "commits");
}

#[test]
fn the_image_does_not_depend_on_the_thread_count() {
    let f = fixture(false);
    let v = &f.vol;
    golden_tree(v);
    for i in 0..20 {
        file(
            v,
            ROOT,
            &format!("t{i}"),
            &text(i % 7, 1000 + 997 * i as usize),
        );
    }
    file(
        v,
        ROOT,
        "big",
        &[text(1, MIB), noise(2, MIB), text(1, MIB)].concat(),
    );
    // `x` holds the only reference to chunk X and is squeezed into something
    // else, releasing X; `y`, planned later, holds X's bytes. Whether X still
    // exists when `y` is planned must not depend on the applies' progress.
    let cell = noise(3, MIB);
    let x = file(v, ROOT, "x", &cell);
    pack_file_as(v, x.0, Some(CodecId::RAW));
    force_commit(v);
    v.setattr(
        &CTX,
        x,
        None,
        &SetAttr {
            size: Some(MIB as u64 / 2),
            ..SetAttr::default()
        },
    )
    .unwrap();
    put(v, x, 600_000, b"tail");
    file(v, ROOT, "y", &cell);
    v.commit_now().unwrap();
    let image = f.disk.image();
    let run = |threads| {
        let (disk, vol) = reopen(image.clone(), &f.clock);
        let report = vol
            .squeeze(&SqueezeOptions {
                threads,
                ..opts(Level::Balanced)
            })
            .unwrap();
        assert_eq!(report.skipped_changed, 0, "{report:?}");
        vol.close().unwrap();
        disk.image()
    };
    let one = run(1);
    assert!(one == run(4), "images differ between 1 and 4 threads");
    assert!(verify_image(one).is_ok());
}

// ---- concurrency: the user's change always wins ----

/// Runs a squeeze on another thread and, every time it reaches `point`
/// (holding no lock there), runs `at(volume, n)` on this thread before it
/// goes on.
fn squeeze_pausing(
    v: &Volume,
    o: &SqueezeOptions,
    point: &'static str,
    mut at: impl FnMut(&Volume, usize),
) -> SqueezeReport {
    enum Msg {
        Paused,
        Done(Result<SqueezeReport, CoreError>),
    }
    let (tx, rx) = mpsc::channel::<Msg>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let hook_tx = tx.clone();
    set_race_hook(v, move |p| {
        if p == point && hook_tx.send(Msg::Paused).is_ok() {
            let _ = go_rx.lock().unwrap().recv();
        }
    });
    let report = std::thread::scope(|s| {
        s.spawn(|| tx.send(Msg::Done(v.squeeze(o))).unwrap());
        let mut n = 0;
        loop {
            match rx.recv().unwrap() {
                Msg::Paused => {
                    at(v, n);
                    n += 1;
                    go_tx.send(()).unwrap();
                }
                Msg::Done(r) => break r.unwrap(),
            }
        }
    });
    set_race_hook(v, |_| {});
    report
}

/// What a test does to the planned file inside the window.
#[derive(Debug, Clone, Copy)]
enum Change {
    Write,
    Truncate,
    Unlink,
    RenameOver,
}

fn race(point: &'static str, change: Change) {
    let f = fixture(false);
    let v = &f.vol;
    let data = noise(1, 2 * MIB);
    let target = file(v, ROOT, "target", &data);
    let other = file(v, ROOT, "other", &noise(2, 30_000));
    v.commit_now().unwrap();
    let mut model = data.clone();
    let report = squeeze_pausing(v, &opts(Level::None), point, |v, n| {
        if n != 0 {
            return;
        }
        match change {
            Change::Write => {
                put(v, target, 100, b"user bytes");
                model[100..110].copy_from_slice(b"user bytes");
            }
            Change::Truncate => {
                v.setattr(
                    &CTX,
                    target,
                    None,
                    &SetAttr {
                        size: Some(1000),
                        ..SetAttr::default()
                    },
                )
                .unwrap();
                model.truncate(1000);
            }
            Change::Unlink => v.unlink(&CTX, ROOT, b"target").unwrap(),
            Change::RenameOver => rename(v, ROOT, "other", ROOT, "target").unwrap(),
        }
    });
    assert!(
        report.skipped_changed >= 1,
        "{change:?} at {point}: {report:?}"
    );
    match change {
        Change::Write | Change::Truncate => {
            assert_eq!(content(v, target), model, "{change:?} at {point}");
            // The unit the user changed is still raw; a later pass takes it.
            assert!(kinds(v, target).iter().any(|&(_, packed)| !packed) || model.len() < 1001);
            let again = v.squeeze(&opts(Level::None)).unwrap();
            assert_eq!(again.skipped_changed, 0);
            assert_eq!(content(v, target), model);
        }
        Change::Unlink | Change::RenameOver => {
            assert!(find(v, ROOT, "target").is_ok() == matches!(change, Change::RenameOver));
            if matches!(change, Change::RenameOver) {
                let now = find(v, ROOT, "target").unwrap().ino;
                assert_eq!(now, other);
                assert_eq!(content(v, now), noise(2, 30_000));
            }
        }
    }
    assert_consistent(&f, &format!("{change:?} at {point}"));
}

#[test]
fn a_change_between_plan_and_apply_wins_over_squeeze() {
    for point in ["squeeze:planned", "squeeze:before-apply"] {
        for change in [
            Change::Write,
            Change::Truncate,
            Change::Unlink,
            Change::RenameOver,
        ] {
            race(point, change);
        }
    }
}

/// Eight writers (writes, truncates, re-creates) and repeated squeeze passes
/// at once: no writer sees an error, nothing deadlocks, and every file ends
/// as its writer's model says.
#[test]
fn writers_and_squeeze_together_lose_nothing() {
    const WRITERS: usize = 8;
    let f = fixture(false);
    let v = &f.vol;
    let inos: Vec<Ino> = (0..WRITERS)
        .map(|i| {
            file(
                v,
                ROOT,
                &format!("w{i}"),
                &noise(i as u64, 300_000 + i * 70_000),
            )
        })
        .collect();
    v.commit_now().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let models = std::thread::scope(|s| {
        let writers: Vec<_> = inos
            .iter()
            .enumerate()
            .map(|(i, &ino)| {
                s.spawn(move || {
                    let mut model = noise(i as u64, 300_000 + i * 70_000);
                    let mut x = (i as u64 + 1).wrapping_mul(0x2545_f491_4f6c_dd1d);
                    let mut next = |n: u64| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x % n
                    };
                    let mut round = 0u64;
                    while Instant::now() < deadline || round < 20 {
                        round += 1;
                        match next(10) {
                            0 => {
                                let size = next(2 * MIB as u64);
                                v.setattr(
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
                            1 => {
                                // Same bytes as another writer's start: dedup.
                                let data = noise(99, 40_000);
                                put(v, ino, 0, &data);
                                if model.len() < data.len() {
                                    model.resize(data.len(), 0);
                                }
                                model[..data.len()].copy_from_slice(&data);
                            }
                            _ => {
                                let off = next(2 * MIB as u64) as usize;
                                let len = 1 + next(150_000) as usize;
                                let data = noise(round * 31 + i as u64, len);
                                put(v, ino, off as u64, &data);
                                if model.len() < off + len {
                                    model.resize(off + len, 0);
                                }
                                model[off..off + len].copy_from_slice(&data);
                            }
                        }
                    }
                    model
                })
            })
            .collect();
        let squeezer = s.spawn(|| {
            let mut passes = 0;
            let mut total = SqueezeReport::default();
            while Instant::now() < deadline || passes < 3 {
                let r = v
                    .squeeze(&SqueezeOptions {
                        commit_every: 4 * MIB as u64,
                        ..opts(Level::None)
                    })
                    .unwrap();
                total.units += r.units;
                total.skipped_changed += r.skipped_changed;
                passes += 1;
            }
            (passes, total)
        });
        let committer = s.spawn(|| {
            while Instant::now() < deadline {
                v.commit_now().unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let models: Vec<Vec<u8>> = writers.into_iter().map(|w| w.join().unwrap()).collect();
        let (passes, total) = squeezer.join().unwrap();
        committer.join().unwrap();
        assert!(total.units > 0, "squeeze did nothing in {passes} passes");
        models
    });
    for (ino, model) in inos.iter().zip(&models) {
        assert_eq!(content(v, *ino), *model);
    }
    // A last pass takes what the writers left raw.
    v.squeeze(&opts(Level::None)).unwrap();
    for (ino, model) in inos.iter().zip(&models) {
        assert_eq!(content(v, *ino), *model);
    }
    assert_consistent(&f, "after the stress run");
}

#[test]
fn files_being_written_are_not_cold() {
    let f = fixture(false);
    let v = &f.vol;
    let old = file(v, ROOT, "old", &text(1, 9000));
    f.clock.advance(Duration::from_secs(600));
    let young = file(v, ROOT, "young", &text(2, 9000));
    let o = SqueezeOptions {
        cold_age: Duration::from_secs(300),
        ..opts(Level::None)
    };
    let report = v.squeeze(&o).unwrap();
    assert_eq!((report.files_seen, report.units), (1, 1));
    assert_eq!(kinds(v, old), [(0, true)]);
    assert_eq!(kinds(v, young), [(0, false)]);
    // Opening with truncate keeps working on a squeezed file.
    let fh = v
        .open(
            &CTX,
            old,
            OpenFlags {
                write: true,
                truncate: true,
                ..OpenFlags::default()
            },
        )
        .unwrap();
    v.release(old, fh);
    assert!(extmap_row(v, old.0, 0).is_none());
    force_commit(v);
    assert_consistent(&f, "cold age");
}

// ---- repack ----

/// Six small files in one solid raw pack, four of them deleted: the pack is
/// a third live. Returns the inodes of the two left and the pack's id.
fn sparse_pack(f: &Fixture, names: [&str; 6], data: [Vec<u8>; 6]) -> (Vec<Ino>, u64) {
    let v = &f.vol;
    let inos: Vec<Ino> = names
        .iter()
        .zip(&data)
        .map(|(n, d)| file(v, ROOT, n, d))
        .collect();
    v.commit_now().unwrap();
    let r = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!(r.packs, 1, "{r:?}");
    let packs = pack_rows(v);
    assert_eq!(packs.len(), 1);
    (inos, packs[0].0)
}

#[test]
fn repack_moves_the_live_chunks_out_of_mostly_dead_packs() {
    let f = fixture(false);
    let v = &f.vol;
    let data: [Vec<u8>; 6] = std::array::from_fn(|i| text(i as u64, 40_000));
    let (inos, old) = sparse_pack(&f, ["a", "b", "c", "d", "e", "f"], data.clone());
    for name in ["a", "b", "c", "d"] {
        v.unlink(&CTX, ROOT, name.as_bytes()).unwrap();
    }
    v.commit_now().unwrap();
    let p = pack_rows(v)[0].1;
    assert_eq!((p.live_bytes, p.raw_len), (80_000, 240_000));
    let (rows, tree, stats) = (namespace_rows(v), snapshot(v), attrs(v));

    let r = v.squeeze(&opts(Level::Balanced)).unwrap();
    assert_eq!(r.units, 0, "{r:?}");
    assert_eq!(
        (
            r.repacked_chunks,
            r.repacked_bytes,
            r.repack_packs,
            r.repack_packs_freed
        ),
        (2, 80_000, 1, 1),
        "{r:?}"
    );
    assert_eq!(r.commits, 1, "{r:?}");
    // The old pack is gone; the new one is all live, compressed.
    let packs = pack_rows(v);
    assert_eq!(packs.len(), 1);
    let (id, p) = packs[0];
    assert!(id > old);
    assert_eq!((p.live_bytes, p.raw_len), (80_000, 80_000));
    assert!(u64::from(p.extent.len) < 80_000 / 10, "{p:?}");
    assert_eq!(r.repack_stored_bytes, u64::from(p.extent.len));
    assert_eq!(namespace_rows(v), rows, "repack changed a namespace row");
    assert_eq!(snapshot(v), tree);
    assert_eq!(attrs(v), stats);
    for (ino, d) in inos[4..].iter().zip(&data[4..]) {
        assert_eq!(&content(v, *ino), d);
    }
    assert_consistent(&f, "after repack");

    // A full pack made by this pass is not repacked again; nothing to do.
    let again = v.squeeze(&opts(Level::None)).unwrap();
    assert_eq!((again.repacked_chunks, again.commits), (0, 0), "{again:?}");
}

#[test]
fn a_chunk_that_changes_before_repack_applies_keeps_the_users_change() {
    let f = fixture(false);
    let v = &f.vol;
    // `keep` and `dupe` share a chunk; `gone` will go during the pass.
    let data = [
        text(1, 40_000),
        text(2, 40_000),
        text(3, 40_000),
        text(4, 40_000),
        text(10, 40_000),
        text(11, 40_000),
    ];
    let (inos, _) = sparse_pack(&f, ["a", "b", "c", "d", "keep", "gone"], data.clone());
    file(v, ROOT, "dupe", &data[4]);
    v.commit_now().unwrap();
    assert_eq!(v.squeeze(&opts(Level::None)).unwrap().dedup_hits, 1);
    for name in ["a", "b", "c", "d"] {
        v.unlink(&CTX, ROOT, name.as_bytes()).unwrap();
    }
    v.commit_now().unwrap();
    assert_eq!(pack_rows(v)[0].1.live_bytes, 80_000);

    let r = squeeze_pausing(v, &opts(Level::None), "repack:before-apply", |v, n| {
        if n == 0 {
            // `keep` loses a reference but stays put; `gone` goes entirely.
            v.unlink(&CTX, ROOT, b"dupe").unwrap();
            v.unlink(&CTX, ROOT, b"gone").unwrap();
            v.commit_now().unwrap();
        }
    });
    assert_eq!((r.repacked_chunks, r.skipped_changed), (1, 1), "{r:?}");
    assert_eq!(r.repack_packs_freed, 1, "{r:?}");
    let chunks = chunk_rows(v);
    assert_eq!(chunks.len(), 1);
    let (id, rec) = chunks[0];
    assert_eq!(id, ChunkId::of(&data[4]));
    assert_eq!(rec.refcount, 1, "the user's release is kept");
    assert_eq!(pack_rows(v)[0].0, rec.pack);
    assert_eq!(content(v, inos[4]), data[4]);
    assert_consistent(&f, "after the race");
}
