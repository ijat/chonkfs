//! The chonkfs file system proper: [`Volume`] implements
//! [`chonkfs_vfs::Filesystem`] on the metadata store and the container.
//!
//! The namespace (inodes, directory entries, links, extended attributes) lives
//! in redb tables inside the image; see FORMAT.md → File system. Every
//! mutation is exactly one redb write transaction run under a shared "epoch"
//! lock, which lets a commit capture only whole operations. File bytes live in
//! extents of the container, located by `fs.extmap` mappings (see `data.rs`).

mod cache;
mod checked;
mod clock;
mod commit;
mod compact;
mod convert;
mod data;
mod dir;
mod error;
mod fs_impl;
mod fsck;
mod handles;
mod inherit;
mod inode;
mod locks;
mod name;
mod node;
mod open;
mod orphan;
mod pipeline;
mod progress;
mod refs;
mod release;
mod schema;
mod scrub;
mod squeeze;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod totals;
mod volume;
pub mod walk;
mod xattr;

pub use clock::{Clock, ManualClock, SystemClock};
pub use compact::{CompactReport, RelocateReport};
pub use convert::{ConvertReport, convert, create_target, estimate};
pub use data::{FILE_BLOCK, MAX_FILE_SIZE, MAX_IO};
pub use error::{CoreError, Result};
pub use fsck::{
    AffectedFiles, FsDamage, FsStats, FsckReport, MAX_LISTED_FILES, MAX_PATH_BYTES, files_of, fsck,
    fsck_with,
};
pub use inherit::InheritedXattrs;
pub use progress::{Progress, ProgressState, Unit};
pub use scrub::{
    MAX_ITEMS_WITH_FILES, Refused, Repair, RepairSource, ScrubItem, ScrubOptions, ScrubReport,
    Unrepairable, scrub, scrub_with,
};
pub use squeeze::{
    BackgroundSqueeze, BackgroundState, BackgroundStatus, SqueezeOptions, SqueezeReport,
};
pub use totals::VolumeTotals;
pub use volume::{Owner, Volume, VolumeOptions};
pub use walk::{MAX_RECOVERY_ROWS, RecoveryScan, WalkReport, bounded_walk, scan_recovery_rows};
