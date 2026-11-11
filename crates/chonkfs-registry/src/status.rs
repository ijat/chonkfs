//! A serving daemon's status file: `key=value` pairs (see [`kv`]) next to its
//! registry entry, rewritten every couple of seconds. The CLI writes it and
//! `chonkfs status` and the apps read it through [`Status`], so there is one
//! parser (plan D39).

use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use crate::Error;
use crate::kv::{self, Fields, Malformed};

/// A status file larger than this is not read: a daemon writes under 1 KiB.
pub const MAX_BYTES: usize = 64 * 1024;

/// The keys of a status file.
pub mod key {
    /// When the mount started, seconds since the epoch.
    pub const SINCE: &str = "since";
    /// When this snapshot was written, seconds since the epoch.
    pub const UPDATED: &str = "updated";
    /// The commit number of the newest root.
    pub const COMMIT: &str = "commit";
    /// Where the image's data ends, in bytes.
    pub const DATA_END: &str = "data_end";
    /// Reads rebuilt from recovery data.
    pub const HEALED: &str = "healed";
    /// Metadata reads served from the second copy.
    pub const DEGRADED: &str = "degraded";
    /// The background squeeze state: `off`, `waiting`, `running` or `failed`.
    pub const SQUEEZE: &str = "squeeze";
    /// What the squeeze state needs said: why it is off, how long until it
    /// starts, or what failed. One line.
    pub const DETAIL: &str = "detail";
    /// How long the volume has had no requests, in milliseconds.
    pub const IDLE_MS: &str = "idle_ms";
    /// Configured idle time before a pass starts, in milliseconds.
    pub const CFG_IDLE_MS: &str = "cfg_idle_ms";
    /// Configured age a file must reach to be squeezed, in milliseconds.
    pub const CFG_COLD_MS: &str = "cfg_cold_ms";
    /// Squeeze passes started.
    pub const PASSES: &str = "passes";
    /// Passes cut short by requests.
    pub const INTERRUPTED: &str = "interrupted";
    /// Commits the squeeze made.
    pub const COMMITS: &str = "commits";
    /// Files squeezed.
    pub const FILES: &str = "files";
    /// Bytes read into squeezing.
    pub const BYTES_IN: &str = "bytes_in";
    /// Bytes they were stored as.
    pub const BYTES_STORED: &str = "bytes_stored";
    /// Packs written.
    pub const PACKS: &str = "packs";
    /// Bytes saved by deduplication.
    pub const DEDUP_BYTES: &str = "dedup_bytes";
    /// Bytes repacked.
    pub const REPACKED_BYTES: &str = "repacked_bytes";
    /// Extents moved by the squeeze.
    pub const MOVED: &str = "moved";
    /// `1` when everything cold enough is squeezed.
    pub const CAUGHT_UP: &str = "caught_up";
    /// Time since the last pass ended, in milliseconds.
    pub const LAST_PASS_AGO_MS: &str = "last_pass_ago_ms";
    /// The phase of the running pass.
    pub const PHASE: &str = "phase";
    /// Bytes done in the running phase.
    pub const DONE: &str = "done";
    /// Bytes the running phase has to do, when known.
    pub const TOTAL: &str = "total";
    /// Bytes stored so far by the running pass.
    pub const PASS_STORED: &str = "pass_stored";
    /// Bytes of regular files in the volume (whole-volume total).
    pub const LOGICAL_BYTES: &str = "logical_bytes";
    /// Regular files in the volume.
    pub const LOGICAL_FILES: &str = "logical_files";
    /// The image file's length in bytes.
    pub const IMAGE_BYTES: &str = "image_bytes";
    /// When the totals were counted, seconds since the epoch.
    pub const TOTALS_AT: &str = "totals_at";
}

/// The state of the background squeeze.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Squeeze {
    /// Not running; `detail` says why.
    Off,
    /// Waiting for the volume to go quiet.
    Waiting,
    /// A pass is running.
    Running,
    /// It stopped after an error; `detail` says which.
    Failed,
}

impl Squeeze {
    /// The word the status file holds for this state.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Failed => "failed",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        [Self::Off, Self::Waiting, Self::Running, Self::Failed]
            .into_iter()
            .find(|s| s.as_str() == word)
    }
}

/// A decoded status file: the pairs plus typed getters for what the apps read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    fields: Fields,
}

impl Status {
    /// Decodes a status file's text.
    pub fn decode(text: &str) -> Result<Self, Malformed> {
        kv::decode(text).map(|fields| Self { fields })
    }

    /// Every pair, for readers of keys the getters don't cover (see [`key`]).
    #[must_use]
    pub fn fields(&self) -> &Fields {
        &self.fields
    }

    /// When this snapshot was written, seconds since the epoch.
    #[must_use]
    pub fn updated(&self) -> Option<u64> {
        self.fields.u64(key::UPDATED)
    }

    /// The squeeze state; `None` when absent or not one of the four words.
    #[must_use]
    pub fn squeeze(&self) -> Option<Squeeze> {
        self.fields.get(key::SQUEEZE).and_then(Squeeze::parse)
    }

    /// The phase of the running pass.
    #[must_use]
    pub fn phase(&self) -> Option<&str> {
        self.fields.get(key::PHASE)
    }

    /// Bytes done in the running phase.
    #[must_use]
    pub fn done(&self) -> Option<u64> {
        self.fields.u64(key::DONE)
    }

    /// Bytes the running phase has to do.
    #[must_use]
    pub fn total(&self) -> Option<u64> {
        self.fields.u64(key::TOTAL)
    }

    /// Reads rebuilt from recovery data; 0 when absent (an older chonkfs).
    #[must_use]
    pub fn healed(&self) -> u64 {
        self.fields.u64(key::HEALED).unwrap_or(0)
    }

    /// Metadata reads served from the second copy; 0 when absent.
    #[must_use]
    pub fn degraded(&self) -> u64 {
        self.fields.u64(key::DEGRADED).unwrap_or(0)
    }

    /// Bytes of regular files in the volume, as last counted.
    #[must_use]
    pub fn logical_bytes(&self) -> Option<u64> {
        self.fields.u64(key::LOGICAL_BYTES)
    }

    /// Regular files in the volume, as last counted.
    #[must_use]
    pub fn logical_files(&self) -> Option<u64> {
        self.fields.u64(key::LOGICAL_FILES)
    }

    /// The image file's length in bytes.
    #[must_use]
    pub fn image_bytes(&self) -> Option<u64> {
        self.fields.u64(key::IMAGE_BYTES)
    }

    /// When the totals were counted, seconds since the epoch.
    #[must_use]
    pub fn totals_at(&self) -> Option<u64> {
        self.fields.u64(key::TOTALS_AT)
    }
}

/// Reads and decodes the status file at `path`. `Ok(None)` when it doesn't
/// exist (the mount just started, or its chonkfs is older); an error when it
/// can't be read, is over [`MAX_BYTES`], isn't UTF-8 or isn't in the format.
pub fn read(path: &Path) -> Result<Option<Status>, Error> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("read", path, e)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io("read", path, e))?;
    if bytes.len() > MAX_BYTES {
        return Err(Error::TooLarge {
            path: path.to_owned(),
            limit: MAX_BYTES,
        });
    }
    let text = String::from_utf8(bytes).map_err(|_| Error::NotUtf8 {
        path: path.to_owned(),
    })?;
    Status::decode(&text)
        .map(Some)
        .map_err(|source| Error::Malformed {
            path: path.to_owned(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&dir.path().join("none.status")).unwrap().is_none());
    }

    #[test]
    fn a_file_reads_back_through_the_getters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.status");
        fs::write(
            &path,
            "updated=9\nsqueeze=running\nphase=pack\ndone=5\ntotal=10\nhealed=2\n\
             logical_bytes=300\nlogical_files=4\nimage_bytes=100\ntotals_at=8\n",
        )
        .unwrap();
        let s = read(&path).unwrap().unwrap();
        assert_eq!(s.updated(), Some(9));
        assert_eq!(s.squeeze(), Some(Squeeze::Running));
        assert_eq!(s.phase(), Some("pack"));
        assert_eq!((s.done(), s.total()), (Some(5), Some(10)));
        assert_eq!((s.healed(), s.degraded()), (2, 0));
        assert_eq!(s.logical_bytes(), Some(300));
        assert_eq!(s.logical_files(), Some(4));
        assert_eq!(s.image_bytes(), Some(100));
        assert_eq!(s.totals_at(), Some(8));
    }

    #[test]
    fn bad_files_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.status");
        fs::write(&path, "a=1\na=2\n").unwrap();
        assert!(matches!(read(&path), Err(Error::Malformed { .. })));
        fs::write(&path, b"a=\xff\n").unwrap();
        assert!(matches!(read(&path), Err(Error::NotUtf8 { .. })));
        fs::write(&path, format!("a={}\n", "x".repeat(MAX_BYTES))).unwrap();
        assert!(matches!(read(&path), Err(Error::TooLarge { .. })));
        let just_fits = "a=".to_owned() + &"x".repeat(MAX_BYTES - 3) + "\n";
        assert_eq!(just_fits.len(), MAX_BYTES);
        fs::write(&path, just_fits).unwrap();
        assert!(read(&path).unwrap().is_some());
    }

    #[test]
    fn squeeze_words_round_trip() {
        for s in [
            Squeeze::Off,
            Squeeze::Waiting,
            Squeeze::Running,
            Squeeze::Failed,
        ] {
            assert_eq!(Squeeze::parse(s.as_str()), Some(s));
        }
        assert_eq!(Squeeze::parse("paused"), None);
    }
}
