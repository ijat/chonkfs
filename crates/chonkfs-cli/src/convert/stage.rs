//! Named points of a conversion where a test can stop it or make it fail, so
//! that every place a crash can hit is one a test did hit. Compiled away in
//! release builds.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

/// `pause:<stage>:<path>` creates `<path>` at that stage and waits until it is
/// gone; `fail:<stage>` fails there. Several are given one to a line.
const VAR: &str = "CHONKFS_TEST_CONVERT";

/// What the rename that puts the new volume in place does: `before` fails
/// without doing it, `after` does it and reports a failure all the same.
const RENAME_VAR: &str = "CHONKFS_TEST_CONVERT_RENAME";

/// A paused conversion ends by itself after this, so a test that died leaves
/// no process behind.
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// Where a conversion is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// The key file was just made and is not noted yet; the attempt's lock is
    /// held.
    Keying,
    /// The key file exists; nothing else does.
    Keyed,
    /// The new file exists, empty.
    Created,
    /// About half the data is in the new file.
    Copying,
    /// The new file is written and closed.
    Copied,
    /// The new file passed its check.
    Checked,
    /// The new file has the image's attributes and is durable.
    Dressed,
    /// Past the point of no return, before the swap.
    Swapping,
    /// The new file is the image; the folder isn't flushed yet.
    Swapped,
    /// A cancel has said how it ended, and the process is about to end.
    Cancelled,
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Keying => "keying",
            Self::Keyed => "keyed",
            Self::Created => "created",
            Self::Copying => "copying",
            Self::Copied => "copied",
            Self::Checked => "checked",
            Self::Dressed => "dressed",
            Self::Swapping => "swapping",
            Self::Swapped => "swapped",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The conversion got to `stage`.
pub(super) fn reached(stage: Stage) -> Result<()> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let Ok(asked) = std::env::var(VAR) else {
        return Ok(());
    };
    for asked in asked.lines() {
        if let Some(rest) = asked.strip_prefix("pause:") {
            if let Some((at, marker)) = rest.split_once(':')
                && at == stage.name()
            {
                pause(Path::new(marker))?;
            }
        } else if asked.strip_prefix("fail:") == Some(stage.name()) {
            bail!("a test made it fail at {}", stage.name());
        }
    }
    Ok(())
}

fn pause(marker: &Path) -> Result<()> {
    std::fs::write(marker, "")?;
    let end = Instant::now() + LONGEST_PAUSE;
    while marker.exists() {
        if Instant::now() >= end {
            bail!("nobody ended the pause");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Runs `rename`, or what a test wants of it.
pub(super) fn renaming(rename: impl Fn() -> io::Result<()>) -> io::Result<()> {
    if !cfg!(debug_assertions) {
        return rename();
    }
    let failed = |when: &str| Err(io::Error::other(format!("a test made it fail {when}")));
    match std::env::var(RENAME_VAR).as_deref() {
        Ok("before") => failed("before the rename"),
        Ok("after") => rename().and_then(|()| failed("after the rename")),
        _ => rename(),
    }
}
