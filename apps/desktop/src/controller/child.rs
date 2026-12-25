//! One child process, run without ever waiting on it (C2 rev 1, D32, D33).
//!
//! A `chonkfs` child can block in the kernel for as long as a dead mount
//! lasts, and a process in that state ignores every signal. So a child is never
//! killed and never `wait()`ed: [`run`] polls it with `try_wait` up to its
//! bound, and a child still running then is handed back as abandoned, for the
//! controller to reap with `try_wait` whenever it ends. Its pipes are drained
//! on their own threads, so a child that writes a lot never blocks on a full
//! pipe and nobody blocks reading one. Stdin is null, except for the one
//! child that is given a recovery code ([`Io::input`]).
//!
//! [`run`] itself blocks for up to its bound: it runs on a worker thread,
//! never on the controller's.

use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use chonkfs_registry::PREFLIGHT_TIMEOUT_VAR;

use crate::model::Secret;
use crate::platform;

/// How often a running child is asked whether it has ended.
const POLL_EVERY: Duration = Duration::from_millis(20);
/// How long, after the child ended, its stderr gets to reach end of file. The
/// pipes close with the child unless something it started kept them; the
/// mount daemon doesn't (`chonkfs-cli/src/mount.rs`: its stdin is null, its
/// stdout a pipe to the CLI, its stderr the log file).
const READER_GRACE: Duration = Duration::from_millis(500);
/// The longest line kept from a child's stderr, in characters: what the CLI
/// is told an app keeps, so it puts first what must not be lost.
const MAX_LINE_CHARS: usize = chonkfs_registry::convert::LINE_KEPT;
/// The most bytes of one line buffered before the rest of it is dropped.
const MAX_LINE_BYTES: usize = 4 * MAX_LINE_CHARS;
/// The most bytes of a child's stdout that are kept when it is captured: an
/// `unlock-info` answer is a few short lines.
const MAX_CAPTURE: usize = 64 * 1024;

/// What a child said on stderr: its first and last non-empty lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Said {
    /// The first non-empty line (the setup check shows it: dyld's complaint
    /// comes first).
    pub first: Option<String>,
    /// The last non-empty line (the CLI's error comes last).
    pub last: Option<String>,
}

/// How a child ended, as far as the App waited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Exit {
    /// It exited with this status code.
    Code {
        /// The exit status.
        code: i32,
        /// Its stderr.
        said: Said,
    },
    /// A signal ended it.
    Signal {
        /// The signal number.
        signal: i32,
        /// Its stderr.
        said: Said,
    },
    /// It was still running at the bound and was abandoned.
    NoAnswer,
    /// It couldn't be started.
    SpawnFailed(String),
}

impl Exit {
    /// The stderr of a child that ended.
    pub(crate) fn said(&self) -> Option<&Said> {
        match self {
            Exit::Code { said, .. } | Exit::Signal { said, .. } => Some(said),
            Exit::NoAnswer | Exit::SpawnFailed(_) => None,
        }
    }
}

/// What a child gets and gives besides its arguments.
#[derive(Debug, Default)]
pub(crate) struct Io {
    /// Written to its stdin as one line, which is then closed. Without it
    /// stdin is null.
    pub input: Option<Secret>,
    /// Keep its stdout, bounded.
    pub capture: bool,
}

/// What [`run`] found, and the child when it was abandoned.
#[derive(Debug)]
pub(crate) struct Ran {
    /// How it ended.
    pub exit: Exit,
    /// The child, still running, when the bound passed (or it couldn't be
    /// watched): whoever gets this must reap it with `try_wait`.
    pub abandoned: Option<Child>,
    /// Its stdout when it was to be captured and it ended, else empty.
    pub output: String,
}

/// A `chonkfs` child: `args`, then `--` and `paths` (D32: a path that starts
/// with `-` is never taken for an option; a path given as an option's value is
/// among `args`, and the caller sees that it is absolute), with the CLI's own preflight
/// deadline (D33: the variable removed), the root variable (`HOME`;
/// `LOCALAPPDATA` on Windows) set, no console window where there would be
/// one, stdin null and both outputs piped.
///
/// # Errors
/// When a path isn't absolute: the App passes absolute paths only (a relative
/// one would resolve against `/` under LaunchServices).
pub(crate) fn cli<A: AsRef<OsStr>>(
    program: &Path,
    home: &Path,
    args: &[A],
    paths: &[&Path],
) -> Result<Command, String> {
    if let Some(p) = paths.iter().find(|p| !p.is_absolute()) {
        return Err(format!("{} isn't an absolute path", p.display()));
    }
    let mut cmd = base(program, home);
    cmd.args(args);
    if !paths.is_empty() {
        cmd.arg("--").args(paths);
    }
    Ok(cmd)
}

/// The OS's opener on `target` (D42: `/usr/bin/open`; File Explorer on
/// Windows, D10), set up like a CLI child: a child, so a dead mount point can
/// hang it but never the App. `target` is an absolute path or a URL, so it
/// can't be read as an option.
///
/// # Errors
/// The words for the log when the platform won't open `target` (on Windows,
/// anything but a drive root or one of the App's own URLs).
pub(crate) fn open(home: &Path, target: &OsStr) -> Result<Command, String> {
    let (program, args) = platform::opener(target)?;
    let mut cmd = base(&program, home);
    cmd.args(args);
    Ok(cmd)
}

fn base(program: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_remove(PREFLIGHT_TIMEOUT_VAR)
        .env(platform::ROOT_VAR, home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    platform::configure_child(&mut cmd);
    cmd
}

/// [`run_io`] with nothing to give and nothing to keep.
pub(crate) fn run(cmd: Command, bound: Duration) -> Ran {
    run_io(cmd, bound, Io::default())
}

/// Starts `cmd` and polls it until it ends or `bound` passes. Blocks the
/// calling (worker) thread for at most `bound` plus [`READER_GRACE`] for each
/// pipe.
pub(crate) fn run_io(mut cmd: Command, bound: Duration, io: Io) -> Ran {
    let started = Instant::now();
    if io.input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return Ran {
                exit: Exit::SpawnFailed(e.to_string()),
                abandoned: None,
                output: String::new(),
            };
        }
    };
    if let (Some(secret), Some(mut pipe)) = (io.input, child.stdin.take()) {
        // A code is far shorter than a pipe's buffer, so this never blocks; a
        // child that ended already is judged by its exit, not by EPIPE here.
        if let Err(e) = writeln!(pipe, "{}", secret.expose()) {
            tracing::debug!(error = %e, "a child didn't take its input");
        }
    }
    let captured = match child.stdout.take() {
        Some(out) if io.capture => Some(capture(out)),
        Some(out) => {
            drain(out, None);
            None
        }
        None => None,
    };
    let said = Stderr::watch(child.stderr.take());
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = captured
                    .and_then(|rx| rx.recv_timeout(READER_GRACE).ok())
                    .unwrap_or_default();
                return Ran {
                    exit: exit_of(status, said.finish()),
                    abandoned: None,
                    output,
                };
            }
            Ok(None) if started.elapsed() >= bound => {
                return Ran {
                    exit: Exit::NoAnswer,
                    abandoned: Some(child),
                    output: String::new(),
                };
            }
            Ok(None) => thread::sleep(POLL_EVERY),
            Err(e) => {
                tracing::warn!(error = %e, "can't watch a child; abandoning it");
                return Ran {
                    exit: Exit::NoAnswer,
                    abandoned: Some(child),
                    output: String::new(),
                };
            }
        }
    }
}

/// A child's stderr being read on its own thread.
pub(crate) struct Stderr {
    said: Arc<Mutex<Said>>,
    eof: mpsc::Receiver<()>,
}

impl Stderr {
    /// Starts reading `pipe`, if there is one.
    pub(crate) fn watch<R: Read + Send + 'static>(pipe: Option<R>) -> Self {
        let said = Arc::new(Mutex::new(Said::default()));
        let (eof_tx, eof) = mpsc::channel::<()>();
        if let Some(pipe) = pipe {
            drain(pipe, Some((Arc::clone(&said), eof_tx)));
        }
        Self { said, eof }
    }

    /// What the child, which has ended, said: waits for the end of the pipe
    /// for at most [`READER_GRACE`].
    pub(crate) fn finish(self) -> Said {
        // Disconnected (end of file) or the grace ran out: either way what was
        // read so far is what it said.
        let _ = self.eof.recv_timeout(READER_GRACE);
        match self.said.lock() {
            Ok(said) => said.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

pub(crate) fn exit_of(status: ExitStatus, said: Said) -> Exit {
    match (status.code(), platform::exit_signal(&status)) {
        (Some(code), _) => Exit::Code { code, said },
        (None, Some(signal)) => Exit::Signal { signal, said },
        // Neither: not possible on Unix; read as a failure.
        (None, None) => Exit::Code { code: -1, said },
    }
}

/// Keeps only the abandoned children that are still running: one that has
/// ended is reaped by its `try_wait` (no zombie left). One that can't be asked
/// any more (already reaped) is dropped. Never blocks.
pub(crate) fn reap(abandoned: &mut Vec<Child>) {
    abandoned.retain_mut(|child| match child.try_wait() {
        Ok(None) => true,
        Ok(Some(status)) => {
            tracing::info!(pid = child.id(), %status, "an abandoned child ended");
            false
        }
        Err(e) => {
            tracing::warn!(pid = child.id(), error = %e, "an abandoned child can't be asked");
            false
        }
    });
}

/// Reads `pipe` to its end on its own thread; with a sink, notes the first and
/// last non-empty lines and drops the sender at the end.
fn drain<R: Read + Send + 'static>(pipe: R, sink: Option<(Arc<Mutex<Said>>, mpsc::Sender<()>)>) {
    let spawned = thread::Builder::new()
        .name("chonkfs-app-pipe".into())
        .spawn(move || read_lines(pipe, sink));
    if let Err(e) = spawned {
        // The pipe end went with the closure: the child gets EPIPE on its
        // next write, and its output is lost.
        tracing::warn!(error = %e, "can't start a pipe reader");
    }
}

/// Reads `pipe` to its end on its own thread and sends what it said, at most
/// [`MAX_CAPTURE`] bytes of it (the rest is read and dropped).
fn capture<R: Read + Send + 'static>(mut pipe: R) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("chonkfs-app-pipe".into())
        .spawn(move || {
            let mut kept = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = MAX_CAPTURE - kept.len();
                        kept.extend_from_slice(&buf[..n.min(room)]);
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&kept).into_owned());
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "can't start a pipe reader");
    }
    rx
}

fn read_lines<R: Read>(pipe: R, sink: Option<(Arc<Mutex<Said>>, mpsc::Sender<()>)>) {
    let said = sink.as_ref().map(|(said, _)| said);
    each_line(pipe, |line| note(said, line));
}

/// Reads `pipe` to its end, handing over every line without its break; of a
/// line longer than [`MAX_LINE_BYTES`] only that much. A last line without a
/// break counts.
pub(crate) fn each_line<R: Read>(mut pipe: R, mut take: impl FnMut(&[u8])) {
    let mut buf = [0u8; 4096];
    let mut line = Vec::new();
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' {
                        take(&line);
                        line.clear();
                    } else if line.len() < MAX_LINE_BYTES {
                        line.push(b);
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    take(&line);
}

fn note(said: Option<&Arc<Mutex<Said>>>, line: &[u8]) {
    let Some(said) = said else { return };
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let text: String = text.chars().take(MAX_LINE_CHARS).collect();
    let mut said = match said.lock() {
        Ok(said) => said,
        Err(poisoned) => poisoned.into_inner(),
    };
    if said.first.is_none() {
        said.first = Some(text.clone());
    }
    said.last = Some(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    // only-on: macos, linux: it starts `/bin/sh`
    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    // only-on: macos, linux: the test drives `/bin/sh` and Unix paths, and the Unix environment the CLI is given
    #[cfg(unix)]
    #[test]
    fn the_builder_puts_double_dash_before_the_paths_and_fixes_the_environment() {
        use std::ffi::OsString;
        let cmd = cli(
            Path::new("/app/chonkfs"),
            Path::new("/h"),
            &["mount"],
            &[Path::new("/i/-x.chonk"), Path::new("/m")],
        )
        .expect("absolute");
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(args, ["mount", "--", "/i/-x.chonk", "/m"]);
        assert_eq!(cmd.get_program(), "/app/chonkfs");
        let envs: Vec<(OsString, Option<OsString>)> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
            .collect();
        assert!(
            envs.contains(&(PREFLIGHT_TIMEOUT_VAR.into(), None)),
            "the preflight variable is removed"
        );
        assert!(envs.contains(&("HOME".into(), Some("/h".into()))));
        assert_eq!(envs.len(), 2, "nothing else is set or removed");
    }

    // only-on: macos, linux: it starts `/bin/sh`
    #[cfg(unix)]
    #[test]
    fn stdin_is_null_unless_an_input_is_given_and_then_holds_one_line() {
        // `cat` ends at once on a null stdin.
        let ran = run_io(
            sh("cat; echo end"),
            Duration::from_secs(10),
            Io {
                input: None,
                capture: true,
            },
        );
        assert_eq!(ran.output, "end\n");

        let ran = run_io(
            sh("cat; echo end"),
            Duration::from_secs(10),
            Io {
                input: Some(Secret::new("AAAA-BBBB")),
                capture: true,
            },
        );
        assert_eq!(ran.output, "AAAA-BBBB\nend\n");
    }

    // only-on: macos, linux: it starts `/bin/sh`
    #[cfg(unix)]
    #[test]
    fn a_captured_stdout_is_bounded_and_uncaptured_stdout_is_dropped() {
        let loud = "dd if=/dev/zero bs=1024 count=200 2>/dev/null | tr '\\0' x";
        let ran = run_io(
            sh(loud),
            Duration::from_secs(10),
            Io {
                input: None,
                capture: true,
            },
        );
        assert_eq!(ran.output.len(), MAX_CAPTURE);
        assert!(matches!(ran.exit, Exit::Code { code: 0, .. }));
        assert_eq!(run(sh(loud), Duration::from_secs(10)).output, "");
    }

    #[test]
    fn a_call_without_paths_has_no_double_dash() {
        let cmd = cli(Path::new("/c"), Path::new("/h"), &["--version"], &[]).expect("ok");
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(args, ["--version"]);
    }

    #[test]
    fn a_relative_path_is_refused_before_anything_runs() {
        let err = cli(
            Path::new("/c"),
            Path::new("/h"),
            &["eject"],
            &[Path::new("mnt")],
        )
        .expect_err("relative");
        assert!(err.contains("mnt"), "{err}");
    }

    // only-on: macos, linux: the Windows CLI child gets LOCALAPPDATA; the twin follows
    #[cfg(windows)]
    #[test]
    fn the_builder_puts_double_dash_before_the_paths_and_fixes_the_environment() {
        use std::ffi::OsString;
        let cmd = cli(
            Path::new(r"C:\app\chonkfs.exe"),
            Path::new(r"C:\Users\u\AppData\Local"),
            &["mount"],
            &[Path::new(r"C:\i\-x.chonk"), Path::new(r"X:\")],
        )
        .expect("absolute");
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(args, ["mount", "--", r"C:\i\-x.chonk", r"X:\"]);
        assert_eq!(cmd.get_program(), r"C:\app\chonkfs.exe");
        let envs: Vec<(OsString, Option<OsString>)> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
            .collect();
        assert!(envs.contains(&(PREFLIGHT_TIMEOUT_VAR.into(), None)));
        assert!(envs.contains(&(
            "LOCALAPPDATA".into(),
            Some(r"C:\Users\u\AppData\Local".into())
        )));
        assert_eq!(envs.len(), 2, "nothing else is set or removed");
    }

    // only-on: macos, linux: the test drives `/bin/sh` and Unix paths, and the Unix environment the CLI is given
    #[cfg(unix)]
    #[test]
    fn open_passes_its_target_alone() {
        let cmd = open(Path::new("/h"), OsStr::new("/Volumes/a")).expect("allowed");
        assert_eq!(cmd.get_program(), platform::OPEN);
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(args, ["/Volumes/a"]);
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == PREFLIGHT_TIMEOUT_VAR && v.is_none())
        );
    }

    // only-on: macos, linux: the test drives `/bin/sh` and Unix paths, and the Unix environment the CLI is given
    #[cfg(unix)]
    #[test]
    fn exit_codes_signals_and_the_lines_said_are_reported() {
        let r = run(
            sh("echo first >&2; echo; echo 'chonkfs: last' >&2; exit 2"),
            Duration::from_secs(5),
        );
        assert!(r.abandoned.is_none());
        assert_eq!(
            r.exit,
            Exit::Code {
                code: 2,
                said: Said {
                    first: Some("first".into()),
                    last: Some("chonkfs: last".into()),
                },
            }
        );
        let r = run(sh("kill -ABRT $$"), Duration::from_secs(5));
        assert!(
            matches!(r.exit, Exit::Signal { signal: 6, .. }),
            "{:?}",
            r.exit
        );
    }

    /// The line of a last step that went half way, as the real CLI says it
    /// (its tests/outcomes.txt), with paths of 200 characters: what is kept
    /// of it still names the file to keep and what opens it.
    #[test]
    fn what_is_kept_of_a_long_line_names_the_file_to_keep_and_what_opens_it() {
        let dir = format!("/{}", "d".repeat(191));
        assert_eq!(format!("{dir}/v.chonk").len(), 200);
        let said = crate::model::said::outcome("half-way", &dir);
        let line = format!("chonkfs: {}\n", said.err);
        assert!(line.len() > MAX_LINE_CHARS);
        let kept = Arc::new(Mutex::new(Said::default()));
        let (tx, _eof) = mpsc::channel();
        read_lines(line.as_bytes(), Some((Arc::clone(&kept), tx)));
        let last = kept.lock().expect("lock").last.clone().expect("a line");
        assert_eq!(last.chars().count(), MAX_LINE_CHARS);
        let start = format!(
            "chonkfs: keep {dir}/v.chonk.converting, which opens with the key file \
             {dir}/keys/v.key and the recovery code just shown: "
        );
        assert!(last.starts_with(&start), "{last}");
    }

    #[test]
    fn a_program_that_cannot_start_is_a_spawn_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let r = run(
            Command::new(dir.path().join("nonexistent").join("chonkfs")),
            Duration::from_secs(1),
        );
        assert!(matches!(r.exit, Exit::SpawnFailed(_)), "{:?}", r.exit);
    }

    // only-on: macos, linux: the test drives `/bin/sh` and Unix paths, and the Unix environment the CLI is given
    #[cfg(unix)]
    #[test]
    fn a_long_line_is_cut_and_a_flood_of_output_doesnt_block_the_child() {
        let r = run(
            sh(
                "head -c 300000 /dev/zero | tr '\\0' x; head -c 300000 /dev/zero | tr '\\0' y >&2; exit 0",
            ),
            Duration::from_secs(10),
        );
        let said = r.exit.said().expect("ended").clone();
        let last = said.last.expect("a line");
        assert_eq!(last.chars().count(), MAX_LINE_CHARS);
        assert!(last.chars().all(|c| c == 'y'));
    }

    // only-on: macos, linux: the test drives `/bin/sh` and Unix paths, and the Unix environment the CLI is given
    #[cfg(unix)]
    #[test]
    fn a_child_still_running_at_the_bound_is_abandoned_and_reaped_once_it_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let flag = dir.path().join("flag");
        std::fs::write(&flag, b"").expect("flag");
        let script = format!(
            "while [ -e '{}' ]; do sleep 0.05; done; exit 0",
            flag.display()
        );
        let started = Instant::now();
        let r = run(sh(&script), Duration::from_millis(200));
        assert_eq!(r.exit, Exit::NoAnswer);
        assert!(started.elapsed() < Duration::from_secs(3));
        let mut abandoned: Vec<Child> = r.abandoned.into_iter().collect();
        assert_eq!(abandoned.len(), 1);
        let pid = abandoned[0].id();
        reap(&mut abandoned);
        assert_eq!(abandoned.len(), 1, "still running: kept");
        std::fs::remove_file(&flag).expect("release");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !abandoned.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            reap(&mut abandoned);
        }
        assert!(abandoned.is_empty(), "reaped after its flag went");
        // Reaped, not a zombie: the pid no longer names our child.
        let mut probe = Command::new("/bin/sh");
        probe.arg("-c").arg(format!("kill -0 {pid} 2>/dev/null"));
        let alive = probe.status().expect("probe").success();
        assert!(!alive, "pid {pid} is gone");
    }
}
