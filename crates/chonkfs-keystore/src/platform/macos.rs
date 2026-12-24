//! The login keychain for the secret and `LocalAuthentication` (Touch ID or
//! the login password) for the question. An ad-hoc signed program can't use
//! the protected keychain, so an item is readable by the build that saved it
//! without any question, and by another build only after the Keychain's own
//! dialog.
//!
//! It also holds the one other piece of macOS FFI the CLI needs: copying a
//! file's access control list ([`copy_access_rules`]).

#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use chonkfs_crypt::SavedSecret;
use objc2::runtime::Bool;
use objc2_foundation::{NSError, NSString};
use objc2_local_authentication::{LAContext, LAPolicy};
use security_framework::item::{ItemClass, ItemSearchOptions};
use security_framework::passwords::{
    delete_generic_password, get_generic_password, set_generic_password,
};

use crate::error::{KeyStoreError, Result};
use crate::{Item, KeyStore};

/// `errSecItemNotFound`.
const NOT_FOUND: i32 = -25300;
/// `errSecUserCanceled`: the Keychain dialog's Deny.
const DENIED: i32 = -128;
/// `errSecAuthFailed`.
const AUTH_FAILED: i32 = -25293;
/// `errSecInteractionNotAllowed`.
const NO_INTERACTION: i32 = -25308;

/// How long an invalidated prompt gets to answer.
const INVALIDATE_WAIT: Duration = Duration::from_secs(2);

struct Keychain;

pub(crate) fn system(_window: Option<u64>) -> Box<dyn KeyStore> {
    Box::new(Keychain)
}

fn failed(e: security_framework::base::Error) -> KeyStoreError {
    match e.code() {
        NOT_FOUND => KeyStoreError::Missing,
        DENIED | AUTH_FAILED | NO_INTERACTION => KeyStoreError::Refused,
        code => KeyStoreError::Os(format!("the Keychain says: {e} ({code})")),
    }
}

/// Why an evaluation failed, by its `LAError` code.
fn refusal(code: isize) -> KeyStoreError {
    match code {
        // userCancel, userFallback, systemCancel, appCancel.
        -2 | -3 | -4 | -9 => KeyStoreError::Cancelled,
        // authenticationFailed
        -1 => KeyStoreError::Refused,
        code => KeyStoreError::Unavailable(format!(
            "this Mac can't ask you (Touch ID or login password; LocalAuthentication \
             error {code})"
        )),
    }
}

impl KeyStore for Keychain {
    fn can_ask(&self) -> Result<()> {
        // SAFETY: a plain object creation; the context stays on this thread.
        let context = unsafe { LAContext::new() };
        // SAFETY: a valid context and a policy the system defines; nothing is
        // shown.
        unsafe { context.canEvaluatePolicy_error(LAPolicy::DeviceOwnerAuthentication) }
            .map_err(|e| refusal(e.code()))
    }

    fn ask(&self, reason: &str, limit: Duration) -> Result<()> {
        // SAFETY: a plain object creation; the context stays on this thread.
        let context = unsafe { LAContext::new() };
        let (say, answer) = mpsc::channel::<std::result::Result<(), isize>>();
        let reply = RcBlock::new(move |allowed: Bool, error: *mut NSError| {
            let result = if allowed.as_bool() {
                Ok(())
            } else {
                // SAFETY: the framework passes null or a valid error object
                // that lives for the length of the call.
                Err(unsafe { error.as_ref() }.map_or(0, |e| e.code()))
            };
            let _ = say.send(result);
        });
        let reason = NSString::from_str(reason);
        // SAFETY: the reason is not empty, and the block captures only a
        // channel sender, which may be used from the framework's own queue.
        // The context lives until this function returns.
        unsafe {
            context.evaluatePolicy_localizedReason_reply(
                LAPolicy::DeviceOwnerAuthentication,
                &reason,
                &reply,
            );
        }
        match answer.recv_timeout(limit) {
            Ok(result) => result.map_err(refusal),
            Err(_) => {
                // SAFETY: a valid context; this closes its prompt.
                unsafe { context.invalidate() };
                let _ = answer.recv_timeout(INVALIDATE_WAIT);
                Err(KeyStoreError::TimedOut { note: "" })
            }
        }
    }

    fn save(&self, item: &Item, secret: &SavedSecret) -> Result<()> {
        set_generic_password(item.service(), item.account(), secret.expose_secret()).map_err(failed)
    }

    fn load(&self, item: &Item) -> Result<SavedSecret> {
        let mut bytes = get_generic_password(item.service(), item.account()).map_err(failed)?;
        let secret = SavedSecret::from_bytes(&bytes)
            .map_err(|_| KeyStoreError::Os("the saved key is damaged".to_owned()));
        bytes.fill(0);
        std::hint::black_box(&bytes);
        secret
    }

    fn exists(&self, item: &Item) -> Result<bool> {
        // Attributes only: no secret is asked for, so no dialog comes up.
        let found = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(item.service())
            .account(item.account())
            .load_attributes(true)
            .search();
        match found {
            Ok(found) => Ok(!found.is_empty()),
            Err(e) if e.code() == NOT_FOUND => Ok(false),
            Err(e) => Err(failed(e)),
        }
    }

    fn delete(&self, item: &Item) -> Result<()> {
        match delete_generic_password(item.service(), item.account()) {
            Err(e) if e.code() != NOT_FOUND => Err(failed(e)),
            _ => Ok(()),
        }
    }
}

/// `ACL_TYPE_EXTENDED`, the kind of access list macOS files have.
const ACL_TYPE_EXTENDED: libc::c_uint = 0x0000_0100;

unsafe extern "C" {
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_set_file(
        path: *const libc::c_char,
        kind: libc::c_uint,
        acl: *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_free(object: *mut libc::c_void) -> libc::c_int;
}

/// Gives the file open as `to` the access control list of the one open as
/// `from`; a `from` without one leaves `to` without explicit entries. A list
/// the file system can't keep can't be on `from` either when both are on one
/// volume.
///
/// # Errors
/// What `fcopyfile` reports.
pub fn copy_access_rules(from: &File, to: &File) -> io::Result<()> {
    // SAFETY: two open descriptors that live across the call, no state object,
    // and a flag that copies the access list only.
    let done = unsafe {
        libc::fcopyfile(
            from.as_raw_fd(),
            to.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_ACL,
        )
    };
    if done == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Removes every entry of the access control list of the file at `path`, so
/// that an entry that denies deletion can't keep a leftover file of chonkfs's
/// own in place.
///
/// # Errors
/// What the system reports.
pub fn clear_access_rules(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: makes an empty access list, freed below.
    let empty = unsafe { acl_init(0) };
    if empty.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a NUL-terminated path and the list just made, both valid for
    // the call.
    let done = unsafe { acl_set_file(path.as_ptr(), ACL_TYPE_EXTENDED, empty) };
    let result = if done == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    };
    // SAFETY: the list `acl_init` returned, not used after this.
    unsafe { acl_free(empty) };
    result
}
