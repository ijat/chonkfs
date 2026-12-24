//! A child started by `spawn_with_own_handles` gets its three standard handles
//! and no other handle of the starter's, and its arguments arrive as given.

// only-on: windows: Win32 handle inheritance
#![cfg(windows)]
#![allow(clippy::unwrap_used)]

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::mem::size_of;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chonkfs_win32::{DetachedChild, spawn_with_own_handles};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Pipes::CreatePipe;

/// The argument that names the helper's mode (`MODE=echo`); libtest takes it
/// for one more test-name filter and ignores it.
const MODE: &str = "MODE=";
/// The helper's own lifetime cap, in case a test dies before it lets go.
const HELPER_LIFETIME: Duration = Duration::from_secs(60);

/// Every test that starts a process holds this: an inheritable handle one test
/// makes would otherwise be inherited by a plain spawn of another.
static SPAWNING: Mutex<()> = Mutex::new(());

/// The helper: this test binary re-executed with a `MODE=<mode>` argument. In
/// a normal run it does nothing.
///
/// - `echo`: prints the arguments after the mode and how many bytes its
///   standard input holds.
/// - `stderr`: writes a marker to standard error.
/// - `exit7`: exits with code 7.
/// - `linger`: writes to standard output until that fails (its reader left).
#[test]
fn helper_entry() {
    let args: Vec<String> = std::env::args().collect();
    let Some(at) = args.iter().position(|a| a.starts_with(MODE)) else {
        return;
    };
    match &args[at][MODE.len()..] {
        "echo" => {
            let mut stdin = Vec::new();
            std::io::stdin().read_to_end(&mut stdin).unwrap();
            let mut out = std::io::stdout().lock();
            // A leading newline: libtest has just printed `test helper_entry ... `.
            for arg in &args[at + 1..] {
                writeln!(out, "\nARG:{arg:?}").unwrap();
            }
            writeln!(out, "\nSTDIN:{}", stdin.len()).unwrap();
        }
        "stderr" => eprintln!("MARKER-ON-STDERR"),
        "exit7" => std::process::exit(7),
        "linger" => {
            let start = Instant::now();
            let mut out = std::io::stdout();
            while start.elapsed() < HELPER_LIFETIME {
                if out.write_all(b"x").and_then(|()| out.flush()).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        other => panic!("unknown helper mode {other}"),
    }
}

fn helper_program() -> PathBuf {
    std::env::current_exe().unwrap()
}

/// Libtest's own arguments for running only [`helper_entry`] in `mode`, then
/// `extra`.
fn helper_args(mode: &str, extra: &[&str]) -> Vec<OsString> {
    ["--exact", "helper_entry", "--nocapture"]
        .into_iter()
        .map(OsString::from)
        .chain([OsString::from(format!("{MODE}{mode}"))])
        .chain(extra.iter().map(OsString::from))
        .collect()
}

fn scratch_log(name: &str) -> (File, PathBuf) {
    let path =
        std::env::temp_dir().join(format!("chonkfs-win32-spawn-{}-{name}", std::process::id()));
    let file = File::options()
        .create(true)
        .append(true)
        .read(true)
        .open(&path)
        .unwrap();
    (file, path)
}

/// Starts the helper in `mode` through the function under test.
fn start(mode: &str, extra: &[&str], log: &File) -> DetachedChild {
    spawn_with_own_handles(&helper_program(), &helper_args(mode, extra), log, 0, None).unwrap()
}

fn wait_for_exit(child: &mut DetachedChild, cap: Duration) -> Option<std::process::ExitStatus> {
    let end = Instant::now() + cap;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        if Instant::now() >= end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn arguments_reach_the_child_as_given_and_its_stdin_is_empty() {
    let _guard = SPAWNING.lock().unwrap();
    let (log, path) = scratch_log("args");
    let tricky = [
        "plain",
        "with space",
        "",
        "quo\"te",
        "trailing\\",
        "C:\\my dir\\",
        "a\\\"b c",
        "caf\u{e9} \u{1f600}",
    ];
    let mut child = start("echo", &tricky, &log);
    let mut text = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    let args: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("ARG:"))
        .collect();
    let expected: Vec<String> = tricky.iter().map(|a| format!("{a:?}")).collect();
    assert_eq!(
        args, expected,
        "arguments as the child saw them; full output: {text}"
    );
    assert!(
        text.lines().any(|l| l == "STDIN:0"),
        "stdin should be empty: {text}"
    );
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(10))
            .unwrap()
            .success()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn input_reaches_the_child_and_then_its_stdin_ends() {
    let _guard = SPAWNING.lock().unwrap();
    let (log, path) = scratch_log("input");
    let args = helper_args("echo", &[]);
    let input = [7u8; 39];
    let mut child =
        spawn_with_own_handles(&helper_program(), &args, &log, 0, Some(&input)).unwrap();
    let mut text = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert!(text.lines().any(|l| l == "STDIN:39"), "{text}");
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(10))
            .unwrap()
            .success()
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn the_child_writes_stderr_to_the_given_file_and_its_exit_status_reads_back() {
    let _guard = SPAWNING.lock().unwrap();
    let (log, path) = scratch_log("stderr");
    let mut child = start("stderr", &[], &log);
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(10))
            .unwrap()
            .success()
    );
    let mut text = String::new();
    File::open(&path)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert!(text.contains("MARKER-ON-STDERR"), "log file: {text}");

    let mut child = start("exit7", &[], &log);
    let status = wait_for_exit(&mut child, Duration::from_secs(10)).unwrap();
    assert_eq!(status.code(), Some(7));
    let _ = std::fs::remove_file(&path);
}

/// The two ends of a pipe that a child could inherit: what an SSH session's
/// pipes are to the process it starts.
fn inheritable_pipe() -> (File, OwnedHandle) {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap(),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let (mut read, mut write) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: two writable handle slots and a valid attributes struct.
    let created = unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) };
    assert_ne!(created, 0);
    // SAFETY: two new handles, owned by this process from here.
    unsafe {
        (
            File::from(OwnedHandle::from_raw_handle(read)),
            OwnedHandle::from_raw_handle(write),
        )
    }
}

/// How long the read end of a fresh inheritable pipe took to see its end of
/// file after the starter closed its write end, with the child `spawn` starts
/// alive; `cap` when it never did. `spawn` returns what ends that child.
fn eof_after_closing_the_writer(
    cap: Duration,
    spawn: impl FnOnce() -> Box<dyn FnOnce()>,
) -> Duration {
    let (mut read, write) = inheritable_pipe();
    let end_child = spawn();
    drop(write);
    let started = Instant::now();
    let reader = std::thread::spawn(move || {
        let mut sink = Vec::new();
        let _ = read.read_to_end(&mut sink);
    });
    while !reader.is_finished() && started.elapsed() < cap {
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = started.elapsed().min(cap);
    end_child();
    took
}

#[test]
fn a_child_does_not_inherit_a_stray_inheritable_handle_of_its_starter() {
    let _guard = SPAWNING.lock().unwrap();
    let cap = Duration::from_secs(3);

    // The instrument first: a plain `Command` spawn does inherit the handle,
    // so the pipe never ends while that child lives.
    let control = eof_after_closing_the_writer(cap, || {
        let mut child = Command::new(helper_program())
            .args(helper_args("linger", &[]))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        Box::new(move || {
            drop(stdout);
            child.wait().unwrap();
        })
    });
    assert_eq!(
        control, cap,
        "the control must show the leak, or the measurement below means nothing"
    );

    let (log, path) = scratch_log("stray");
    let isolated = eof_after_closing_the_writer(Duration::from_secs(10), || {
        let mut child = start("linger", &[], &log);
        let stdout = child.stdout.take().unwrap();
        Box::new(move || {
            drop(stdout);
            assert!(wait_for_exit(&mut child, Duration::from_secs(10)).is_some());
        })
    });
    let _ = std::fs::remove_file(&path);
    assert!(
        isolated < Duration::from_secs(3),
        "the pipe stayed open {isolated:?} after the starter closed its end"
    );
}
