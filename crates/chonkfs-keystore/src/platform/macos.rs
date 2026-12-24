//! The login keychain for the secret and `LocalAuthentication` (Touch ID or
//! the login password) for the question. An ad-hoc signed program can't use
//! the protected keychain, so an item is readable by the build that saved it
//! without any question, and by another build only after the Keychain's own
//! dialog.
//!
//! It also holds the one other piece of macOS FFI the CLI needs: files that are
//! their owner's alone whatever their folder's access list says
//! ([`create_private`]), and copying such a list ([`copy_access_rules`]).

#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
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
/// `ACL_FLAG_NO_INHERIT`: a file created with a list that says this takes no
/// entry of its folder's.
const ACL_FLAG_NO_INHERIT: libc::c_uint = 1 << 17;
/// `FILESEC_MODE` and `FILESEC_ACL`: what [`openx_np`] gives a new file.
const FILESEC_MODE: libc::c_int = 4;
const FILESEC_ACL: libc::c_int = 5;
/// `_PC_EXTENDED_SECURITY_NP`: whether a volume keeps access lists.
const PC_EXTENDED_SECURITY: libc::c_int = 13;

unsafe extern "C" {
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_free(object: *mut libc::c_void) -> libc::c_int;
    fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_uint) -> *mut libc::c_void;
    fn acl_set_fd_np(fd: libc::c_int, acl: *mut libc::c_void, kind: libc::c_uint) -> libc::c_int;
    fn acl_set_file(
        path: *const libc::c_char,
        kind: libc::c_uint,
        acl: *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_get_flagset_np(object: *mut libc::c_void, flags: *mut *mut libc::c_void) -> libc::c_int;
    fn acl_add_flag_np(flags: *mut libc::c_void, flag: libc::c_uint) -> libc::c_int;
    fn filesec_init() -> *mut libc::c_void;
    fn filesec_free(security: *mut libc::c_void);
    fn filesec_set_property(
        security: *mut libc::c_void,
        property: libc::c_int,
        value: *const libc::c_void,
    ) -> libc::c_int;
    fn openx_np(
        path: *const libc::c_char,
        flags: libc::c_int,
        security: *mut libc::c_void,
    ) -> libc::c_int;
}

/// The result of a call that answers 0 when it worked.
fn done(answer: libc::c_int) -> io::Result<()> {
    if answer == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// An access control list, freed when dropped.
struct AccessList(*mut libc::c_void);

impl AccessList {
    /// A list without entries.
    fn empty() -> io::Result<Self> {
        // SAFETY: takes a number; the list it makes is owned by the result.
        let list = unsafe { acl_init(0) };
        if list.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(list))
    }

    /// The list of `file`, inherited entries included; `None` if it has none.
    fn of(file: &File) -> io::Result<Option<Self>> {
        // SAFETY: an open descriptor; the list it makes is owned by the result.
        let list = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if list.is_null() {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                _ => Err(e),
            };
        }
        Ok(Some(Self(list)))
    }

    /// Makes this the whole list of `file`.
    fn give_to(&self, file: &File) -> io::Result<()> {
        // SAFETY: an open descriptor and a list that lives while `self` does.
        done(unsafe { acl_set_fd_np(file.as_raw_fd(), self.0, ACL_TYPE_EXTENDED) })
    }
}

impl Drop for AccessList {
    fn drop(&mut self) {
        // SAFETY: made by the system for `self` alone and freed only here.
        unsafe { acl_free(self.0) };
    }
}

/// What a file is created with, freed when dropped.
struct Security(*mut libc::c_void);

impl Security {
    /// Mode 0600, and nothing from the folder's access list.
    fn owner_only() -> io::Result<Self> {
        let list = AccessList::empty()?;
        let mut flags = std::ptr::null_mut();
        // SAFETY: a valid list and a place for the pointer to its flags.
        done(unsafe { acl_get_flagset_np(list.0, &raw mut flags) })?;
        // SAFETY: the flags just found, inside `list`, which is alive.
        done(unsafe { acl_add_flag_np(flags, ACL_FLAG_NO_INHERIT) })?;
        // SAFETY: takes nothing; what it makes is owned by the result.
        let security = Self(unsafe { filesec_init() });
        if security.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mode: libc::mode_t = 0o600;
        // SAFETY: the property's value is a `mode_t`, which is copied.
        done(unsafe { filesec_set_property(security.0, FILESEC_MODE, (&raw const mode).cast()) })?;
        // SAFETY: the property's value is a list, which is copied: `list` may
        // be freed after this.
        done(unsafe { filesec_set_property(security.0, FILESEC_ACL, (&raw const list.0).cast()) })?;
        Ok(security)
    }
}

impl Drop for Security {
    fn drop(&mut self) {
        // SAFETY: made by `filesec_init` for `self` alone, freed only here.
        unsafe { filesec_free(self.0) };
    }
}

/// Creates the file `path`, which must not exist, open for reading and
/// writing, and readable by its owner alone from the moment it exists: mode
/// 0600, and none of the entries its folder's access list hands down. On a
/// volume that keeps no access lists the mode is all there is.
///
/// # Errors
/// What the system reports; then no file was made, or it was removed again.
pub fn create_private(path: &Path) -> io::Result<File> {
    let folder = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let folder = CString::new(folder.as_os_str().as_bytes())?;
    // SAFETY: a NUL-terminated path that lives across the call.
    let keeps_lists = unsafe { libc::pathconf(folder.as_ptr(), PC_EXTENDED_SECURITY) } == 1;
    let file = if keeps_lists {
        let name = CString::new(path.as_os_str().as_bytes())?;
        let security = Security::owner_only()?;
        let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
        // SAFETY: a NUL-terminated path and what the file is made with, both
        // alive across the call.
        let fd = unsafe { openx_np(name.as_ptr(), flags, security.0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a descriptor just opened, which nothing else owns.
        unsafe { File::from_raw_fd(fd) }
    } else {
        File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
    };
    // Whatever the volume made of that: nothing is written before it holds.
    let private = match AccessList::of(&file) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => AccessList::empty().and_then(|none| none.give_to(&file)),
        Err(e) => Err(e),
    };
    private.map(|()| file).inspect_err(|_| {
        // This call made it.
        let _ = std::fs::remove_file(path);
    })
}

/// Makes the access control list of the file open as `to` that of the one open
/// as `from`: every entry, inherited ones too, and no other.
///
/// # Errors
/// What the system reports; `to` may then have either list.
pub fn copy_access_rules(from: &File, to: &File) -> io::Result<()> {
    match (AccessList::of(from)?, AccessList::of(to)?) {
        (Some(list), _) => list.give_to(to),
        // Nothing to do, and a volume without lists would refuse an empty one.
        (None, None) => Ok(()),
        (None, Some(_)) => AccessList::empty()?.give_to(to),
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
    let none = AccessList::empty()?;
    // SAFETY: a NUL-terminated path and a list, both valid for the call.
    done(unsafe { acl_set_file(path.as_ptr(), ACL_TYPE_EXTENDED, none.0) })
}
