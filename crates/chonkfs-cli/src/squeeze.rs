//! `chonkfs squeeze`: compress, pack and deduplicate the data of an image
//! that isn't mounted, now (the background service does the same on a
//! mounted volume, a little at a time). With `--compact`, then shrink the
//! file to its live data, discarding the rollback history.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chonkfs_core::{CompactReport, Progress, SqueezeOptions, SqueezeReport, VolumeOptions};
use chonkfs_crypt::Unlock;
use chonkfs_format::ROOT_RING_LEN;

use crate::{preflight, ui};

pub(crate) fn run(
    path: &Path,
    threads: Option<usize>,
    compact: bool,
    way: Option<&Unlock>,
) -> Result<u8> {
    preflight::screen(path, true, way)?;
    // Refuse before any writable open: a writable store marks the image open,
    // and closing it again marks it clean, so even a refusal would rewrite the
    // header of an image it then leaves changed.
    if !preflight::probe(path, way)?.is_packed() {
        bail!(
            "{} was made by chonkfs older than 0.2.0 and can't hold squeezed data; \
             run `chonkfs upgrade` on it first",
            path.display()
        );
    }
    let volume = preflight::open_writable(path, VolumeOptions::default(), way)?;

    let mut opts = SqueezeOptions::default();
    if let Some(n) = threads {
        opts.threads = n;
    }
    let progress = Arc::new(Progress::new());
    opts.progress = Some(progress.clone());
    crate::step!(
        "squeezing {} with {} thread{}",
        path.display(),
        opts.threads,
        if opts.threads == 1 { "" } else { "s" }
    );
    let squeezed = ui::ui().track("squeeze", &progress, || volume.squeeze(&opts));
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
        crate::step!("compacting: dropping rollback history and moving data down");
        let compacted = ui::ui()
            .track("compact", &progress, || {
                volume.compact_with(Some(&progress))
            })
            .with_context(|| format!("compacting {} failed", path.display()))?;
        print_compact(&compacted);
    } else {
        crate::step!("closing (one commit)");
        volume.close()?;
        crate::step!(
            "the replaced raw data stays in the file for the rollback history until \
             {ROOT_RING_LEN} more commits; `chonkfs squeeze --compact` gives the space back now"
        );
    }
    Ok(0)
}

fn print_compact(r: &CompactReport) {
    crate::out!(
        "compacted {} pass{}, {} extents ({}) moved down",
        r.passes,
        if r.passes == 1 { "" } else { "es" },
        r.extents_moved,
        ui::bytes(r.bytes_moved)
    );
    crate::out!(
        "metadata  redb file {} -> {} (logical, as closed)",
        ui::bytes(r.meta_len_before),
        ui::bytes(r.meta_len_after)
    );
    crate::out!(
        "file      {} -> {} ({} bytes, {} smaller)",
        ui::bytes(r.len_before),
        ui::bytes(r.len_after),
        r.len_after,
        ui::bytes(r.len_before.saturating_sub(r.len_after))
    );
    crate::out!(
        "rollback  {} older roots discarded: the image now keeps only its newest commit, \
         so there is nothing to roll back to",
        r.roots_discarded
    );
}

fn print(path: &Path, r: &SqueezeReport) {
    crate::out!("squeezed  {}", path.display());
    crate::out!(
        "files     {} looked at, {} squeezed",
        r.files_seen,
        r.files_squeezed
    );
    crate::out!(
        "data      {} in {} units -> {} in {} packs ({})",
        ui::bytes(r.bytes_in),
        r.units,
        ui::bytes(r.bytes_stored),
        r.packs,
        ui::ratio(r.bytes_in, r.bytes_stored)
    );
    crate::out!(
        "dedup     {} units ({}) share data stored once; {} units of zeros are holes",
        r.dedup_hits,
        ui::bytes(r.dedup_bytes),
        r.zero_units
    );
    if r.repacked_chunks > 0 {
        crate::out!(
            "repack    {} chunks ({}) moved out of mostly dead packs; {} packs freed",
            r.repacked_chunks,
            ui::bytes(r.repacked_bytes),
            r.repack_packs_freed
        );
    }
    if let Some(line) = recovery_line(r) {
        crate::out!("{line}");
    }
    if let Some(line) = left_alone_line(r) {
        crate::out!("{line}");
    }
    let skipped = r.skipped_changed + r.skipped_layout + r.skipped_damaged;
    if skipped + r.poisoned_chunks + r.failed_packs > 0 {
        crate::out!(
            "skipped   {} changed, {} odd layout, {} unreadable, {} damaged chunks, {} failed packs",
            r.skipped_changed,
            r.skipped_layout,
            r.skipped_damaged,
            r.poisoned_chunks,
            r.failed_packs
        );
    }
    crate::out!("commits   {}", r.commits);
}

/// Why units with raw data stay raw, if any do: a user who sees them unpacked
/// should know it isn't an error.
fn left_alone_line(r: &SqueezeReport) -> Option<String> {
    (r.left_alone > 0).then(|| {
        format!(
            "left      {} units as they are: packing them would take more room than it gives back",
            r.left_alone
        )
    })
}

/// What the pass did for recovery, if there is anything to say.
fn recovery_line(r: &SqueezeReport) -> Option<String> {
    (r.parity_bytes > 0 || r.backfill_skipped > 0).then(|| {
        format!(
            "recovery  {} of parity written; {} older packs protected, {} unreadable packs skipped",
            ui::bytes(r.parity_bytes),
            r.backfilled_packs,
            r.backfill_skipped
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_left_alone_line_shows_only_when_a_unit_was() {
        assert_eq!(left_alone_line(&SqueezeReport::default()), None);
        let left = SqueezeReport {
            left_alone: 3,
            ..SqueezeReport::default()
        };
        assert!(
            left_alone_line(&left).is_some_and(|l| l.contains("3 units")),
            "{:?}",
            left_alone_line(&left)
        );
    }

    #[test]
    fn the_recovery_line_shows_only_when_there_is_something_to_say() {
        assert_eq!(recovery_line(&SqueezeReport::default()), None);
        let skipped = SqueezeReport {
            backfill_skipped: 2,
            ..SqueezeReport::default()
        };
        assert!(
            recovery_line(&skipped).is_some_and(|l| l.contains("2 unreadable packs skipped")),
            "{:?}",
            recovery_line(&skipped)
        );
        let wrote = SqueezeReport {
            parity_bytes: 8192,
            backfilled_packs: 1,
            ..SqueezeReport::default()
        };
        assert!(
            recovery_line(&wrote).is_some_and(
                |l| l.starts_with("recovery  ") && l.contains("1 older packs protected")
            ),
            "{:?}",
            recovery_line(&wrote)
        );
    }
}
