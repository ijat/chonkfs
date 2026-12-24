//! Runs a child process under a deadline without ever blocking on it.
//!
//! The image may lie on a dead FUSE mount, where a read leaves the child in
//! uninterruptible sleep: it then ignores every signal, and a blocking
//! `wait()` (or `wait_with_output()`, or reading its pipes to the end) would
//! hang the parent with it (CLAUDE.md T3). So this module only polls
//! `try_wait`, drains the pipes on threads it never joins, and on timeout
//! signals the child and walks away.

use std::io::{ErrorKind, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::Verdict;
use super::child::{DAMAGED, REFUSED};
use crate::platform;

/// After the deadline: how long a child gets to exit after being asked to
/// stop (SIGTERM; none on Windows, which has no such request for a child
/// without a console).
pub(super) const TERM_GRACE: Duration = platform::TERM_GRACE;
/// Then: how long after SIGKILL before it is abandoned.
pub(super) const KILL_GRACE: Duration = Duration::from_secs(1);
/// After the child exited: how long each pipe gets to reach end of file. A
/// grandchild that inherited the pipe can hold it open indefinitely.
pub(super) const PIPE_GRACE: Duration = Duration::from_millis(500);
/// Bytes of each pipe kept; the rest is read and dropped, so a chatty child
/// never blocks on a full pipe.
const KEEP: usize = 64 * 1024;
/// Longest pause between two `try_wait` polls. The first polls come sooner,
/// since a preflight usually ends within milliseconds.
const MAX_POLL: Duration = Duration::from_millis(25);

/// How a supervised child ended.
#[derive(Debug)]
pub(crate) enum Ended {
    /// It exited; with its stdout (empty unless captured), cut at 64 KiB.
    /// Its stderr went to the debug log.
    Exited { status: ExitStatus, stdout: Vec<u8> },
    /// It was still running at the deadline and was signalled and abandoned
    /// (it may still be running).
    TimedOut,
}

/// One pipe being drained on its own thread.
struct Drain {
    kept: Arc<Mutex<Vec<u8>>>,
    eof: Receiver<()>,
}

impl Drain {
    fn start(mut pipe: impl Read + Send + 'static) -> Result<Self> {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let (tx, eof) = mpsc::channel();
        let sink = kept.clone();
        thread::Builder::new()
            .name("preflight-pipe".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut kept = sink.lock().unwrap_or_else(PoisonError::into_inner);
                            let room = KEEP.saturating_sub(kept.len());
                            kept.extend_from_slice(&buf[..n.min(room)]);
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = tx.send(());
            })
            .context("can't start a thread to read the child's output")?;
        Ok(Self { kept, eof })
    }

    /// What was read so far, after waiting up to `grace` for end of file.
    /// The thread is never joined: it ends by itself once every writer is
    /// gone.
    fn take(&self, grace: Duration) -> Vec<u8> {
        let _ = self.eof.recv_timeout(grace);
        std::mem::take(&mut *self.kept.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Runs `cmd` with stdin closed (or, with `input`, a pipe that holds those
/// bytes and is then closed; they must be few enough to fit a pipe's buffer),
/// stdout and stderr captured (`capture`) or inherited, until it exits or
/// `deadline` (`None`: no deadline) passes.
///
/// Never blocks on the child longer than `deadline` + 3 s + 0.5 s per
/// captured pipe: on expiry it sends SIGTERM, waits ≤ 2 s, sends SIGKILL
/// (the child never serves a mount, so this is allowed: CLAUDE.md T1),
/// waits ≤ 1 s more, then returns [`Ended::TimedOut`] without waiting
/// further.
pub(crate) fn run(
    mut cmd: Command,
    deadline: Option<Duration>,
    capture: bool,
    input: Option<&[u8]>,
) -> Result<Ended> {
    cmd.stdin(match input {
        None => Stdio::null(),
        Some(_) => Stdio::piped(),
    });
    if capture {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let started = Instant::now();
    let mut child = cmd
        .spawn()
        .with_context(|| format!("can't start {:?}", cmd.get_program()))?;
    if let (Some(bytes), Some(mut pipe)) = (input, child.stdin.take()) {
        // A child that is gone already shows in how it ended.
        let _ = pipe.write_all(bytes);
    }
    let drains = match (child.stdout.take(), child.stderr.take()) {
        (Some(out), Some(err)) => match Drain::start(out).and_then(|o| Ok((o, Drain::start(err)?)))
        {
            Ok(d) => Some(d),
            Err(e) => {
                let _ = child.kill();
                return Err(e);
            }
        },
        _ => None,
    };

    let end = deadline.map(|d| started + d);
    let mut poll = Duration::from_millis(1);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                return Err(e).context("can't watch the child process");
            }
        }
        if end.is_some_and(|end| Instant::now() >= end) {
            abandon(&mut child);
            if let Some((_, err)) = &drains {
                log_stderr(&err.take(Duration::ZERO));
            }
            return Ok(Ended::TimedOut);
        }
        thread::sleep(poll);
        poll = (poll * 2).min(MAX_POLL);
    };
    let (stdout, stderr) = match drains {
        Some((out, err)) => (out.take(PIPE_GRACE), err.take(PIPE_GRACE)),
        None => (Vec::new(), Vec::new()),
    };
    log_stderr(&stderr);
    Ok(Ended::Exited { status, stdout })
}

/// Asks the child to stop (SIGTERM; skipped where there is no grace), then
/// kills it, each followed by a bounded poll; never a blocking wait. A child
/// in uninterruptible sleep survives both and is left behind.
fn abandon(child: &mut Child) {
    if !TERM_GRACE.is_zero() {
        platform::ask_child_to_stop(child.id());
    }
    if exited_within(child, TERM_GRACE) {
        return;
    }
    let _ = child.kill();
    if !exited_within(child, KILL_GRACE) {
        tracing::warn!(
            pid = child.id(),
            "the preflight child ignored the kill (stuck in the kernel?); left behind"
        );
    }
}

fn exited_within(child: &mut Child, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < end => thread::sleep(MAX_POLL),
            _ => return false,
        }
    }
}

/// The child's stderr goes to the debug log only: the user sees the verdict.
fn log_stderr(stderr: &[u8]) {
    if !stderr.is_empty() {
        tracing::debug!(stderr = %String::from_utf8_lossy(stderr).trim_end(), "preflight child");
    }
}

/// Runs `cmd` as a preflight child (see [`run`]; output captured if
/// `capture`) and classifies how it ended: exit 0 passed, 10 damaged, 11
/// refused (each with the first line of its stdout), anything else crashed.
pub(crate) fn supervise(
    cmd: Command,
    deadline: Duration,
    capture: bool,
    input: Option<&[u8]>,
) -> Result<Verdict> {
    Ok(match run(cmd, Some(deadline), capture, input)? {
        Ended::TimedOut => Verdict::TimedOut(deadline),
        Ended::Exited { status, stdout, .. } => {
            let line = || {
                String::from_utf8_lossy(&stdout)
                    .lines()
                    .next()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .unwrap_or("the preflight check gave no reason")
                    .to_owned()
            };
            match status.code().map(u8::try_from) {
                Some(Ok(0)) => Verdict::Passed,
                Some(Ok(DAMAGED)) => Verdict::Damaged(line()),
                Some(Ok(REFUSED)) => Verdict::Refused(line()),
                _ => Verdict::Crashed(describe(status)),
            }
        }
    })
}

/// How a crashed child ended, for a message: `SIGABRT`, `exit code 101`
/// (`exit code 0xC0000409` on Windows).
pub(crate) fn describe(status: ExitStatus) -> String {
    platform::describe_exit(status)
}

// only-on: macos, linux: the cases run `/bin/sh` scripts and POSIX signals
#[cfg(test)]
#[cfg(unix)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use super::*;

    const T: Duration = Duration::from_secs(10);

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[test]
    fn exit_0_passes() {
        assert_eq!(
            supervise(sh("exit 0"), T, true, None).unwrap(),
            Verdict::Passed
        );
    }

    #[test]
    fn exit_10_and_11_carry_their_line() {
        assert_eq!(
            supervise(sh("echo 'metadata damaged: x'; exit 10"), T, true, None).unwrap(),
            Verdict::Damaged("metadata damaged: x".into())
        );
        assert_eq!(
            supervise(sh("echo \"can't open a: in use\"; exit 11"), T, true, None).unwrap(),
            Verdict::Refused("can't open a: in use".into())
        );
    }

    #[test]
    fn any_other_exit_code_is_a_crash() {
        assert_eq!(
            supervise(
                sh("echo 'thread main panicked' >&2; exit 101"),
                T,
                true,
                None
            )
            .unwrap(),
            Verdict::Crashed("exit code 101".into())
        );
        assert_eq!(
            supervise(sh("exit 1"), T, true, None).unwrap(),
            Verdict::Crashed("exit code 1".into())
        );
    }

    #[test]
    fn an_abort_is_a_crash_naming_the_signal() {
        assert_eq!(
            supervise(sh("kill -ABRT $$"), T, true, None).unwrap(),
            Verdict::Crashed("SIGABRT".into())
        );
    }

    #[test]
    fn a_child_past_its_deadline_is_abandoned_promptly() {
        let started = Instant::now();
        let v = supervise(sh("exec /bin/sleep 30"), Duration::from_secs(1), true, None).unwrap();
        assert_eq!(v, Verdict::TimedOut(Duration::from_secs(1)));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_child_ignoring_sigterm_is_killed() {
        let started = Instant::now();
        let v = supervise(
            sh("trap '' TERM; sleep 30"),
            Duration::from_secs(1),
            true,
            None,
        )
        .unwrap();
        assert_eq!(v, Verdict::TimedOut(Duration::from_secs(1)));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_chatty_child_does_not_deadlock_on_its_pipes() {
        let v = supervise(
            sh("head -c 1048576 /dev/zero; head -c 1048576 /dev/zero >&2; exit 0"),
            T,
            true,
            None,
        )
        .unwrap();
        assert_eq!(v, Verdict::Passed);
    }

    #[test]
    fn output_is_kept_up_to_64_kib() {
        let Ended::Exited { stdout, .. } =
            run(sh("head -c 1048576 /dev/zero"), Some(T), true, None).unwrap()
        else {
            panic!("timed out");
        };
        assert_eq!(stdout.len(), KEEP);
    }

    #[test]
    fn a_grandchild_holding_the_pipe_does_not_hold_the_verdict() {
        let started = Instant::now();
        let v = supervise(sh("echo done; sleep 30 & exit 0"), T, true, None).unwrap();
        assert_eq!(v, Verdict::Passed);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn without_capture_the_status_still_comes_back() {
        let Ended::Exited { status, stdout, .. } = run(sh("exit 2"), None, false, None).unwrap()
        else {
            panic!("timed out");
        };
        assert_eq!(status.code(), Some(2));
        assert!(stdout.is_empty());
    }
}

// only-on: windows: the Windows twin of the cases above (`cmd`, `powershell`)
#[cfg(test)]
#[cfg(windows)]
mod windows_tests {
    #![allow(clippy::unwrap_used, clippy::panic)]

    use std::os::windows::process::CommandExt;

    use super::*;

    const T: Duration = Duration::from_secs(30);

    /// `cmd /C <script>`, the script passed as it is (`&` separates commands).
    fn cmd(script: &str) -> Command {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").raw_arg(script);
        cmd
    }

    #[test]
    fn exit_0_passes() {
        assert_eq!(
            supervise(cmd("exit 0"), T, true, None).unwrap(),
            Verdict::Passed
        );
    }

    #[test]
    fn exit_10_and_11_carry_their_line() {
        assert_eq!(
            supervise(cmd("echo metadata damaged: x& exit 10"), T, true, None).unwrap(),
            Verdict::Damaged("metadata damaged: x".into())
        );
        assert_eq!(
            supervise(cmd("echo can't open a: in use& exit 11"), T, true, None).unwrap(),
            Verdict::Refused("can't open a: in use".into())
        );
    }

    #[test]
    fn any_other_exit_code_is_a_crash() {
        assert_eq!(
            supervise(cmd("exit 101"), T, true, None).unwrap(),
            Verdict::Crashed("exit code 101".into())
        );
        assert_eq!(
            supervise(cmd("exit 1"), T, true, None).unwrap(),
            Verdict::Crashed("exit code 1".into())
        );
    }

    #[test]
    fn an_access_violation_is_a_crash_in_hex() {
        // 0xC0000005, as the system ends a process that touches bad memory.
        assert_eq!(
            supervise(cmd("exit 3221225477"), T, true, None).unwrap(),
            Verdict::Crashed("exit code 0xC0000005".into())
        );
    }

    #[test]
    fn a_child_past_its_deadline_is_killed_promptly() {
        let mut sleeper = Command::new("powershell");
        sleeper.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"]);
        let started = Instant::now();
        let v = supervise(sleeper, Duration::from_secs(2), true, None).unwrap();
        assert_eq!(v, Verdict::TimedOut(Duration::from_secs(2)));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn without_capture_the_status_still_comes_back() {
        let Ended::Exited { status, stdout, .. } = run(cmd("exit 2"), None, false, None).unwrap()
        else {
            panic!("timed out");
        };
        assert_eq!(status.code(), Some(2));
        assert!(stdout.is_empty());
    }
}
