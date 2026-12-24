//! Named points of a conversion where a test can stop it or make it fail, so
//! that every place a crash can hit is one a test did hit. Compiled away in
//! release builds.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

/// `pause:<stage>:<path>` creates `<path>` at that stage and waits until it is
/// gone; `fail:<stage>` fails there.
const VAR: &str = "CHONKFS_TEST_CONVERT";

/// A paused conversion ends by itself after this, so a test that died leaves
/// no process behind.
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// Where a conversion is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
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
}

impl Stage {
    fn name(self) -> &'static str {
        match self {
            Self::Keyed => "keyed",
            Self::Created => "created",
            Self::Copying => "copying",
            Self::Copied => "copied",
            Self::Checked => "checked",
            Self::Dressed => "dressed",
            Self::Swapping => "swapping",
            Self::Swapped => "swapped",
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
    if let Some(rest) = asked.strip_prefix("pause:") {
        if let Some((at, marker)) = rest.split_once(':')
            && at == stage.name()
        {
            pause(Path::new(marker))?;
        }
    } else if asked.strip_prefix("fail:") == Some(stage.name()) {
        bail!("a test made it fail at {}", stage.name());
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
