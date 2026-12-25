//! The child side of the preflight: `chonkfs __preflight IMAGE [--rehearse |
//! --rollback N | --headers]`. `--headers` only reads the header copies
//! ([`headers`]); the others open the image, with a key from standard input if
//! it is encrypted.
//!
//! Runs the redb code paths a command is about to run on the image, so that
//! if crafted or damaged metadata makes redb panic or abort, this
//! short-lived process dies instead of the command (or a serving mount).
//! It never writes the image file (read-only file, and the rehearsal's
//! writes stay in memory), never mounts or unmounts anything, and never
//! spawns a process. A panic stays a panic (exit 101) and an abort stays
//! `SIGABRT`: the parent classifies them.
//!
//! Exit status: 0 = passed; [`DAMAGED`] = redb's integrity check failed;
//! [`REFUSED`] = the image can't be opened for an ordinary reason. Both print
//! one line on stdout first.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chonkfs_core::{Volume, VolumeOptions, bounded_walk, scan_recovery_rows};
use chonkfs_crypt::Unlock;
use chonkfs_format::{HEADER_SIZE, HeaderSlot};
use chonkfs_meta::Meta;
use chonkfs_store::{FileBacking, OpenOptions, OverlayBacking, read_header_copies};
use chonkfs_vfs::{Ctx, Filesystem, Ino, OpenFlags};

/// The hidden subcommand that runs this.
pub(crate) const SUBCOMMAND: &str = "__preflight";
/// Exit status: redb's integrity check failed.
pub(crate) const DAMAGED: u8 = 10;
/// Exit status: refused for an ordinary reason (in use, unknown features, no
/// file system), with the message the command itself would give.
pub(crate) const REFUSED: u8 = 11;

/// The line for [`DAMAGED`] (plan R1-D4).
const DAMAGED_LINE: &str = "metadata damaged: redb integrity check failed; \
                            mount --readonly to copy data out, chonkfs check for details";

/// Name of the file the rehearsal creates and unlinks in the root; only
/// ever exists in the rehearsal's memory.
const PROBE_NAME: &[u8] = b".chonkfs-preflight-probe";

/// The slots as the first byte of each record [`headers`] prints.
const SLOTS: [HeaderSlot; 3] = [HeaderSlot::A, HeaderSlot::B, HeaderSlot::Tail];

/// Writes the header copies of `image` to standard output, each one byte
/// naming its slot and then its 4096 bytes, and returns the exit status.
pub(crate) fn headers(image: &Path) -> u8 {
    let read = FileBacking::open(image, false)
        .and_then(|backing| read_header_copies(&backing))
        .with_context(|| format!("can't open {}", image.display()));
    match read {
        Ok(copies) => {
            let mut out = std::io::stdout().lock();
            for (slot, copy) in copies {
                let tag = SLOTS.iter().position(|&s| s == slot).unwrap_or(SLOTS.len());
                // Three slots: the position fits a byte.
                let written = out
                    .write_all(&[tag as u8])
                    .and_then(|()| out.write_all(&copy));
                if written.is_err() {
                    return REFUSED;
                }
            }
            u8::from(out.flush().is_err())
        }
        Err(e) => {
            println!("{e:#}");
            REFUSED
        }
    }
}

/// Reads what [`headers`] wrote; a record that is cut short or names no slot
/// is left out.
pub(crate) fn decode_copies(bytes: &[u8]) -> Vec<(HeaderSlot, Vec<u8>)> {
    bytes
        .chunks_exact(1 + HEADER_SIZE)
        .filter_map(|record| Some((*SLOTS.get(usize::from(record[0]))?, record[1..].to_vec())))
        .collect()
}

/// Runs the preflight on the root of `image` that is `rollback` commits back
/// (0 = the newest) and returns the exit status. A rehearsal only exists for
/// the newest root, the only one a command writes.
pub(crate) fn run(image: &Path, rehearse: bool, rollback: usize, way: Option<&Unlock>) -> u8 {
    match stages(image, rehearse, rollback, way) {
        Ok(true) => 0,
        Ok(false) => {
            println!("{DAMAGED_LINE}");
            DAMAGED
        }
        Err(e) => {
            println!("{e:#}");
            REFUSED
        }
    }
}

/// The stages of plan R1-D2; `Ok(false)` if redb's integrity check failed.
fn stages(image: &Path, rehearse: bool, rollback: usize, way: Option<&Unlock>) -> Result<bool> {
    // 1. Read-only open (shared lock) of the root the command will open, and
    // redb's integrity check.
    let store = super::open_store_read_only(image, rollback, way)?;
    let mut meta = Meta::open(Arc::new(store))?;
    let sound = match meta.check_integrity() {
        Ok(sound) => sound,
        Err(e) => {
            eprintln!("preflight: redb's integrity check could not run: {e}");
            false
        }
    };
    // 2. The volume, read-only, and a bounded walk of what a mount serves.
    // A damaged image still gets here: a read-only mount of it goes ahead.
    let volume = Volume::open(meta, VolumeOptions::default())?;
    let walked = bounded_walk(&volume);
    eprintln!("preflight: walked {walked:?}");
    // The walk never enters `fs.recovery`, which the delete path reads inside
    // write transactions: scan a bounded part of it. Nothing is refused for
    // what it counts; a panic is what this stage is for.
    let scanned = scan_recovery_rows(&volume);
    eprintln!("preflight: scanned {scanned:?}");
    if let Err(e) = volume.close() {
        eprintln!("preflight: closing the read-only volume: {e}");
    }
    // 3. A writable command refuses a damaged image anyway; rehearse only a
    // sound one.
    if sound && rehearse {
        rehearse_writes(image, way)?;
    }
    Ok(sound)
}

/// Plan R1-D2 stage 3: the paths that write (the orphan purge, a write op's
/// commit, publishing the metadata, close), over a copy-on-write overlay of
/// the file so nothing reaches it. Errors that a writable open gives are
/// refusals, with the message the command's own open would give; errors
/// after it are left to the command (this only looks for crashes).
fn rehearse_writes(image: &Path, way: Option<&Unlock>) -> Result<()> {
    let backing = FileBacking::open(image, false)
        .with_context(|| format!("can't open {}", image.display()))?;
    let overlay = OverlayBacking::new(Box::new(backing))
        .with_context(|| format!("can't open {}", image.display()))?;
    let (store, _) = super::open_store(
        overlay,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
        way,
    )
    .with_context(|| format!("can't open {}", image.display()))?;
    let meta = Meta::open(Arc::new(store))?;
    let volume = Volume::open(meta, VolumeOptions::default())?;
    if let Err(e) = write_probe(&volume) {
        eprintln!("preflight: rehearsed write: {e}");
    }
    if let Err(e) = volume.commit_now() {
        eprintln!("preflight: rehearsed commit: {e}");
    }
    if let Err(e) = volume.close() {
        eprintln!("preflight: rehearsed close: {e}");
    }
    Ok(())
}

/// Creates [`PROBE_NAME`] in the root, writes one byte and unlinks it.
fn write_probe(volume: &Volume) -> chonkfs_vfs::Result<()> {
    let ctx = Ctx::default();
    let flags = OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
    };
    let (entry, fh) = volume.create(&ctx, Ino::ROOT, PROBE_NAME, 0o600, flags, true)?;
    let ino = entry.attr.ino;
    let written = volume.write(ino, Some(fh), 0, b"x");
    volume.release(ino, fh);
    volume.forget(ino, 1);
    let unlinked = volume.unlink(&ctx, Ino::ROOT, PROBE_NAME);
    written.and(unlinked)
}
