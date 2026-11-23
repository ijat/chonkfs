//! What differs between the operating systems this adapter serves on, behind
//! one set of names: mount options, xattr rules, how another process
//! unmounts a volume, and how the session knows the kernel let go of it.
//!
//! One file per OS: `macos.rs` (macFUSE's FSKit backend; also the fallback
//! for other Unix targets, which only ever build the stub) and `linux.rs`
//! (the kernel's FUSE through libfuse3 and the setuid `fusermount3`). This
//! file holds what both share: the bounded run of an unmount tool.
//!
//! Pure Rust and no libfuse, so it compiles and is tested in the stub build.

#![cfg_attr(not(chonkfs_fuse), allow(dead_code))]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;

#[cfg(not(target_os = "linux"))]
mod macos;
#[cfg(not(target_os = "linux"))]
pub(crate) use macos::*;

use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::OFlags;

/// Longest wait for one run of the unmount tool (CLAUDE.md T3).
pub(crate) const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(20);

/// How one unmount attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnmountOutcome {
    /// The kernel released the mount point.
    Done,
    /// Files on the volume are in use; nothing changed.
    Busy,
    /// The tool failed for another reason (its message, or its exit status).
    Failed(String),
    /// The tool didn't return within the bound: the mount may be wedged.
    /// The tool is left running (never waited for or killed again); this
    /// is its pid. Never retried.
    Stuck { pid: u32 },
}

/// How a bounded run of a tool ended.
#[derive(Debug)]
enum Run {
    /// It exited: whether successfully, its stderr, its exit status.
    Exited {
        success: bool,
        stderr: String,
        status: String,
    },
    /// It couldn't be started.
    NotStarted(String),
    /// Still running after the bound; left alone.
    Stuck { pid: u32 },
}

/// Runs `cmd` with stdin/stdout closed, waiting at most `bound`. stderr is
/// read only after the tool exited, without blocking (a stray grandchild
/// holding the pipe can't stall us), and after a timeout the child is
/// abandoned: no `wait`, no signal (a process stuck on a dead mount ignores
/// both).
fn run_bounded(cmd: &mut Command, bound: Duration) -> Run {
    let mut child = match cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            return Run::NotStarted(format!(
                "can't run {}: {e}",
                cmd.get_program().to_string_lossy()
            ));
        }
    };
    let deadline = Instant::now() + bound;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                return Run::NotStarted(format!(
                    "can't wait for {}: {e}",
                    cmd.get_program().to_string_lossy()
                ));
            }
        }
        if Instant::now() >= deadline {
            return Run::Stuck { pid: child.id() };
        }
        thread::sleep(POLL);
    };
    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stderr.take()
        && rustix::fs::fcntl_setfl(&pipe, OFlags::NONBLOCK).is_ok()
    {
        let mut chunk = [0u8; 4096];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => stderr.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }
    Run::Exited {
        success: status.success(),
        stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
        status: status.to_string(),
    }
}

/// Maps a finished run to an outcome: success is `Done`, `busy(stderr)` is
/// `Busy`, anything else `Failed` with the (cleaned) message, or the exit
/// status when the tool printed nothing.
fn outcome(
    run: Run,
    busy: impl Fn(&str) -> bool,
    clean: impl Fn(&str) -> String,
) -> UnmountOutcome {
    match run {
        Run::Exited { success: true, .. } => UnmountOutcome::Done,
        Run::Exited { stderr, status, .. } => {
            let why = clean(&stderr);
            if busy(&why) {
                UnmountOutcome::Busy
            } else if why.is_empty() {
                UnmountOutcome::Failed(status)
            } else {
                UnmountOutcome::Failed(why)
            }
        }
        Run::NotStarted(why) => UnmountOutcome::Failed(why),
        Run::Stuck { pid } => UnmountOutcome::Stuck { pid },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(script);
        cmd
    }

    fn plain(run: Run) -> UnmountOutcome {
        outcome(run, |s| s.contains("busy"), str::to_owned)
    }

    #[test]
    fn success_is_done() {
        assert_eq!(
            plain(run_bounded(&mut sh("exit 0"), UNMOUNT_TIMEOUT)),
            UnmountOutcome::Done
        );
    }

    #[test]
    fn failures_carry_stderr_or_the_status() {
        assert_eq!(
            plain(run_bounded(
                &mut sh("echo nope >&2; exit 1"),
                UNMOUNT_TIMEOUT
            )),
            UnmountOutcome::Failed("nope".into())
        );
        let silent = plain(run_bounded(&mut sh("exit 3"), UNMOUNT_TIMEOUT));
        assert!(matches!(silent, UnmountOutcome::Failed(s) if s.contains('3')));
    }

    #[test]
    fn a_tool_that_cannot_start_fails() {
        let got = plain(run_bounded(
            &mut Command::new("/nonexistent/tool"),
            UNMOUNT_TIMEOUT,
        ));
        assert!(matches!(got, UnmountOutcome::Failed(s) if s.contains("/nonexistent/tool")));
    }

    #[test]
    fn a_tool_past_the_bound_is_abandoned_as_stuck() {
        let started = Instant::now();
        let got = plain(run_bounded(
            Command::new("/bin/sleep").arg("3"),
            Duration::from_millis(200),
        ));
        assert!(matches!(got, UnmountOutcome::Stuck { pid } if pid > 0));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "returned at the bound"
        );
    }

    #[test]
    fn a_grandchild_holding_stderr_does_not_block_the_read() {
        let started = Instant::now();
        let got = plain(run_bounded(
            &mut sh("echo gone >&2; /bin/sleep 3 & exit 1"),
            UNMOUNT_TIMEOUT,
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(got, UnmountOutcome::Failed(_)));
    }
}
