//! A long-lived child must not keep its starter's captured output open.

// only-on: windows: Win32 handle inheritance
#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chonkfs_win32::make_std_handles_private;

const HELPER_ENV: &str = "CHONKFS_WIN32_HANDLES_HELPER";
/// How long the grandchild lives: `ping -n 21` sends 20 pings one second apart.
const GRANDCHILD_PINGS: &str = "21";

/// The helper: this test binary re-executed with `HELPER_ENV` set to `private`
/// or `leaky`. It starts a long-lived grandchild with its own null standard
/// handles, as `chonkfs mount` starts its serving child, and exits at once.
/// In a normal run it does nothing.
#[test]
fn helper_entry() {
    let Ok(mode) = std::env::var(HELPER_ENV) else {
        return;
    };
    if mode == "private" {
        make_std_handles_private().unwrap();
    }
    // Left running on purpose: it is the long-lived child under test.
    #[allow(clippy::zombie_processes)]
    let _grandchild = Command::new("ping")
        .args(["-n", GRANDCHILD_PINGS, "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
}

/// Runs the helper in `mode` with its output captured through a pipe and
/// returns how long the pipe took to reach its end after the helper exited,
/// capped at `cap`.
fn pipe_end_after_exit(mode: &str, cap: Duration) -> Duration {
    let mut helper = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "helper_entry", "--nocapture"])
        .env(HELPER_ENV, mode)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = helper.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = out.read_to_end(&mut sink);
    });
    helper.wait().unwrap();
    let exited = Instant::now();
    while !reader.is_finished() && exited.elapsed() < cap {
        std::thread::sleep(Duration::from_millis(20));
    }
    exited.elapsed().min(cap)
}

/// The instrument first: a helper that doesn't call the function leaves the
/// pipe open for as long as its grandchild lives, so the measurement can tell.
#[test]
fn a_child_keeps_its_starters_captured_output_open_without_the_call() {
    let cap = Duration::from_secs(3);
    assert_eq!(
        pipe_end_after_exit("leaky", cap),
        cap,
        "the control must show the leak, or the measurement below means nothing"
    );
}

#[test]
fn a_starter_that_made_its_handles_private_does_not() {
    let cap = Duration::from_secs(10);
    let took = pipe_end_after_exit("private", cap);
    assert!(
        took < Duration::from_secs(3),
        "the pipe stayed open {took:?} after the helper exited"
    );
}
