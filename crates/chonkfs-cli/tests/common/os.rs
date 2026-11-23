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

/// Whether the mount table names `needle`, a mount point's unique directory
/// name, read with a bounded wait (T3): macOS lists it with `/sbin/mount`.
#[cfg(not(target_os = "linux"))]
pub fn mount_table_mentions(needle: &str) -> bool {
    let o = super::run_bounded(&mut std::process::Command::new("/sbin/mount"));
    assert!(o.status.success(), "mount: {o:?}");
    super::text(&o.stdout).contains(needle)
}

/// Whether the mount table names `needle`: Linux reads `/proc/self/mounts`
/// (no tool to run), on a thread with a bounded wait.
#[cfg(target_os = "linux")]
pub fn mount_table_mentions(needle: &str) -> bool {
    let needle = needle.to_owned();
    super::within("read the mount table", move || {
        std::fs::read_to_string("/proc/self/mounts")
            .expect("/proc/self/mounts")
            .contains(&needle)
    })
}

/// "No such attribute".
#[cfg(not(target_os = "linux"))]
pub const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NOATTR;
/// "No such attribute".
#[cfg(target_os = "linux")]
pub const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NODATA;

/// Whether an empty value set without flags is stored (Linux, D7) rather than
/// read as a removal (macOS, D18).
pub const EMPTY_PLAIN_SETXATTR_STORES: bool = cfg!(target_os = "linux");

/// An attribute name a symlink can carry: Linux refuses `user.*` on anything
/// but regular files and directories (`xattr_permission`), but takes a name
/// outside the kernel's namespaces.
pub const LINK_XATTR: &str = if cfg!(target_os = "linux") {
    "chonkfs.link"
} else {
    "user.link"
};

/// Whether a forced unmount ends the daemon while a file on the volume is
/// still open: macOS's FSKit ends the volume at once; Linux's forced unmount
/// is a lazy detach (D6) and the daemon exits once the file is closed.
pub const FORCED_UNMOUNT_ENDS_OPEN_FILES: bool = cfg!(not(target_os = "linux"));

/// Whether a file on the volume reports a birth time (`created()`): macOS
/// does; Linux's FUSE interface has no field for it.
pub const HAS_BIRTH_TIME: bool = cfg!(not(target_os = "linux"));
