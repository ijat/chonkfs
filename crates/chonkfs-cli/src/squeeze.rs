//! `chonkfs squeeze`: compress, pack and deduplicate the data of an image
//! that isn't mounted, now (the background service does the same on a
//! mounted volume, a little at a time). With `--compact`, then shrink the
//! file to its live data, discarding the rollback history.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chonkfs_core::{CompactReport, SqueezeOptions, SqueezeReport, Volume, VolumeOptions};
use chonkfs_meta::Meta;
use chonkfs_store::{FileBacking, OpenOptions, Store};

use crate::preflight;

pub(crate) fn run(path: &Path, threads: Option<usize>, compact: bool) -> Result<u8> {
    // Refuse before any writable open: a writable store marks the image open,
    // and closing it again marks it clean, so even a refusal would rewrite the
    // header of an image it then leaves changed.
    if !preflight::probe(path)?.is_packed() {
        bail!(
            "{} was made by chonkfs older than 0.2.0 and can't hold squeezed data; \
             run `chonkfs upgrade` on it first",
            path.display()
        );
    }
    let backing = FileBacking::open(path, true)
        .with_context(|| format!("can't open {} for writing", path.display()))?;
    let (store, _) = Store::open(
        backing,
        OpenOptions {
            writable: true,
            rollback: 0,
        },
    )
    .with_context(|| format!("can't open {}", path.display()))?;
    let store = Arc::new(store);
    let volume = match Meta::open(store.clone())
        .map_err(anyhow::Error::from)
        .and_then(|meta| Ok(Volume::open(meta, VolumeOptions::default())?))
    {
        Ok(v) => v,
        Err(e) => {
            if let Some(store) = Arc::into_inner(store) {
                let _ = store.close();
            }
            return Err(e);
        }
    };
    drop(store);

    let mut opts = SqueezeOptions::default();
    if let Some(n) = threads {
        opts.threads = n;
    }
    let squeezed = volume.squeeze(&opts);
    let report = match squeezed {
        Ok(r) => r,
        Err(e) => {
            // Every unit applied so far is consistent on its own: close (and
            // commit) anyway.
            let _ = volume.close();
            return Err(e.into());
        }
    };
    print(path, &report);
    if compact {
        let compacted = volume
            .compact()
            .with_context(|| format!("compacting {} failed", path.display()))?;
        print_compact(&compacted);
    } else {
        volume.close()?;
    }
    Ok(0)
}

fn print_compact(r: &CompactReport) {
    println!(
        "compacted {} passes, {} extents ({} bytes) moved down",
        r.passes, r.extents_moved, r.bytes_moved
    );
    println!("file      {} -> {} bytes", r.len_before, r.len_after);
    println!(
        "rollback  {} older roots discarded: the image now keeps only its newest commit, \
         so there is nothing to roll back to",
        r.roots_discarded
    );
}

fn print(path: &Path, r: &SqueezeReport) {
    println!("squeezed  {}", path.display());
    println!(
        "files     {} looked at, {} squeezed",
        r.files_seen, r.files_squeezed
    );
    println!(
        "data      {} bytes in {} units -> {} bytes in {} packs{}",
        r.bytes_in,
        r.units,
        r.bytes_stored,
        r.packs,
        ratio(r)
    );
    println!(
        "dedup     {} units ({} bytes) share data stored once; {} units of zeros are holes",
        r.dedup_hits, r.dedup_bytes, r.zero_units
    );
    let skipped = r.skipped_changed + r.skipped_layout + r.skipped_damaged;
    if skipped + r.poisoned_chunks + r.failed_packs > 0 {
        println!(
            "skipped   {} changed, {} odd layout, {} unreadable, {} damaged chunks, {} failed packs",
            r.skipped_changed,
            r.skipped_layout,
            r.skipped_damaged,
            r.poisoned_chunks,
            r.failed_packs
        );
    }
    println!("commits   {}", r.commits);
}

/// `, 3.21x`: file bytes squeezed (dedup and holes included) per byte stored.
fn ratio(r: &SqueezeReport) -> String {
    if r.bytes_stored == 0 {
        return String::new();
    }
    format!(", {:.2}x", r.bytes_in as f64 / r.bytes_stored as f64)
}
