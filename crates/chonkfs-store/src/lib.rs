//! chonkfs container: one image file holding header copies and extents.
//!
//! The store knows nothing about files or directories. It hands out
//! checksummed extents, mirrors metadata, and turns a set of new extents plus
//! a metadata root into one crash-safe commit. Layers above (metadata, codecs)
//! decide what the bytes mean.

mod alloc;
mod backing;
mod error;
mod overlay;
mod platform;
mod store;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use backing::{Backing, FileBacking, HostSpace};
pub use error::{Result, StoreError};
pub use overlay::{DEFAULT_OVERLAY_CAP, OverlayBacking};
pub use store::{CreateOptions, ExtentRead, OpenOptions, OpenReport, ReadPin, Store};
