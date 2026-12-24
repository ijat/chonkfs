//! The Win32 calls the CLI and the App need outside a mount adapter, behind a safe API.
//!
//! Why it exists: the workspace allows `unsafe` only in FFI and adapter
//! crates, `chonkfs-registry` must stay a dependency-free leaf and
//! `chonkfs-cli` is not an FFI crate (DECISIONS.md D3 of the Windows port).
//! Apart from the mount adapters, this is the only crate with `unsafe`.
//!
//! Turning a console's echo off while a secret is typed ([`console`]).
//!
//! It holds the named stop event ([`stop`]): the way `chonkfs eject` asks a
//! serving process on Windows to end, without killing it (T1); and which
//! drive letters are in use ([`drives`]), asked without touching any volume.
//!
//! Whether the volume under a path can hold named streams ([`volume`]): only
//! on one that can does a file carry a `Zone.Identifier` mark; and how much
//! space the volume holding an open file has left.
//!
//! The App's shell calls ([`shell`]): its AppUserModelID, the Windows folder
//! and the right to bring a running copy's window forward. The App itself
//! stays free of `unsafe` (plan M3 D1).
//!
//! What a saved key needs: Credential Manager ([`credential`]) and Windows
//! Hello as the question asked before it is used ([`consent`]).
//!
//! The App's folder dialog ([`folder_dialog`]), where the new key file of an
//! encrypted volume is made.
//!
//! What a conversion needs to replace an image: its owner and access rules,
//! and files that are this user's alone ([`replace`]), the streams of an open
//! file ([`stream`]), and being told of Ctrl-C ([`interrupt`]).
//!
//! It also starts a background mount's serving child with exactly the handles
//! it needs ([`spawn`]): it must not carry its starter's captured output
//! pipe (an SSH session's, a script's) along.
//!
//! The crate is empty on every other OS.

#![cfg(windows)]

pub mod consent;
pub mod console;
pub mod credential;
pub mod drives;
pub mod folder_dialog;
pub mod interrupt;
pub mod replace;
pub mod shell;
pub mod spawn;
pub mod stop;
pub mod stream;
pub mod volume;

pub use console::{EchoOff, echo_off};
pub use drives::drive_letter_in_use;
pub use interrupt::on_interrupt;
pub use replace::{FileOwner, copy_access, create_private, owner_of};
pub use shell::{allow_any_foreground, app_user_model_id, set_app_user_model_id, windows_dir};
pub use spawn::{DetachedChild, spawn_with_own_handles};
pub use stop::{StopEvent, StopRequest, request_stop};
pub use stream::{create_stream, open_stream};
pub use volume::{
    VolumeSpace, file_supports_named_streams, keeps_permissions, space_of_file,
    supports_named_streams,
};
