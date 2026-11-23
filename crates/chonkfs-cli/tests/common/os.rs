//! What differs between the operating systems the gated suites run on, in
//! one place (plan D10): a test asks here instead of testing `cfg` itself.

/// The spelling a case-only or normalization-only rename leaves on a
/// case-insensitive volume (`from` renamed to `to`, which look up to the same
/// name). macOS applies the rename, so the new spelling is stored. On Linux
/// the kernel sees one inode behind both names and skips the rename without
/// asking the file system (`vfs_rename`: `source == target` returns 0), so the
/// old spelling stays (plan D12). Renaming through a temporary name changes
/// the spelling on both.
pub fn case_only_rename_result<'a>(from: &'a str, to: &'a str) -> &'a str {
    if cfg!(target_os = "linux") { from } else { to }
}
