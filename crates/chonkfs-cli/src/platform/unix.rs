//! What macOS and Linux share: the FUSE adapter as the one serving backend,
//! POSIX signals and sessions, `getuid`, extended attributes, `st_dev`.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chonkfs_core::Owner;
use chonkfs_mount_fuse::FuseBackend;
use chonkfs_registry::entry::Entry;
use chonkfs_vfs::{FileKind, ServingBackend, Timestamp, UnmountOutcome};
use rustix::fs::{Access, XattrFlags};
use rustix::process::{Pid, Signal, kill_process};
use rustix::termios::{LocalModes, OptionalActions, Termios, tcgetattr, tcsetattr};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use super::{
    ACCESS_ATTRIBUTES, Identity, NO_ATTRIBUTE, SYSTEM_ATTRIBUTES, full_sync,
    system_creates_mountpoint_in,
};

/// The backend used when none is named.
pub(crate) const DEFAULT_BACKEND: &str = "fuse";

/// The serving backend that ends mounts here: `chonkfs eject` unmounts through
/// it, since registry entries record no backend and each OS has one serving
/// backend (an OS with two would have to record it in the entry).
pub(crate) fn serving_default() -> &'static dyn ServingBackend {
    &FuseBackend
}

/// Ends the mount `entry` records, which is served by a live daemon of this
/// session: the serving backend's own unmount, the way the system's tool
/// does it.
pub(crate) fn end_mount(entry: &Entry, force: bool) -> UnmountOutcome {
    serving_default().unmount(&entry.mountpoint, force)
}

/// The serving process has closed the image and removed its entry. Nothing
/// to do on Unix: no handler there waits for this.
pub(crate) fn finished_serving() {}

/// Help of `eject --force`.
pub(crate) const EJECT_FORCE_HELP: &str =
    "Unmount even if files are open (their programs lose access)";

/// The serving child of a background mount, as the starter sees it.
pub(crate) type Detached = Child;

/// Starts the serving child of a background mount: a plain spawn on Unix, with
/// stdin closed (or, with `input`, a pipe that holds those bytes and is then
/// closed), stdout piped to the starter and stderr into `log`; the child
/// detaches itself ([`detach_self`]). The second value is a warning for the
/// user, never set here.
pub(crate) fn spawn_detached(
    cmd: &mut Command,
    log: File,
    input: Option<&[u8]>,
) -> io::Result<(Detached, Option<String>)> {
    let stdin = match input {
        None => Stdio::null(),
        Some(_) => Stdio::piped(),
    };
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(log)
        .spawn()?;
    if let (Some(bytes), Some(mut pipe)) = (input, child.stdin.take()) {
        // A child that is gone already reports for itself.
        let _ = pipe.write_all(bytes);
    }
    Ok((child, None))
}

/// Keeps what is typed off the terminal until dropped.
pub(crate) struct HiddenInput(Termios);

/// Turns off the echo of the terminal standard input is. An interrupt ends the
/// process with the echo still off; the shell puts its own modes back.
pub(crate) fn hide_input() -> io::Result<HiddenInput> {
    let before = tcgetattr(io::stdin())?;
    let mut quiet = before.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    tcsetattr(io::stdin(), OptionalActions::Now, &quiet)?;
    Ok(HiddenInput(before))
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        if let Err(e) = tcsetattr(io::stdin(), OptionalActions::Now, &self.0) {
            tracing::warn!("can't turn the terminal's echo back on: {e}");
        }
    }
}

/// Whether the file system kept the new key file at `path` to its owner: FAT
/// and exFAT (a USB stick) keep no permissions and show every file as
/// runnable.
pub(crate) fn keeps_permissions(path: &Path) -> io::Result<bool> {
    Ok(fs::metadata(path)?.mode() & 0o177 == 0)
}

/// Detaches the serving child from its starting terminal, from inside the
/// child: its own session, so the terminal's SIGINT/SIGHUP no longer reach it.
pub(crate) fn detach_self() -> Result<(), String> {
    rustix::process::setsid()
        .map(|_| ())
        .map_err(|e| format!("setsid failed: {e}"))
}

/// Asks a child process to end, the polite way (SIGTERM): if it mounted in
/// the meantime, it unmounts first (T1). Never SIGKILL.
pub(crate) fn ask_child_to_stop(pid: u32) {
    if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
        let _ = kill_process(pid, Signal::TERM);
    }
}

/// How long a supervised child gets to exit after [`ask_child_to_stop`]
/// before it is killed.
pub(crate) const TERM_GRACE: Duration = Duration::from_secs(2);

/// The owner of a new volume's root directory: the caller.
pub(crate) fn volume_owner() -> Owner {
    Owner {
        uid: rustix::process::getuid().as_raw(),
        gid: rustix::process::getgid().as_raw(),
    }
}

/// Largest quarantine value read from an image (real ones are well under
/// 1 KiB).
const MAX_QUARANTINE_LEN: usize = 64 * 1024;

/// The value of the extended attribute `attribute` on the image file, if it
/// has one: the quarantine macOS puts on downloaded files (see
/// `mount::inherited_xattrs`). Fails closed: if the image's attributes can't
/// be read, nothing is mounted.
pub(crate) fn quarantine_of(image: &Path, attribute: &str) -> Result<Option<Vec<u8>>> {
    let mut value = Vec::with_capacity(MAX_QUARANTINE_LEN);
    match rustix::fs::getxattr(image, attribute, rustix::buffer::spare_capacity(&mut value)) {
        Ok(_) => Ok(Some(value)),
        // No attribute, or a file system without attributes: not quarantined.
        Err(e) if e == NO_ATTRIBUTE || e == rustix::io::Errno::NOTSUP => Ok(None),
        Err(e) => Err(anyhow!(
            "can't check whether {} is quarantined: {e}",
            image.display()
        )),
    }
}

/// Why the caller may not replace the open `file`: it isn't its own, as every
/// file it creates is. Follows the file's name in a message.
pub(crate) fn not_the_callers(_path: &Path, file: &File) -> io::Result<Option<String>> {
    let own = file.metadata()?.uid() == rustix::process::geteuid().as_raw();
    Ok((!own).then(|| super::ANOTHER_USERS.to_owned()))
}

/// Fails if the caller can't create files in `folder`.
pub(crate) fn folder_writable(folder: &Path) -> io::Result<()> {
    Ok(rustix::fs::access(
        folder,
        Access::WRITE_OK | Access::EXEC_OK,
    )?)
}

/// Opens the file at `path` for reading: `path` itself if it is a link (which
/// fails), and without waiting for the other end of a pipe.
pub(crate) fn open_itself(path: &Path) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    Ok(rustix::fs::open(path, flags, Mode::empty())?.into())
}

/// Gives the new file `to` the extended attributes, group, permission bits and
/// access list of the open image `from`, which messages call `image`; `to` has
/// no access list yet ([`create_private`](super::create_private)). Both are
/// open files, since their names may lead elsewhere by now. Returns what could
/// not be carried over, in words, except for the attribute `must_keep`, without
/// which a new file would pass for one that never had it, and the access list,
/// without which it might be open to more people: those fail.
///
/// After each call here nobody has a right to `to` that `from` doesn't give
/// them: it stays its owner's alone up to [`give_access`]. Not so where a server
/// keeps NFSv4 lists ([`keeps_nfs4_lists`](super::keeps_nfs4_lists)).
pub(crate) fn copy_attributes(
    from: &File,
    image: &Path,
    to: &File,
    must_keep: &str,
) -> Result<Vec<String>> {
    let mut missed = Vec::new();
    let names =
        listed_names(|names| rustix::fs::flistxattr(from, rustix::buffer::spare_capacity(names)))
            .with_context(|| format!("can't read the extended attributes of {}", image.display()))?;
    let mut lists = Vec::new();
    for name in names {
        if SYSTEM_ATTRIBUTES.contains(&name.as_slice()) || name == must_keep.as_bytes() {
            continue;
        }
        if ACCESS_ATTRIBUTES.contains(&name.as_slice()) {
            lists.push(name);
        } else if let Err(e) = copy_xattr(from, to, &name) {
            missed.push(format!(
                "the extended attribute {:?} could not be kept: {e}",
                String::from_utf8_lossy(&name)
            ));
        }
    }
    copy_quarantine(from, to, must_keep)
        .with_context(|| format!("can't copy the quarantine of {}", image.display()))?;
    let gid = from.metadata()?.gid();
    let group = if to.metadata()?.gid() == gid {
        Ok(())
    } else {
        std::os::unix::fs::fchown(to, None, Some(gid))
    };
    missed.extend(give_access(from, image, to, &lists, group)?);
    Ok(missed)
}

/// Opens `to`, until now its owner's alone, to whom `from` is open to: its
/// access list, kept in the attributes `lists` or by the system, then its
/// permission bits. `group` is whether `to` has the group of `from` already:
/// an access list and the bits both give rights to whatever group a file has.
///
/// The list comes before the bits, for an entry of it can deny what they give.
/// Without the group its members are others to `to`, and get no more than they
/// had. Returns what was lost, in words.
fn give_access(
    from: &File,
    image: &Path,
    to: &File,
    lists: &[Vec<u8>],
    group: io::Result<()>,
) -> Result<Option<String>> {
    let failed = || format!("can't copy the access rules of {}", image.display());
    let mut mode = from.metadata()?.mode() & 0o7777;
    let mut lost = None;
    match group {
        Ok(()) => {
            for name in lists {
                copy_xattr(from, to, name).with_context(failed)?;
            }
        }
        Err(e) if lists.is_empty() => {
            let others = mode & (mode >> 3) & 0o007;
            let and_others = if others == mode & 0o007 {
                ""
            } else {
                ", and others have only what it had too"
            };
            mode = mode & !0o2077 | others;
            lost = Some(format!(
                "the image's group could not be kept ({e}), so its group has no access any \
                 more{and_others}"
            ));
        }
        Err(e) => {
            // The list speaks of that group, and may deny it something. The words
            // say what was not done, not who has access: a server's own list may
            // still hold what the folder handed down.
            mode &= !0o2077;
            lost = Some(format!(
                "the image's group could not be kept ({e}), nor its access list without it, so \
                 what its group, others and those the list named could do was not carried over"
            ));
        }
    }
    super::copy_access_rules(from, to).with_context(failed)?;
    to.set_permissions(fs::Permissions::from_mode(mode))
        .context("can't set the permissions of the new file")?;
    Ok(lost)
}

/// Gives `to` the attribute `attribute` of `from`, if it has it, and reads it
/// back.
fn copy_quarantine(from: &File, to: &File, attribute: &str) -> io::Result<()> {
    let of = |file: &File| match xattr_of(file, attribute.as_bytes(), MAX_QUARANTINE_LEN) {
        // A file system without attributes.
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::NOTSUP.raw_os_error()) => Ok(None),
        other => other,
    };
    let Some(mark) = of(from)? else {
        return Ok(());
    };
    rustix::fs::fsetxattr(to, attribute, &mark, XattrFlags::empty())?;
    if of(to)?.as_ref() != Some(&mark) {
        return Err(io::Error::other("it isn't on the new file afterwards"));
    }
    Ok(())
}

/// Copies the extended attribute `name`, whatever its size.
fn copy_xattr(from: &File, to: &File, name: &[u8]) -> io::Result<()> {
    let text = OsStr::from_bytes(name);
    let len = rustix::fs::fgetxattr(from, text, &mut [0u8; 0])?;
    // One that grew since fails, and one that is gone is nothing to copy.
    if let Some(value) = xattr_of(from, name, len.max(1))? {
        rustix::fs::fsetxattr(to, text, &value, XattrFlags::empty())?;
    }
    Ok(())
}

/// Puts the file `from` in the place of `to`, in one step: whatever happens,
/// `to` names the one or the other. An error doesn't say which: a server can do
/// it and lose the answer.
pub(crate) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/// Whether `e` from [`replace`] can come from the replaced file being open:
/// never on Unix.
pub(crate) fn replaces_only_closed(_e: &io::Error) -> bool {
    false
}

/// Makes a [`replace`] of `path` durable: its folder holds the name.
pub(crate) fn sync_replaced(path: &Path) -> io::Result<()> {
    let folder = path
        .parent()
        .ok_or_else(|| io::Error::other("no folder to flush"))?;
    full_sync(&File::open(folder)?)
}

/// Runs `cancel`, on a thread of its own, each time the user interrupts this
/// process (Ctrl-C, or SIGTERM), which then no longer ends it.
pub(crate) fn on_interrupt(cancel: impl Fn() + Send + Sync + 'static) -> io::Result<()> {
    let mut signals = Signals::new([SIGINT, SIGTERM])?;
    std::thread::Builder::new()
        .name("interrupts".into())
        .spawn(move || signals.forever().for_each(|_| cancel()))?;
    Ok(())
}

/// The device a file lives on: a mount point is on another device than its
/// parent once something is mounted there.
fn device(meta: &Metadata) -> io::Result<u64> {
    Ok(meta.dev())
}

/// Every mount point form is accepted before anything is resolved: a Unix
/// mount point is any directory, and what is wrong with one is found when it
/// is checked ([`check_mountpoint`]).
#[allow(clippy::unnecessary_wraps)] // the Windows side refuses forms
pub(crate) fn mountpoint_form(_mountpoint: &Path) -> Result<()> {
    Ok(())
}

/// What [`is_mounted`] compares against: the device of the mount point's
/// parent, taken before anything is mounted.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MountWatch {
    parent_dev: u64,
}

/// Checks the mount point before mounting and returns what [`is_mounted`]
/// needs to see the mount appear.
///
/// Any existing directory works; a missing one only where the system
/// creates it itself (macOS: directly under its volumes folder, plan D14
/// rev1).
pub(crate) fn check_mountpoint(mountpoint: &Path) -> Result<MountWatch> {
    let parent = mountpoint
        .parent()
        .ok_or_else(|| anyhow!("can't mount on {}", mountpoint.display()))?;
    let parent_dev =
        device(&fs::metadata(parent).with_context(|| format!("can't use {}", parent.display()))?)
            .with_context(|| format!("can't use {}", parent.display()))?;
    match fs::metadata(mountpoint) {
        Ok(m) if !m.is_dir() => bail!("{} is not a directory", mountpoint.display()),
        Ok(m) if device(&m)? != parent_dev => {
            bail!("{} is already a mount point", mountpoint.display())
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound && system_creates_mountpoint_in(parent) => {}
        Err(e) => return Err(e).with_context(|| format!("can't use {}", mountpoint.display())),
    }
    Ok(MountWatch { parent_dev })
}

/// Whether the mount point is on its own device now (the kernel finished
/// mounting, which happens only after FUSE `init` was answered).
pub(crate) fn is_mounted(mountpoint: &Path, watch: &MountWatch) -> bool {
    fs::metadata(mountpoint)
        .ok()
        .and_then(|m| device(&m).ok())
        .is_some_and(|dev| dev != watch.parent_dev)
}

/// How a crashed child ended, for a message: `SIGABRT`, `exit code 101`.
pub(crate) fn describe_exit(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    let Some(sig) = status.signal() else {
        return status.to_string();
    };
    let named = [
        (Signal::ABORT, "SIGABRT"),
        (Signal::SEGV, "SIGSEGV"),
        (Signal::BUS, "SIGBUS"),
        (Signal::ILL, "SIGILL"),
        (Signal::FPE, "SIGFPE"),
        (Signal::TRAP, "SIGTRAP"),
        (Signal::SYS, "SIGSYS"),
        (Signal::KILL, "SIGKILL"),
        (Signal::TERM, "SIGTERM"),
        (Signal::INT, "SIGINT"),
        (Signal::HUP, "SIGHUP"),
        (Signal::PIPE, "SIGPIPE"),
    ];
    named
        .iter()
        .find(|(s, _)| s.as_raw() == sig)
        .map_or_else(|| format!("signal {sig}"), |(_, name)| (*name).to_owned())
}

/// A host name as the bytes the image stores: Unix names are bytes already.
pub(crate) fn name_bytes(name: &OsStr) -> io::Result<Vec<u8>> {
    Ok(name.as_bytes().to_vec())
}

/// Identity `(st_dev, st_ino)` and link count of the item `meta` describes
/// (read without following a symlink). `path` is unused here.
pub(crate) fn identity(_path: &Path, meta: &Metadata) -> io::Result<Identity> {
    Ok(Identity {
        id: (meta.dev(), meta.ino()),
        links: meta.nlink(),
    })
}

/// The owner import acts as: the effective user and group.
pub(crate) fn effective_owner() -> Owner {
    Owner {
        uid: rustix::process::geteuid().as_raw(),
        gid: rustix::process::getegid().as_raw(),
    }
}

/// The owner of a host item.
pub(crate) fn owner_of(meta: &Metadata) -> Owner {
    Owner {
        uid: meta.uid(),
        gid: meta.gid(),
    }
}

/// The permission bits of a host item, setuid/setgid/sticky included.
pub(crate) fn mode(meta: &Metadata) -> u16 {
    // The mask leaves 12 bits.
    (meta.mode() & 0o7777) as u16
}

/// Access time of a host item.
pub(crate) fn atime(meta: &Metadata) -> Option<Timestamp> {
    Some(stat_ts(meta.atime(), meta.atime_nsec()))
}

/// Modification time of a host item.
pub(crate) fn mtime(meta: &Metadata) -> Option<Timestamp> {
    Some(stat_ts(meta.mtime(), meta.mtime_nsec()))
}

fn stat_ts(secs: i64, nanos: i64) -> Timestamp {
    Timestamp {
        secs,
        // `stat` keeps nanoseconds in 0..1e9.
        nanos: nanos.clamp(0, 999_999_999) as u32,
    }
}

/// Where the symlink at `path` points, as the bytes the image stores.
pub(crate) fn symlink_target(path: &Path) -> io::Result<Vec<u8>> {
    Ok(std::fs::read_link(path)?.as_os_str().as_bytes().to_vec())
}

/// Identity and link count of an open file, whatever names it has now.
pub(crate) fn identity_of(file: &File) -> io::Result<Identity> {
    let meta = file.metadata()?;
    Ok(Identity {
        id: (meta.dev(), meta.ino()),
        links: meta.nlink(),
    })
}

/// The kind and device number of a fifo or device node, `None` for anything
/// else.
pub(crate) fn special_kind(meta: &Metadata) -> Option<(FileKind, u64)> {
    let ft = meta.file_type();
    let kind = if ft.is_fifo() {
        FileKind::Fifo
    } else if ft.is_char_device() {
        FileKind::CharDevice
    } else if ft.is_block_device() {
        FileKind::BlockDevice
    } else {
        return None;
    };
    Some((kind, meta.rdev()))
}

/// The names of `path`'s extended attributes, not following a symlink.
pub(crate) fn xattr_names(path: &Path) -> io::Result<Vec<Vec<u8>>> {
    listed_names(|names| rustix::fs::llistxattr(path, rustix::buffer::spare_capacity(names)))
}

/// The names `list` puts into the buffer it is given, one after the other.
fn listed_names(
    list: impl Fn(&mut Vec<u8>) -> rustix::io::Result<usize>,
) -> io::Result<Vec<Vec<u8>>> {
    let mut cap = 4096;
    loop {
        let mut names = Vec::with_capacity(cap);
        match list(&mut names) {
            Ok(_) => {
                return Ok(names
                    .split(|&b| b == 0)
                    .filter(|n| !n.is_empty())
                    .map(<[u8]>::to_vec)
                    .collect());
            }
            Err(rustix::io::Errno::RANGE) if cap < (1 << 24) => cap *= 16,
            // A file system without extended attributes.
            Err(rustix::io::Errno::NOTSUP) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        }
    }
}

/// The value of extended attribute `name` of `path`, not following a
/// symlink; `None` if it is gone. A value longer than `limit` fails with an
/// error [`xattr_too_large`] recognises.
pub(crate) fn xattr_value(path: &Path, name: &[u8], limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut value = Vec::with_capacity(limit);
    let buffer = rustix::buffer::spare_capacity(&mut value);
    let read = rustix::fs::lgetxattr(path, OsStr::from_bytes(name), buffer);
    if_there(read.map(|_| value))
}

/// As [`xattr_value`], of an open file.
fn xattr_of(file: &File, name: &[u8], limit: usize) -> io::Result<Option<Vec<u8>>> {
    let mut value = Vec::with_capacity(limit);
    let buffer = rustix::buffer::spare_capacity(&mut value);
    let read = rustix::fs::fgetxattr(file, OsStr::from_bytes(name), buffer);
    if_there(read.map(|_| value))
}

/// `None` for an attribute that isn't there.
fn if_there(read: rustix::io::Result<Vec<u8>>) -> io::Result<Option<Vec<u8>>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(e) if e == NO_ATTRIBUTE => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Whether `e` from [`xattr_value`] says the value is longer than the limit.
pub(crate) fn xattr_too_large(e: &io::Error) -> bool {
    e.raw_os_error() == Some(rustix::io::Errno::RANGE.raw_os_error())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_serving_default_is_the_default_backend() {
        assert_eq!(serving_default().name(), DEFAULT_BACKEND);
    }

    /// `image` in a new folder, holding a few bytes, with the bits `mode`.
    fn image(mode: u32) -> (tempfile::TempDir, std::path::PathBuf, File) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        fs::write(&path, "image").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        let file = File::open(&path).unwrap();
        (dir, path, file)
    }

    fn bits(file: &File) -> u32 {
        file.metadata().unwrap().mode() & 0o7777
    }

    /// Dresses new files as `from`, one after the other, while another thread
    /// asks `open_to_strangers` of each all the time.
    fn watch_dressing(
        (path, from): (&Path, &File),
        open_to_strangers: impl Fn(&Path, &File) -> bool + Sync,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let mut looks = 0_u32;
        for _ in 0..400 {
            let new = path.with_extension("new");
            let to = super::super::create_private(&new).unwrap();
            let seen_from = to.try_clone().unwrap();
            let dressed = AtomicBool::new(false);
            looks += std::thread::scope(|s| {
                let watcher = s.spawn(|| {
                    let mut looks = 0;
                    while !dressed.load(Ordering::Acquire) {
                        assert!(
                            !open_to_strangers(&new, &seen_from),
                            "it was open meanwhile"
                        );
                        looks += 1;
                    }
                    looks
                });
                let missed = copy_attributes(from, path, &to, "com.apple.quarantine").unwrap();
                dressed.store(true, Ordering::Release);
                assert!(missed.is_empty(), "{missed:?}");
                watcher.join().unwrap()
            });
            assert_eq!(bits(&to), bits(from));
            fs::remove_file(&new).unwrap();
        }
        assert!(looks > 400, "it was hardly looked at: {looks}");
    }

    /// `to` never has rights for a group that is not the image's: an access
    /// list gives them as soon as it is set.
    // only-on: linux: an access list that sets the group's bits
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_file_is_never_open_to_the_callers_own_group() {
        let (_dir, path, from) = image(0o640);
        let own = from.metadata().unwrap().gid();
        let mut groups = rustix::process::getgroups().unwrap();
        if rustix::process::geteuid().is_root() {
            groups.push(rustix::process::Gid::from_raw(1));
        }
        let Some(other) = groups.into_iter().map(|g| g.as_raw()).find(|&g| g != own) else {
            eprintln!("not tested: this user is in one group only");
            return;
        };
        std::os::unix::fs::fchown(&from, None, Some(other)).unwrap();
        give_list(&from);
        watch_dressing((&path, &from), |_, new| {
            let meta = new.metadata().unwrap();
            meta.mode() & 0o070 != 0 && meta.gid() != other
        });
    }

    /// The access list `u::rw-,u:65534:r--,g::r--,m::r--,o::---`.
    #[cfg(target_os = "linux")]
    fn give_list(file: &File) {
        let mut list = 2_u32.to_le_bytes().to_vec();
        for (tag, perm, id) in [
            (0x01_u16, 6_u16, u32::MAX),
            (0x02, 4, 65534),
            (0x04, 4, u32::MAX),
            (0x10, 4, u32::MAX),
            (0x20, 0, u32::MAX),
        ] {
            list.extend(tag.to_le_bytes());
            list.extend(perm.to_le_bytes());
            list.extend(id.to_le_bytes());
        }
        rustix::fs::fsetxattr(file, LIST, &list, XattrFlags::empty()).unwrap();
    }

    #[cfg(target_os = "linux")]
    const LIST: &str = "system.posix_acl_access";

    /// `to` is never open to somebody whom an entry of the image's list denies
    /// what its bits give. The denied one here is everybody, the test's own user
    /// too: a file that has the bits must not open.
    // only-on: macos: access control lists with entries that deny
    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_file_is_never_open_to_somebody_its_list_denies() {
        let (_dir, path, from) = image(0o644);
        let denied = Command::new("/bin/chmod")
            .args(["+a", "everyone deny read"])
            .arg(&path)
            .status();
        assert!(denied.unwrap().success());
        assert!(File::open(&path).is_err());
        watch_dressing((&path, &from), |path, new| {
            bits(new) & 0o044 != 0 && File::open(path).is_ok()
        });
    }

    /// Where the image's group can't be kept its members are others to the new
    /// file, and must not get more as such than they had.
    #[test]
    fn without_its_group_the_new_file_gives_nobody_more() {
        for (mode, left, says_others) in [
            (0o640, 0o600, false),
            (0o644, 0o604, false),
            (0o604, 0o600, true),
            (0o647, 0o604, true),
            (0o2755, 0o705, false),
        ] {
            let (_dir, path, from) = image(mode);
            let to = super::super::create_private(&path.with_extension("new")).unwrap();
            let refused = Err(io::ErrorKind::PermissionDenied.into());
            let lost = give_access(&from, &path, &to, &[], refused)
                .unwrap()
                .unwrap();
            assert_eq!(bits(&to), left, "{mode:o}: {lost}");
            assert_eq!(lost.contains("and others have only"), says_others, "{lost}");
        }
    }

    // only-on: linux: an access list kept as an extended attribute
    #[cfg(target_os = "linux")]
    #[test]
    fn without_its_group_an_image_with_a_list_is_its_owners_alone() {
        let (_dir, path, from) = image(0o644);
        give_list(&from);
        let lists = [LIST.as_bytes().to_vec()];
        let to = super::super::create_private(&path.with_extension("new")).unwrap();
        let refused = Err(io::ErrorKind::PermissionDenied.into());
        let lost = give_access(&from, &path, &to, &lists, refused)
            .unwrap()
            .unwrap();
        assert!(
            lost.contains("those the list named could do was not carried over"),
            "{lost}"
        );
        assert_eq!(bits(&to), 0o600);
        let mut none = [0_u8; 0];
        let list = rustix::fs::fgetxattr(&to, LIST, &mut none);
        assert_eq!(list, Err(NO_ATTRIBUTE));
    }
}
