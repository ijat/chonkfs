//! `chonkfs check`: read-only verification of the container, the metadata and
//! the file system on top. Exit status 0 = clean,
//! 1 = problems found, 2 = couldn't check at all.
//!
//! redb can panic or abort on crafted metadata, in its integrity check and in
//! the table scans alike, so the check never runs in the process the user
//! started: that process runs the preflight child, then the check itself in a
//! second child (plan R1-D5), and turns a crash of either into a problem
//! line, never a panic or a signal of its own.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use chonkfs_core::{FsStats, Progress, fsck_with};
use chonkfs_format::{Level, VolumeState};
use chonkfs_meta::{Meta, MetaError};
use chonkfs_store::{FileBacking, OpenOptions, Store};

use crate::preflight::{self, Ended, Verdict};
use crate::ui::Verbosity;

/// `chonkfs check` as the user runs it: screens `path` in the preflight
/// child, then checks it in a second child whose output goes straight to
/// this process's stdout and stderr. Returns the exit status. The second
/// child has no deadline (it reads every extent, so its time grows with the
/// image); Ctrl-C reaches it, as it shares this process group.
pub(crate) fn supervise(path: &Path, rollback: usize) -> Result<u8> {
    match preflight::preflight_root(path, rollback)? {
        Verdict::Crashed(kind) => return Ok(crashed(&kind)),
        Verdict::TimedOut(deadline) => {
            return Ok(crashed(&format!(
                "the preflight check took longer than {} s",
                deadline.as_secs()
            )));
        }
        // What the preflight refuses or finds damaged, the check itself
        // reports, as it always did. It screened the root the check reads
        // (`rollback`), not the newest.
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
    cmd.args(["check", "--supervised-child"])
        .arg(format!("--rollback={rollback}"))
        .arg("--")
        .arg(path);
    Ok(match preflight::run_supervised(cmd, None, false)? {
        Ended::Exited { status, .. } => match status.code().map(u8::try_from) {
            Some(Ok(code @ 0..=2)) => code,
            _ => crashed(&preflight::describe(status)),
        },
        // Unreachable without a deadline; a crash all the same.
        Ended::TimedOut => crashed("timed out"),
    })
}

/// Prints the problem line for a child that crashed (or timed out) and
/// returns the exit status for "problems found".
fn crashed(kind: &str) -> u8 {
    println!("PROBLEM   the metadata crashed redb ({kind}): image damaged or crafted");
    1
}

/// The check itself, in the child [`supervise`] starts; `Ok(true)` if clean.
pub(crate) fn run(path: &Path, rollback: usize) -> Result<bool> {
    let backing =
        FileBacking::open(path, false).with_context(|| format!("can't open {}", path.display()))?;
    let (store, report) = Store::open(
        backing,
        OpenOptions {
            writable: false,
            rollback,
        },
    )?;
    let header = store.header()?;
    let mut problems = Vec::new();

    crate::out!("image     {}", path.display());
    crate::out!("uuid      {}", hex(&header.image_uuid));
    crate::out!(
        "commit    {} (opened from {:?}{})",
        header.sequence,
        report.slot,
        if rollback > 0 {
            format!(", rolled back {rollback}")
        } else {
            String::new()
        }
    );
    crate::out!(
        "state     {}",
        match header.state {
            VolumeState::Clean => "closed cleanly",
            VolumeState::Open => "open, or not closed cleanly (last commit is intact)",
        }
    );
    crate::out!(
        "settings  level {}, {}, recovery {}%",
        match header.settings.level {
            Level::None => "none",
            Level::Balanced => "balanced",
            Level::Max => "max",
        },
        if header.settings.case_sensitive {
            "case-sensitive"
        } else {
            "case-insensitive"
        },
        header.settings.recovery_percent
    );
    crate::out!("features  {}", header.features.describe());
    crate::out!(
        "versions  created by {}, last written by {}",
        header.creator_version,
        header.writer_version
    );
    crate::out!("roots     {} kept for rollback", header.roots.len());

    for (slot, res) in store.header_copies()? {
        match res {
            Ok(seq) => crate::out!("header    {slot:?}: commit {seq}"),
            Err(why) => {
                // After a single commit one start slot is legitimately empty.
                let expected_empty = header.sequence == 1
                    && slot != chonkfs_format::HeaderSlot::for_sequence(1)
                    && slot != chonkfs_format::HeaderSlot::Tail;
                if expected_empty {
                    crate::out!("header    {slot:?}: not written yet");
                } else {
                    problems.push(format!("header copy {slot:?}: {why}"));
                }
            }
        }
    }

    let store = Arc::new(store);
    match Meta::open(store.clone()) {
        Ok(mut meta) => {
            if meta.repaired_on_open() {
                problems.push("metadata needed repair on open".into());
            }
            let progress = Progress::new();
            crate::step!("verifying every table and checksum-reading every extent");
            let fs = crate::ui::ui()
                .track("check", &progress, || fsck_with(&mut meta, Some(&progress)))?;
            let v = &fs.metadata;
            crate::out!(
                "metadata  {} bytes in {} blocks, {} bytes stored (both copies), {} extent copies verified",
                v.logical_len,
                v.blocks,
                v.stored_len,
                v.copies_checked
            );
            if header.features.has_compressed_meta() && v.blocks > 0 {
                crate::out!(
                    "metadata  {} of {} blocks compressed, {} smaller",
                    v.coded_blocks,
                    v.blocks,
                    crate::ui::ratio(
                        v.blocks as u64 * 2 * u64::from(chonkfs_meta::BLOCK_SIZE),
                        v.blocks_stored_len
                    )
                );
            }
            if fs.stats.has_file_system {
                print_stats(&fs.stats);
                if header.features.is_packed() {
                    print_packed(&fs.stats);
                }
                let image = store.data_end()?;
                crate::out!(
                    "size      {} of files in a {} image ({} smaller)",
                    crate::ui::bytes(fs.stats.file_bytes),
                    crate::ui::bytes(image),
                    crate::ui::ratio(fs.stats.file_bytes, image)
                );
            }
            problems.extend(fs.problems);
        }
        Err(MetaError::Missing) => problems.push("image has no metadata store".into()),
        Err(e) => problems.push(format!("metadata: {e}")),
    }
    crate::out!(
        "space     {} bytes in extents, {} reusable",
        store.data_end()?,
        store.free_bytes()?
    );
    if store.degraded_reads()? > 0 {
        problems.push(format!(
            "{} mirrored reads fell back to the second copy",
            store.degraded_reads()?
        ));
    }

    if problems.is_empty() {
        crate::out!("OK");
        Ok(true)
    } else {
        // Problems are what `check` is for: printed even with `-q`.
        for p in &problems {
            println!("PROBLEM   {p}");
        }
        Ok(false)
    }
}

fn print_stats(s: &FsStats) {
    crate::out!(
        "files     {} files, {} directories, {} symlinks, {} other",
        s.files,
        s.dirs,
        s.symlinks,
        s.specials
    );
    crate::out!(
        "data      {} bytes in {} extents ({} bytes stored), {} extended attributes, {} unlinked",
        s.file_bytes,
        s.extents,
        s.stored_bytes,
        s.xattrs,
        s.orphans
    );
}

fn print_packed(s: &FsStats) {
    crate::out!(
        "packed    {} packs ({} bytes stored, {} raw, {} live), {} chunks, {} references, \
         {} bytes saved by sharing",
        s.packs,
        s.pack_stored_bytes,
        s.pack_raw_bytes,
        s.pack_live_bytes,
        s.chunks,
        s.chunk_refs,
        s.dedup_saved_bytes
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
