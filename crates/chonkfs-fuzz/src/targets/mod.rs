//! One module per fuzz target; see [`crate::TARGETS`].

mod header;
mod image;
mod meta_block;
mod pack;
mod records;
mod rows;
mod seal;
pub(crate) mod sim;
pub(crate) mod volume;
mod walk;

pub use header::header;
pub use image::image;
pub use meta_block::meta_block;
pub use pack::pack;
pub use records::records;
pub use rows::{rows, rows_op};
pub use seal::{reseal_header, reseal_image_headers};
pub use volume::{seal as seal_volume_image, volume};

pub(crate) use rows::sel;
