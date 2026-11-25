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
//! job in the environment. On Unix it kills itself with SIGKILL rather than
//! `abort()`: the same uncatchable death without a macOS crash report per run.
//! On Windows it calls `abort()`, which ends the process at once with exit code
//! `0xC0000409` and no cleanup (`os` below).
//!
//! A second pair, `process_crash_squeeze_child` and the test that runs it,
//! does the same to the M4 background operations on a real image file: a
//! squeeze pass (killed at a seeded unit or a seeded moment), a relocation
//! pass and a compaction (killed at a seeded moment or between passes). They
//! change no file, so the image must show the base tree, with every root
//! still in its ring readable.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chonkfs_core::testing::{OWNER, START, fixture, ref_problems, set_race_hook};
use chonkfs_core::{ManualClock, SqueezeOptions, Volume, VolumeOptions, fsck};
use chonkfs_format::{CREATE_FEATURES, Level, Settings};
use chonkfs_meta::Meta;
use chonkfs_store::{CreateOptions, FileBacking, OpenOptions, Store};
use chonkfs_vfs::{Filesystem, Ino, SetAttr};
use common::*;

/// How the child dies and how the parent recognises it, per OS.
mod os {
    use std::process::ExitStatus;

    /// SIGKILL to this process; returns never (the signal arrives first).
    // only-on: unix: SIGKILL is a Unix signal; the child dies without unwinding or flushing
    #[cfg(unix)]
    pub fn die() -> ! {
        rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL)
            .unwrap();
        loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    /// `abort()` ends the process at once, runs no destructor and flushes nothing.
    // only-on: windows: no SIGKILL on Windows; abort() is the uncatchable end (exit code 0xC0000409, P7)
    #[cfg(windows)]
    pub fn die() -> ! {
        std::process::abort()
    }

    /// Whether `status` is the end `die` causes.
    // only-on: unix: the child ends by signal 9
    #[cfg(unix)]
    pub fn is_the_kill(status: &ExitStatus) -> bool {
        std::os::unix::process::ExitStatusExt::signal(status) == Some(9)
    }

    /// Whether `status` is the end `die` causes.
    // only-on: windows: abort() ends the process with STATUS_FAIL_FAST_EXCEPTION
    #[cfg(windows)]
    pub fn is_the_kill(status: &ExitStatus) -> bool {
        status.code() == Some(0xC000_0409_u32 as i32)
    }
}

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
        os::die();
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

/// Held while a child process is being spawned and while an image is opened
/// (locked) in this process. The two parent tests run in parallel threads,
/// and a spawned child briefly holds copies of every descriptor open at that
/// moment, `flock`s included, until it execs. A sibling test that has just
/// closed its image and reopens it in that window gets `Locked`. Serialising
/// the spawn and the locking opens removes the window, provided the guard
/// outlives the exec: on Linux `spawn` can return before the child's
/// close-on-exec descriptors are closed (the vfork parent resumes at the
/// exec's `mm` switch, which comes first), so [`run_child`] keeps the guard
/// until the child writes its first line (seen 1 in ~100 runs before).
static SPAWN: Mutex<()> = Mutex::new(());

fn spawn_guard() -> MutexGuard<'static, ()> {
    SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
}

fn open_backing(path: &Path, writable: bool) -> FileBacking {
    let _guard = spawn_guard();
    FileBacking::open(path, writable).unwrap()
}

fn make_image(path: &Path) {
    let backing = {
        let _guard = spawn_guard();
        FileBacking::create(path).unwrap()
    };
    let store = Store::create(
        backing,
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
        open_backing(path, writable),
        OpenOptions {
            writable,
            rollback: 0,
        },
    )
    .unwrap();
    Meta::open(Arc::new(store)).unwrap()
}

/// Runs the child `test` to its death, with its job in `env`; returns the
/// last operation count it reported committed.
fn run_child(test: &str, env: &str, path: &Path, seed: u64) -> usize {
    let (mut child, stdout) = {
        let _guard = spawn_guard();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(env, format!("{}|{seed}", path.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The harness's first line comes after the exec has finished, so the
        // child no longer holds this process's descriptors.
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        stdout.read_line(&mut String::new()).unwrap();
        (child, stdout)
    };
    let reader = std::thread::spawn(move || {
        let mut committed = 0;
        for line in stdout.lines() {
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
    if !os::is_the_kill(&status) {
        let mut err = String::new();
        std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
        panic!("seed {seed}: the child ended with {status:?}, not the planned kill:\n{err}");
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
        let committed = run_child("process_crash_child", JOB_ENV, &path, seed);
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

// ---- M4: squeeze, relocation and compaction ----

const SQUEEZE_JOB_ENV: &str = "CHONKFS_CRASH_SQUEEZE_CHILD";
const SQUEEZE_SEEDS: u64 = 16;
const MIB: usize = 1 << 20;

fn die_after(ms: u64) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(ms));
        os::die();
    });
}

fn squeeze_options() -> SqueezeOptions {
    SqueezeOptions {
        threads: 2,
        level: Some(Level::Balanced),
        // Several commits, so a death can also land between them.
        commit_every: 400_000,
        ..SqueezeOptions::default()
    }
}

fn volume_on(path: &Path, writable: bool) -> Volume {
    Volume::open(
        open_image(path, writable),
        VolumeOptions {
            clock: Arc::new(ManualClock::new(START)),
            ..VolumeOptions::default()
        },
    )
    .unwrap()
}

/// The M4 child: seed % 4 picks the operation and the death. It never mounts
/// anything.
#[test]
fn process_crash_squeeze_child() {
    let Ok(job) = std::env::var(SQUEEZE_JOB_ENV) else {
        return;
    };
    let mut parts = job.split('|');
    let path = parts.next().unwrap().to_owned();
    let seed: u64 = parts.next().unwrap().parse().unwrap();
    let mut rng = Rng::new(seed ^ 0xfeed_f00d);
    let vol = volume_on(Path::new(&path), true);
    let counter = std::sync::atomic::AtomicUsize::new(0);
    let kill_at = |point: &'static str, nth: usize| {
        move |at: &'static str| {
            if at == point && counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 == nth
            {
                os::die();
            }
        }
    };
    match seed % 4 {
        // Squeeze, killed between two units.
        0 => {
            let nth = 1 + rng.below(3);
            let hook = kill_at("squeeze:before-apply", nth);
            set_race_hook(&vol, hook);
            let _ = vol.squeeze(&squeeze_options());
        }
        // Squeeze, killed at a seeded moment: mid-pack, mid-commit.
        1 => {
            die_after(2 + rng.below(80) as u64);
            let _ = vol.squeeze(&squeeze_options());
        }
        // Relocation and compaction, killed at a seeded moment.
        2 => {
            die_after(2 + rng.below(80) as u64);
            let _ = vol.relocate();
            let _ = vol.compact();
        }
        // Compaction, killed after one of its passes.
        _ => {
            let nth = 1 + rng.below(2);
            let hook = kill_at("compact:pass", nth);
            set_race_hook(&vol, hook);
            let _ = vol.compact();
        }
    }
    // The operation was faster than the death: die right after it.
    os::die();
}

fn put_all(v: &Volume, ino: Ino, data: &[u8]) {
    for (i, part) in data.chunks(MIB).enumerate() {
        put(v, ino, (i * MIB) as u64, part);
    }
}

/// Builds an image of small files and a 2.5 MiB file at `path`; with
/// `squeezed`, squeezes it and deletes half of it, so compaction has
/// something to do. Returns every tree the image has had (one per commit).
fn build_image(path: &Path, squeezed: bool) -> Vec<Tree> {
    make_image(path);
    let v = volume_on(path, true);
    let mut known = vec![snapshot(&v)];
    let docs = mkdir(&v, ROOT, "docs");
    for i in 0..30u64 {
        file_with(
            &v,
            docs,
            &format!("t{i}"),
            &text(i % 5, 3000 + 700 * i as usize),
        );
    }
    let big = touch(&v, ROOT, "big");
    put_all(&v, big, &[text(9, 2 * MIB), noise(5, 500_000)].concat());
    v.commit_now().unwrap();
    known.push(snapshot(&v));
    if squeezed {
        v.squeeze(&SqueezeOptions {
            threads: 2,
            level: Some(Level::Balanced),
            ..SqueezeOptions::default()
        })
        .unwrap();
        v.commit_now().unwrap();
        known.push(snapshot(&v));
        v.unlink(&CTX, ROOT, b"big").unwrap();
        for i in (0..30).step_by(2) {
            v.unlink(&CTX, docs, format!("t{i}").as_bytes()).unwrap();
        }
        v.commit_now().unwrap();
        known.push(snapshot(&v));
    }
    v.close().unwrap();
    known
}

#[test]
fn recovery_after_process_death_during_squeeze_relocation_and_compaction() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("raw.chonk");
    let squeezed = dir.path().join("squeezed.chonk");
    let known_raw = build_image(&raw, false);
    let known_squeezed = build_image(&squeezed, true);
    let (raw_bytes, squeezed_bytes) = (
        std::fs::read(&raw).unwrap(),
        std::fs::read(&squeezed).unwrap(),
    );

    let mut touched = 0;
    let mut rings = BTreeSet::new();
    for seed in 0..SQUEEZE_SEEDS {
        let compacting = seed % 4 >= 2;
        let (base, known, base_bytes) = if compacting {
            (&squeezed, &known_squeezed, &squeezed_bytes)
        } else {
            (&raw, &known_raw, &raw_bytes)
        };
        let path = dir.path().join(format!("seed{seed}.chonk"));
        std::fs::copy(base, &path).unwrap();
        run_child("process_crash_squeeze_child", SQUEEZE_JOB_ENV, &path, seed);
        touched += usize::from(std::fs::read(&path).unwrap() != *base_bytes);

        // The operations change no file: the base tree, every root readable.
        let known: Vec<&Tree> = known.iter().collect();
        let tree = *known.last().unwrap();
        let seen = check_ring(
            &|rollback| {
                Store::open(
                    open_backing(&path, false),
                    OpenOptions {
                        writable: false,
                        rollback,
                    },
                )
                .map(|(store, _)| store)
            },
            &[tree],
            &known,
        );
        rings.insert(seen.ring);

        // Recovery: the same tree, and the interrupted operation can be run
        // again to its end.
        let vol = volume_on(&path, true);
        assert!(
            snapshot(&vol) == *tree,
            "seed {seed}: recovery changed the tree"
        );
        let problems = ref_problems(&vol);
        assert!(problems.is_empty(), "seed {seed}: refcounts: {problems:#?}");
        if compacting {
            let report = vol.compact().unwrap();
            eprintln!("seed {seed}: compacted after the death: {report:?}");
        } else {
            let report = vol.squeeze(&squeeze_options()).unwrap();
            eprintln!("seed {seed}: squeezed after the death: {report:?}");
            vol.close().unwrap();
        }
        let mut meta = open_image(&path, false);
        assert!(!meta.repaired_on_open(), "seed {seed}: redb needed repair");
        let report = fsck(&mut meta).unwrap();
        assert!(
            report.is_ok(),
            "seed {seed} after rerun: {:#?}",
            report.problems
        );
        let vol = Volume::open(meta, VolumeOptions::default()).unwrap();
        assert!(
            snapshot(&vol) == *tree,
            "seed {seed}: the rerun changed the tree"
        );
        assert!(
            ref_problems(&vol).is_empty(),
            "seed {seed}: refcounts after the rerun"
        );
    }
    eprintln!(
        "images changed before the death: {touched} of {SQUEEZE_SEEDS}; ring lengths {rings:?}"
    );
    // The instrument must see deaths after work began, not only before it.
    assert!(touched >= 3, "the children died too early: {touched}");
    assert!(rings.len() >= 2, "ring lengths seen: {rings:?}");
}
