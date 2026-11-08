//! The mount registry: one small `key=value` file per running mount in
//! `~/Library/Application Support/chonkfs/mounts/`, so `eject` can find the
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

use anyhow::{Context, Result, anyhow};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

/// Suffix of committed entries; temp files use another name, so a reader never
/// sees a half-written entry.
const SUFFIX: &str = "mount";
/// Suffix of a daemon's status file, next to its entry.
const STATUS_SUFFIX: &str = "status";

/// One registered mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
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
pub(crate) enum Liveness {
    /// Its process exists and holds its entry's lock.
    Alive,
    /// Its process is gone, or the entry's lock is free: the mount ended
    /// abnormally (a clean exit removes the entry).
    Gone,
}

/// How a daemon's registration ended, seen from outside (see
/// [`Entry::wait_released`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Release {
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
pub(crate) struct Registration {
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
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).with_context(|| format!("can't remove {}", self.path.display()))
            }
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

    fn encode(&self) -> String {
        format!(
            "pid={}\nimage={}\nmountpoint={}\nuuid={}\nreadonly={}\nrollback={}\n",
            self.pid,
            self.image.display(),
            self.mountpoint.display(),
            self.uuid,
            u8::from(self.read_only),
            self.rollback
        )
    }

    fn decode(id: &str, text: &str) -> Option<Self> {
        let mut pid = None;
        let mut image = None;
        let mut mountpoint = None;
        let mut uuid = String::new();
        let mut read_only = false;
        let mut rollback = 0;
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "pid" => pid = value.parse().ok(),
                "image" => image = Some(PathBuf::from(value)),
                "mountpoint" => mountpoint = Some(PathBuf::from(value)),
                "uuid" => uuid = value.to_owned(),
                "readonly" => read_only = value == "1",
                "rollback" => rollback = value.parse().unwrap_or(0),
                _ => {}
            }
        }
        Some(Self {
            id: id.to_owned(),
            pid: pid?,
            image: image?,
            mountpoint: mountpoint?,
            uuid,
            read_only,
            rollback,
        })
    }

    /// Writes the entry atomically (temp file + rename) and keeps it locked
    /// until the returned [`Registration`] is dropped or removed.
    pub fn register(self) -> Result<Registration> {
        self.register_in(&dir()?)
    }

    fn register_in(self, dir: &Path) -> Result<Registration> {
        fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
        let tmp = dir.join(format!(".{}.tmp", self.id));
        let path = self.path(dir);
        let res = (|| -> io::Result<fs::File> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(self.encode().as_bytes())?;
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
                Err(e).with_context(|| format!("can't write {}", path.display()))
            }
        }
    }

    /// Where the daemon publishes its status for `chonkfs status`.
    pub fn status_path(&self) -> Result<PathBuf> {
        Ok(dir()?.join(format!("{}.{STATUS_SUFFIX}", self.id)))
    }

    /// Removes a stale entry (and its status file); already gone is fine.
    pub fn remove(&self) -> Result<()> {
        if let Ok(status) = self.status_path() {
            let _ = fs::remove_file(status);
        }
        let path = self.path(&dir()?);
        match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).with_context(|| format!("can't remove {}", path.display()))
            }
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

/// `~/Library/Application Support/chonkfs/mounts`.
pub(crate) fn dir() -> Result<PathBuf> {
    Ok(home()?.join("Library/Application Support/chonkfs/mounts"))
}

/// `~/Library/Logs/chonkfs`, where background mounts log.
pub(crate) fn logs_dir() -> Result<PathBuf> {
    Ok(home()?.join("Library/Logs/chonkfs"))
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))
}

/// Every readable entry with its daemon's [`Liveness`] at the time of
/// listing. Unreadable or malformed files are skipped with a warning: they
/// can't name a mount point or image, so they never block or match anything.
pub(crate) fn list() -> Result<Vec<(Entry, Liveness)>> {
    list_in(&dir()?)
}

fn list_in(dir: &Path) -> Result<Vec<(Entry, Liveness)>> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("can't read {}", dir.display())),
    };
    let mut entries = Vec::new();
    for item in read {
        let path = item?.path();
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
pub(crate) fn normalize(path: &Path) -> Result<PathBuf> {
    let abs =
        std::path::absolute(path).with_context(|| format!("can't resolve {}", path.display()))?;
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => Ok(parent
            .canonicalize()
            .with_context(|| format!("can't resolve {}", parent.display()))?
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
mod tests {
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use super::*;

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

    fn spawn_true() -> Result<std::process::Child> {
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
        assert_eq!(Entry::decode("42-7", &e.encode()), Some(e));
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
    fn normalize_resolves_the_parent_only() -> Result<()> {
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

    fn only(dir: &Path) -> Result<(Entry, Liveness)> {
        let mut all = list_in(dir)?;
        assert_eq!(all.len(), 1, "{all:?}");
        Ok(all.remove(0))
    }

    /// F1: liveness never looks at the image, so a mount whose image was
    /// moved or deleted (or is unreadable) still resolves to alive or gone.
    #[test]
    fn liveness_follows_the_entry_lock_not_the_image() -> Result<()> {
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
    fn a_held_lock_with_a_dead_pid_is_gone() -> Result<()> {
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
    fn malformed_and_foreign_files_are_skipped() -> Result<()> {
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
    fn release_tells_a_clean_close_from_an_unconfirmed_one() -> Result<()> {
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
        closer.join().map_err(|_| anyhow!("closer panicked"))??;
        Ok(())
    }

    #[test]
    fn own_pid_exists_and_reaped_child_does_not() -> Result<()> {
        assert!(pid_exists(std::process::id().try_into()?));
        let mut child = spawn_true()?;
        let pid = i32::try_from(child.id())?;
        child.wait()?;
        assert!(!pid_exists(pid));
        assert!(!pid_exists(0));
        Ok(())
    }
}
