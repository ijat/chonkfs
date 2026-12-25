//! Fuzz targets for every parser of untrusted input in chonkfs.
//!
//! Each target is a plain `fn(&[u8])` that must neither panic nor hang nor
//! allocate without bound on any input, and does no host I/O: volumes live on
//! a [`SimDisk`](chonkfs_store::testing::SimDisk). The libFuzzer driver in
//! `fuzz/` (its own cargo workspace, so libFuzzer stays out of the product
//! build) calls them through [`TARGETS`]; `cargo test` replays [`seeds`]
//! derived from the golden images and the `regressions/` of fixed findings
//! over the same functions.
//!
//! A deliberate `abort` is a finding too: `rows` aborts when a decoded record
//! doesn't survive encode and decode again, `recovery` when the erasure
//! code returns bytes that aren't the pack or loses a pack it should rebuild,
//! `repair` when a healed read or a scrub breaks its promise, `key_file` when
//! a recovery code doesn't read back as it is shown, and `sealed` when a key
//! slot isn't kept as read or sealed data doesn't open to itself.

pub mod seeds;
pub mod targets;

/// A fuzz target: takes the fuzzer's bytes, returns normally on every input.
pub type Target = fn(&[u8]);

/// Every target by name; the names are the driver's binary names, the
/// `regressions/` directory names and the keys of [`seeds::seeds`].
pub const TARGETS: &[(&str, Target)] = &[
    ("header", targets::header),
    ("records", targets::records),
    ("rows", targets::rows),
    ("pack", targets::pack),
    ("recovery", targets::recovery),
    ("meta_block", targets::meta_block),
    ("volume", targets::volume),
    ("image", targets::image),
    ("repair", targets::repair),
    ("key_file", targets::key_file),
    ("sealed", targets::sealed),
];
