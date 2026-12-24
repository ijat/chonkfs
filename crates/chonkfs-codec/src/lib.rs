//! chonkfs codecs: compression, block transforms, content detection and the
//! policy that picks between them.
//!
//! This crate does no I/O and holds no unsafe code (the C libraries live in
//! the `zstd-sys` and `liblzma-sys` crates, bundled and statically linked).
//! The decoders read bytes from an untrusted image, so each one returns
//! exactly the claimed length or an error and allocates no more than that
//! length plus fixed codec state (FORMAT.md → Feature `packed`). The
//! [`recovery`] module holds the erasure code that protects stored packs.

mod codec;
mod detect;
mod error;
mod policy;
mod raw;
pub mod recovery;
mod transform;
mod xz;
mod zstd;

pub use codec::{Codec, CodecRegistry};
pub use detect::{Arch, Class, SAMPLE_LEN, detect};
pub use error::{CodecError, Result};
pub use policy::{Encoded, encode};
pub use raw::Raw;
pub use transform::{Identity, Sealed, Transform, TransformRegistry};
pub use xz::Xz;
pub use zstd::{FAST_LEVEL, Zstd};
