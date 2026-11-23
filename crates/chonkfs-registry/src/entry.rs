//! The mount registry: one small `key=value` file per running mount in the
//! user's chonkfs state directory ([`dir`]), so `eject` can find the
//! daemon of a mount point or image without asking the system's mount table
//! (which can hang on a mount whose daemon died, plan C-DEADMOUNT).
//!
//! A daemon is alive only if its pid exists **and** it still holds the
//! exclusive `flock` on its own entry file ([`Registration`]). The lock dies
//! with its process, so a reused pid can't make a dead mount look alive (plan
//! D22), and it never depends on the image: an image that was moved, renamed
//! or deleted while mounted, or that the caller can't open, doesn't make an
//! entry undecidable (review F1). Entries are never trusted beyond that.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

use crate::{Error, kv, platform};

type Result<T, E = Error> = std::result::Result<T, E>;

/// Suffix of committed entries; temp files use another name, so a reader never
/// sees a half-written entry.
const SUFFIX: &str = "mount";
/// Suffix of a daemon's status file, next to its entry.
const STATUS_SUFFIX: &str = "status";

/// One registered mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// File name without the suffix; unique per mount.
    pub id: String,
    /// The serving process.
    pub pid: i32,
    /// Absolute path of the image (see [`normalize`]).
    pub image: PathBuf,
    /// Absolute path of the mount point (see [`normalize`]).
    pub mountpoint: PathBuf,
    /// Image identity, hex.
    pub uuid: String,
    /// Mounted read-only: the image's header isn't rewritten at eject.
    pub read_only: bool,
    /// How many commits back the mounted root is (`mount --rollback N`); 0 =
    /// the newest. Entries written before this field existed read as 0.
    pub rollback: usize,
}

/// Whether a registered daemon is still serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// Its process exists and holds its entry's lock.
    Alive,
    /// Its process is gone, or the entry's lock is free: the mount ended
    /// abnormally (a clean exit removes the entry).
    Gone,
}

/// How a daemon's registration ended, seen from outside (see
/// [`Entry::wait_released`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release {
    /// The daemon closed the image cleanly and removed its entry.
    Closed,
    /// The daemon let go of its entry without removing it: closing the image
    /// failed, or the process died.
    NotConfirmed,
    /// The daemon still held its entry when the wait ran out.
    TimedOut,
}

/// A mount's entry while its daemon serves: the entry file, exclusively
/// `flock`ed for as long as this value lives. The lock is the daemon's proof
/// of life (see the module docs); the descriptor is close-on-exec and the CLI
/// never forks, so no other process can inherit it.
#[derive(Debug)]
pub struct Registration {
    entry: Entry,
    path: PathBuf,
    _lock: fs::File,
}

impl Registration {
    /// Removes the entry file, then releases the lock. In that order: whoever
    /// gets the lock afterwards sees the file gone, which is how `eject` tells
    /// a clean close from a failed one ([`Entry::wait_released`]).
    pub fn remove(self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &self.path, e)),
            _ => Ok(()),
        }
    }

    /// The registered entry.
    pub fn entry(&self) -> &Entry {
        &self.entry
    }
}

impl Entry {
    /// A new entry for this process.
    pub fn new(
        image: PathBuf,
        mountpoint: PathBuf,
        uuid: String,
        read_only: bool,
        rollback: usize,
    ) -> Self {
        let pid = rustix::process::getpid().as_raw_nonzero().get();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Self {
            id: format!("{pid}-{nanos}"),
            pid,
            image,
            mountpoint,
            uuid,
            read_only,
            rollback,
        }
    }

    /// The entry file's text. Fails, writing nothing, when a path isn't UTF-8
    /// or any field holds a line break: the file couldn't be read back as
    /// written (plan D28).
    fn encode(&self) -> Result<String> {
        let pid = self.pid.to_string();
        let read_only = u8::from(self.read_only).to_string();
        let rollback = self.rollback.to_string();
        kv::encode(&[
            ("pid", &pid),
            ("image", path_text(&self.image)?),
            ("mountpoint", path_text(&self.mountpoint)?),
            ("uuid", &self.uuid),
            ("readonly", &read_only),
            ("rollback", &rollback),
        ])
    }

    fn decode(id: &str, text: &str) -> Option<Self> {
        let fields = kv::decode(text).ok()?;
        Some(Self {
            id: id.to_owned(),
            pid: fields.get("pid")?.parse().ok()?,
            image: PathBuf::from(fields.get("image")?),
            mountpoint: PathBuf::from(fields.get("mountpoint")?),
            uuid: fields.get("uuid").unwrap_or_default().to_owned(),
            read_only: fields.get("readonly") == Some("1"),
            rollback: fields
                .get("rollback")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        })
    }

    /// Writes the entry atomically (temp file + rename) and keeps it locked
    /// until the returned [`Registration`] is dropped or removed.
    pub fn register(self) -> Result<Registration> {
        self.register_in(&dir()?)
    }

    fn register_in(self, dir: &Path) -> Result<Registration> {
        // Encoded first: an entry that can't be written leaves nothing behind.
        let text = self.encode()?;
        fs::create_dir_all(dir).map_err(|e| Error::io("create", dir, e))?;
        let tmp = dir.join(format!(".{}.tmp", self.id));
        let path = self.path(dir);
        let res = (|| -> io::Result<fs::File> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            // Locked before it gets its listed name, so no reader ever sees
            // this entry unlocked while the daemon lives. A fresh temp file
            // nobody else knows about: the lock can't be contended.
            f.try_lock().map_err(io::Error::from)?;
            fs::rename(&tmp, &path)?;
            Ok(f)
        })();
        match res {
            Ok(lock) => Ok(Registration {
                entry: self,
                path,
                _lock: lock,
            }),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(Error::io("write", path, e))
            }
        }
    }

    /// Where the daemon publishes its status for `chonkfs status`.
    pub fn status_path(&self) -> Result<PathBuf> {
        Ok(self.status_path_in(&dir()?))
    }

    /// [`status_path`](Self::status_path) in `dir` (see [`dir_in`]).
    #[must_use]
    pub fn status_path_in(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.{STATUS_SUFFIX}", self.id))
    }

    /// Removes a stale entry (and its status file); already gone is fine.
    pub fn remove(&self) -> Result<()> {
        if let Ok(status) = self.status_path() {
            let _ = fs::remove_file(status);
        }
        let path = self.path(&dir()?);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", path, e)),
            _ => Ok(()),
        }
    }

    fn path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.{SUFFIX}", self.id))
    }

    /// Waits until the daemon lets go of this entry (it exits, or closes the
    /// image and drops its [`Registration`]), polling every `poll` until
    /// `deadline`. Needs neither the image nor the mount point.
    pub fn wait_released(&self, deadline: Instant, poll: std::time::Duration) -> Release {
        let path = match dir() {
            Ok(dir) => self.path(&dir),
            Err(_) => return Release::NotConfirmed,
        };
        wait_released_at(&path, deadline, poll)
    }
}

fn wait_released_at(path: &Path, deadline: Instant, poll: std::time::Duration) -> Release {
    loop {
        let file = match fs::File::open(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Release::Closed,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "can't open mount entry");
                return Release::NotConfirmed;
            }
            Ok(file) => file,
        };
        // Shared, like `liveness`: concurrent probes never contend with each
        // other, only with the daemon's exclusive lock.
        match file.try_lock_shared() {
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                drop(file);
                std::thread::sleep(poll);
            }
            Err(fs::TryLockError::WouldBlock) => return Release::TimedOut,
            Err(fs::TryLockError::Error(e)) => {
                tracing::warn!(path = %path.display(), error = %e, "can't probe mount entry");
                return Release::NotConfirmed;
            }
            // The daemon removes its entry *before* releasing the lock, so
            // with the lock in hand the name tells: gone (or replaced) means
            // it was removed after a clean close.
            Ok(()) => {
                let same = match (file.metadata(), fs::symlink_metadata(path)) {
                    (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
                    _ => false,
                };
                return if same {
                    Release::NotConfirmed
                } else {
                    Release::Closed
                };
            }
        }
    }
}

/// The directory of registered mounts under `home`; where it is depends on
/// the operating system (`platform`).
#[must_use]
pub fn dir_in(home: &Path) -> PathBuf {
    platform::mounts_dir_in(home)
}

/// The directory of registered mounts for the user's `HOME` (on Linux
/// `XDG_STATE_HOME` too, when it is an absolute path).
pub fn dir() -> Result<PathBuf> {
    Ok(platform::mounts_dir(&home()?))
}

/// The directory where background mounts log, under `home`.
#[must_use]
pub fn logs_dir_in(home: &Path) -> PathBuf {
    platform::logs_dir_in(home)
}

/// The directory where background mounts log, for the user's `HOME` (and
/// `XDG_STATE_HOME`, as [`dir`]).
pub fn logs_dir() -> Result<PathBuf> {
    Ok(platform::logs_dir(&home()?))
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or(Error::HomeNotSet)
}

/// `path` as the text an entry stores, or why it can't be stored.
fn path_text(path: &Path) -> Result<&str> {
    let text = path.to_str().ok_or_else(|| Error::PathNotUtf8 {
        path: path.to_owned(),
    })?;
    if text.contains(['\n', '\r']) {
        return Err(Error::PathLineBreak {
            path: path.to_owned(),
        });
    }
    Ok(text)
}

/// Whether an image or mount point path can be recorded in an entry: UTF-8,
/// without a line break. Checked before anything is started, so a mount is
/// refused instead of running unregistered.
pub fn check_storable(path: &Path) -> Result<()> {
    path_text(path).map(drop)
}

/// Every readable entry with its daemon's [`Liveness`] at the time of
/// listing. Unreadable or malformed files are skipped with a warning: they
/// can't name a mount point or image, so they never block or match anything.
pub fn list() -> Result<Vec<(Entry, Liveness)>> {
    list_in(&dir()?)
}

/// [`list`] for the entries in `dir` (see [`dir_in`]).
pub fn list_in(dir: &Path) -> Result<Vec<(Entry, Liveness)>> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("read", dir, e)),
    };
    let mut entries = Vec::new();
    for item in read {
        let path = item.map_err(|e| Error::io("read", dir, e))?.path();
        if path.extension().and_then(|e| e.to_str()) != Some(SUFFIX) {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let read = fs::File::open(&path).and_then(|mut file| {
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            Ok((file, text))
        });
        match read {
            Ok((file, text)) => match Entry::decode(id, &text) {
                Some(entry) => {
                    let liveness = liveness(&entry, &file, &path);
                    entries.push((entry, liveness));
                }
                None => tracing::warn!(path = %path.display(), "ignoring malformed mount entry"),
            },
            // Removed by its daemon between `read_dir` and here: it ended.
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(path = %path.display(), error = %e, "can't read mount entry"),
        }
    }
    entries.sort_by(|a, b| a.0.id.cmp(&b.0.id));
    Ok(entries)
}

/// Whether `entry`'s daemon still serves (plan D22): its pid exists and the
/// lock on `file` (the entry file, already open) is held. Never touches the
/// image or the mount point, so it always reaches a verdict.
fn liveness(entry: &Entry, file: &fs::File, path: &Path) -> Liveness {
    if !pid_exists(entry.pid) {
        return Liveness::Gone;
    }
    // A shared probe: other CLIs probing the same entry at the same moment
    // hold shared locks too, so `WouldBlock` comes only from the daemon's
    // exclusive lock (F5). Released again when `file` is dropped.
    match file.try_lock_shared() {
        Ok(()) => Liveness::Gone,
        Err(fs::TryLockError::WouldBlock) => Liveness::Alive,
        // Unexpected on a file this process just read. Gone is the safe
        // verdict: it never sends `umount` to a mount whose daemon may be
        // dead (C-DEADMOUNT); wrongly applied to a live daemon, it only
        // drops that mount's entry, and the mount still ends normally.
        Err(fs::TryLockError::Error(e)) => {
            tracing::warn!(path = %path.display(), error = %e, "can't probe mount entry; treating it as gone");
            Liveness::Gone
        }
    }
}

/// An absolute spelling of `path` that is the same however the user wrote it
/// (`/tmp/x` and `/private/tmp/x`): the parent directory is resolved, the
/// last component is kept as is. The path itself is never `stat`ed, since it
/// may be a mount point whose daemon died.
pub fn normalize(path: &Path) -> Result<PathBuf> {
    let abs = std::path::absolute(path).map_err(|e| Error::io("resolve", path, e))?;
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => Ok(parent
            .canonicalize()
            .map_err(|e| Error::io("resolve", parent, e))?
            .join(name)),
        _ => Ok(abs),
    }
}

/// Whether a process with this pid exists (ours or another user's).
fn pid_exists(pid: i32) -> bool {
    let Some(pid) = Pid::from_raw(pid) else {
        return false;
    };
    // EPERM: it exists but belongs to someone else. Any other error is
    // unexpected; count it as existing so nothing is declared dead on a guess.
    !matches!(test_kill_process(pid), Err(Errno::SRCH))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// Held while a child process is being spawned and for the whole of a
    /// test that releases an entry lock and then checks for it. Tests run in
    /// parallel threads, and a spawned child briefly holds copies of every
    /// descriptor open at that moment, `flock`s included, until it execs: a
    /// lock released in that window still looks held. Serialising the two
    /// removes the window.
    static SPAWN: Mutex<()> = Mutex::new(());

    fn spawn_guard() -> MutexGuard<'static, ()> {
        SPAWN.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn spawn_true() -> TestResult<std::process::Child> {
        let _guard = spawn_guard();
        Ok(std::process::Command::new("/usr/bin/true").spawn()?)
    }

    fn entry() -> Entry {
        Entry {
            id: "42-7".into(),
            pid: 42,
            image: "/a b/x.chonk".into(),
            mountpoint: "/Volumes/x".into(),
            uuid: "00ff".into(),
            read_only: true,
            rollback: 3,
        }
    }

    #[test]
    fn encode_decode_round_trip() {
        let e = entry();
        assert_eq!(Entry::decode("42-7", &e.encode().unwrap()), Some(e));
    }

    #[test]
    fn decode_needs_pid_image_and_mountpoint() {
        assert_eq!(Entry::decode("x", "image=/a\nmountpoint=/b\n"), None);
        assert_eq!(Entry::decode("x", "pid=1\nmountpoint=/b\n"), None);
        assert_eq!(Entry::decode("x", "pid=1\nimage=/a\n"), None);
        let e = Entry::decode("x", "pid=1\nimage=/a\nmountpoint=/b=c\nfuture=1\n");
        assert_eq!(
            e.map(|e| (e.mountpoint, e.read_only, e.rollback)),
            Some(("/b=c".into(), false, 0)),
            "an entry without `rollback` reads as the newest root"
        );
        let e = Entry::decode("x", "pid=1\nimage=/a\nmountpoint=/b\nrollback=oops\n");
        assert_eq!(e.map(|e| e.rollback), Some(0), "a bad value reads as 0");
    }

    #[test]
    fn normalize_resolves_the_parent_only() -> TestResult {
        let dir = tempfile::tempdir()?;
        let real = dir.path().canonicalize()?;
        // The last component needn't exist (and is never looked at).
        assert_eq!(
            normalize(&dir.path().join("missing"))?,
            real.join("missing")
        );
        assert_eq!(
            normalize(&dir.path().join("sub/../missing")).ok(),
            None,
            "a parent that doesn't exist can't be resolved"
        );
        Ok(())
    }

    fn own_entry(image: &str) -> Entry {
        Entry::new(image.into(), "/Volumes/mp".into(), "00".into(), false, 0)
    }

    fn only(dir: &Path) -> TestResult<(Entry, Liveness)> {
        let mut all = list_in(dir)?;
        assert_eq!(all.len(), 1, "{all:?}");
        Ok(all.remove(0))
    }

    /// F1: liveness never looks at the image, so a mount whose image was
    /// moved or deleted (or is unreadable) still resolves to alive or gone.
    #[test]
    fn liveness_follows_the_entry_lock_not_the_image() -> TestResult {
        let _guard = spawn_guard();
        let dir = tempfile::tempdir()?;
        let reg = own_entry("/nonexistent/moved.chonk").register_in(dir.path())?;
        assert_eq!(only(dir.path())?, (reg.entry().clone(), Liveness::Alive));
        // Probing twice doesn't disturb the daemon's lock.
        assert_eq!(only(dir.path())?.1, Liveness::Alive);
        // A daemon that died (lock released) leaves a gone entry, even though
        // its pid (this process) still exists: pid reuse can't revive it.
        drop(reg);
        assert_eq!(only(dir.path())?.1, Liveness::Gone);
        // F5: another CLI probing the same gone entry at the same moment
        // (holding its shared probe lock) doesn't make it look alive.
        let entry = only(dir.path())?.0;
        let other_probe = fs::File::open(entry.path(dir.path()))?;
        other_probe.try_lock_shared().map_err(io::Error::from)?;
        assert_eq!(only(dir.path())?.1, Liveness::Gone);
        Ok(())
    }

    #[test]
    fn a_held_lock_with_a_dead_pid_is_gone() -> TestResult {
        let dir = tempfile::tempdir()?;
        let mut child = spawn_true()?;
        let dead = i32::try_from(child.id())?;
        child.wait()?;
        let mut e = own_entry("/nonexistent/x.chonk");
        e.pid = dead;
        let _reg = e.register_in(dir.path())?;
        assert_eq!(only(dir.path())?.1, Liveness::Gone);
        Ok(())
    }

    #[test]
    fn malformed_and_foreign_files_are_skipped() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("junk.mount"), b"\xff\xfe not utf-8")?;
        fs::write(dir.path().join("half.mount"), b"pid=1\n")?;
        fs::write(
            dir.path().join("other.txt"),
            b"pid=1\nimage=/a\nmountpoint=/b\n",
        )?;
        assert!(list_in(dir.path())?.is_empty());
        Ok(())
    }

    fn entry_path(dir: &Path, reg: &Registration) -> PathBuf {
        reg.entry().path(dir)
    }

    #[test]
    fn release_tells_a_clean_close_from_an_unconfirmed_one() -> TestResult {
        let _guard = spawn_guard();
        let dir = tempfile::tempdir()?;
        let poll = std::time::Duration::from_millis(5);
        let now = Instant::now;

        let reg = own_entry("/x").register_in(dir.path())?;
        let path = entry_path(dir.path(), &reg);
        assert_eq!(wait_released_at(&path, now(), poll), Release::TimedOut);
        reg.remove()?;
        assert_eq!(wait_released_at(&path, now(), poll), Release::Closed);

        let reg = own_entry("/y").register_in(dir.path())?;
        let path = entry_path(dir.path(), &reg);
        drop(reg);
        assert_eq!(
            wait_released_at(&path, now(), poll),
            Release::NotConfirmed,
            "released without removing: the close failed or the daemon died"
        );
        // F5: a concurrent probe's shared lock isn't mistaken for the daemon.
        let other_probe = fs::File::open(&path)?;
        other_probe.try_lock_shared().map_err(io::Error::from)?;
        assert_eq!(wait_released_at(&path, now(), poll), Release::NotConfirmed);
        drop(other_probe);

        // A daemon that closes while eject waits.
        let reg = own_entry("/z").register_in(dir.path())?;
        let path = entry_path(dir.path(), &reg);
        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            reg.remove()
        });
        let deadline = now() + std::time::Duration::from_secs(30);
        assert_eq!(wait_released_at(&path, deadline, poll), Release::Closed);
        closer.join().map_err(|_| "closer panicked")??;
        Ok(())
    }

    #[test]
    fn own_pid_exists_and_reaped_child_does_not() -> TestResult {
        assert!(pid_exists(std::process::id().try_into()?));
        let mut child = spawn_true()?;
        let pid = i32::try_from(child.id())?;
        child.wait()?;
        assert!(!pid_exists(pid));
        assert!(!pid_exists(0));
        Ok(())
    }

    #[test]
    fn an_entry_that_cannot_be_encoded_is_not_registered() -> TestResult {
        let dir = tempfile::tempdir()?;
        // Never created: registering must fail before it writes anything.
        let sub = dir.path().join("mounts");
        let mut cases = vec![own_entry("/tmp/a\nb.chonk"), own_entry("/tmp/a\rb.chonk")];
        let mut mountpoint = own_entry("/x");
        mountpoint.mountpoint = "/Volumes/a\nb".into();
        cases.push(mountpoint);
        for case in cases {
            let err = case.register_in(&sub).unwrap_err();
            assert!(matches!(err, Error::PathLineBreak { .. }), "{err}");
            assert!(err.to_string().contains("line break"), "{err}");
        }
        let mut uuid = own_entry("/x");
        uuid.uuid = "a\nb".into();
        assert!(uuid.register_in(&sub).is_err(), "any field, not only paths");
        assert!(!sub.exists(), "nothing was written, not even the directory");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_path_cannot_be_stored() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/tmp/\xff.chonk"));
        let err = check_storable(path).unwrap_err();
        assert!(err.to_string().contains("not UTF-8"), "{err}");
        assert!(check_storable(Path::new("/tmp/ok b.chonk")).is_ok());
    }

    #[test]
    fn a_repeated_key_makes_the_file_malformed() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("dup.mount"),
            b"pid=1\npid=2\nimage=/a\nmountpoint=/b\n",
        )?;
        fs::write(
            dir.path().join("crlf.mount"),
            b"pid=1\r\nimage=/a\r\nmountpoint=/b\r\n",
        )?;
        assert!(list_in(dir.path())?.is_empty());
        Ok(())
    }

    #[test]
    fn paths_with_spaces_and_equals_round_trip() {
        let mut e = entry();
        e.image = "/a b/x=y .chonk".into();
        e.mountpoint = "/Volumes/ x=1 ".into();
        assert_eq!(Entry::decode("42-7", &e.encode().unwrap()), Some(e));
    }

    #[test]
    fn directories_hang_off_home() {
        // The exact places per OS are pinned in `platform`'s tests.
        let home = Path::new("/h");
        assert!(dir_in(home).starts_with(home) && dir_in(home).ends_with("mounts"));
        assert!(logs_dir_in(home).starts_with(home));
        assert_ne!(dir_in(home), logs_dir_in(home));
    }
}
