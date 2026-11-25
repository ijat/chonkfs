//! The mount registry: one small `key=value` file per running mount in the
//! user's chonkfs state directory ([`dir`]), so `eject` can find the
//! daemon of a mount point or image without asking the system's mount table
//! (which can hang on a mount whose daemon died, plan C-DEADMOUNT).
//!
//! A daemon is alive only while it holds an exclusive lock that dies with
//! its process ([`Registration`]). On Unix the lock is a `flock` on the entry
//! file itself and the daemon's pid must exist too; on Windows, where locks
//! are mandatory and would make a locked entry unreadable, it is a lock on a
//! sidecar file `<id>.lock` beside the entry (plan D2). Either way a reused
//! pid can't make a dead mount look alive (plan D22), and liveness never
//! depends on the image: an image that was moved, renamed or deleted while
//! mounted, or that the caller can't open, doesn't make an entry undecidable
//! (review F1). Entries are never trusted beyond that. The per-OS parts live
//! in `platform`.

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
    /// Its process holds its entry's lock (on Unix its pid exists, too).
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

/// A mount's entry while its daemon serves, with the file whose exclusive
/// lock lives as long as this value: the entry itself on Unix, its sidecar on
/// Windows. The lock is the daemon's proof of life (see the module docs); the
/// handle isn't inherited by children (close-on-exec on Unix, where the CLI
/// never forks; std's handles are not inheritable on Windows).
#[derive(Debug)]
pub struct Registration {
    entry: Entry,
    path: PathBuf,
    lock: fs::File,
}

impl Registration {
    /// Removes the entry file, then (on Windows) its sidecar, then releases
    /// the lock. In that order: whoever gets the lock afterwards sees the
    /// entry gone, which is how `eject` tells a clean close from a failed one
    /// ([`Entry::wait_released`]). If the entry can't be removed, the lock is
    /// released as if the daemon had died.
    pub fn remove(self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &self.path, e)),
            _ => {
                platform::release(self.lock, &self.path);
                Ok(())
            }
        }
    }

    /// The registered entry.
    pub fn entry(&self) -> &Entry {
        &self.entry
    }
}

impl Entry {
    /// A new entry for this process. Fails when this process's id doesn't
    /// fit the `pid` field ([`Error::PidOutOfRange`]); it is never truncated.
    pub fn new(
        image: PathBuf,
        mountpoint: PathBuf,
        uuid: String,
        read_only: bool,
        rollback: usize,
    ) -> Result<Self> {
        let own = std::process::id();
        let pid = i32::try_from(own).map_err(|_| Error::PidOutOfRange { pid: own })?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Ok(Self {
            id: format!("{pid}-{nanos}"),
            pid,
            image,
            mountpoint,
            uuid,
            read_only,
            rollback,
        })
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
        // The entry gets its listed name only once the lock is held, so no
        // reader ever sees it unlocked while the daemon lives.
        let lock = platform::register(&tmp, &path, &text)?;
        Ok(Registration {
            entry: self,
            path,
            lock,
        })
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

    /// Removes a stale entry (and its status file, and on Windows its
    /// sidecar lock); already gone is fine.
    pub fn remove(&self) -> Result<()> {
        if let Ok(status) = self.status_path() {
            let _ = fs::remove_file(status);
        }
        let path = self.path(&dir()?);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", path, e)),
            _ => platform::remove_stale_lock(&path),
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
        match platform::probe_release(path) {
            Some(release) => return release,
            None if Instant::now() < deadline => std::thread::sleep(poll),
            None => return Release::TimedOut,
        }
    }
}

/// The directory of registered mounts under `home` (on Windows the root of the
/// per-user local data folder); where it is depends on the operating system
/// (`platform`).
#[must_use]
pub fn dir_in(home: &Path) -> PathBuf {
    platform::mounts_dir_in(home)
}

/// The directory of registered mounts for the user: under the user's home on
/// Unix (on Linux `XDG_STATE_HOME` too, when it is an absolute path), under
/// the local data folder on Windows (`platform` names the variables).
pub fn dir() -> Result<PathBuf> {
    Ok(platform::mounts_dir(&platform::state_root()?))
}

/// The directory where background mounts log, under `home` (see [`dir_in`]).
#[must_use]
pub fn logs_dir_in(home: &Path) -> PathBuf {
    platform::logs_dir_in(home)
}

/// The directory where background mounts log, for the user (the same root
/// as [`dir`]).
pub fn logs_dir() -> Result<PathBuf> {
    Ok(platform::logs_dir(&platform::state_root()?))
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
                    let liveness = platform::liveness(entry.pid, &file, &path);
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

/// An absolute spelling of `path` that is the same however the user wrote it
/// (`/tmp/x` and `/private/tmp/x`): the parent directory is resolved, the
/// last component is kept as is. The path itself is never `stat`ed, since it
/// may be a mount point whose daemon died. On Windows a resolved `\\?\X:\`
/// prefix is written `X:\`, and a drive letter alone (`X:`, `x:`, `X:\`) is
/// `X:\` without asking the file system anything ([`drive_root`]).
pub fn normalize(path: &Path) -> Result<PathBuf> {
    if let Some(root) = drive_root(path) {
        return Ok(root);
    }
    let abs = std::path::absolute(path).map_err(|e| Error::io("resolve", path, e))?;
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => Ok(platform::plain(
            parent
                .canonicalize()
                .map_err(|e| Error::io("resolve", parent, e))?
                .join(name),
        )),
        _ => Ok(abs),
    }
}

/// The mount point `X:\` that a drive letter alone names (`X:`, `x:`, `X:\`,
/// `X:/`; one ASCII letter and nothing else), upper case, or `None` for any
/// other text. It is a spelling rule only: no file system is asked, since a
/// letter served by a dead daemon can block any call that reaches it. Always
/// `None` where mount points are not drive letters.
#[must_use]
pub fn drive_root(path: &Path) -> Option<PathBuf> {
    platform::drive_root(path)
}

/// Whether `a` and `b` (both [`normalize`]d) name the same place: equal text,
/// except where the file system ignores case (Windows), where they are equal
/// after Unicode upper-casing of both. Used wherever a path the user typed is
/// looked up among registered paths.
#[must_use]
pub fn same_path(a: &Path, b: &Path) -> bool {
    platform::same_path(a, b)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io;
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

    // only-on: macos, linux: a child that exits at once, to get a dead pid; Windows doesn't consult the pid
    #[cfg(unix)]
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

    // only-on: macos, linux: Unix paths compare as written and have no drive letters
    #[cfg(unix)]
    #[test]
    fn unix_paths_are_compared_as_written() {
        assert!(same_path(Path::new("/a/B"), Path::new("/a/B")));
        assert!(!same_path(Path::new("/a/B"), Path::new("/a/b")));
        assert_eq!(drive_root(Path::new("x:")), None);
        assert_eq!(drive_root(Path::new("X:\\")), None);
    }

    // only-on: windows: drive letters and case-insensitive paths are a Windows rule
    #[cfg(windows)]
    #[test]
    fn a_drive_letter_alone_normalizes_to_its_root_whatever_the_drive_is() -> TestResult {
        // Free, in use or not even a drive: only the spelling matters.
        for text in ["x:", "X:", "X:\\", "x:/", "q:", "C:", "c:\\"] {
            let want = format!("{}:\\", text[..1].to_ascii_uppercase());
            assert_eq!(normalize(Path::new(text))?, Path::new(&want), "{text}");
            assert_eq!(
                drive_root(Path::new(text)).as_deref(),
                Some(Path::new(&want))
            );
        }
        // A longer path is a path, not a letter.
        let dir = tempfile::tempdir()?;
        assert_eq!(drive_root(dir.path()), None);
        Ok(())
    }

    // only-on: windows: the case rule of path lookups
    #[cfg(windows)]
    #[test]
    fn registered_paths_match_whatever_their_case() {
        assert!(same_path(Path::new("X:\\"), Path::new("x:\\")));
        assert!(same_path(
            Path::new("C:\\Data\\Disk.chonk"),
            Path::new("c:\\data\\disk.CHONK")
        ));
        assert!(!same_path(
            Path::new("C:\\Data\\a"),
            Path::new("C:\\Data\\b")
        ));
    }

    #[test]
    fn normalize_resolves_the_parent_only() -> TestResult {
        let dir = tempfile::tempdir()?;
        let real = dir.path().canonicalize()?;
        // The last component needn't exist (and is never looked at).
        assert_eq!(
            normalize(&dir.path().join("missing"))?,
            platform::plain(real.join("missing"))
        );
        // On Windows `absolute` folds `sub\..` away by itself, so the parent
        // that doesn't exist is spelled without it there.
        let missing_parent = if cfg!(windows) {
            "sub/missing"
        } else {
            "sub/../missing"
        };
        assert_eq!(
            normalize(&dir.path().join(missing_parent)).ok(),
            None,
            "a parent that doesn't exist can't be resolved"
        );
        Ok(())
    }

    fn own_entry(image: &str) -> Entry {
        Entry::new(image.into(), "/Volumes/mp".into(), "00".into(), false, 0).unwrap()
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

    // only-on: macos, linux: Windows liveness reads the sidecar lock only, not the pid
    #[cfg(unix)]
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

    // only-on: macos, linux: the pid check is part of the Unix protocol only
    #[cfg(unix)]
    #[test]
    fn own_pid_exists_and_reaped_child_does_not() -> TestResult {
        use platform::pid_exists;
        assert!(pid_exists(std::process::id().try_into()?));
        let mut child = spawn_true()?;
        let pid = i32::try_from(child.id())?;
        child.wait()?;
        assert!(!pid_exists(pid));
        assert!(!pid_exists(0));
        Ok(())
    }

    #[test]
    fn a_new_entry_carries_this_process_id() -> TestResult {
        let e = own_entry("/x");
        assert_eq!(e.pid, i32::try_from(std::process::id())?);
        assert!(e.id.starts_with(&format!("{}-", e.pid)), "{}", e.id);
        Ok(())
    }

    /// The protocol seen from outside, on every OS: registered = alive and
    /// readable; removed = gone and closed; dropped (death) = gone and not
    /// confirmed.
    #[test]
    fn register_remove_and_death_seen_from_outside() -> TestResult {
        let _guard = spawn_guard();
        let dir = tempfile::tempdir()?;
        let poll = std::time::Duration::from_millis(5);

        let reg = own_entry("/x").register_in(dir.path())?;
        let path = entry_path(dir.path(), &reg);
        assert_eq!(only(dir.path())?, (reg.entry().clone(), Liveness::Alive));
        // Readable while held through another handle (r5 L-A's failure on
        // Windows would show here as os error 33).
        assert_eq!(fs::read_to_string(&path)?, reg.entry().encode()?);
        reg.remove()?;
        assert!(!path.exists(), "the entry is removed");
        assert!(list_in(dir.path())?.is_empty());
        assert_eq!(
            wait_released_at(&path, Instant::now(), poll),
            Release::Closed
        );

        let reg = own_entry("/y").register_in(dir.path())?;
        let path = entry_path(dir.path(), &reg);
        drop(reg);
        assert_eq!(only(dir.path())?.1, Liveness::Gone);
        assert_eq!(
            wait_released_at(&path, Instant::now(), poll),
            Release::NotConfirmed
        );
        // Stale cleanup leaves nothing of the entry's lock behind.
        fs::remove_file(&path)?;
        platform::remove_stale_lock(&path)?;
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn an_orphaned_lock_file_is_not_listed() -> TestResult {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("42-7.lock"), b"")?;
        fs::write(
            dir.path().join("43-7.lock"),
            b"pid=1\nimage=/a\nmountpoint=/b\n",
        )?;
        assert!(list_in(dir.path())?.is_empty());
        Ok(())
    }

    // only-on: windows: sidecar placement, P3
    #[cfg(windows)]
    #[test]
    fn registration_creates_and_removes_a_sidecar() -> TestResult {
        let dir = tempfile::tempdir()?;
        let reg = own_entry("C:\\x.chonk").register_in(dir.path())?;
        let path = entry_path(dir.path(), &reg);
        let sidecar = path.with_extension("lock");
        assert!(sidecar.exists());
        // The entry itself is never locked: it can be locked by anyone.
        let entry_file = fs::File::open(&path)?;
        entry_file.try_lock_shared().map_err(io::Error::from)?;
        drop(entry_file);
        reg.remove()?;
        assert!(!path.exists() && !sidecar.exists());
        Ok(())
    }

    // only-on: windows: sidecar placement, P3
    #[cfg(windows)]
    #[test]
    fn normalize_writes_a_plain_drive_path() -> TestResult {
        assert_eq!(normalize(Path::new("\\\\?\\C:\\x"))?, Path::new("C:\\x"));
        let dir = tempfile::tempdir()?;
        let n = normalize(&dir.path().join("m"))?;
        assert!(
            !n.to_string_lossy().starts_with("\\\\?\\"),
            "{}",
            n.display()
        );
        Ok(())
    }

    /// The helper of `a_killed_daemon_is_gone_within_a_second`: registers in
    /// the directory the variable names, says so, then waits to be killed.
    /// Does nothing when the variable is unset (a normal test run).
    // only-on: windows: sidecar placement, P3
    #[cfg(windows)]
    #[test]
    fn registry_helper() -> TestResult {
        use std::io::Write as _;
        let Ok(dir) = std::env::var(HELPER_ENV) else {
            return Ok(());
        };
        let reg = own_entry("C:\\helper.chonk").register_in(Path::new(&dir))?;
        // On a line of its own: the harness has already printed the test's
        // name without a line break.
        println!("\nREGISTERED {}", reg.entry().id);
        io::stdout().flush()?;
        std::thread::sleep(std::time::Duration::from_secs(60));
        drop(reg);
        Ok(())
    }

    // only-on: windows: sidecar placement, P3
    #[cfg(windows)]
    const HELPER_ENV: &str = "CHONKFS_REGISTRY_TEST_HELPER";

    /// Kills its child when dropped, so a failing test leaves no helper.
    // only-on: windows: sidecar placement, P3
    #[cfg(windows)]
    struct Helper(std::process::Child);

    // only-on: windows: sidecar placement, P3
    #[cfg(windows)]
    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A daemon ended by `TerminateProcess` (it serves no mount: T1 doesn't
    /// apply) is seen gone within 1 s, and its entry stays readable.
    // only-on: windows: sidecar placement, P3
    #[cfg(windows)]
    #[test]
    fn a_killed_daemon_is_gone_within_a_second() -> TestResult {
        use std::io::BufRead as _;
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir()?;
        let mut helper = {
            let _guard = spawn_guard();
            Helper(
                Command::new(std::env::current_exe()?)
                    .args([
                        "--exact",
                        "entry::tests::registry_helper",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env(HELPER_ENV, dir.path())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()?,
            )
        };
        let stdout = helper.0.stdout.take().ok_or("no stdout")?;
        let mut lines = io::BufReader::new(stdout).lines();
        loop {
            let line = lines.next().ok_or("helper ended before registering")??;
            if line.starts_with("REGISTERED ") {
                break;
            }
        }
        let (entry, liveness) = only(dir.path())?;
        assert_eq!(liveness, Liveness::Alive);
        assert_eq!(entry.pid, i32::try_from(helper.0.id())?);
        let path = entry.path(dir.path());
        let written = fs::read_to_string(&path)?;
        assert_eq!(written, entry.encode()?, "readable while the helper lives");

        helper.0.kill()?;
        let killed = Instant::now();
        while only(dir.path())?.1 != Liveness::Gone {
            assert!(
                killed.elapsed() < std::time::Duration::from_secs(1),
                "still alive 1 s after the kill"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            fs::read_to_string(&path)?,
            written,
            "the entry is left readable"
        );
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

    // only-on: macos, linux: a non-UTF-8 path can only be built from bytes on Unix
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
