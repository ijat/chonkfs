//! Windows: the mount is served through Dokany 2 (`chonkfs-mount-dokany`),
//! the one serving backend, and a mount point is a drive letter (M6 D4). What
//! the commands ask of the OS is answered here: which letter is free and when
//! a mount appears, how a serving process is told to stop (its named stop
//! event) and what `--force` adds, how a background child is detached so it
//! outlives the starting session, the quarantine of an image, and what import
//! reads of the host.

use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chonkfs_core::Owner;
use chonkfs_mount_dokany::DokanyBackend;
use chonkfs_registry::entry::{self as registry, Entry};
use chonkfs_vfs::{FileKind, MountBackend, ServingBackend, Timestamp, UnmountOutcome};
use chonkfs_win32::{
    DetachedChild, FileOwner, StopRequest, create_stream, drive_letter_in_use,
    file_supports_named_streams, open_stream, request_stop, spawn_with_own_handles,
    supports_named_streams,
};
use winapi_util::{Handle, file::information};

use super::{Identity, motw, system_ts};

/// The backend used when none is named.
pub(crate) const DEFAULT_BACKEND: &str = "dokany";

/// Every backend, in the order `--help` lists them.
pub(crate) const BACKENDS: &[MountBackend] = &[MountBackend::Serving(&DokanyBackend)];

/// The serving backend that ends mounts here: `chonkfs eject --force` removes
/// the drive through it, since registry entries record no backend and Windows
/// has one serving backend.
pub(crate) fn serving_default() -> &'static dyn ServingBackend {
    &DokanyBackend
}

/// The serving process has closed the image and removed its entry: only now
/// may closing a foreground mount's console end the process (Windows ends it
/// when the console handler returns, so the handler waits for this).
pub(crate) fn finished_serving() {
    chonkfs_mount_dokany::console_finished();
}

/// What `chonkfs mount --help` says about `fsync` (a sentence).
pub(crate) const MOUNT_FSYNC_HELP: &str = "An application's `fsync` (`FlushFileBuffers`) commits at once, so a program that syncs often is as slow as a commit; `chonkfs eject` also commits, and with `--sync` every change commits before it returns.";

/// Help of the mount point argument.
pub(crate) const MOUNTPOINT_HELP: &str =
    "A free drive letter such as X: (required; a folder or network path can't be a mount point)";

/// Help of `--log-file`.
pub(crate) const LOG_FILE_HELP: &str = "Log file of a background mount (default: <image name>.log in chonkfs's logs folder, %LOCALAPPDATA%\\chonkfs\\logs)";

/// Help of `eject --force`.
pub(crate) const EJECT_FORCE_HELP: &str = "Also remove the drive through Dokany when the serving process can't be told to stop (it runs in another session). Files open on the volume lose access at every eject";

/// What `eject` adds when a mount's daemon is gone: Windows keeps listing a
/// drive Dokany still holds.
pub(crate) fn gone_mount_note(mountpoint: &Path) -> String {
    let letter = mountpoint
        .to_str()
        .and_then(|m| m.chars().next())
        .unwrap_or('X');
    format!(
        "if Windows still lists {letter}:, remove it with `dokanctl /u {letter}:` from an \
         administrator prompt (Dokany's own tool)"
    )
}

/// The mount point form the CLI takes: one drive letter (`X:`, `X:\`), checked
/// from the text alone, before any path is resolved (M6 D4). A folder, a
/// network path and a `\\?\` path are refused: only the letter form was
/// stress-tested against Dokany, and nothing derived from user text may reach
/// the mount options.
pub(crate) fn mountpoint_form(mountpoint: &Path) -> Result<()> {
    if registry::drive_root(mountpoint).is_some() {
        return Ok(());
    }
    bail!(
        "{} can't be a mount point on Windows: give a free drive letter such as X:",
        mountpoint.display()
    )
}

/// The drive letter (upper case) of a normalized mount point `X:\`.
fn letter_of(mountpoint: &Path) -> Option<u8> {
    match mountpoint.to_str()?.as_bytes() {
        [letter, b':', b'\\'] if letter.is_ascii_alphabetic() => Some(letter.to_ascii_uppercase()),
        _ => None,
    }
}

/// What [`is_mounted`] watches: the drive letter being mounted.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MountWatch {
    letter: u8,
}

/// Checks the mount point before mounting: it must be a free drive letter.
/// Asked of the object manager alone (`GetLogicalDrives`), never of a file
/// system, so a letter held by a dead or hung daemon can't block it (T3).
pub(crate) fn check_mountpoint(mountpoint: &Path) -> Result<MountWatch> {
    let Some(letter) = letter_of(mountpoint) else {
        bail!(
            "can't mount on {}: give a free drive letter such as X:",
            mountpoint.display()
        );
    };
    if drive_letter_in_use(letter) {
        bail!(
            "drive {}: is already in use; give a free drive letter",
            char::from(letter)
        );
    }
    Ok(MountWatch { letter })
}

/// Whether the letter is in use now, which is when Dokany has defined the
/// drive. The mount point text isn't consulted (the letter was read once).
pub(crate) fn is_mounted(_mountpoint: &Path, watch: &MountWatch) -> bool {
    drive_letter_in_use(watch.letter)
}

/// Ends the mount `entry` records by asking its serving process to stop,
/// through its named stop event (`chonkfs-win32`). Never terminates a
/// process (T1). Open files lose access at the stop whatever `force` says
/// (D7), so there is no "busy". With `force`, a process that can't be reached
/// (another session) is not the end of it: the drive is removed through
/// Dokany from here, and the daemon, seeing its volume removed, closes the
/// image cleanly.
pub(crate) fn end_mount(entry: &Entry, force: bool) -> UnmountOutcome {
    let Ok(pid) = u32::try_from(entry.pid) else {
        return UnmountOutcome::Failed(format!("the registered pid {} is not valid", entry.pid));
    };
    let mountpoint = &entry.mountpoint;
    let unreached = match request_stop(pid) {
        Ok(StopRequest::Sent) => return UnmountOutcome::Done,
        Ok(StopRequest::NoListener) => format!(
            "the process serving {} (pid {pid}) can't be reached from this session",
            mountpoint.display()
        ),
        Err(e) => format!(
            "can't ask the process serving {} (pid {pid}) to stop: {e}",
            mountpoint.display()
        ),
    };
    if !force {
        return UnmountOutcome::Failed(unreached);
    }
    match serving_default().unmount(mountpoint, true) {
        UnmountOutcome::Failed(why) => UnmountOutcome::Failed(format!(
            "{unreached}, and removing the drive through Dokany failed: {why}"
        )),
        other => other,
    }
}

/// `DETACHED_PROCESS`: no console, so nothing from the starting terminal
/// (Ctrl-C, Ctrl-Break, its closing) reaches the child.
const DETACHED_PROCESS: u32 = 0x0000_0008;
/// `CREATE_NEW_PROCESS_GROUP`: the child is not in the starter's group.
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// `CREATE_BREAKAWAY_FROM_JOB`: the child leaves the starter's job object, so
/// it is not ended when the job is (an SSH session's end closes its job and
/// ends everything in it: an unplanned kill of a serving process).
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
/// `ERROR_ACCESS_DENIED`: what a spawn with `CREATE_BREAKAWAY_FROM_JOB` fails
/// with when the starter's job forbids breakaway.
const ERROR_ACCESS_DENIED: i32 = 5;

/// What the parent tells the user when the child could not leave the job.
const NO_BREAKAWAY: &str = "this session's job object forbids leaving it, so the mount ends when \
     this session ends (or when the job does)";

/// The serving child of a background mount, as the starter sees it.
pub(crate) type Detached = DetachedChild;

/// Starts the serving child of a background mount, detached: no console, its
/// own process group, and out of the starter's job so that it outlives the
/// session (D8). A job that forbids breakaway (`ERROR_ACCESS_DENIED` from the
/// spawn, and only that) gets a second spawn without the flag, and the
/// returned warning says the mount then ends with the session.
///
/// The child gets exactly three handles: stdin from `NUL` (or a pipe holding
/// `input`), stdout into a pipe
/// the starter reads (`READY` or `ERROR: ...`), stderr into `log`. It does not
/// inherit anything else the starter holds. Handle inheritance of a plain
/// spawn would hand it every inheritable handle, and a caller that captured
/// this process's output (an SSH session, a script, a test, an app) would see
/// that output stay open until the mount ends, as if `mount` hung (F1 of M6
/// step 8). Only `cmd`'s program and arguments are used; the signature is
/// Unix's, which sets the standard handles on `cmd`.
pub(crate) fn spawn_detached(
    cmd: &mut Command,
    log: File,
    input: Option<&[u8]>,
) -> io::Result<(Detached, Option<String>)> {
    let program = Path::new(cmd.get_program());
    let args: Vec<OsString> = cmd.get_args().map(OsStr::to_owned).collect();
    let (child, breakaway) =
        spawn_with_fallback(|flags| spawn_with_own_handles(program, &args, &log, flags, input))?;
    Ok((child, (!breakaway).then(|| NO_BREAKAWAY.to_owned())))
}

/// Spawns with the breakaway flag; on `ERROR_ACCESS_DENIED` and nothing else,
/// again without it. Returns the child and whether it broke away.
fn spawn_with_fallback<T>(mut spawn: impl FnMut(u32) -> io::Result<T>) -> io::Result<(T, bool)> {
    let base = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    match spawn(base | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(child) => Ok((child, true)),
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
            spawn(base).map(|child| (child, false))
        }
        Err(e) => Err(e),
    }
}

/// Keeps what is typed off the console until dropped.
pub(crate) type HiddenInput = chonkfs_win32::EchoOff;

/// Turns off the echo of the console standard input is.
pub(crate) fn hide_input() -> io::Result<HiddenInput> {
    chonkfs_win32::echo_off()
}

/// Whether the volume the new key file at `path` is on keeps access lists: FAT
/// and exFAT (a USB stick) don't, so anyone who can reach the file can read it.
pub(crate) fn keeps_permissions(path: &Path) -> io::Result<bool> {
    chonkfs_win32::keeps_permissions(path)
}

/// Detaches the serving child from inside the child: nothing to do, the
/// spawn flags did it ([`spawn_detached`]).
pub(crate) fn detach_self() -> Result<(), String> {
    Ok(())
}

/// Asks a child that never became ready to end: sets its stop event, if it
/// has made one. Never terminates it (T1); a child with no event is left
/// alone.
pub(crate) fn ask_child_to_stop(pid: u32) {
    let _ = request_stop(pid);
}

/// A supervised child gets no grace: Windows has no SIGTERM for a child
/// without a console, and it never writes the image or serves a mount.
pub(crate) const TERM_GRACE: Duration = Duration::ZERO;

/// The owner of a new volume's root directory and of imported items: 0/0.
/// chonkfs checks no permissions, so it only decides what `ls -l` shows
/// where the image is mounted on Unix.
pub(crate) fn volume_owner() -> Owner {
    Owner { uid: 0, gid: 0 }
}

/// Refuses an image whose `Zone.Identifier` stream (Mark-of-the-Web) isn't
/// plainly local, intranet or trusted (M6 D9), before anything opens it.
/// Windows has no quarantine attribute to hand on, so an allowed image
/// returns `None`.
///
/// No stream is the usual case and mounts. Anything else but a clean zone 0, 1
/// or 2 refuses, including a stream that can't be read: chonkfs can't tell
/// what Windows would make of it, so any doubt fails closed. The one read
/// error that is no mark is a volume without named streams (FAT, exFAT; Q39),
/// which can't hold one ([`unreadable_mark`]). Only `mount` and
/// `import` call this; `check`, `info` and the rest don't.
pub(crate) fn quarantine_of(image: &Path, _attribute: &str) -> Result<Option<Vec<u8>>> {
    let file = match File::open(mark_stream(image)) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return unreadable_mark(image, &e, supports_named_streams),
    };
    let mut bytes = Vec::new();
    // One byte past the cap tells the verdict the stream is too long.
    if let Err(e) = file
        .take(motw::MAX_STREAM_LEN as u64 + 1)
        .read_to_end(&mut bytes)
    {
        bail!(
            "can't read the Mark-of-the-Web of {}, so it isn't mounted or imported into: {e}. {UNBLOCK}",
            image.display()
        );
    }
    match motw::zone_verdict(&bytes) {
        Ok(motw::Allowed) => Ok(None),
        Err(refusal) => bail!(
            "{} carries a Mark-of-the-Web from the Internet or one chonkfs can't read as local ({refusal}), so it isn't mounted or imported into. {UNBLOCK}",
            image.display()
        ),
    }
}

/// What a stream that can't be opened (an error other than not-found) means
/// for `image`: on a volume without named streams (FAT, exFAT) there can be no
/// mark, so the image is unmarked; on one with them, or when that can't be
/// told, the image is refused (fail closed). `streams` answers whether the
/// volume under a path holds named streams (a seam for the tests).
fn unreadable_mark(
    image: &Path,
    error: &io::Error,
    streams: impl FnOnce(&Path) -> io::Result<bool>,
) -> Result<Option<Vec<u8>>> {
    if matches!(streams(image), Ok(false)) {
        return Ok(None);
    }
    bail!(
        "can't read the Mark-of-the-Web of {}, so it isn't mounted or imported into: {error}. {UNBLOCK}",
        image.display()
    )
}

/// The most a `Zone.Identifier` stream is copied of: far more than a mount
/// would accept.
const MAX_COPIED_MARK: u64 = 1024 * 1024;

/// The stream that holds the Mark-of-the-Web.
const MARK: &str = "Zone.Identifier";

/// The `Zone.Identifier` stream of the open `file`, whatever it says; `None` if
/// it has none or its volume can't hold one.
fn mark_of(file: &File) -> io::Result<Option<Vec<u8>>> {
    let stream = match open_stream(file, MARK) {
        Ok(stream) => stream,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) if matches!(file_supports_named_streams(file), Ok(false)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    stream.take(MAX_COPIED_MARK + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_COPIED_MARK {
        return Err(io::Error::other("it is longer than 1 MiB"));
    }
    Ok(Some(bytes))
}

fn mark_stream(path: &Path) -> OsString {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":");
    stream.push(MARK);
    stream
}

/// Whether the file system `path` is on keeps access lists that only Linux's
/// NFS client shows: not a question here.
#[allow(clippy::unnecessary_wraps)] // the Linux side can fail
pub(crate) fn keeps_nfs4_lists(_path: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Creates the file `path`, which must not exist, open to this user alone:
/// nothing its folder's access rules hand down applies to it.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    chonkfs_win32::create_private(path)
}

/// Why the caller may not replace `file`, open from `path`: it isn't its own,
/// as every file it creates is. Follows the file's name in a message.
pub(crate) fn not_the_callers(path: &Path, file: &File) -> io::Result<Option<String>> {
    Ok(match chonkfs_win32::owner_of(file)? {
        FileOwner::Caller => None,
        FileOwner::Administrators => {
            let path = registry::normalize(path).unwrap_or_else(|_| path.to_owned());
            let user = std::env::var("USERNAME").unwrap_or_else(|_| "YOUR-NAME".into());
            Some(administrators_own(&path, &user))
        }
        FileOwner::Other => Some(super::ANOTHER_USERS.to_owned()),
    })
}

/// What is said of a file the administrators own as a group: there is no such
/// user to log in as, and which of them made it can't be told.
fn administrators_own(path: &Path, user: &str) -> String {
    format!(
        "belongs to this PC's administrators as a group, as everything made in an elevated \
         prompt does: run this in an elevated prompt (Run as administrator), or make the file \
         yours there first with: icacls \"{}\" /setowner \"{user}\"",
        path.display()
    )
}

/// Fails if the caller can't create files in `folder`: opens it with exactly
/// that right, and makes nothing.
pub(crate) fn folder_writable(folder: &Path) -> io::Result<()> {
    const FILE_ADD_FILE: u32 = 0x2;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    File::options()
        .access_mode(FILE_ADD_FILE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(folder)
        .map(drop)
}

/// `FILE_FLAG_OPEN_REPARSE_POINT`.
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Opens the file at `path` for reading: `path` itself if it is a link.
pub(crate) fn open_itself(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Gives the new file `to` the Mark-of-the-Web, the owner and the access rules
/// of the open image `from`, which messages call `image`, or fails: without the
/// mark the file would pass for a local one, and with other rules it might be
/// open to more people. Both are open files, since their names may lead
/// elsewhere by now.
pub(crate) fn copy_attributes(
    from: &File,
    image: &Path,
    to: &File,
    _must_keep: &str,
) -> Result<Vec<String>> {
    let failed = || format!("can't copy the Mark-of-the-Web of {}", image.display());
    if let Some(mark) = mark_of(from).with_context(failed)? {
        create_stream(to, MARK)
            .and_then(|mut stream| stream.write_all(&mark))
            .with_context(failed)?;
        if mark_of(to).with_context(failed)?.as_ref() != Some(&mark) {
            bail!(failed());
        }
    }
    // Last: they may forbid what was done above.
    chonkfs_win32::copy_access(from, to)
        .with_context(|| format!("can't copy the access rules of {}", image.display()))?;
    Ok(Vec::new())
}

/// Flushes `file` to stable storage.
pub(crate) fn full_sync(file: &File) -> io::Result<()> {
    file.sync_all()
}

/// Whoever may delete in the folder may delete the file here, whatever rules it
/// took over.
#[allow(clippy::unnecessary_wraps)] // the macOS side can fail
pub(crate) fn allow_removal(_file: &File) -> io::Result<()> {
    Ok(())
}

/// Puts the file `from` in the place of `to`, in one step: whatever happens,
/// `to` names the one or the other. An error doesn't say which: a server can do
/// it and lose the answer.
pub(crate) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::rename(from, to)
}

/// `ERROR_SHARING_VIOLATION`.
const ERROR_SHARING_VIOLATION: i32 = 32;

/// Whether `e` from [`replace`] can come from the replaced file being open:
/// NTFS replaces an open file, FAT and exFAT don't.
pub(crate) fn replaces_only_closed(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
    )
}

/// Makes a [`replace`] of `path` durable. Windows has no folder flush; the
/// file's own flush writes the file system's log up to its last change, the
/// new name.
pub(crate) fn sync_replaced(path: &Path) -> io::Result<()> {
    File::options().write(true).open(path)?.sync_all()
}

/// Runs `cancel`, on another thread, each time the user interrupts this
/// process (Ctrl-C, Ctrl-Break), which then no longer ends it.
pub(crate) fn on_interrupt(cancel: impl Fn() + Send + Sync + 'static) -> io::Result<()> {
    chonkfs_win32::on_interrupt(cancel)
}

/// How to clear a Mark-of-the-Web, once the image is trusted.
const UNBLOCK: &str = "If you trust the image, run `Unblock-File <image>` in PowerShell (or untick Unblock in its Properties) and try again";

/// What import says of a symlink or a junction: both are skipped, never
/// followed (their targets are drive paths that mean nothing in a POSIX
/// image, and following one could read outside the source tree).
const LINK_SKIPPED: &str = "symbolic links and junctions are not imported on Windows";

/// A host name as the bytes the image stores: UTF-8 of a valid Unicode name.
/// A name with an unpaired surrogate is refused, never converted lossily.
pub(crate) fn name_bytes(name: &OsStr) -> io::Result<Vec<u8>> {
    name.to_str()
        .map(|n| n.as_bytes().to_vec())
        .ok_or_else(|| io::Error::other("the name is not valid Unicode"))
}

/// Identity (volume serial number, file index) and link count of the item
/// at `path`, which `meta` (read without following links) describes. Opens
/// the item, so a symlink or junction is refused first: it is never opened.
pub(crate) fn identity(path: &Path, meta: &Metadata) -> io::Result<Identity> {
    if meta.file_type().is_symlink() {
        return Err(io::Error::other(LINK_SKIPPED));
    }
    let info = information(&Handle::from_path_any(path)?)?;
    Ok(Identity {
        id: (info.volume_serial_number(), info.file_index()),
        links: info.number_of_links(),
    })
}

/// Identity and link count of an open file, whatever names it has now.
pub(crate) fn identity_of(file: &File) -> io::Result<Identity> {
    let info = information(file)?;
    Ok(Identity {
        id: (info.volume_serial_number(), info.file_index()),
        links: info.number_of_links(),
    })
}

/// The owner import acts as: 0/0 (see [`volume_owner`]).
pub(crate) fn effective_owner() -> Owner {
    volume_owner()
}

/// The owner of a host item: 0/0, whoever owns it on the host.
pub(crate) fn owner_of(_meta: &Metadata) -> Owner {
    volume_owner()
}

/// The permission bits an item gets: directories 0o755, files 0o644, or
/// 0o444 with the read-only attribute.
pub(crate) fn mode(meta: &Metadata) -> u16 {
    mode_of(meta.is_dir(), meta.permissions().readonly())
}

fn mode_of(is_dir: bool, read_only: bool) -> u16 {
    match (is_dir, read_only) {
        (true, _) => 0o755,
        (false, true) => 0o444,
        (false, false) => 0o644,
    }
}

/// Access time of a host item.
pub(crate) fn atime(meta: &Metadata) -> Option<Timestamp> {
    meta.accessed().ok().and_then(system_ts)
}

/// Modification time of a host item.
pub(crate) fn mtime(meta: &Metadata) -> Option<Timestamp> {
    meta.modified().ok().and_then(system_ts)
}

/// Windows items carry no BSD file flags.
pub(crate) fn bsd_flags(_meta: &Metadata) -> u32 {
    0
}

/// Symlinks and junctions are not imported, so nothing is read from one.
pub(crate) fn symlink_target(_path: &Path) -> io::Result<Vec<u8>> {
    Err(io::Error::other(LINK_SKIPPED))
}

/// Windows has no fifos or device nodes to import.
pub(crate) fn special_kind(_meta: &Metadata) -> Option<(FileKind, u64)> {
    None
}

/// Windows items carry no extended attributes chonkfs reads (alternate data
/// streams are not imported).
pub(crate) fn xattr_names(_path: &Path) -> io::Result<Vec<Vec<u8>>> {
    Ok(Vec::new())
}

/// Never called while [`xattr_names`] lists nothing.
pub(crate) fn xattr_value(
    _path: &Path,
    _name: &[u8],
    _limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    Ok(None)
}

/// No value is ever read, so none is too large.
pub(crate) fn xattr_too_large(_e: &io::Error) -> bool {
    false
}

/// First status code of the NTSTATUS error range (`0xC0000005` access
/// violation, `0xC0000409` stack buffer overrun): shown in hex.
const NTSTATUS_ERROR: u32 = 0xC000_0000;

/// How a crashed child ended, for a message: `exit code 1`, `exit code
/// 0xC0000409`.
pub(crate) fn describe_exit(status: ExitStatus) -> String {
    status.code().map_or_else(
        || status.to_string(),
        |code| describe_code(u32::from_ne_bytes(code.to_ne_bytes())),
    )
}

fn describe_code(code: u32) -> String {
    if code >= NTSTATUS_ERROR {
        format!("exit code {code:#010X}")
    } else {
        format!("exit code {code}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crash_codes_read_in_hex_and_plain_codes_in_decimal() {
        assert_eq!(describe_code(0xC000_0005), "exit code 0xC0000005");
        assert_eq!(describe_code(0xC000_0409), "exit code 0xC0000409");
        assert_eq!(describe_code(1), "exit code 1");
        assert_eq!(describe_code(101), "exit code 101");
    }

    #[test]
    fn a_real_exit_status_is_described() {
        use std::os::windows::process::ExitStatusExt;
        assert_eq!(
            describe_exit(ExitStatus::from_raw(0xC000_0409)),
            "exit code 0xC0000409"
        );
        assert_eq!(describe_exit(ExitStatus::from_raw(3)), "exit code 3");
    }

    #[test]
    fn dokany_is_the_default_and_the_only_serving_backend() {
        let names: Vec<_> = BACKENDS.iter().map(MountBackend::name).collect();
        assert_eq!(names, [DEFAULT_BACKEND]);
        assert_eq!(DEFAULT_BACKEND, "dokany");
        assert!(matches!(BACKENDS[0], MountBackend::Serving(_)));
        assert_eq!(serving_default().name(), DEFAULT_BACKEND);
    }

    #[test]
    fn only_a_drive_letter_is_a_mount_point_form() {
        for ok in ["X:", "x:", "X:\\", "x:/", "C:"] {
            assert!(mountpoint_form(Path::new(ok)).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "X",
            "X:\\dir",
            "C:\\Users\\me\\mnt",
            "mnt",
            ".\\X:",
            "\\\\server\\share",
            "\\\\server\\share\\x",
            "\\\\?\\X:\\",
            "\\\\?\\C:\\dir",
            "\\\\.\\X:",
            "XY:",
        ] {
            let err = mountpoint_form(Path::new(bad)).unwrap_err().to_string();
            assert!(err.contains("free drive letter such as X:"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_letter_is_read_from_the_normalized_root_only() {
        assert_eq!(letter_of(Path::new("X:\\")), Some(b'X'));
        assert_eq!(letter_of(Path::new("x:\\")), Some(b'X'));
        for bad in ["X:", "X:\\a", "XY:\\", "1:\\", "C:\\Users"] {
            assert_eq!(letter_of(Path::new(bad)), None, "{bad}");
        }
    }

    #[test]
    fn the_system_drive_is_never_a_free_mount_point() {
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let root = format!("{}\\", system.to_ascii_uppercase());
        let err = check_mountpoint(Path::new(&root)).unwrap_err().to_string();
        assert!(err.contains("already in use"), "{err}");
        let err = check_mountpoint(Path::new("C:\\dir"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("free drive letter"), "{err}");
    }

    #[test]
    fn a_free_letter_is_watched_until_it_is_in_use() {
        // Z: is free on a test machine; if not, the check says so and there is nothing to watch.
        let free = (b'D'..=b'Z')
            .rev()
            .find(|l| !drive_letter_in_use(*l))
            .expect("some letter is free");
        let root = format!("{}:\\", char::from(free));
        let watch = check_mountpoint(Path::new(&root)).unwrap();
        assert!(!is_mounted(Path::new(&root), &watch));
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let in_use = MountWatch {
            letter: system.as_bytes()[0].to_ascii_uppercase(),
        };
        assert!(is_mounted(Path::new(&root), &in_use));
    }

    #[test]
    fn the_gone_note_names_the_letter_and_dokanctl() {
        let note = gone_mount_note(Path::new("X:\\"));
        assert!(note.contains("dokanctl /u X:"), "{note}");
        assert!(note.contains("still lists X:"), "{note}");
    }

    #[test]
    fn breakaway_is_tried_first_and_given_up_only_on_access_denied() {
        let wanted = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB;
        // Allowed: one spawn, with the flag.
        let mut flags = Vec::new();
        let (child, broke_away) = spawn_with_fallback(|f| {
            flags.push(f);
            Ok("child")
        })
        .unwrap();
        assert_eq!((child, broke_away, flags), ("child", true, vec![wanted]));
        // Refused with ERROR_ACCESS_DENIED: a second spawn without the flag.
        let mut flags = Vec::new();
        let (_, broke_away) = spawn_with_fallback(|f| {
            flags.push(f);
            if f & CREATE_BREAKAWAY_FROM_JOB != 0 {
                Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert!(!broke_away);
        assert_eq!(
            flags,
            vec![wanted, DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP]
        );
        // Any other error is reported as it is, with no second spawn.
        let mut tries = 0;
        let err = spawn_with_fallback::<()>(|_| {
            tries += 1;
            Err(io::Error::from_raw_os_error(2))
        })
        .unwrap_err();
        assert_eq!((tries, err.raw_os_error()), (1, Some(2)));
        // A refusal of the second spawn is reported too.
        let err =
            spawn_with_fallback::<()>(|_| Err(io::Error::from_raw_os_error(ERROR_ACCESS_DENIED)))
                .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(ERROR_ACCESS_DENIED));
    }

    #[test]
    fn the_warning_says_the_mount_ends_with_the_session() {
        assert!(
            NO_BREAKAWAY.contains("ends when this session ends"),
            "{NO_BREAKAWAY}"
        );
        assert!(!NO_BREAKAWAY.contains('\n'));
    }

    #[test]
    fn an_unreadable_mark_is_no_mark_only_on_a_volume_that_holds_no_streams() {
        let image = Path::new("X:\\a.chonk");
        let error = io::Error::from_raw_os_error(123);
        // A volume without named streams (FAT, exFAT) can't carry a mark.
        assert!(matches!(
            unreadable_mark(image, &error, |_| Ok(false)),
            Ok(None)
        ));
        // One with streams, or one that can't be asked: refused.
        for answer in [Ok(true), Err(io::Error::from_raw_os_error(5))] {
            let refused = unreadable_mark(image, &error, |_| answer).unwrap_err();
            let said = refused.to_string();
            assert!(said.contains("can't read the Mark-of-the-Web"), "{said}");
            assert!(said.contains("Unblock-File"), "{said}");
        }
    }

    #[test]
    fn the_seam_is_given_the_image_path() {
        let image = Path::new("X:\\a.chonk");
        let error = io::Error::from_raw_os_error(123);
        let mut seen = None;
        let _ = unreadable_mark(image, &error, |p| {
            seen = Some(p.to_owned());
            Ok(false)
        });
        assert_eq!(seen.as_deref(), Some(image));
    }

    #[test]
    fn the_owner_is_zero() {
        let o = volume_owner();
        assert_eq!((o.uid, o.gid), (0, 0));
    }

    #[test]
    fn modes_follow_the_read_only_attribute_and_directories_are_open() {
        assert_eq!(mode_of(false, false), 0o644);
        assert_eq!(mode_of(false, true), 0o444);
        assert_eq!(mode_of(true, false), 0o755);
        assert_eq!(mode_of(true, true), 0o755);
    }

    #[test]
    fn a_file_of_the_administrators_names_both_ways_out() {
        let said = administrators_own(Path::new("C:\\v\\a b.chonk"), "me");
        for needle in [
            "administrators as a group",
            "in an elevated prompt",
            "icacls \"C:\\v\\a b.chonk\" /setowner \"me\"",
        ] {
            assert!(said.contains(needle), "{said}");
        }
        assert!(!said.contains("another user"), "{said}");
    }

    #[test]
    fn every_import_owner_is_zero() {
        let dir = tempfile::tempdir().unwrap();
        let meta = std::fs::metadata(dir.path()).unwrap();
        let o = owner_of(&meta);
        assert_eq!((o.uid, o.gid), (0, 0));
        let o = effective_owner();
        assert_eq!((o.uid, o.gid), (0, 0));
    }

    #[test]
    fn names_must_be_valid_unicode() {
        use std::os::windows::ffi::OsStringExt;
        assert_eq!(
            name_bytes(OsStr::new("a\u{e9}")).unwrap(),
            "a\u{e9}".as_bytes()
        );
        let bad = std::ffi::OsString::from_wide(&[0x61, 0xD800, 0x62]);
        assert!(name_bytes(&bad).is_err());
    }

    #[test]
    fn two_names_of_one_file_share_an_identity_with_two_links() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"x").unwrap();
        std::fs::hard_link(&a, &b).unwrap();
        let other = dir.path().join("c");
        std::fs::write(&other, b"y").unwrap();
        let id = |p: &Path| identity(p, &std::fs::symlink_metadata(p).unwrap()).unwrap();
        assert_eq!(id(&a), id(&b));
        assert_eq!(id(&a).links, 2);
        assert_ne!(id(&a).id, id(&other).id);
        assert_eq!(id(&other).links, 1);
        // Directories can be identified too.
        assert_eq!(id(dir.path()).links, 1);
    }

    #[test]
    fn a_symlink_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("t");
        std::fs::write(&target, b"x").unwrap();
        let link = dir.path().join("l");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            // Creating symlinks needs a privilege this session lacks.
            return;
        }
        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink());
        assert!(identity(&link, &meta).is_err());
        assert!(symlink_target(&link).is_err());
    }
}
