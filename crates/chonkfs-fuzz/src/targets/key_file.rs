//! Target `key_file`: the two secrets a user hands in, the content of a key
//! file and a typed recovery code.

use chonkfs_crypt::{KeyFile, RecoveryCode};

/// Reads `data` as a key file and as a recovery code. A code that is accepted
/// must read back as itself from the text shown for it.
pub fn key_file(data: &[u8]) {
    let _ = KeyFile::parse(data);
    if let Ok(code) = RecoveryCode::parse(data) {
        let shown = code.to_text();
        if RecoveryCode::parse(shown.expose_secret()).ok() != Some(code) {
            std::process::abort();
        }
    }
}
