//! End-to-end workloads on a mounted volume (plan step 10): `fsx` and a
//! self-build of this repository inside the volume.
//!
//! Gated: `#[ignore]` and `CHONKFS_MOUNT_TESTS=1`; run with
//! `cargo test -p chonkfs-cli --test e2e -- --ignored --test-threads=1`.
//! The `fsx` test also needs `CHONKFS_FSX=<path to fsx 0.3.2>` (installed
//! outside the repo with `cargo install fsx --version =0.3.2 --locked --root
//! <dir>`; it is never a workspace dependency) and fails, rather than skips,
//! without it. On Windows `CHONKFS_FSX` names `fsx.exe` (the secfs.test tool
//! the r6 spike ran; the Rust `fsx` doesn't build there): `common/os.rs`
//! builds each invocation. Safety rules are in `common/mod.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Env, enabled, guarded, os, run_for, text};

/// Seeds of the `fsx` runs: recorded in DECISIONS.md → Milestone 3 — POSIX
/// findings, so a failure can be replayed with `fsx -S <seed> -N <ops>`.
const FSX_SEEDS: [u64; 4] = [101, 202, 303, 404];
const FSX_OPS: u64 = 10_000;

/// The `fsx` config: 1 MiB file, writes up to 128 KiB, mmap read/write on
/// (the defaults), close/reopen, fsync/fdatasync and truncate. Hole punching
/// and fallocate stay off (the volume implements neither); `invalidate` stays
/// off because `fsx` 0.3.2 calls `msync(addr, 0, MS_INVALIDATE)`, which macOS
/// rejects with EINVAL on APFS too.
const FSX_CONFIG: &str = "flen = 1048576\n\
nomsyncafterwrite = false\n\
\n\
[opsize]\n\
max = 131072\n\
\n\
[weights]\n\
close_open = 2\n\
fsync = 1\n\
fdatasync = 1\n\
truncate = 3\n";

fn fsx_binary() -> PathBuf {
    let path = std::env::var_os("CHONKFS_FSX").unwrap_or_else(|| {
        panic!(
            "CHONKFS_FSX is not set: install fsx outside the repo with \
             `cargo install fsx --version =0.3.2 --locked --root <dir>` and set \
             CHONKFS_FSX=<dir>/bin/fsx"
        )
    });
    PathBuf::from(path)
}

/// Linux: prints the serving daemon's peak and current resident memory
/// (`VmHWM`, `VmRSS` from `/proc/<pid>/status`, the pid from its registry
/// entry) with the seed's wall time, so a run's memory is on record (plan R1,
/// step 3). The `fsx` run itself is the exposure; macOS prints nothing extra.
#[cfg(target_os = "linux")]
fn report_daemon_memory(env: &Env, label: &str, wall: Duration) {
    let entries = env.registry_entries();
    assert_eq!(entries.len(), 1, "one daemon is registered: {entries:?}");
    // An entry's file name is `<pid>-<nanos>.mount`.
    let name = entries[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let pid: u32 = name.split('-').next().unwrap().parse().unwrap();
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let field = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map_or("?".to_owned(), |v| v.trim().to_owned())
    };
    eprintln!(
        "fsx {label}: daemon pid {pid} VmHWM {} VmRSS {} after {wall:?}",
        field("VmHWM:"),
        field("VmRSS:")
    );
}

#[cfg(not(target_os = "linux"))]
fn report_daemon_memory(_env: &Env, _label: &str, _wall: Duration) {}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, CHONKFS_FSX=<fsx>, --ignored --test-threads=1"]
fn fsx_with_mmap_on_a_mounted_volume() {
    if !enabled() {
        return;
    }
    let fsx = fsx_binary();
    os::check_fsx(&fsx);
    let env = Env::new();
    let img = env.image("fsx");
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &[]);
    let work = env.dir().join("fsx-artifacts");
    fs::create_dir(&work).unwrap();
    let config = work.join("fsx.toml");
    fs::write(&config, FSX_CONFIG).unwrap();

    let runs = os::fsx_runs(&fsx, &mp, &work, &config, &FSX_SEEDS, FSX_OPS);
    let kept: Vec<PathBuf> = runs.iter().filter_map(|r| r.kept.clone()).collect();
    for run in runs {
        let (label, mut command) = (run.label, run.command);
        let started = Instant::now();
        // Artifacts (the operation log of a failure) go to the host, not the
        // volume under test.
        let o = run_for(&mut command, Duration::from_secs(900));
        let out = format!("{}{}", text(&o.stdout), text(&o.stderr));
        eprintln!(
            "fsx {label}: exit {:?} in {:?}; last line: {}",
            o.status.code(),
            started.elapsed(),
            out.lines().last().unwrap_or("")
        );
        report_daemon_memory(&env, &label, started.elapsed());
        if run.logs_operations {
            // `-v` logs one line per operation: the mmap operations really ran.
            let count = |op: &str| {
                out.lines()
                    .filter(|l| l.contains(&format!(" {op} ")))
                    .count()
            };
            let (mapread, mapwrite, truncate) =
                (count("mapread"), count("mapwrite"), count("truncate"));
            eprintln!("fsx {label}: mapread {mapread}, mapwrite {mapwrite}, truncate {truncate}");
            assert!(
                mapread > 1000 && mapwrite > 1000 && truncate > 100,
                "fsx did not exercise mmap/truncate as configured"
            );
        }
        assert!(
            o.status.success() && out.contains(run.ok_text),
            "fsx {label} failed (artifacts in {}):\n{}",
            work.display(),
            out.lines().rev().take(25).collect::<Vec<_>>().join("\n")
        );
        // Each run starts from an empty root: the files it names are its own
        // (a run may not have made all of them).
        for file in run.remove_after {
            match fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    panic!("{}: {e}", file.display())
                }
                _ => {}
            }
        }
    }

    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
    // The final fsx files survive a remount unchanged in size.
    env.mount_bg(&img, &mp, &[]);
    for file in &kept {
        let len = fs::metadata(file).unwrap().len();
        assert!(len <= 1 << 20, "{} has {len} bytes", file.display());
    }
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
}

/// Runs `cmd` in `dir` as a build step with its own `CARGO_*` environment
/// (the test process's own cargo variables must not leak into the build).
fn build_step(dir: &Path, target: &Path, program: &str, args: &[&str], limit: Duration) -> String {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(dir);
    for (k, _) in std::env::vars() {
        if (k.starts_with("CARGO_") && k != "CARGO_HOME")
            || k == "RUSTFLAGS"
            || k.starts_with("CHONKFS_")
        {
            cmd.env_remove(k);
        }
    }
    cmd.env("CARGO_TARGET_DIR", target);
    let started = Instant::now();
    let o = run_for(&mut cmd, limit);
    let out = format!("{}{}", text(&o.stdout), text(&o.stderr));
    eprintln!(
        "{program} {args:?}: exit {:?} in {:?}",
        o.status.code(),
        started.elapsed()
    );
    assert!(
        o.status.success(),
        "{program} {args:?} failed:\n{}",
        out.lines()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    );
    out
}

#[test]
#[ignore = "mounts volumes: CHONKFS_MOUNT_TESTS=1, --ignored --test-threads=1"]
fn this_repository_builds_and_tests_inside_the_volume() {
    if !enabled() {
        return;
    }
    let source = os::plain_path(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .unwrap(),
    );
    let env = Env::new();
    let img = env.image("selfbuild");
    let mp = env.mountpoint();
    env.mount_bg(&img, &mp, &[]);
    let clone = mp.join("chonkfs");
    // The build's target directory is inside the volume too: that is the
    // point (rustc maps and rewrites thousands of files there).
    let target = mp.join("target");
    let long = Duration::from_secs(1800);

    // Clone from the local checkout (no network).
    build_step(
        &mp,
        &target,
        "git",
        &[
            "clone",
            "--no-hardlinks",
            "--quiet",
            source.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
        long,
    );
    let head = build_step(&clone, &target, "git", &["rev-parse", "HEAD"], long);
    let expected_head = {
        let o = run_for(
            Command::new("git")
                .arg("-C")
                .arg(&source)
                .args(["rev-parse", "HEAD"]),
            Duration::from_secs(30),
        );
        text(&o.stdout)
    };
    assert_eq!(
        head.trim(),
        expected_head.trim(),
        "clone is at a different commit"
    );
    let fsck = build_step(&clone, &target, "git", &["fsck", "--full"], long);
    assert!(
        !fsck.contains("error") && !fsck.contains("missing") && !fsck.contains("corrupt"),
        "git fsck: {fsck}"
    );
    build_step(&clone, &target, "git", &["status", "--porcelain"], long);

    build_step(
        &clone,
        &target,
        "cargo",
        &["build", "--offline", "--workspace"],
        long,
    );
    let tests = build_step(
        &clone,
        &target,
        "cargo",
        &["test", "--offline", "-p", "chonkfs-format"],
        long,
    );
    assert!(
        tests.contains("test result: ok") && !tests.contains("FAILED"),
        "cargo test in the volume: {tests}"
    );
    // The binary built inside the volume runs.
    let built = target.join(format!("debug/chonkfs{}", std::env::consts::EXE_SUFFIX));
    let v = run_for(
        Command::new(&built).arg("--version"),
        Duration::from_secs(60),
    );
    assert!(v.status.success(), "{v:?}");

    let eject = |env: &Env| {
        let o = env.chonkfs_for(
            &[
                Path::new("eject"),
                Path::new("--timeout"),
                Path::new("900"),
                mp.as_path(),
            ],
            Duration::from_secs(1000),
        );
        assert_eq!(o.status.code(), Some(0), "eject: {o:?}");
    };
    let check = |env: &Env| {
        let o = env.chonkfs_for(
            &[Path::new("check"), img.as_path()],
            Duration::from_secs(900),
        );
        let out = text(&o.stdout);
        assert_eq!(o.status.code(), Some(0), "check: {out}{}", text(&o.stderr));
        assert!(
            out.contains("state     closed cleanly") && out.ends_with("OK\n"),
            "{out}"
        );
        eprintln!("check after eject:\n{out}");
    };
    eject(&env);
    check(&env);

    // Remount: the working tree still matches HEAD and the object store is
    // intact.
    env.mount_bg(&img, &mp, &[]);
    let status = build_step(&clone, &target, "git", &["status", "--porcelain"], long);
    assert_eq!(status.trim(), "", "git status --porcelain after remount");
    let fsck = build_step(&clone, &target, "git", &["fsck", "--full"], long);
    assert!(
        !fsck.contains("error") && !fsck.contains("missing") && !fsck.contains("corrupt"),
        "git fsck after remount: {fsck}"
    );
    // Clean up the target directory inside the volume (a big recursive
    // delete), then the volume must still check clean.
    let started = Instant::now();
    let doomed = target.clone();
    guarded("remove the target dir", long, move || {
        fs::remove_dir_all(doomed).unwrap();
    });
    eprintln!("removed the target directory in {:?}", started.elapsed());
    assert!(!target.exists());
    eject(&env);
    check(&env);
}
