//! Generic credentials of Windows Credential Manager: what a saved volume key
//! is kept in. The credential set is that of the logon session, and any program
//! running as the user can read from it.

use std::io;

use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};

/// A secret read from the store, zeroed when dropped.
pub struct Blob(Vec<u8>);

impl Blob {
    /// The bytes.
    #[must_use]
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

fn wide(text: &str) -> io::Result<Vec<u16>> {
    if text.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a credential name can't contain a NUL",
        ));
    }
    Ok(text.encode_utf16().chain([0]).collect())
}

fn not_found(e: &io::Error) -> bool {
    e.raw_os_error() == i32::try_from(ERROR_NOT_FOUND).ok()
}

/// Stores `secret` as the generic credential `target` of `user`, kept on this
/// computer only.
///
/// # Errors
/// The OS's refusal, e.g. 1312 in a session without a credential set.
pub fn write(target: &str, user: &str, secret: &[u8]) -> io::Result<()> {
    let mut target = wide(target)?;
    let mut user = wide(user)?;
    let size = u32::try_from(secret.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the secret is too long"))?;
    // SAFETY: an all-zero `CREDENTIALW` is valid: null pointers, zero counts.
    let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = target.as_mut_ptr();
    credential.UserName = user.as_mut_ptr();
    credential.CredentialBlobSize = size;
    credential.CredentialBlob = secret.as_ptr().cast_mut();
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    // SAFETY: the structure and every buffer it names live across the call,
    // which only reads them.
    if unsafe { CredWriteW(&credential, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The secret of the generic credential `target`; `None` if there is none.
///
/// # Errors
/// The OS's refusal other than "not found".
pub fn read(target: &str) -> io::Result<Option<Blob>> {
    let target = wide(target)?;
    let mut found: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: a NUL-terminated name, and `found` is a place for the pointer
    // the call allocates.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } == 0 {
        let e = io::Error::last_os_error();
        return if not_found(&e) { Ok(None) } else { Err(e) };
    }
    // SAFETY: on success `found` points at one credential whose blob holds
    // `CredentialBlobSize` bytes; the bytes are copied, then zeroed in place,
    // and the allocation is freed once.
    let secret = unsafe {
        let credential = &*found;
        let len = credential.CredentialBlobSize as usize;
        let secret = if credential.CredentialBlob.is_null() || len == 0 {
            Vec::new()
        } else {
            let bytes = std::slice::from_raw_parts_mut(credential.CredentialBlob, len);
            let copy = bytes.to_vec();
            bytes.fill(0);
            std::hint::black_box(bytes);
            copy
        };
        CredFree(found.cast_const().cast());
        secret
    };
    Ok(Some(Blob(secret)))
}

/// Removes the generic credential `target`; one that doesn't exist is removed.
///
/// # Errors
/// The OS's refusal other than "not found".
pub fn delete(target: &str) -> io::Result<()> {
    let target = wide(target)?;
    // SAFETY: a NUL-terminated name.
    if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
        let e = io::Error::last_os_error();
        if !not_found(&e) {
            return Err(e);
        }
    }
    Ok(())
}
