//! The recovery code: 18 random bytes and a 2-byte checksum, written as 8
//! groups of 4 Crockford base32 characters.
//!
//! The checksum is CRC-16 (polynomial `0x1021`, start `0xFFFF`, most
//! significant bit first) of the 18 bytes, big-endian. It runs over the bits in
//! the order the characters carry them, so it catches every mistake confined to
//! 16 neighbouring bits: any one wrong character and any two swapped
//! neighbours.

use std::fmt;

use lunecrypto::{Secret, SecretVec};

use crate::error::{CryptError, Result};
use crate::keys::os_random;

const SECRET_LEN: usize = 18;
const CHECK_LEN: usize = 2;
const CODE_BYTES: usize = SECRET_LEN + CHECK_LEN;
const CHARS: usize = CODE_BYTES * 8 / 5;
const GROUP: usize = 4;
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// The secret of a recovery code.
pub struct RecoveryCode(Secret<SECRET_LEN>);

impl RecoveryCode {
    /// A new code from the operating system.
    pub fn generate() -> Result<Self> {
        let mut secret = Secret::from_bytes([0; SECRET_LEN]);
        os_random(secret.expose_secret_mut())?;
        Ok(Self(secret))
    }

    /// Reads a typed code. Letter case, spaces, dashes and a line ending don't
    /// matter; `O` reads as 0, `I` and `L` as 1. A code that isn't exactly one
    /// chonkfs wrote is [`CryptError::CodeMistyped`].
    pub fn parse(text: &[u8]) -> Result<Self> {
        let mut bytes = SecretVec::zeroed(CODE_BYTES);
        let out = bytes.expose_secret_mut();
        let mut chars = 0;
        for &typed in text {
            if matches!(typed, b' ' | b'-' | b'\r' | b'\n') {
                continue;
            }
            let c = match typed.to_ascii_uppercase() {
                b'O' => b'0',
                b'I' | b'L' => b'1',
                c => c,
            };
            let value = ALPHABET
                .iter()
                .position(|&a| a == c)
                .ok_or(CryptError::CodeMistyped)?;
            if chars == CHARS {
                return Err(CryptError::CodeMistyped);
            }
            for bit in 0..5 {
                let at = chars * 5 + bit;
                if value & (0x10 >> bit) != 0 {
                    out[at / 8] |= 0x80 >> (at % 8);
                }
            }
            chars += 1;
        }
        if chars != CHARS {
            return Err(CryptError::CodeMistyped);
        }
        let mut check = [0; CHECK_LEN];
        check.copy_from_slice(&out[SECRET_LEN..]);
        if Secret::from_bytes(check) != checksum(&out[..SECRET_LEN]) {
            return Err(CryptError::CodeMistyped);
        }
        Self::from_secret(&out[..SECRET_LEN])
    }

    /// The code as shown to its owner: `XXXX-XXXX-...`, in ASCII.
    pub fn to_text(&self) -> SecretVec {
        let mut bytes = SecretVec::zeroed(CODE_BYTES);
        let all = bytes.expose_secret_mut();
        all[..SECRET_LEN].copy_from_slice(self.0.expose_secret());
        let check = checksum(&all[..SECRET_LEN]);
        all[SECRET_LEN..].copy_from_slice(check.expose_secret());

        let mut text = SecretVec::zeroed(CHARS + CHARS / GROUP - 1);
        let out = text.expose_secret_mut();
        out.fill(b'-');
        for n in 0..CHARS {
            let value = (0..5).fold(0, |value, bit| {
                let at = n * 5 + bit;
                value << 1 | usize::from(all[at / 8] >> (7 - at % 8) & 1)
            });
            out[n + n / GROUP] = ALPHABET[value];
        }
        text
    }

    pub(crate) fn from_secret(secret: &[u8]) -> Result<Self> {
        Secret::try_from_slice(secret)
            .map(Self)
            .map_err(|_| CryptError::BadSecret)
    }

    pub(crate) fn expose_secret(&self) -> &[u8; SECRET_LEN] {
        self.0.expose_secret()
    }
}

/// Equality in constant time.
impl PartialEq for RecoveryCode {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for RecoveryCode {}

impl fmt::Debug for RecoveryCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryCode([redacted])")
    }
}

fn checksum(bytes: &[u8]) -> Secret<CHECK_LEN> {
    let crc = bytes.iter().fold(0xFFFF_u16, |crc, &byte| {
        (0..8).fold(crc ^ u16::from(byte) << 8, |crc, _| {
            if crc & 0x8000 == 0 {
                crc << 1
            } else {
                crc << 1 ^ 0x1021
            }
        })
    });
    Secret::from_bytes(crc.to_be_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The published check value of this CRC (CRC-16/IBM-3740).
    #[test]
    fn crc_of_the_standard_check_string() {
        assert_eq!(checksum(b"123456789").expose_secret(), &[0x29, 0xB1]);
    }
}
