//! How a command gets the key of an encrypted image, and hands it to the
//! processes it starts.
//!
//! A command never opens the image to find out whether it needs a key: the
//! preflight child reads the header copies ([`preflight::read_headers`]) and
//! this process picks one and checks the key on those bytes. The key is tried
//! before any other child starts, so a missing or wrong one has its own exit
//! code (`chonkfs_registry::EXIT_KEY_NEEDED` and the codes after it) and never
//! reads as a damaged image. Every later child and open checks it again.
//!
//! A child gets the key on its standard input, as one framed message through a
//! pipe that is closed after it: never in arguments, environment, logs or a
//! file.

use std::io::{self, BufRead, IsTerminal, Read};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_crypt::{CryptError, KeyFile, RecoveryCode, SlotKind, Unlock, Unlocked};
use chonkfs_format::HeaderSlot;
use chonkfs_registry::{
    EXIT_KEY_CANCELLED, EXIT_KEY_FILE, EXIT_KEY_NEEDED, EXIT_SAVED_KEY, EXIT_WRONG_KEY,
};
use chonkfs_store::{PublicHeader, StoreError};

use crate::platform;
use crate::preflight::{self, Headers};
use crate::saved::{Saved, SavedError};

/// The flag that tells a child its key is on standard input.
const STDIN_FLAG: &str = "--unlock-stdin";
/// How a framed key starts.
const MAGIC: [u8; 4] = *b"CKU1";
/// The magic, the slot kind and the secret's length.
const FRAME_HEADER: usize = MAGIC.len() + 2 + 1;
/// Longest secret a frame carries.
const MAX_SECRET: usize = 64;
/// Longest line read as a recovery code: far more than a code with spaces.
const MAX_CODE_LINE: u64 = 4096;

/// The options of every command that opens an image.
#[derive(Debug, Clone, Default, clap::Args)]
pub(crate) struct UnlockArgs {
    /// Open an encrypted image with this key file
    #[arg(long, value_name = "PATH", conflicts_with = "recovery_code")]
    pub key_file: Option<PathBuf>,
    /// Open an encrypted image with its recovery code, typed at a hidden
    /// prompt (or read as one line of standard input when that is no terminal)
    #[arg(long)]
    pub recovery_code: bool,
    /// Open an encrypted image with the key saved on this computer, which asks
    /// you first. Without any key option it is used too, when there is one
    #[arg(long, conflicts_with_all = ["key_file", "recovery_code"])]
    pub saved_key: bool,
    /// The key is on standard input, from the chonkfs that started this one
    #[arg(long, hide = true, conflicts_with_all = ["key_file", "recovery_code", "saved_key"])]
    pub unlock_stdin: bool,
    /// Internal: the handle of the application window a prompt for a saved key
    /// belongs to (Windows)
    #[arg(long, hide = true, value_name = "HANDLE")]
    pub prompt_window: Option<u64>,
}

impl UnlockArgs {
    fn gave_a_key(&self) -> bool {
        self.key_file.is_some() || self.recovery_code || self.saved_key || self.unlock_stdin
    }
}

/// A failure to get a key, with the exit code that names it.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct UnlockError {
    pub(crate) code: u8,
    message: String,
}

fn failure(code: u8, message: String) -> anyhow::Error {
    UnlockError { code, message }.into()
}

/// The key saved on this computer couldn't be used.
fn saved_failed(image: &Path, error: SavedError) -> anyhow::Error {
    if let SavedError::Header(e) = error {
        // As with a key file: another key would not help.
        return anyhow!(e).context(format!("can't open {}", image.display()));
    }
    failure(
        error.code(),
        format!(
            "can't use the key saved on this computer for {}: {error}. Open it with \
             --key-file PATH or --recovery-code",
            image.display()
        ),
    )
}

/// A command needs a key for `image` and was given none.
pub(crate) fn key_needed(image: &Path) -> anyhow::Error {
    failure(
        EXIT_KEY_NEEDED,
        format!(
            "{} is encrypted: give --key-file PATH or --recovery-code",
            image.display()
        ),
    )
}

/// What a command learns about an image before it opens it.
pub(crate) enum Look {
    /// The header couldn't be read or isn't one, and no key was given: the
    /// command goes on and reports that as it always did.
    Unreadable(String),
    /// Not encrypted.
    Plain,
    /// Encrypted, and no key was given. Nothing in the header is proven.
    Locked(Box<PublicHeader>),
    /// Encrypted, and the key opens it.
    Open {
        way: Unlock,
        header: Box<PublicHeader>,
        unlocked: Unlocked,
    },
}

/// Looks at the header of `image` without opening it in this process, and
/// tries the key `args` give. A key for an image that is not encrypted, or
/// whose header can't be read, is refused.
pub(crate) fn look(args: &UnlockArgs, image: &Path) -> Result<Look> {
    match preflight::read_headers(image)? {
        Headers::Copies(copies) => look_at(args, image, &copies),
        Headers::Refused(line) if args.gave_a_key() => Err(anyhow!(line)),
        Headers::Refused(line) => Ok(Look::Unreadable(line)),
    }
}

/// [`look`] on header copies that were read already.
pub(crate) fn look_at(
    args: &UnlockArgs,
    image: &Path,
    copies: &[(HeaderSlot, Vec<u8>)],
) -> Result<Look> {
    let unreadable = |why: String| {
        if args.gave_a_key() {
            Err(anyhow!(why))
        } else {
            Ok(Look::Unreadable(why))
        }
    };
    let header = match PublicHeader::from_copies(copies) {
        Ok(header) => Box::new(header),
        Err(e) => return unreadable(format!("can't open {}: {e}", image.display())),
    };
    if !header.is_encrypted() {
        if args.gave_a_key() {
            bail!(
                "a key was given, but {} is not encrypted: if it should be, \
                 this is not the file you think it is",
                image.display()
            );
        }
        return Ok(Look::Plain);
    }
    if !args.gave_a_key() {
        return Ok(Look::Locked(header));
    }
    if args.saved_key {
        let (way, unlocked) = Saved::open(args.prompt_window)
            .unlock(image, &header, true)
            .map_err(|e| saved_failed(image, e))?
            .ok_or_else(|| {
                failure(
                    EXIT_SAVED_KEY,
                    format!(
                        "no key is saved on this computer for {}: give --key-file PATH or \
                         --recovery-code",
                        image.display()
                    ),
                )
            })?;
        return Ok(Look::Open {
            way,
            header,
            unlocked,
        });
    }
    let way = obtain(args)?;
    let unlocked = header.try_unlock(&way).map_err(|e| match e {
        StoreError::Crypt(CryptError::CannotUnlock) => failure(
            EXIT_WRONG_KEY,
            format!(
                "this {} doesn't open {}",
                way_name(way.kind()),
                image.display()
            ),
        ),
        e => anyhow!(e).context(format!("can't open {}", image.display())),
    })?;
    Ok(Look::Open {
        way,
        header,
        unlocked,
    })
}

/// The key a command that was given none opens `image` with: the one saved on
/// this computer, after its owner allowed it. Without one, the command needs a
/// key.
pub(crate) fn from_saved(args: &UnlockArgs, image: &Path, header: &PublicHeader) -> Result<Unlock> {
    let found = Saved::open(args.prompt_window)
        .unlock(image, header, false)
        .map_err(|e| saved_failed(image, e))?;
    found.map(|(way, _)| way).ok_or_else(|| key_needed(image))
}

/// The key a command opens `image` with: `None` for an image that is not
/// encrypted (or whose header can't be read, which the command reports).
pub(crate) fn require(args: &UnlockArgs, image: &Path) -> Result<Option<Unlock>> {
    match look(args, image)? {
        Look::Unreadable(_) | Look::Plain => Ok(None),
        Look::Locked(header) => from_saved(args, image, &header).map(Some),
        Look::Open { way, .. } => Ok(Some(way)),
    }
}

/// What a slot of `kind` is called.
pub(crate) fn way_name(kind: SlotKind) -> &'static str {
    match kind {
        SlotKind::KEY_FILE => "key file",
        SlotKind::RECOVERY_CODE => "recovery code",
        SlotKind::PASSWORD => "password",
        SlotKind::SAVED => "saved key",
        _ => "unknown kind of key",
    }
}

/// Reads the key file at `path`; a failure has the key file's exit code.
pub(crate) fn read_key_file(path: &Path) -> Result<KeyFile> {
    KeyFile::read(path).map_err(|e| match e {
        CryptError::KeyFileIo { source, .. } => failure(
            EXIT_KEY_FILE,
            format!("can't read the key file {}: {source}", path.display()),
        ),
        CryptError::NotAKeyFile => failure(
            EXIT_KEY_FILE,
            format!("{} is not a chonkfs key file", path.display()),
        ),
        e => e.into(),
    })
}

/// The key the options name: read from the key file, or asked for.
fn obtain(args: &UnlockArgs) -> Result<Unlock> {
    if let Some(path) = &args.key_file {
        return Ok(Unlock::KeyFile(read_key_file(path)?));
    }
    if !args.recovery_code {
        return from_stdin(args)?.context("no key was given");
    }
    let line = read_code_line().context("can't read the recovery code")?;
    if line.iter().all(u8::is_ascii_whitespace) {
        return Err(failure(
            EXIT_KEY_CANCELLED,
            "no recovery code was entered".to_owned(),
        ));
    }
    RecoveryCode::parse(&line)
        .map(Unlock::RecoveryCode)
        .map_err(|e| match e {
            CryptError::CodeMistyped => failure(
                EXIT_WRONG_KEY,
                "the recovery code is mistyped: check each character".to_owned(),
            ),
            e => e.into(),
        })
}

/// One line of standard input, typed at a prompt that doesn't echo it when
/// that is a terminal.
fn read_code_line() -> io::Result<Wiped> {
    let hidden = if io::stdin().is_terminal() {
        let hidden = platform::hide_input()?;
        eprint!("recovery code: ");
        Some(hidden)
    } else {
        None
    };
    // Room for the whole line, so that no copy is left behind by growing.
    let mut line = Wiped(Vec::with_capacity(MAX_CODE_LINE as usize + 1));
    let read = io::stdin()
        .lock()
        .take(MAX_CODE_LINE)
        .read_until(b'\n', &mut line.0);
    if hidden.is_some() {
        drop(hidden);
        eprintln!();
    }
    read.map(|_| line)
}

/// Bytes that hold a secret, zeroed when dropped.
pub(crate) struct Wiped(pub(crate) Vec<u8>);

impl Deref for Wiped {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Wiped {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

/// `way` as the message a child reads from standard input.
fn frame(way: &Unlock) -> Wiped {
    let secret = way.expose_secret();
    let mut bytes = Vec::with_capacity(FRAME_HEADER + secret.len());
    bytes.extend_from_slice(&MAGIC);
    bytes.extend_from_slice(&way.kind().0.to_le_bytes());
    // Every kind's secret is shorter than a byte can count.
    bytes.push(secret.len() as u8);
    bytes.extend_from_slice(secret);
    Wiped(bytes)
}

/// Reads one [`frame`].
fn unframe(input: &mut impl Read) -> Result<Unlock> {
    const BAD: &str = "no key arrived on standard input";
    let mut header = [0; FRAME_HEADER];
    input.read_exact(&mut header).context(BAD)?;
    let len = usize::from(header[FRAME_HEADER - 1]);
    if header[..MAGIC.len()] != MAGIC || len > MAX_SECRET {
        bail!(BAD);
    }
    let kind = SlotKind(u16::from_le_bytes([header[4], header[5]]));
    let mut secret = Wiped(vec![0; len]);
    input.read_exact(&mut secret.0).context(BAD)?;
    Unlock::from_secret(kind, &secret).context(BAD)
}

/// The key a parent handed this process, if it said it would.
pub(crate) fn from_stdin(args: &UnlockArgs) -> Result<Option<Unlock>> {
    args.unlock_stdin
        .then(|| unframe(&mut io::stdin().lock()))
        .transpose()
}

/// Prepares `cmd` to hand `way` to the child: adds the flag (so call this
/// before any `--`) and returns what to write to the child's standard input.
/// Without a key, nothing changes and the child's standard input stays closed.
pub(crate) fn pass(cmd: &mut Command, way: Option<&Unlock>) -> Option<Wiped> {
    way.map(|way| {
        cmd.arg(STDIN_FLAG);
        frame(way)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use chonkfs_registry::CLI_UNLOCK_INFO_LONGEST;

    use super::*;

    fn ways() -> [Unlock; 2] {
        [
            Unlock::KeyFile(KeyFile::generate().unwrap()),
            Unlock::RecoveryCode(RecoveryCode::generate().unwrap()),
        ]
    }

    #[test]
    fn a_framed_key_reads_back() {
        for way in ways() {
            let bytes = frame(&way);
            let back = unframe(&mut &bytes[..]).unwrap();
            assert_eq!(back.kind(), way.kind());
            assert_eq!(back.expose_secret(), way.expose_secret());
        }
    }

    #[test]
    fn a_cut_or_foreign_message_is_no_key() {
        let [way, _] = ways();
        let bytes = frame(&way);
        for cut in [0, 3, FRAME_HEADER, bytes.len() - 1] {
            assert!(unframe(&mut &bytes[..cut]).is_err(), "{cut}");
        }
        let mut other = bytes.to_vec();
        other[0] ^= 1;
        assert!(unframe(&mut &other[..]).is_err());
    }

    #[test]
    fn the_flag_goes_with_a_key_and_the_key_is_not_an_argument() {
        let mut bare = Command::new("x");
        assert!(pass(&mut bare, None).is_none());
        assert_eq!(bare.get_args().count(), 0);
        let [way, _] = ways();
        let mut cmd = Command::new("x");
        assert!(pass(&mut cmd, Some(&way)).is_some());
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), [STDIN_FLAG]);
        assert_eq!(cmd.get_envs().count(), 0);
    }

    #[test]
    fn the_longest_header_read_fits_the_bound_the_app_waits_for() {
        let longest = preflight::longest_wait(preflight::HEADER_DEADLINE);
        assert!(
            longest <= CLI_UNLOCK_INFO_LONGEST,
            "{longest:?} is more than CLI_UNLOCK_INFO_LONGEST {CLI_UNLOCK_INFO_LONGEST:?}"
        );
    }
}
