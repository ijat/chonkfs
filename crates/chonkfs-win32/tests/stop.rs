//! The named stop event: create once per process, wait, request from another
//! process.

// only-on: windows: Win32 named events
#![cfg(windows)]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chonkfs_win32::{StopEvent, StopRequest, request_stop};

const HELPER_ENV: &str = "CHONKFS_WIN32_STOP_HELPER";

/// Tests of one process share its event name; they run one at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn exclusive() -> std::sync::MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// The helper process: this test binary re-executed with `HELPER_ENV` set.
/// It creates its event, says so, waits up to 10 s and exits 0 only if the
/// event was set. In a normal run it does nothing.
#[test]
fn helper_entry() {
    if std::env::var_os(HELPER_ENV).is_none() {
        return;
    }
    let event = StopEvent::create().unwrap();
    println!("READY");
    let set = event.wait(Some(Duration::from_secs(10))).unwrap();
    std::process::exit(if set { 0 } else { 1 });
}

#[test]
fn second_create_in_one_process_is_refused() {
    let _g = exclusive();
    let first = StopEvent::create().unwrap();
    let second = StopEvent::create().unwrap_err();
    assert_eq!(second.kind(), std::io::ErrorKind::AlreadyExists);
    drop(first);
    // The name is free again once the owner is gone.
    drop(StopEvent::create().unwrap());
}

#[test]
fn wait_times_out_when_nothing_is_sent() {
    let _g = exclusive();
    let event = StopEvent::create().unwrap();
    let start = Instant::now();
    assert!(!event.wait(Some(Duration::from_millis(50))).unwrap());
    assert!(start.elapsed() >= Duration::from_millis(40));
}

#[test]
fn request_to_own_event_is_seen_by_wait() {
    let _g = exclusive();
    let event = StopEvent::create().unwrap();
    assert_eq!(request_stop(std::process::id()).unwrap(), StopRequest::Sent);
    assert!(event.wait(Some(Duration::from_secs(5))).unwrap());
    // Manual reset: it stays set.
    assert!(event.wait(Some(Duration::ZERO)).unwrap());
}

#[test]
fn huge_timeout_is_clamped_not_an_error() {
    let _g = exclusive();
    let event = StopEvent::create().unwrap();
    assert_eq!(request_stop(std::process::id()).unwrap(), StopRequest::Sent);
    // A set event returns at once whatever the bound.
    assert!(event.wait(Some(Duration::from_secs(u64::MAX / 2))).unwrap());
}

#[test]
fn request_reaches_a_helper_process_and_then_finds_no_listener() {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "helper_entry", "--nocapture"])
        .env(HELPER_ENV, "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // libtest prints its own banner lines before the helper's READY.
    loop {
        let Some(line) = lines.next() else {
            let _ = child.kill();
            panic!("helper ended before it was ready");
        };
        if line.unwrap() == "READY" {
            break;
        }
    }
    assert_eq!(request_stop(pid).unwrap(), StopRequest::Sent);

    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            panic!("helper did not exit within 5 s of the stop request");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "helper exited with {status}");
    assert_eq!(request_stop(pid).unwrap(), StopRequest::NoListener);
}

#[test]
fn request_for_a_pid_without_an_event_finds_no_listener() {
    assert_eq!(request_stop(0xFFFF_FFF0).unwrap(), StopRequest::NoListener);
}
