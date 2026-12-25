//! `chonkfs scrub`: finds damaged copies and packs in an image and restores
//! the ones whose right bytes the image still holds, in place. Exit status
//! 0 = nothing `check` would flag is left, 1 = damage or another problem is
//! left, 2 = couldn't scrub at all. Under `--dry-run`: 0 = clean, 1 = damage
//! found, 2 = couldn't scrub.
//!
//! Like `check`, scrub reads metadata through redb, which can panic or abort
//! on crafted input, so the process the user started only runs the preflight
//! child and then the scrub itself in a second child (plan D10), and turns a
//! crash of either into a problem line, never a panic or a signal of its own.
//! The second child opens the image with the exclusive lock (the shared one
//! for `--dry-run`) and keeps it across both phases of the scrub.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use chonkfs_core::{
    AffectedFiles, Progress, Refused, Repair, ScrubOptions, ScrubReport, Unrepairable, scrub,
    scrub_with,
};
use chonkfs_crypt::Unlock;
use chonkfs_store::FileBacking;

use crate::preflight::{self, Ended, Verdict};
use crate::ui::Verbosity;
use crate::unlock;

/// `chonkfs scrub` as the user runs it: screens `path` in the preflight
/// child, then scrubs it in a second child whose output goes straight to this
/// process's stdout and stderr. Returns the exit status. The second child has
/// no deadline (it reads every extent, so its time grows with the image);
/// Ctrl-C reaches it, as it shares this process group.
pub(crate) fn supervise(path: &Path, dry_run: bool, way: Option<&Unlock>) -> Result<u8> {
    match preflight::preflight(path, false, way)? {
        Verdict::Crashed(kind) => return Ok(crashed(&kind)),
        Verdict::TimedOut(deadline) => {
            return Ok(crashed(&format!(
                "the preflight check took longer than {} s",
                deadline.as_secs()
            )));
        }
        // The child's line is the error the scrub itself would give (in use,
        // unknown features, no file system).
        Verdict::Refused(line) => return Err(anyhow!(line)),
        // Damaged metadata is what scrub is for; the second child is the one
        // that meets it.
        Verdict::Passed | Verdict::Damaged(_) => {}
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
    cmd.args(["scrub", "--supervised-child"]);
    if dry_run {
        cmd.arg("--dry-run");
    }
    let input = unlock::pass(&mut cmd, way);
    cmd.arg("--").arg(path);
    Ok(
        match preflight::run_supervised(cmd, None, false, input.as_deref())? {
            Ended::Exited { status, .. } => match status.code().map(u8::try_from) {
                Some(Ok(code @ 0..=2)) => code,
                _ => stopped(&preflight::describe(status), dry_run),
            },
            // Unreachable without a deadline; a crash all the same.
            Ended::TimedOut => stopped("timed out", dry_run),
        },
    )
}

/// Prints the problem line for a preflight child that crashed (or timed out)
/// and returns the exit status for "couldn't scrub". The wording blames redb
/// because the preflight runs nothing else.
fn crashed(kind: &str) -> u8 {
    println!(
        "PROBLEM   the metadata crashed redb ({kind}): image damaged or crafted; not scrubbed"
    );
    2
}

/// Prints the problem line for a scrub child that ended abnormally and
/// returns the exit status for "couldn't scrub". The child may have stopped
/// in phase 1, which only reads (redb panicking on damaged or crafted
/// metadata: the case seen so far), or in phase 2, which writes. A dry run
/// never writes, so its line says nothing was written. In repair mode the
/// parent can't tell the phases apart, so the line covers both: a restore cut
/// short is a power cut that a rerun finishes, and a rerun that stops the
/// same way points at the metadata rather than an interruption.
fn stopped(kind: &str, dry_run: bool) -> u8 {
    if dry_run {
        println!(
            "PROBLEM   the scrub stopped abnormally ({kind}): image damaged or crafted; \
             nothing was written"
        );
    } else {
        println!(
            "PROBLEM   the scrub stopped abnormally ({kind}): image damaged or crafted, or \
             interrupted while repairing; repairs already written are whole or cut like a \
             power cut, and a rerun finishes them; if it stops the same way again, the \
             metadata is what crashes it"
        );
    }
    2
}

/// The scrub itself, in the child [`supervise`] starts; returns the exit
/// status.
pub(crate) fn run(path: &Path, dry_run: bool, way: Option<&Unlock>) -> Result<u8> {
    // The lock is taken here and held by the backing through both phases:
    // exclusive for a repair, shared for a dry run (D3).
    let backing = FileBacking::open(path, !dry_run).with_context(|| {
        if dry_run {
            format!("can't open {}", path.display())
        } else {
            format!("can't open {} for writing", path.display())
        }
    })?;
    crate::out!("image     {}", path.display());
    crate::out!(
        "mode      {}",
        if dry_run {
            "dry run: reports what it would repair, writes nothing"
        } else {
            "repair: writes only bytes equal to their checksums, in place"
        }
    );
    let progress = Progress::new();
    crate::step!("verifying every table and checksum-reading every extent");
    let opts = ScrubOptions { dry_run };
    let report = crate::ui::ui().track("scrub", &progress, || match way {
        Some(way) => scrub_with(Box::new(backing), opts, way, Some(&progress)),
        None => scrub(Box::new(backing), opts, Some(&progress)),
    })?;
    print_report(&report);
    u8::try_from(report.exit_code()).context("scrub gave an exit code out of range")
}

/// Prints what the scrub found and did. Damage, refusals and problems are
/// printed even with `-q`, as `check` prints its problems.
fn print_report(r: &ScrubReport) {
    if !r.was_clean {
        crate::out!(
            "note      the image was not closed cleanly before; scrub keeps that marker \
             (chonkfs check still says so)"
        );
    }
    for repair in &r.repairs {
        crate::out!("{}", repair_line(repair, r.dry_run));
    }
    for u in &r.unrepairable {
        print_unrepairable(u);
    }
    for Refused { repair, reason } in &r.refused {
        println!("REFUSED   {}: {reason}", repair_text(repair));
    }
    if r.other_problems > 0 {
        println!(
            "PROBLEM   {} problem(s) no repair covers; the full list from the check pass \
             (it includes the damage named above):",
            r.other_problems
        );
        for p in &r.problems {
            println!("PROBLEM   {p}");
        }
    }
    let left = r.unrepairable.len() + r.refused.len();
    crate::out!(
        "summary   {} {}, {left} damaged item(s) left{}",
        r.repairs.len(),
        if r.dry_run {
            "would be repaired"
        } else {
            "repaired"
        },
        if r.dry_run { "; nothing written" } else { "" }
    );
    if left > 0 {
        println!(
            "note      damage is left: restore the affected files from a backup, or copy a \
             good image over this one; scrub can only restore bytes the image still holds"
        );
    }
    if r.exit_code() == 0 {
        crate::out!("OK");
    }
}

fn repair_text(repair: &Repair) -> String {
    format!("{} {}", repair.item, repair.source)
}

fn repair_line(repair: &Repair, dry_run: bool) -> String {
    let label = if dry_run { "would repair" } else { "repaired " };
    format!("{label} {}", repair_text(repair))
}

fn print_unrepairable(u: &Unrepairable) {
    println!("DAMAGE    {}: {}", u.item, u.reason);
    if let Some(files) = &u.files {
        print_files(files);
    }
}

/// The files damaged data breaks, as [`chonkfs_core::files_of`] named them
/// (up to its cap), then how many more there are.
fn print_files(files: &AffectedFiles) {
    for (ino, path) in &files.listed {
        match path {
            Some(path) => println!("            file {path}"),
            None => println!("            inode {ino} (no folder entry reaches it)"),
        }
    }
    if files.more > 0 {
        println!("            and {} more", files.more);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chonkfs_core::{RepairSource, ScrubItem};

    fn header_repair() -> Repair {
        Repair {
            item: ScrubItem::Header(chonkfs_format::HeaderSlot::A),
            source: RepairSource::HeaderCommit,
        }
    }

    #[test]
    fn a_repair_line_says_what_and_from_where() {
        assert_eq!(
            repair_line(&header_repair(), false),
            "repaired  header slot A by rewriting the header slots"
        );
    }

    #[test]
    fn a_dry_run_says_would_repair() {
        assert_eq!(
            repair_line(&header_repair(), true),
            "would repair header slot A by rewriting the header slots"
        );
    }
}
