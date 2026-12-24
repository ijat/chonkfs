//! The key file: one ASCII line `chonkfs-key-v1:<64 hex>:<8 hex>`.
//!
//! The first group is 32 random bytes; the second is the first 4 bytes of the
//! SHA-256 of everything before the second colon, so a damaged file is told
//! apart from the wrong one. Lower-case hexadecimal only, and one line ending
//! is allowed. Only files chonkfs made are accepted: a file a person chose
//! could be guessable.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use lunecrypto::{Secret, SecretVec, hash};

use crate::error::{CryptError, Result};
use crate::keys::os_random;

/// Longer files are refused unread.
pub const MAX_KEY_FILE_LEN: usize = 4096;

const SECRET_LEN: usize = 32;
const CHECK_LEN: usize = 4;
const PREFIX: &[u8] = b"chonkfs-key-v1:";
/// The prefix and the secret: what the checksum covers.
const BODY_LEN: usize = PREFIX.len() + 2 * SECRET_LEN;
/// The line without its ending.
const LINE_LEN: usize = BODY_LEN + 1 + 2 * CHECK_LEN;
const HEX: &[u8; 16] = b"0123456789abcdef";

/// How a new key file was made durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flush {
    /// Flushed to the medium.
    Full,
    /// The volume has no full flush: the system was asked to write it, and a
    /// power cut soon after may still lose it.
    Plain,
}

impl Flush {
    /// The weaker of the two.
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Full, Self::Full) => Self::Full,
            _ => Self::Plain,
        }
    }
}

/// The secret of a key file.
pub struct KeyFile(Secret<SECRET_LEN>);

impl KeyFile {
    /// A new secret from the operating system.
    pub fn generate() -> Result<Self> {
        let mut secret = Secret::from_bytes([0; SECRET_LEN]);
        os_random(secret.expose_secret_mut())?;
        Ok(Self(secret))
    }

    /// Reads the content of a key file.
    pub fn parse(content: &[u8]) -> Result<Self> {
        if content.len() > MAX_KEY_FILE_LEN {
            return Err(CryptError::NotAKeyFile);
        }
        let line = content
            .strip_suffix(b"\r\n")
            .or_else(|| content.strip_suffix(b"\n"))
            .or_else(|| content.strip_suffix(b"\r"))
            .unwrap_or(content);
        if line.len() != LINE_LEN || !line.starts_with(PREFIX) || line[BODY_LEN] != b':' {
            return Err(CryptError::NotAKeyFile);
        }
        let mut secret = Secret::from_bytes([0; SECRET_LEN]);
        unhex(&line[PREFIX.len()..BODY_LEN], secret.expose_secret_mut())?;
        let mut check = Secret::from_bytes([0; CHECK_LEN]);
        unhex(&line[BODY_LEN + 1..], check.expose_secret_mut())?;
        if check != checksum(&line[..BODY_LEN]) {
            return Err(CryptError::NotAKeyFile);
        }
        Ok(Self(secret))
    }

    /// Reads the key file at `path`.
    pub fn read(path: &Path) -> Result<Self> {
        let failed = |source| io_error("read", path, source);
        let mut file = File::open(path).map_err(failed)?;
        // One byte over the limit, so that a longer file is seen to be one. A
        // fixed buffer leaves no copies behind as a growing one would.
        let mut content = SecretVec::zeroed(MAX_KEY_FILE_LEN + 1);
        let mut len = 0;
        loop {
            match file.read(&mut content.expose_secret_mut()[len..]) {
                Ok(0) => break,
                Ok(n) => len += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(failed(e)),
            }
        }
        Self::parse(&content.expose_secret()[..len])
    }

    /// Writes this key to the new file `new_file` makes at `path`, and succeeds
    /// only once the file is durable and reads back as this key. A half-made
    /// one is removed; if it can't be, the error names it.
    ///
    /// `new_file` must fail if the path exists, and must make the file one
    /// that only its owner can read before it returns: a folder's access list
    /// can add readers to any new file, and keeping them out takes system
    /// calls this crate doesn't have.
    ///
    /// The answer says how durable: a volume without the full flush (some
    /// network shares) takes a plain flush instead, and the caller should tell
    /// its user.
    pub fn create(
        &self,
        path: &Path,
        new_file: impl FnOnce(&Path) -> io::Result<File>,
    ) -> Result<Flush> {
        let failed = |source| io_error("create", path, source);
        let mut file = new_file(path).map_err(failed)?;
        let folder = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let written = file
            .write_all(self.line().expose_secret())
            .and_then(|()| platform::flush(&file))
            .and_then(|flush| Ok(flush.and(platform::sync_folder(folder)?)))
            .map_err(failed)
            .and_then(|flush| {
                if Self::read(path)? == *self {
                    Ok(flush)
                } else {
                    Err(failed(io::Error::other("it does not read back as written")))
                }
            });
        drop(file);
        // This call made the file.
        written.map_err(|failed| match fs::remove_file(path) {
            Err(left) if left.kind() != io::ErrorKind::NotFound => CryptError::KeyFileLeft {
                path: path.to_owned(),
                left,
                source: Box::new(failed),
            },
            _ => failed,
        })
    }

    pub(crate) fn from_secret(secret: &[u8]) -> Result<Self> {
        Secret::try_from_slice(secret)
            .map(Self)
            .map_err(|_| CryptError::BadSecret)
    }

    pub(crate) fn expose_secret(&self) -> &[u8; SECRET_LEN] {
        self.0.expose_secret()
    }

    /// The file's content.
    fn line(&self) -> SecretVec {
        let mut line = SecretVec::zeroed(LINE_LEN + 1);
        let out = line.expose_secret_mut();
        out[..PREFIX.len()].copy_from_slice(PREFIX);
        hex(self.0.expose_secret(), &mut out[PREFIX.len()..BODY_LEN]);
        let check = checksum(&out[..BODY_LEN]);
        out[BODY_LEN] = b':';
        hex(check.expose_secret(), &mut out[BODY_LEN + 1..LINE_LEN]);
        out[LINE_LEN] = b'\n';
        line
    }
}

/// Equality in constant time.
impl PartialEq for KeyFile {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for KeyFile {}

impl fmt::Debug for KeyFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyFile([redacted])")
    }
}

fn checksum(body: &[u8]) -> Secret<CHECK_LEN> {
    let digest = hash::digest(body);
    let mut check = [0; CHECK_LEN];
    check.copy_from_slice(&digest[..CHECK_LEN]);
    Secret::from_bytes(check)
}

/// `out` is twice as long as `bytes`.
fn hex(bytes: &[u8], out: &mut [u8]) {
    for (byte, pair) in bytes.iter().zip(out.chunks_exact_mut(2)) {
        pair[0] = HEX[usize::from(byte >> 4)];
        pair[1] = HEX[usize::from(byte & 0xf)];
    }
}

/// `text` is twice as long as `out`.
fn unhex(text: &[u8], out: &mut [u8]) -> Result<()> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        _ => Err(CryptError::NotAKeyFile),
    };
    for (pair, byte) in text.chunks_exact(2).zip(out) {
        *byte = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Ok(())
}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> CryptError {
    CryptError::KeyFileIo {
        action,
        path: path.to_owned(),
        source,
    }
}

/// What differs per operating system in making a key file durable. `File::sync_all`
/// is the full flush everywhere (`F_FULLFSYNC` on macOS).
mod platform {
    use std::fs::File;
    use std::io;
    use std::path::Path;

    use super::Flush;

    /// The full flush, or a plain `fsync` where the volume says it has no
    /// full one. Any other failure is a failure.
    #[cfg(unix)]
    pub(super) fn flush(file: &File) -> io::Result<Flush> {
        match file.sync_all() {
            Ok(()) => Ok(Flush::Full),
            Err(e) if unsupported(&e) => {
                rustix::fs::fsync(file)?;
                Ok(Flush::Plain)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether `e` says the file system can't do what was asked at all.
    #[cfg(unix)]
    pub(super) fn unsupported(e: &io::Error) -> bool {
        use rustix::io::Errno;
        [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOTTY]
            .iter()
            .any(|n| e.raw_os_error() == Some(n.raw_os_error()))
    }

    /// Makes the file's name durable.
    #[cfg(unix)]
    pub(super) fn sync_folder(folder: &Path) -> io::Result<Flush> {
        flush(&File::open(folder)?)
    }

    /// `FlushFileBuffers`, which every Windows file system has.
    #[cfg(windows)]
    pub(super) fn flush(file: &File) -> io::Result<Flush> {
        file.sync_all().map(|()| Flush::Full)
    }

    /// Windows has no folder flush; NTFS journals the name.
    #[cfg(windows)]
    #[allow(clippy::unnecessary_wraps)] // the Unix side can fail
    pub(super) fn sync_folder(_folder: &Path) -> io::Result<Flush> {
        Ok(Flush::Full)
    }
}

// only-on: macos, linux: the error numbers of `fsync`
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use rustix::io::Errno;

    use super::*;

    #[test]
    fn only_not_supported_falls_back_to_a_plain_flush() {
        let e = |n: Errno| io::Error::from_raw_os_error(n.raw_os_error());
        for n in [Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOTTY] {
            assert!(platform::unsupported(&e(n)), "{n}");
        }
        for n in [Errno::IO, Errno::NOSPC, Errno::ROFS, Errno::PERM] {
            assert!(!platform::unsupported(&e(n)), "{n}");
        }
    }
}
