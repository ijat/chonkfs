//! `chonkfs info`: what an image is and how much it holds against what it
//! costs, without mounting it.
//!
//! An unmounted image is read like `check` reads it: redb can panic on
//! crafted metadata, so the image is screened in the preflight child and then
//! opened read-only in a second child ([`run_child`]) whose output goes
//! straight to this process's stdout; a crash of either is a PROBLEM line and
//! exit 1, never a crash of this process. A mounted image is never opened and
//! its mount point never touched (its daemon may be dead): the figures come
//! from the serving process's status file, as for `chonkfs status`.
//!
//! Exit status: 0 shown; 1 the image crashed the preflight or the read; 2
//! couldn't (no such image, not an image, in use).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::SystemTime;

use anyhow::{Result, bail};
use chonkfs_core::{Volume, VolumeOptions};
use chonkfs_crypt::Unlock;
use chonkfs_format::Header;
use chonkfs_meta::Meta;
use chonkfs_registry::entry::{self as registry, Entry, Liveness};
use chonkfs_registry::status as file;

use crate::check::{crashed, hex, versions_line};
use crate::preflight::{self, Ended, Verdict};
use crate::status::{contents_line, totals_line, unix};
use crate::ui::Verbosity;
use crate::unlock::{self, Look, UnlockArgs};

/// `chonkfs info IMAGE` as the user runs it.
pub(crate) fn run(image: &Path, args: &UnlockArgs) -> Result<u8> {
    let image = registry::normalize(image)?;
    let entries: Vec<(Entry, Liveness)> = registry::list()?
        .into_iter()
        .filter(|(entry, _)| registry::same_path(&entry.image, &image))
        .collect();
    if let Some((entry, _)) = entries.iter().find(|(_, l)| *l == Liveness::Alive) {
        return mounted(entry);
    }
    // A live daemon wins over stale entries; with none, say what the stale
    // one means and read the image as any unmounted one.
    if let Some((entry, _)) = entries.first() {
        crate::out!(
            "note      the last mount at {} ended abnormally (its chonkfs process is gone); \
             `chonkfs eject` on that mount point clears the record",
            entry.mountpoint.display()
        );
    }
    unmounted(&image, args)
}

/// The facts of the header every image has: its identity and versions.
fn print_header(image: &Path, header: &Header) {
    crate::out!("image     {}", image.display());
    crate::out!("uuid      {}", hex(&header.image_uuid));
    crate::out!("features  {}", header.features.describe());
    crate::out!(
        "{}",
        versions_line(&header.creator_version, &header.writer_version)
    );
}

/// The image is served by a running daemon: what its status file says.
fn mounted(entry: &Entry) -> Result<u8> {
    crate::out!("image     {}", entry.image.display());
    crate::out!(
        "state     mounted at {} (pid {})",
        entry.mountpoint.display(),
        entry.pid
    );
    let status = match entry.status_path().map(|p| file::read(&p)) {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            tracing::warn!("can't read the status file: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("no status file: {e}");
            None
        }
    };
    let line = status.and_then(|s| totals_line(&s, unix(SystemTime::now())));
    crate::out!(
        "{}",
        line.unwrap_or_else(|| "contents  size not counted yet".to_owned())
    );
    Ok(0)
}

/// Screens `image` in the preflight child, then reads it in a second child.
/// An encrypted image without a key shows what its header says, unproven.
fn unmounted(image: &Path, args: &UnlockArgs) -> Result<u8> {
    let way = match unlock::look(args, image)? {
        Look::Locked(header) => {
            print_header(image, header.header());
            crate::out!(
                "encrypted yes: give --key-file PATH or --recovery-code to see its contents"
            );
            return Ok(0);
        }
        Look::Open { way, .. } => Some(way),
        Look::Plain | Look::Unreadable(_) => None,
    };
    let way = way.as_ref();
    match preflight::preflight_root(image, 0, way)? {
        Verdict::Crashed(kind) => return Ok(crashed(&kind)),
        Verdict::TimedOut(deadline) => {
            return Ok(crashed(&format!(
                "the preflight check took longer than {} s",
                deadline.as_secs()
            )));
        }
        // A refusal or a failed integrity check is what the read itself
        // reports (or shows): the child opens the image the same way.
        Verdict::Passed | Verdict::Damaged(_) | Verdict::Refused(_) => {}
    }
    let mut cmd = preflight::own_command()?;
    match crate::ui::ui().verbosity() {
        Verbosity::Quiet => {
            cmd.arg("-q");
        }
        Verbosity::Normal => {}
        Verbosity::Verbose(n) => {
            cmd.arg(format!("-{}", "v".repeat(usize::from(n))));
        }
    }
    cmd.args(["info", "--supervised-child"]);
    let input = unlock::pass(&mut cmd, way);
    cmd.arg("--").arg(image);
    Ok(
        match preflight::run_supervised(cmd, None, false, input.as_deref())? {
            Ended::Exited { status, .. } => match status.code().map(u8::try_from) {
                Some(Ok(code @ (0 | 2))) => code,
                _ => crashed(&preflight::describe(status)),
            },
            // Unreachable without a deadline; a crash all the same.
            Ended::TimedOut => crashed("timed out"),
        },
    )
}

/// The read itself, in the child [`unmounted`] starts: the image's identity
/// and its contents, from a read-only open.
pub(crate) fn run_child(image: &Path, way: Option<&Unlock>) -> Result<u8> {
    let store = preflight::open_store_read_only(image, 0, way)?;
    print_header(image, &store.header()?);
    let volume = Volume::open(Meta::open(Arc::new(store))?, VolumeOptions::default())?;
    let counted = volume.totals(&AtomicBool::new(false));
    if let Err(e) = volume.close() {
        tracing::warn!("closing the read-only volume: {e}");
    }
    let Some(totals) = counted? else {
        // Only a set stop flag gives None, and nothing here sets it.
        bail!("the count of the volume's files was stopped");
    };
    crate::out!(
        "{}",
        contents_line(
            totals.logical_bytes,
            totals.logical_files,
            totals.image_bytes,
            None
        )
    );
    Ok(0)
}
