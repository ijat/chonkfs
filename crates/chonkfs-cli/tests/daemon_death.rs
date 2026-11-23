//! What a killed serving daemon leaves behind on Linux (plan step 7, A3).
//!
//! libfuse's `auto_unmount` makes `fusermount3` stay behind as a watcher that
//! unmounts the mount point once the daemon is gone. This test kills the
//! daemon with SIGKILL and checks that the mount point is cleared, that
//! `eject` says so, that the image is consistent and that it mounts again.
//!
//! It is the one test that ever kills a serving process: the user allowed it
//! on the Linux test VM only (Q4, 2026-11-23), never on macOS (T1). So it needs both
//! `CHONKFS_MOUNT_TESTS=1` and `CHONKFS_DAEMON_DEATH_TEST=1`, and it is
//! compiled only for Linux. If the mount isn't cleared within the bound it
//! stops and reports what is left, without retrying and without forcing
//! anything: a wedge there can only be cleared by the VM's owner.
//!
//! ```text
//! CHONKFS_MOUNT_TESTS=1 CHONKFS_DAEMON_DEATH_TEST=1 cargo test -p chonkfs-cli \
//!     --test daemon_death -- --ignored --test-threads=1 --nocapture
//! ```

// only-on: linux: the user allowed SIGKILL of a serving daemon on the Linux test VM only (Q4, 2026-11-23); never on macOS (T1)
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs::{self, File};
use std::io::Write;
use std::time::{Duration, Instant};

use chonkfs_registry::entry::{self, Liveness};
use common::{Env, POLL, enabled, header_sequence, os, text, within};
use rustix::process::{Pid, Signal, kill_process};

/// How long the watcher gets to clear the mount (the unmount bound of the
/// other tests).
const CLEAR_BOUND: Duration = Duration::from_secs(10);

/// The `/proc/self/mounts` line naming `needle`, read on a bounded thread.
fn mount_line(needle: &str) -> Option<String> {
    let needle = needle.to_owned();
    within("read the mount table", move || {
        fs::read_to_string("/proc/self/mounts")
            .expect("/proc/self/mounts")
            .lines()
            .find(|l| l.contains(&needle))
            .map(str::to_owned)
    })
}

#[test]
#[ignore = "kills a daemon: CHONKFS_MOUNT_TESTS=1, CHONKFS_DAEMON_DEATH_TEST=1, --ignored --test-threads=1"]
fn a_killed_daemons_mount_is_cleared_by_auto_unmount() {
    if !enabled() {
        return;
    }
    if std::env::var("CHONKFS_DAEMON_DEATH_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: set CHONKFS_DAEMON_DEATH_TEST=1 to kill a serving daemon");
        return;
    }
    let env = Env::new();
    let img = env.image("death");
    let mp = env.mountpoint();
    let needle = mp.file_name().unwrap().to_string_lossy().into_owned();
    env.mount_bg(&img, &mp, &[]);

    // A file whose fsync (a full commit on Linux) returned before the kill.
    let before = header_sequence(&img);
    let file = mp.join("survivor.txt");
    within("write and fsync", {
        let file = file.clone();
        move || {
            let mut f = File::create(file)?;
            f.write_all(b"committed before the kill")?;
            f.sync_all()
        }
    })
    .unwrap();
    let committed = header_sequence(&img);
    assert!(
        committed > before,
        "fsync didn't commit: {before} -> {committed}"
    );

    let (entry, liveness) = entry::list_in(&env.registry_dir())
        .unwrap()
        .into_iter()
        .next()
        .expect("a registry entry");
    assert_eq!(liveness, Liveness::Alive);
    let pid = entry.pid;
    assert_ne!(pid as u32, std::process::id());
    eprintln!(
        "before the kill: daemon pid {pid}, mount line {:?}",
        mount_line(&needle)
    );

    // The one approved SIGKILL of a serving process (Q4).
    kill_process(Pid::from_raw(pid).unwrap(), Signal::KILL).unwrap();
    let killed = Instant::now();

    // Wait for the watcher, reading only the mount table: nothing that
    // touches the mount point itself while it may still be dead (T3).
    let cleared = loop {
        if !os::mount_table_mentions(&needle) {
            break killed.elapsed();
        }
        if killed.elapsed() > CLEAR_BOUND {
            eprintln!(
                "STUCK: the mount wasn't cleared {CLEAR_BOUND:?} after the kill; daemon pid {pid}; \
                 mount line {:?}; image {}; mount point {}; not retrying, not forcing",
                mount_line(&needle),
                img.display(),
                mp.display()
            );
            // Leave everything as it is: dropping the env would touch the mount.
            std::mem::forget(env);
            panic!("vm wedge: mount still listed {CLEAR_BOUND:?} after SIGKILL of pid {pid}");
        }
        std::thread::sleep(POLL);
    };
    eprintln!("cleared in {} ms", cleared.as_millis());

    // The mount point is a plain, empty directory again.
    let listing = within("list the cleared mount point", {
        let mp = mp.clone();
        move || fs::read_dir(mp).map(|d| d.count())
    });
    assert_eq!(listing.unwrap(), 0, "the cleared mount point isn't empty");

    // `eject` finds the daemon gone, clears its entry and says so.
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(2), "{o:?}");
    let err = text(&o.stderr);
    assert!(err.contains("is gone"), "{err}");
    eprintln!("eject said: {}", err.trim_end());
    assert!(env.registry_entries().is_empty(), "the entry stayed");

    // The image is consistent as of the last commit.
    let o = env.check(&img);
    assert_eq!(
        o.status.code(),
        Some(0),
        "check: {}{}",
        text(&o.stdout),
        text(&o.stderr)
    );

    // And it mounts again at the same place, showing the committed file.
    env.mount_bg(&img, &mp, &[]);
    let data = within("read the survivor", move || fs::read(file)).unwrap();
    assert_eq!(data, b"committed before the kill");
    let o = env.eject(&mp);
    assert_eq!(o.status.code(), Some(0), "{o:?}");
    env.assert_check_clean(&img);
}
