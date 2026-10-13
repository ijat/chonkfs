//! Process death (D21/T4): a child process opens a real image file through
//! core, runs a seeded sequence of mutations with the background committer
//! running, and is killed at a seeded moment. It never mounts anything.
//!
//! After the death the image must open, pass fsck, and show the tree of some
//! prefix of the operation sequence that includes every operation the child
//! reported as committed (I-PREFIX: a commit holds a set of operations closed
//! under real-time order, so recovery lands on a prefix of the linearisation).
//!
//! The child is this test binary run again on `process_crash_child` with the
//! job in the environment. It kills itself with SIGKILL rather than
//! `abort()`: the same uncatchable death without a macOS crash report per run.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chonkfs_core::testing::{OWNER, START, fixture};
use chonkfs_core::{ManualClock, Volume, VolumeOptions, fsck};
use chonkfs_format::{CREATE_FEATURES, Settings};
use chonkfs_meta::Meta;
use chonkfs_store::{CreateOptions, FileBacking, OpenOptions, Store};
use chonkfs_vfs::{Filesystem, Ino, SetAttr};
use common::*;

const JOB_ENV: &str = "CHONKFS_CRASH_CHILD";
const OPS: usize = 120;
const DIRS: usize = 3;
const SEEDS: u64 = 20;

/// xorshift64: deterministic, no dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[derive(Debug, Clone)]
enum Op {
    Mkdir(String),
    Create(String),
    Write {
        path: String,
        offset: u64,
        len: usize,
        seed: u8,
    },
    Truncate(String, u64),
    Rename(String, String),
    Unlink(String),
    SetXattr(String, String, usize),
}

/// A valid operation sequence for `seed`: every op succeeds on a volume that
/// has applied the ones before it.
fn ops_for(seed: u64) -> Vec<Op> {
    let mut rng = Rng::new(seed);
    let mut ops = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut counter = 0;
    for d in 0..DIRS {
        ops.push(Op::Mkdir(format!("d{d}")));
    }
    let fresh = |rng: &mut Rng, counter: &mut usize| {
        *counter += 1;
        match rng.below(DIRS + 1) {
            0 => format!("f{counter}"),
            d => format!("d{}/f{counter}", d - 1),
        }
    };
    while ops.len() < OPS {
        let pick = rng.below(100);
        if files.is_empty() || pick < 15 {
            let path = fresh(&mut rng, &mut counter);
            files.push(path.clone());
            ops.push(Op::Create(path));
            continue;
        }
        let target = files[rng.below(files.len())].clone();
        ops.push(match pick {
            15..50 => Op::Write {
                path: target,
                offset: rng.below(100_000) as u64,
                len: 1 + rng.below(40_000),
                seed: rng.below(250) as u8,
            },
            50..60 => Op::Truncate(target, rng.below(120_000) as u64),
            60..75 => {
                let to = if files.len() > 1 && rng.below(2) == 0 {
                    // Over another existing file.
                    let other = files[rng.below(files.len())].clone();
                    if other == target {
                        fresh(&mut rng, &mut counter)
                    } else {
                        files.retain(|f| *f != other);
                        other
                    }
                } else {
                    fresh(&mut rng, &mut counter)
                };
                files.retain(|f| *f != target);
                files.push(to.clone());
                Op::Rename(target, to)
            }
            75..85 => {
                files.retain(|f| *f != target);
                Op::Unlink(target)
            }
            _ => Op::SetXattr(target, format!("user.k{}", rng.below(3)), rng.below(300)),
        });
    }
    ops
}

fn resolve(v: &Volume, path: &str) -> (Ino, String) {
    let mut dir = ROOT;
    let mut parts: Vec<&str> = path.split('/').collect();
    let name = parts.pop().unwrap().to_owned();
    for p in parts {
        dir = find(v, dir, p).unwrap().ino;
    }
    (dir, name)
}

fn ino_of(v: &Volume, path: &str) -> Ino {
    let (dir, name) = resolve(v, path);
    find(v, dir, &name).unwrap().ino
}

fn apply(v: &Volume, op: &Op) {
    match op {
        Op::Mkdir(name) => {
            mkdir(v, ROOT, name);
        }
        Op::Create(path) => {
            let (dir, name) = resolve(v, path);
            touch(v, dir, &name);
        }
        Op::Write {
            path,
            offset,
            len,
            seed,
        } => put(v, ino_of(v, path), *offset, &pattern(*seed, *len)),
        Op::Truncate(path, size) => {
            v.setattr(
                &CTX,
                ino_of(v, path),
                None,
                &SetAttr {
                    size: Some(*size),
                    ..SetAttr::default()
                },
            )
            .unwrap();
        }
        Op::Rename(from, to) => {
            let (fd, fname) = resolve(v, from);
            let (td, tname) = resolve(v, to);
            rename(v, fd, &fname, td, &tname).unwrap();
        }
        Op::Unlink(path) => {
            let (dir, name) = resolve(v, path);
            v.unlink(&CTX, dir, name.as_bytes()).unwrap();
        }
        Op::SetXattr(path, key, len) => set_xattr(v, ino_of(v, path), key, &pattern(7, *len)),
    }
}

/// The child: runs when the parent sets the job variable, does nothing otherwise.
#[test]
fn process_crash_child() {
    let Ok(job) = std::env::var(JOB_ENV) else {
        return;
    };
    let mut parts = job.split('|');
    let path = parts.next().unwrap().to_owned();
    let seed: u64 = parts.next().unwrap().parse().unwrap();
    let ops = ops_for(seed);
    let mut rng = Rng::new(seed ^ 0xdead_beef);

    let (store, _) = Store::open(
        FileBacking::open(Path::new(&path), true).unwrap(),
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .unwrap();
    let meta = Meta::open(Arc::new(store)).unwrap();
    let vol = Volume::open(
        meta,
        VolumeOptions {
            clock: Arc::new(ManualClock::new(START)),
            settle: Duration::from_millis(10),
            commit_interval: Duration::from_millis(50),
            sync: false,
            ..VolumeOptions::default()
        },
    )
    .unwrap();
    vol.init().unwrap();

    let die_after = Duration::from_millis(10 + rng.below(260) as u64);
    std::thread::spawn(move || {
        std::thread::sleep(die_after);
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL)
            .unwrap();
    });

    let stdout = std::io::stdout();
    for (i, op) in ops.iter().enumerate() {
        apply(&vol, op);
        if rng.below(8) == 0 {
            vol.commit_now().unwrap();
            let mut out = stdout.lock();
            writeln!(out, "committed {}", i + 1).unwrap();
            out.flush().unwrap();
        }
        std::thread::sleep(Duration::from_micros(100 + rng.below(900) as u64));
    }
    // Everything applied; wait for the kill.
    std::thread::sleep(Duration::from_secs(60));
}

/// The trees after 0..=OPS operations, from a clean in-memory replay.
fn model_states(ops: &[Op]) -> Vec<Tree> {
    let f = fixture(false);
    let mut states = vec![snapshot(&f.vol)];
    for op in ops {
        apply(&f.vol, op);
        states.push(snapshot(&f.vol));
    }
    states
}

fn make_image(path: &Path) {
    let store = Store::create(
        FileBacking::create(path).unwrap(),
        CreateOptions {
            settings: Settings {
                case_sensitive: false,
                ..Settings::default()
            },
            features: CREATE_FEATURES,
            image_uuid: Some([7; 16]),
        },
    )
    .unwrap();
    let meta = Meta::create(Arc::new(store)).unwrap();
    Volume::format(&meta, OWNER, &ManualClock::new(START)).unwrap();
    let store = meta.close().unwrap();
    Arc::into_inner(store).unwrap().close().unwrap();
}

fn open_image(path: &Path, writable: bool) -> Meta {
    let (store, _) = Store::open(
        FileBacking::open(path, writable).unwrap(),
        OpenOptions {
            writable,
            rollback: 0,
        },
    )
    .unwrap();
    Meta::open(Arc::new(store)).unwrap()
}

/// Runs the child to its death; returns the last operation count it reported
/// committed.
fn run_child(path: &Path, seed: u64) -> usize {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "process_crash_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(JOB_ENV, format!("{}|{seed}", path.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut committed = 0;
        for line in BufReader::new(stdout).lines() {
            let line = line.unwrap();
            if let Some(n) = line.strip_prefix("committed ") {
                committed = committed.max(n.parse::<usize>().unwrap());
            }
        }
        committed
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "seed {seed}: the child never died"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let committed = reader.join().unwrap();
    if status.signal() != Some(9) {
        let mut err = String::new();
        std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
        panic!("seed {seed}: the child ended with {status:?}, not SIGKILL:\n{err}");
    }
    committed
}

#[test]
fn recovery_after_process_death_lands_on_an_operation_prefix() {
    let mut reported = BTreeSet::new();
    let mut landed = Vec::new();
    for seed in 1..=SEEDS {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crash.chonk");
        make_image(&path);
        let ops = ops_for(seed);
        assert_eq!(ops.len(), OPS);
        let committed = run_child(&path, seed);
        reported.insert(committed);
        let states = model_states(&ops);

        // Read-only recovery: fsck clean, the tree is a prefix at or after the
        // last reported commit.
        let mut meta = open_image(&path, false);
        assert!(!meta.repaired_on_open(), "seed {seed}: redb needed repair");
        let report = fsck(&mut meta).unwrap();
        assert!(report.is_ok(), "seed {seed}: {:#?}", report.problems);
        let tree = snapshot(&Volume::open(meta, VolumeOptions::default()).unwrap());
        let j = (committed..=OPS)
            .find(|&j| tree == states[j])
            .unwrap_or_else(|| {
                panic!(
                    "seed {seed}: the tree is no prefix of the operations at or after {committed}"
                )
            });
        landed.push((committed, j));

        // Writable recovery: orphans purged, fsck clean, work continues.
        let vol = Volume::open(open_image(&path, true), VolumeOptions::default()).unwrap();
        assert!(
            tree == snapshot(&vol),
            "seed {seed}: recovery changed the tree"
        );
        file_with(&vol, ROOT, "after-recovery", &pattern(3, 50_000));
        vol.close().unwrap();
        let mut meta = open_image(&path, false);
        let report = fsck(&mut meta).unwrap();
        assert!(
            report.is_ok(),
            "seed {seed} after recovery: {:#?}",
            report.problems
        );
    }
    eprintln!("(last reported commit, recovered prefix) per seed: {landed:?}");
    // The instrument must see commits and deaths mid-run, not only trivial ends.
    assert!(
        reported.len() > 3,
        "children reported too few distinct commits: {reported:?}"
    );
    assert!(
        landed.iter().any(|(c, j)| j > c) || landed.iter().any(|(_, j)| *j > 0),
        "no run recovered anything: {landed:?}"
    );
}
