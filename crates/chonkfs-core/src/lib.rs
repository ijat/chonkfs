//! The chonkfs file system proper: [`Volume`] implements
//! [`chonkfs_vfs::Filesystem`] on the metadata store and the container.
//!
//! The namespace (inodes, directory entries, links, extended attributes) lives
//! in redb tables inside the image; see FORMAT.md → File system. Every
//! mutation is exactly one redb write transaction run under a shared "epoch"
//! lock, which lets a commit capture only whole operations.

mod clock;
mod dir;
mod error;
mod fs_impl;
mod handles;
mod inode;
mod name;
mod node;
mod open;
mod orphan;
mod refs;
mod schema;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod volume;
mod xattr;

pub use clock::{Clock, ManualClock, SystemClock};
pub use error::{CoreError, Result};
pub use volume::{Owner, Volume, VolumeOptions};
