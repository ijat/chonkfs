//! One module per fuzz target; see [`crate::TARGETS`].

mod header;
mod image;
mod key_file;
mod meta_block;
mod pack;
mod records;
mod recovery;
mod repair;
mod rows;
mod seal;
mod sealed;
pub(crate) mod sim;
pub(crate) mod volume;

pub use header::header;
pub use image::image;
pub use key_file::key_file;
pub use meta_block::meta_block;
pub use pack::pack;
pub use records::records;
pub use recovery::{recovery, recovery_op};
pub use repair::{RepairOutcome, repair, repair_op};
pub use rows::{rows, rows_op};
pub use seal::{reseal_header, reseal_image_headers};
pub(crate) use sealed::key_way;
pub use sealed::{sealed, sealed_op};
pub use volume::{seal as seal_volume_image, volume};

pub(crate) use recovery::{CHECKSUM_OF_BLOCKS, HASHES_OF_BLOCKS};
pub(crate) use repair::WHOLE_IMAGE as REPAIR_WHOLE_IMAGE;
pub(crate) use rows::sel;
