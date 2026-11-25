//! What differs between the operating systems the suites run on, in one place
//! (plan D10): a test asks here instead of testing `cfg` itself. Each system
//! has its own arm (macOS, Linux, Windows); none is "everything else", so a
//! new target fails to compile here instead of silently taking another's.
//! What only the mount suites ask (they run on macOS and Linux; their Windows
//! column is M6 step 7) has no Windows arm yet.

/// The owner `chonkfs create` gives the root of a new volume: the caller's
/// own ids on macOS and Linux, 0/0 on Windows (D10), which has no ids and
/// where chonkfs checks no permissions.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn expected_owner() -> (u32, u32) {
    (
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    )
}

/// The owner `chonkfs create` gives the root of a new volume (see above).
#[cfg(windows)]
pub fn expected_owner() -> (u32, u32) {
    (0, 0)
}

/// Whether this build can serve a mount (a build without libfuse3 is a stub
/// that can't); the error says why not.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn mount_layer() -> Result<(), String> {
    chonkfs_vfs::ServingBackend::check_available(&chonkfs_mount_fuse::FuseBackend)
        .map_err(|e| e.to_string())
}

/// Whether this build can serve a mount (a build without Dokany's headers is
/// a stub that can't; so is a machine without Dokany 2.x installed); the
/// error says why not. A stub build's reason contains "built without Dokany".
#[cfg(windows)]
pub fn mount_layer() -> Result<(), String> {
    chonkfs_vfs::ServingBackend::check_available(&chonkfs_mount_dokany::DokanyBackend)
        .map_err(|e| e.to_string())
}

/// The spelling a case-only or normalization-only rename leaves on a
/// case-insensitive volume (`from` renamed to `to`, which look up to the same
/// name). macOS applies the rename, so the new spelling is stored. On Linux
/// the kernel sees one inode behind both names and skips the rename without
/// asking the file system (`vfs_rename`: `source == target` returns 0), so the
/// old spelling stays (plan D12). Renaming through a temporary name changes
/// the spelling on both.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn case_only_rename_result<'a>(from: &'a str, to: &'a str) -> &'a str {
    if cfg!(target_os = "linux") { from } else { to }
}

/// Whether the mount table names `needle`, a mount point's unique directory
/// name, read with a bounded wait (T3): macOS lists it with `/sbin/mount`.
#[cfg(target_os = "macos")]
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
#[cfg(target_os = "macos")]
pub const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NOATTR;
/// "No such attribute".
#[cfg(target_os = "linux")]
pub const NO_ATTRIBUTE: rustix::io::Errno = rustix::io::Errno::NODATA;

/// Whether an empty value set without flags is stored (Linux, D7) rather than
/// read as a removal (macOS, D18).
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const EMPTY_PLAIN_SETXATTR_STORES: bool = cfg!(target_os = "linux");

/// An attribute name a symlink can carry: Linux refuses `user.*` on anything
/// but regular files and directories (`xattr_permission`), but takes a name
/// outside the kernel's namespaces.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const LINK_XATTR: &str = if cfg!(target_os = "linux") {
    "chonkfs.link"
} else {
    "user.link"
};

/// Whether a forced unmount ends the daemon while a file on the volume is
/// still open: macOS's FSKit ends the volume at once; Linux's forced unmount
/// is a lazy detach (D6) and the daemon exits once the file is closed.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const FORCED_UNMOUNT_ENDS_OPEN_FILES: bool = cfg!(target_os = "macos");

/// Whether a file on the volume reports a birth time (`created()`): macOS
/// does; Linux's FUSE interface has no field for it.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const HAS_BIRTH_TIME: bool = cfg!(target_os = "macos");

/// Takes the lock a serving daemon holds for as long as it lives, so a
/// registry entry written by hand reads as `Alive`: on macOS and Linux the
/// entry file's own lock (`flock`), which must exist already.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn hold_alive(entry: &std::path::Path) -> std::fs::File {
    let file = std::fs::File::open(entry).expect("open the entry");
    file.try_lock().expect("lock the entry");
    file
}

/// Takes the lock a serving daemon holds for as long as it lives, so a
/// registry entry written by hand reads as `Alive`: on Windows the entry
/// itself is never locked, its sidecar `<id>.lock` is (registry plan D2); the
/// sidecar is created here.
#[cfg(windows)]
pub fn hold_alive(entry: &std::path::Path) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(entry.with_extension("lock"))
        .expect("create the sidecar");
    file.try_lock().expect("lock the sidecar");
    file
}

/// What `mount --backend fskit` is refused with: macOS lists the backend and
/// says why it can't run; Linux and Windows don't know the name.
#[cfg(target_os = "macos")]
pub const FSKIT_REFUSAL: &str = "paid Apple Developer Program";
/// What `mount --backend fskit` is refused with (see above).
#[cfg(target_os = "linux")]
pub const FSKIT_REFUSAL: &str = "unknown mount backend 'fskit' (known: fuse)";
/// What `mount --backend fskit` is refused with (see above); the only backend
/// there is Dokany.
#[cfg(windows)]
pub const FSKIT_REFUSAL: &str = "unknown mount backend 'fskit' (known: dokany)";
