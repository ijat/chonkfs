//! `chonkfs rollback`: lists the commits an image keeps, or makes an older
//! one the newest.
//!
//! Everything here goes through the store alone: the header's root ring and
//! the allocator state copy of the root it names. No redb and no volume are
//! opened, so unlike `check` and `scrub` nothing needs a supervised child.
//! What a crafted older root's *metadata* could do to redb is the preflight
//! child's to find, and it screens that root before anything is written.

use std::path::Path;

use anyhow::{Context, Result, bail};
use chonkfs_crypt::Unlock;
use chonkfs_format::RootSet;
use chonkfs_store::{FileBacking, OpenOptions, Store};

use crate::preflight;

/// `chonkfs rollback IMAGE [N] [--dry-run]`; returns the exit status.
pub(crate) fn run(
    image: &Path,
    n: Option<usize>,
    dry_run: bool,
    way: Option<&Unlock>,
) -> Result<u8> {
    let ring = read_ring(image, way)?;
    match n {
        None => {
            list(image, &ring);
            Ok(0)
        }
        Some(0) => {
            crate::out!(
                "nothing to do: root 0 is already the newest (commit {})",
                ring[0].seq
            );
            Ok(0)
        }
        Some(n) if n >= ring.len() => bail!(
            "{} keeps {} root{} (0 to {}); there is no root {n} to roll back to",
            image.display(),
            ring.len(),
            if ring.len() == 1 { "" } else { "s" },
            ring.len() - 1
        ),
        Some(n) => roll_back(image, &ring, n, dry_run, way),
    }
}

/// The image's root ring, newest first, read through a read-only store (the
/// shared lock, gone when this returns). A ring is never empty on an image
/// that has committed; one that has not is refused.
fn read_ring(image: &Path, way: Option<&Unlock>) -> Result<Vec<RootSet>> {
    let backing = FileBacking::open(image, false)
        .with_context(|| format!("can't open {}", image.display()))?;
    ring_of(&open_newest(backing, false, way)?)
}

fn open_newest(backing: FileBacking, writable: bool, way: Option<&Unlock>) -> Result<Store> {
    let (store, _) = preflight::open_store(
        backing,
        OpenOptions {
            writable,
            rollback: 0,
        },
        way,
    )
    .context("can't open the image")?;
    Ok(store)
}

fn ring_of(store: &Store) -> Result<Vec<RootSet>> {
    let ring = store.header()?.roots;
    if ring.is_empty() {
        bail!("the image has no commits yet");
    }
    Ok(ring)
}

fn list(image: &Path, ring: &[RootSet]) {
    crate::out!("image     {}", image.display());
    crate::out!(
        "roots     {} kept, newest first (what `--rollback N` takes):",
        ring.len()
    );
    for (i, root) in ring.iter().enumerate() {
        crate::out!(
            "  {i:>2}  commit {}  image {}",
            root.seq,
            crate::ui::bytes(root.data_end)
        );
    }
}

/// The commits an `n`-deep rollback drops, newest first: "commit 9, commit 8".
fn dropped_text(ring: &[RootSet], n: usize) -> String {
    ring[..n]
        .iter()
        .map(|r| format!("commit {}", r.seq))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Makes root `n` (≥ 1, inside the ring) the newest. Screens the root first,
/// then takes the exclusive lock and checks the ring is still the one the
/// user was told about, so a change between the two can't make this drop
/// something else.
fn roll_back(
    image: &Path,
    ring: &[RootSet],
    n: usize,
    dry_run: bool,
    way: Option<&Unlock>,
) -> Result<u8> {
    let target = ring[n];
    // Before this process opens anything for writing: a root whose metadata
    // would crash redb, or fail its integrity check, is not made the newest.
    preflight::screen_root(image, n, true, way)?;
    let dropped = dropped_text(ring, n);
    let plural = if n == 1 { "" } else { "s" };
    crate::out!("image     {}", image.display());
    if dry_run {
        crate::out!(
            "would roll back {n} commit{plural}: drops {dropped}; commit {} becomes the newest \
             (nothing written)",
            target.seq
        );
        return Ok(0);
    }

    let backing = FileBacking::open(image, true)
        .with_context(|| format!("can't open {} for writing", image.display()))?;
    let store = open_newest(backing, false, way)?;
    let seqs = |ring: &[RootSet]| ring.iter().map(|r| r.seq).collect::<Vec<_>>();
    if seqs(&ring_of(&store)?) != seqs(ring) {
        bail!("the image changed while it was being read; nothing was rolled back");
    }
    let (store, _) = preflight::open_store(
        store.into_backing(),
        OpenOptions {
            writable: true,
            rollback: n,
        },
        way,
    )
    .with_context(|| format!("can't open {} at root {n}", image.display()))?;
    // The open has already made root `n` the newest; what is left is the tail
    // copy and the file's length. A failure here leaves a consistent image
    // at root `n` whose tail `check` reports, and `scrub` mends it (D5).
    store
        .rewrite_tail()
        .and_then(|()| store.close_keeping_state())
        .context(format!(
            "the image is at commit {} now, but its tail copy and file length weren't mended; \
             run `chonkfs scrub` on it",
            target.seq
        ))?;
    crate::out!(
        "rolled back {n} commit{plural}: dropped {dropped}; commit {} is the newest",
        target.seq
    );
    crate::out!(
        "note      the space those commits used is reused by the next writes, so they can't be \
         got back"
    );
    crate::out!("OK");
    Ok(0)
}
