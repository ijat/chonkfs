//! Deep verification for `chonkfs check`: every metadata copy, allocator
//! consistency, and redb's own integrity check.

use std::collections::BTreeMap;

use chonkfs_format::{ExtentRef, MirrorRef};

use crate::Meta;
use crate::error::{Result, db_err};

/// What [`Meta::verify`] found. Problems are listed, not returned as errors,
/// so `check` can report everything in one pass.
#[derive(Debug, Default)]
pub struct VerifyReport {
    /// Logical size of the redb file.
    pub logical_len: u64,
    /// Metadata blocks holding data (holes excluded).
    pub blocks: usize,
    /// Extent copies verified (both copies of every mirrored structure).
    pub copies_checked: usize,
    /// One line per problem found.
    pub problems: Vec<String>,
}

impl VerifyReport {
    /// Whether nothing is wrong.
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

impl Meta {
    /// Reads and checksums both copies of every metadata extent, checks no
    /// live extent overlaps another or a free range, then runs redb's
    /// integrity check.
    pub fn verify(&mut self) -> Result<VerifyReport> {
        let mut report = VerifyReport::default();
        let mut live: Vec<(&'static str, ExtentRef)> = Vec::new();
        let mut mirror = |what: &'static str, m: &MirrorRef| {
            live.extend(m.copies.iter().map(|c| (what, *c)));
        };
        {
            let pages = self.backend.pages()?;
            report.logical_len = pages.len_for_verify();
            if let Some(root) = pages.root() {
                mirror("page table", &root);
            }
            for m in pages.blocks().iter().flatten() {
                report.blocks += 1;
                mirror("metadata block", m);
            }
        }
        if let Some(root) = self.store.header()?.current_root() {
            mirror("allocator state", &root.alloc);
        }

        for (what, e) in &live {
            report.copies_checked += 1;
            if let Err(err) = self.store.read_extent(e) {
                report.problems.push(format!("{what}: {err}"));
            }
        }

        // Live extents, then free ranges, as half-open intervals by offset.
        let mut spans: BTreeMap<u64, (u64, String)> = BTreeMap::new();
        let mut add = |start: u64, len: u64, what: String, report: &mut VerifyReport| {
            if let Some((other_end, other)) = spans.insert(start, (start + len, what.clone())) {
                report.problems.push(format!(
                    "{what} and {other} both start at {start} (ends {other_end})"
                ));
            }
        };
        for (what, e) in &live {
            add(
                e.offset,
                e.len.into(),
                format!("{what} at {}", e.offset),
                &mut report,
            );
        }
        let alloc = self.store.alloc_state()?;
        for r in &alloc.free {
            add(
                r.offset,
                r.len,
                format!("free range at {}", r.offset),
                &mut report,
            );
        }
        for p in &alloc.pending {
            add(
                p.range.offset,
                p.range.len,
                format!("pending free at {}", p.range.offset),
                &mut report,
            );
        }
        let mut prev: Option<(u64, &String)> = None;
        for (start, (end, what)) in &spans {
            if let Some((prev_end, prev_what)) = prev
                && *start < prev_end
            {
                report.problems.push(format!("{what} overlaps {prev_what}"));
            }
            prev = Some((*end, what));
        }
        let data_end = self.store.data_end()?;
        if let Some((end, what)) = prev
            && end > data_end
        {
            report
                .problems
                .push(format!("{what} extends past the extent area ({data_end})"));
        }

        if !self.db.check_integrity().map_err(db_err)? {
            report
                .problems
                .push("redb integrity check failed (it repaired in memory only)".into());
        }
        Ok(report)
    }
}
