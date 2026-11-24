//! r6 spike: the layer-neutral mapping between a Windows file-system layer's calls and
//! [`chonkfs_vfs::Filesystem`]. Shared by `serve-winfsp` and (step 4) `serve-dokany`, so both
//! columns of the comparison run the same code. Nothing here names a layer.

mod attrs;
#[cfg(windows)]
mod backing;
mod mapper;
mod names;
mod open;
mod sampler;
mod spelling;
mod status;

pub use attrs::*;
pub use mapper::{Counts, ListedEntry, Mapper, OpenFile, wide};
pub use names::{DEFAULT_NAME_CAP, name_units};
#[cfg(windows)]
pub use open::open_image;
pub use open::{Mapping, OpenError, Options, open_volume};
pub use sampler::{SampleReport, Sampler};
pub use status::*;
