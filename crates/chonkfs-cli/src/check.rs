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
use chonkfs_crypt::Unlock;
use chonkfs_format::{Level, VolumeState};
use chonkfs_meta::{Meta, MetaError};
use chonkfs_store::{FileBacking, OpenOptions};

use crate::preflight::{self, Ended, Verdict};
use crate::ui::Verbosity;
use crate::unlock;

/// `chonkfs check` as the user runs it: screens `path` in the preflight
/// child, then checks it in a second child whose output goes straight to
/// this process's stdout and stderr. Returns the exit status. The second
/// child has no deadline (it reads every extent, so its time grows with the
/// image); Ctrl-C reaches it, as it shares this process group.
pub(crate) fn supervise(path: &Path, rollback: usize, way: Option<&Unlock>) -> Result<u8> {
    match preflight::preflight_root(path, rollback, way)? {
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
        .arg(format!("--rollback={rollback}"));
    let input = unlock::pass(&mut cmd, way);
    cmd.arg("--").arg(path);
    Ok(
        match preflight::run_supervised(cmd, None, false, input.as_deref())? {
            Ended::Exited { status, .. } => match status.code().map(u8::try_from) {
                Some(Ok(code @ 0..=2)) => code,
                _ => crashed(&preflight::describe(status)),
            },
            // Unreachable without a deadline; a crash all the same.
            Ended::TimedOut => crashed("timed out"),
        },
    )
}

/// Prints the problem line for a child that crashed (or timed out) and
/// returns the exit status for "problems found".
pub(crate) fn crashed(kind: &str) -> u8 {
    println!("PROBLEM   the metadata crashed redb ({kind}): image damaged or crafted");
    1
}

/// The check itself, in the child [`supervise`] starts; `Ok(true)` if clean.
pub(crate) fn run(path: &Path, rollback: usize, way: Option<&Unlock>) -> Result<bool> {
    let backing =
        FileBacking::open(path, false).with_context(|| format!("can't open {}", path.display()))?;
    let (store, report) = preflight::open_store(
        backing,
        OpenOptions {
            writable: false,
            rollback,
        },
        way,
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
        "{}",
        versions_line(&header.creator_version, &header.writer_version)
    );
    crate::out!("roots     {} kept for rollback", header.roots.len());

    // An image not closed cleanly may hold uncommitted extents past the last
    // commit, written over the tail copy: nothing is wrong. That holds only
    // when a start copy (A or B) opened the image and is the newest commit
    // (no rollback); the tail copy is then redundant. A bad A or B, and any
    // tail copy of a cleanly closed image, stay problems.
    let tail_may_be_overwritten = header.state == VolumeState::Open
        && rollback == 0
        && report.slot != chonkfs_format::HeaderSlot::Tail;

    for (slot, res) in store.header_copies()? {
        let tail_overwritten_after_crash =
            tail_may_be_overwritten && slot == chonkfs_format::HeaderSlot::Tail && res.is_err();
        match res {
            Ok(seq) => crate::out!("header    {slot:?}: commit {seq}"),
            Err(why) => {
                // After a single commit one start slot is legitimately empty.
                let expected_empty = header.sequence == 1
                    && slot != chonkfs_format::HeaderSlot::for_sequence(1)
                    && slot != chonkfs_format::HeaderSlot::Tail;
                if expected_empty {
                    crate::out!("header    {slot:?}: not written yet");
                } else if tail_overwritten_after_crash {
                    crate::out!(
                        "header    {slot:?}: overwritten after the last commit (expected: not closed cleanly)"
                    );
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
                if header.features.has_recovery() {
                    crate::out!("{}", recovery_line(&fs.stats));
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

/// The `recovery` line: how many packs are protected, and what that costs.
/// The byte counts are exact; the percentage is parity against the packs'
/// stored bytes.
fn recovery_line(s: &FsStats) -> String {
    let protected = s.packs.saturating_sub(s.packs_unprotected);
    let share = if s.pack_stored_bytes == 0 {
        String::new()
    } else {
        // Display only: the precision of f64 is plenty for a percentage.
        let pct = s.recovery_parity_bytes as f64 * 100.0 / s.pack_stored_bytes as f64;
        format!(" ({pct:.1}% of stored pack bytes)")
    };
    format!(
        "recovery  {protected} of {} packs protected, {} bytes parity{share}, {} bytes of rows (both copies)",
        s.packs, s.recovery_parity_bytes, s.recovery_row_bytes
    )
}

/// `text` from inside an image with its control characters as `?`, so a
/// crafted image can't write terminal escapes.
pub(crate) fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The header's version line. The two strings are image-controlled text (any
/// UTF-8 the header decoder accepts), so control characters print as `?`, as
/// the fsck paths do: a crafted image must not write terminal escapes.
pub(crate) fn versions_line(creator: &str, writer: &str) -> String {
    format!(
        "versions  created by {}, last written by {}",
        plain(creator),
        plain(writer)
    )
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_recovery_line_counts_protected_packs_and_shows_the_parity_share() {
        let s = FsStats {
            packs: 4,
            packs_unprotected: 1,
            pack_stored_bytes: 40_960,
            recovery_rows: 3,
            recovery_parity_bytes: 4096,
            recovery_row_bytes: 700,
            ..FsStats::default()
        };
        assert_eq!(
            recovery_line(&s),
            "recovery  3 of 4 packs protected, 4096 bytes parity (10.0% of stored pack bytes), \
             700 bytes of rows (both copies)"
        );
    }

    #[test]
    fn the_versions_line_maps_control_characters_to_question_marks() {
        assert_eq!(
            versions_line("0.4.0", "0.4.0"),
            "versions  created by 0.4.0, last written by 0.4.0"
        );
        assert_eq!(
            versions_line("\x1b]52;c;x\x07", "a\r\x1b[2K\u{9b}b"),
            "versions  created by ?]52;c;x?, last written by a??[2K?b"
        );
    }

    #[test]
    fn the_recovery_line_without_packs_has_no_percentage() {
        assert_eq!(
            recovery_line(&FsStats::default()),
            "recovery  0 of 0 packs protected, 0 bytes parity, 0 bytes of rows (both copies)"
        );
    }
}
