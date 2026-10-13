//! The mount registry: one small `key=value` file per running mount in
//! `~/Library/Application Support/chonkfs/mounts/`, so `eject` can find the
//! daemon of a mount point or image without asking the system's mount table
//! (which can hang on a mount whose daemon died, plan C-DEADMOUNT).
//!
//! A daemon is alive only if its pid exists **and** its image's `flock` is
//! still held; the lock dies with its process, so a reused pid can't make a
//! dead mount look alive (plan D22). Entries are never trusted beyond that.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

/// Suffix of committed entries; temp files use another name, so a reader never
/// sees a half-written entry.
const SUFFIX: &str = "mount";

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
}

/// Whether a registered daemon is still serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Liveness {
    /// Its process exists and holds the image lock.
    Alive,
    /// Its process is gone, or the image lock is free: the mount ended
    /// abnormally (a clean exit removes the entry).
    Gone,
}

impl Entry {
    /// A new entry for this process.
    pub fn new(image: PathBuf, mountpoint: PathBuf, uuid: String, read_only: bool) -> Self {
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
        }
    }

    fn encode(&self) -> String {
        format!(
            "pid={}\nimage={}\nmountpoint={}\nuuid={}\nreadonly={}\n",
            self.pid,
            self.image.display(),
            self.mountpoint.display(),
            self.uuid,
            u8::from(self.read_only)
        )
    }

    fn decode(id: &str, text: &str) -> Option<Self> {
        let mut pid = None;
        let mut image = None;
        let mut mountpoint = None;
        let mut uuid = String::new();
        let mut read_only = false;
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
        })
    }

    /// Writes the entry atomically (temp file + rename).
    pub fn write(&self) -> Result<()> {
        let dir = dir()?;
        fs::create_dir_all(&dir).with_context(|| format!("can't create {}", dir.display()))?;
        let tmp = dir.join(format!(".{}.tmp", self.id));
        let path = self.path(&dir);
        let res = (|| -> io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(self.encode().as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, &path)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res.with_context(|| format!("can't write {}", path.display()))
    }

    /// Removes the entry; already gone is fine.
    pub fn remove(&self) -> Result<()> {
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

    /// Whether the daemon still serves (plan D22). Never touches the mount
    /// point. Fails only if the image can't be inspected (e.g. deleted), in
    /// which case nothing can be concluded.
    pub fn liveness(&self) -> Result<Liveness> {
        if !pid_exists(self.pid) {
            return Ok(Liveness::Gone);
        }
        if image_locked(&self.image)
            .with_context(|| format!("can't inspect {}", self.image.display()))?
        {
            Ok(Liveness::Alive)
        } else {
            Ok(Liveness::Gone)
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

/// Every readable entry. Unreadable or malformed files are skipped with a
/// warning: they can't name a daemon to act on.
pub(crate) fn list() -> Result<Vec<Entry>> {
    let dir = dir()?;
    let read = match fs::read_dir(&dir) {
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
        match fs::read_to_string(&path).map(|text| Entry::decode(id, &text)) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => tracing::warn!(path = %path.display(), "ignoring malformed mount entry"),
            Err(e) => tracing::warn!(path = %path.display(), error = %e, "can't read mount entry"),
        }
    }
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(entries)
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

/// Whether some process holds the image's `flock` (shared or exclusive).
///
/// Probes with a non-blocking exclusive lock on a read-only descriptor, so it
/// detects read-only mounts too and needs no write permission. The probe lock
/// is released before returning.
pub(crate) fn image_locked(image: &Path) -> io::Result<bool> {
    let file = fs::File::open(image)?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(e)) => Err(e),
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
    use super::*;

    fn entry() -> Entry {
        Entry {
            id: "42-7".into(),
            pid: 42,
            image: "/a b/x.chonk".into(),
            mountpoint: "/Volumes/x".into(),
            uuid: "00ff".into(),
            read_only: true,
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
            e.map(|e| (e.mountpoint, e.read_only)),
            Some(("/b=c".into(), false))
        );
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

    #[test]
    fn lock_probe_sees_shared_and_exclusive_locks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("img");
        fs::write(&path, b"x")?;
        assert!(!image_locked(&path)?);
        let holder = fs::File::open(&path)?;
        holder.lock_shared()?;
        assert!(image_locked(&path)?);
        holder.unlock()?;
        assert!(!image_locked(&path)?);
        holder.lock()?;
        assert!(image_locked(&path)?);
        Ok(())
    }

    #[test]
    fn own_pid_exists_and_reaped_child_does_not() -> Result<()> {
        assert!(pid_exists(std::process::id().try_into()?));
        let mut child = std::process::Command::new("/usr/bin/true").spawn()?;
        let pid = i32::try_from(child.id())?;
        child.wait()?;
        assert!(!pid_exists(pid));
        assert!(!pid_exists(0));
        Ok(())
    }
}
