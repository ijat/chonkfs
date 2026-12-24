//! A running `chonkfs encrypt` or `decrypt` (machine mode).
//!
//! Unlike every other child it has no time bound: copying a volume takes as
//! long as it takes. Its standard output is read line by line on a thread of
//! its own, which also waits for it to end, so the controller never does. Its
//! standard input stays open for as long as the conversion is wanted: `go`
//! is written there once the recovery code is safe, and closing it cancels
//! (before the new volume is swapped in; after that the CLI finishes). A
//! dropped [`Conversion`] closes it, as does the App ending, so quitting
//! cancels.
//!
//! The lines: `key-file` (it made the key file, which stays), `recovery-code
//! CODE` (when one is made), `ready`, `progress DONE TOTAL`, and at the end
//! `done` (the image is the new volume) or `unchanged` (the CLI looked: the
//! image is the volume as it was, and nothing is left of a new one). A
//! conversion that ends with neither says nothing of the image, whatever it
//! wrote on standard error ([`crate::model::After`]), unless it refused with
//! `already-encrypted`.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::{ChildStdin, Command, Stdio};
use std::thread;
use std::time::Duration;

use chonkfs_registry::convert::{ALREADY_ENCRYPTED_LINE, KEY_FILE_LINE, UNCHANGED_LINE};

use super::child::{self, Exit, Stderr};
use super::jobs;
use crate::model::{ConvertKind, EncryptKey, Secret, Way};

/// How often a child that closed its stdout is asked whether it has ended.
const POLL_EVERY: Duration = Duration::from_millis(50);

/// What the controller asked to convert to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    /// `chonkfs encrypt`.
    Encrypt {
        /// The volume's key file.
        key: EncryptKey,
        /// Make a recovery code.
        recovery_code: bool,
        /// Remember where the key file is once it worked (D17).
        keep_key_file: bool,
        /// Keep a key on this computer too.
        save_key: bool,
    },
    /// `chonkfs decrypt`, opening the volume with this.
    Decrypt {
        /// The way in.
        way: Way,
    },
}

impl Request {
    /// Which way it goes.
    pub(crate) fn kind(&self) -> ConvertKind {
        match self {
            Self::Encrypt { .. } => ConvertKind::Encrypt,
            Self::Decrypt { .. } => ConvertKind::Decrypt,
        }
    }

    /// The key file path it names, if any.
    pub(crate) fn key_path(&self) -> Option<&PathBuf> {
        match self {
            Self::Encrypt {
                key: EncryptKey::New(p) | EncryptKey::Existing(p),
                ..
            }
            | Self::Decrypt {
                way: Way::KeyFile(p),
            } => Some(p),
            Self::Decrypt { .. } => None,
        }
    }

    /// The command's arguments before the image, and the line its standard
    /// input starts with. `window` is for a prompt for the saved key.
    pub(crate) fn args(&self, window: Option<u64>) -> (Vec<OsString>, Option<Secret>) {
        match self {
            Self::Encrypt {
                key,
                recovery_code,
                save_key,
                ..
            } => {
                let (flag, path) = match key {
                    EncryptKey::New(p) => ("--new-key-file", p),
                    EncryptKey::Existing(p) => ("--use-key-file", p),
                };
                let mut args: Vec<OsString> = vec!["encrypt".into(), flag.into(), path.into()];
                if !recovery_code {
                    args.push("--no-recovery-code".into());
                }
                if *save_key {
                    args.push("--save-key".into());
                }
                args.push("--machine".into());
                (args, None)
            }
            Self::Decrypt { way } => {
                let (way, input) = jobs::way_args(way, window);
                let mut args: Vec<OsString> = vec!["decrypt".into()];
                args.extend(way);
                args.push("--machine".into());
                (args, input)
            }
        }
    }
}

/// What a running conversion reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event {
    /// The key file was made; it stays however this ends.
    KeyFile,
    /// The recovery code, to be saved by the user.
    Code(Secret),
    /// It waits for `go`.
    Ready,
    /// How far the copy and its check are.
    Progress {
        /// Done so far.
        done: u64,
        /// The whole.
        total: u64,
    },
    /// The new volume is in place.
    Done,
    /// The CLI looked: the volume is as it was, and nothing is left of a new
    /// one. Proof only together with an exit by itself.
    Unchanged,
    /// The CLI refused: the volume is encrypted already.
    AlreadyEncrypted,
    /// The child ended; nothing follows.
    Ended(Exit),
}

/// What the controller holds of a running conversion.
#[derive(Debug)]
pub(crate) struct Conversion {
    /// What was asked.
    pub request: Request,
    /// The child's standard input; dropping it cancels.
    stdin: Option<ChildStdin>,
    /// Cancel was asked.
    pub cancelled: bool,
    /// `go` was sent. Before it the CLI makes nothing but the key file.
    pub started: bool,
    /// The `done` line came.
    pub done: bool,
    /// The `unchanged` line came.
    pub unchanged: bool,
    /// The `already-encrypted` line came.
    pub already: bool,
    /// The `key-file` line came.
    pub key_file: bool,
    /// What the try before this one left of the volume isn't known.
    pub unresolved: bool,
}

impl Conversion {
    /// Remembers what a line says for good.
    pub(crate) fn note(&mut self, event: &Event) {
        match event {
            Event::KeyFile => self.key_file = true,
            Event::Done => self.done = true,
            Event::Unchanged => self.unchanged = true,
            Event::AlreadyEncrypted => self.already = true,
            _ => {}
        }
    }

    /// The key file it made, by its own word.
    pub(crate) fn made_key(&self) -> Option<PathBuf> {
        match &self.request {
            Request::Encrypt {
                key: EncryptKey::New(path),
                ..
            } if self.key_file => Some(path.clone()),
            _ => None,
        }
    }

    /// Says `go`: the user has the recovery code, or there is none.
    pub(crate) fn go(&mut self) {
        self.started = true;
        if let Some(stdin) = &mut self.stdin
            && let Err(e) = writeln!(stdin, "go")
        {
            // It ended; its exit says why.
            tracing::debug!(error = %e, "a conversion didn't take go");
        }
    }

    /// Closes its standard input, which cancels it before the swap.
    pub(crate) fn cancel(&mut self) {
        self.cancelled = true;
        self.close();
    }

    /// `stop` says it first: it reaches the CLI even if another child of the
    /// App happens to hold the pipe open.
    fn close(&mut self) {
        if let Some(mut stdin) = self.stdin.take()
            && let Err(e) = writeln!(stdin, "stop")
        {
            tracing::debug!(error = %e, "a conversion had ended already");
        }
    }
}

impl Drop for Conversion {
    fn drop(&mut self) {
        self.close();
    }
}

/// Starts `cmd`, writes `input` to it as a first line and reports what it says
/// to `report`, on a thread of its own, ending with [`Event::Ended`].
///
/// # Errors
/// The words for the row when it can't be started.
pub(crate) fn start(
    request: Request,
    mut cmd: Command,
    input: Option<Secret>,
    report: impl Fn(Event) + Send + 'static,
) -> Result<Conversion, String> {
    cmd.stdin(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("can't run chonkfs: {e}"))?;
    let mut stdin = child.stdin.take();
    if let (Some(secret), Some(pipe)) = (input, stdin.as_mut())
        && let Err(e) = writeln!(pipe, "{}", secret.expose())
    {
        tracing::debug!(error = %e, "a conversion didn't take its input");
    }
    let stdout = child.stdout.take();
    let said = Stderr::watch(child.stderr.take());
    thread::Builder::new()
        .name("chonkfs-app-convert".into())
        .spawn(move || {
            if let Some(out) = stdout {
                child::each_line(out, |line| {
                    if let Some(event) = parse(line) {
                        report(event);
                    }
                });
            }
            // No bound: it is working for as long as it runs. Never a
            // blocking wait, as for any child.
            let exit = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break child::exit_of(status, said.finish()),
                    Ok(None) => thread::sleep(POLL_EVERY),
                    Err(e) => {
                        tracing::warn!(error = %e, "can't watch a conversion");
                        break Exit::NoAnswer;
                    }
                }
            };
            report(Event::Ended(exit));
        })
        .map_err(|e| format!("can't start a worker: {e}"))?;
    Ok(Conversion {
        request,
        stdin,
        cancelled: false,
        started: false,
        done: false,
        unchanged: false,
        already: false,
        key_file: false,
        unresolved: false,
    })
}

/// One line of machine mode; `None` for anything else.
fn parse(line: &[u8]) -> Option<Event> {
    let line = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
    match line.split_once(' ') {
        Some(("recovery-code", code)) if !code.is_empty() => Some(Event::Code(Secret::new(code))),
        Some(("progress", figures)) => {
            let (done, total) = figures.split_once(' ')?;
            Some(Event::Progress {
                done: done.parse().ok()?,
                total: total.parse().ok()?,
            })
        }
        None if line == "ready" => Some(Event::Ready),
        None if line == "done" => Some(Event::Done),
        None if line == UNCHANGED_LINE => Some(Event::Unchanged),
        None if line == ALREADY_ENCRYPTED_LINE => Some(Event::AlreadyEncrypted),
        None if line == KEY_FILE_LINE => Some(Event::KeyFile),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_machine_lines_are_read_and_anything_else_is_ignored() {
        let code = "recovery-code ABCD-EFGH";
        assert_eq!(
            parse(code.as_bytes()),
            Some(Event::Code(Secret::new("ABCD-EFGH")))
        );
        assert_eq!(parse(b"ready"), Some(Event::Ready));
        assert_eq!(parse(b"ready\r"), Some(Event::Ready));
        assert_eq!(
            parse(b"progress 3 10"),
            Some(Event::Progress { done: 3, total: 10 })
        );
        assert_eq!(parse(b"done"), Some(Event::Done));
        assert_eq!(parse(b"unchanged"), Some(Event::Unchanged));
        assert_eq!(parse(b"already-encrypted"), Some(Event::AlreadyEncrypted));
        assert_eq!(parse(b"key-file"), Some(Event::KeyFile));
        for other in [
            "",
            "unchanged ",
            "key-file /k/new.key",
            "v.chonk is unchanged",
            "recovery-code ",
            "progress 3",
            "progress a b",
            "done now",
            "note: something",
        ] {
            assert_eq!(parse(other.as_bytes()), None, "{other:?}");
        }
        assert!(!format!("{:?}", parse(code.as_bytes())).contains("ABCD"));
    }

    #[test]
    fn the_commands_are_the_clis_and_a_code_is_not_among_their_arguments() {
        let encrypt = Request::Encrypt {
            key: EncryptKey::New("/k/new.key".into()),
            recovery_code: true,
            keep_key_file: true,
            save_key: false,
        };
        assert_eq!(
            encrypt.args(None).0,
            ["encrypt", "--new-key-file", "/k/new.key", "--machine"]
        );
        let again = Request::Encrypt {
            key: EncryptKey::Existing("/k/old.key".into()),
            recovery_code: false,
            keep_key_file: false,
            save_key: true,
        };
        assert_eq!(
            again.args(None).0,
            [
                "encrypt",
                "--use-key-file",
                "/k/old.key",
                "--no-recovery-code",
                "--save-key",
                "--machine"
            ]
        );
        let decrypt = Request::Decrypt {
            way: Way::RecoveryCode(Secret::new("AAAA")),
        };
        let (args, input) = decrypt.args(None);
        assert_eq!(args, ["decrypt", "--recovery-code", "--machine"]);
        assert_eq!(input, Some(Secret::new("AAAA")));
        assert!(!format!("{decrypt:?}").contains("AAAA"));
    }
}
