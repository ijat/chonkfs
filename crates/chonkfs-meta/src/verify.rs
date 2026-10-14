//! Deep verification for `chonkfs check`: every metadata copy, allocator
//! consistency, and redb's own integrity check.

use std::collections::BTreeMap;

use chonkfs_format::{BLOCK_SIZE as EXTENT_BLOCK, DATA_START, ExtentRef, MirrorRef};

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
    /// Bytes the metadata occupies in the image: both copies of every
    /// block and of the page table, each rounded up to the extent block
    /// (the allocator state is the store's, not counted).
    pub stored_len: u64,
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
    /// live extent overlaps another or a free range, that no allocated space
    /// is unaccounted for, then runs redb's integrity check.
    ///
    /// Only metadata is known to be live here; use [`verify_with`](Self::verify_with)
    /// on an image that also holds file data.
    pub fn verify(&mut self) -> Result<VerifyReport> {
        self.verify_with(&[])
    }

    /// Like [`verify`](Self::verify), for images whose upper layers own extents
    /// the metadata store doesn't know about. Each `extra` extent (labelled for
    /// the report) is checksum-read and counts as live in the overlap and
    /// space checks. Without them, file data would show up as a leak.
    ///
    /// Run it on a quiescent image: no operation may be between writing an
    /// extent and committing the metadata that references it.
    pub fn verify_with(&mut self, extra: &[(&'static str, ExtentRef)]) -> Result<VerifyReport> {
        self.verify_reporting(extra, &mut |_, _| {})
    }

    /// [`verify_with`](Self::verify_with), calling `read(done, total)` after
    /// each extent it checksum-reads, in bytes (for a progress display).
    pub fn verify_reporting(
        &mut self,
        extra: &[(&'static str, ExtentRef)],
        read: &mut dyn FnMut(u64, u64),
    ) -> Result<VerifyReport> {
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
            report.stored_len = pages
                .root()
                .iter()
                .chain(pages.blocks().iter().flatten())
                .flat_map(|m| m.copies.iter())
                .map(|c| u64::from(c.len).div_ceil(EXTENT_BLOCK) * EXTENT_BLOCK)
                .sum();
        }
        if let Some(root) = self.store.header()?.current_root() {
            mirror("allocator state", &root.alloc);
        }
        live.extend_from_slice(extra);

        let total: u64 = live.iter().map(|(_, e)| u64::from(e.len)).sum();
        let mut done = 0u64;
        for (what, e) in &live {
            report.copies_checked += 1;
            if let Err(err) = self.store.read_extent(e) {
                report.problems.push(format!("{what}: {err}"));
            }
            done += u64::from(e.len);
            read(done, total);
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

        check_space(&live, &alloc, data_end, &spans, &mut report);

        if !self.db.check_integrity().map_err(db_err)? {
            report
                .problems
                .push("redb integrity check failed (it repaired in memory only)".into());
        }
        Ok(report)
    }
}

/// Allocated space (the extent area minus free ranges) must equal the
/// block-rounded live extents plus pending frees: more means an extent was
/// allocated and then forgotten (a leak), less means a double reference.
fn check_space(
    live: &[(&'static str, ExtentRef)],
    alloc: &chonkfs_format::AllocState,
    data_end: u64,
    spans: &BTreeMap<u64, (u64, String)>,
    report: &mut VerifyReport,
) {
    let free: u64 = alloc.free.iter().map(|r| r.len).sum();
    let allocated = data_end.saturating_sub(DATA_START).saturating_sub(free);
    let referenced: u64 = live
        .iter()
        .map(|(_, e)| u64::from(e.len).div_ceil(EXTENT_BLOCK) * EXTENT_BLOCK)
        .sum::<u64>()
        + alloc.pending.iter().map(|p| p.range.len).sum::<u64>();
    if allocated > referenced {
        // Name where: stretches of the extent area that nothing covers.
        let mut cursor = DATA_START;
        let mut holes = Vec::new();
        for (start, (end, _)) in spans {
            if *start > cursor {
                holes.push(format!("{}+{}", cursor, start - cursor));
            }
            // Extents occupy whole blocks; `end` is the exact byte end.
            cursor = cursor.max(end.div_ceil(EXTENT_BLOCK) * EXTENT_BLOCK);
        }
        if data_end > cursor {
            holes.push(format!("{}+{}", cursor, data_end - cursor));
        }
        holes.truncate(8);
        report.problems.push(format!(
            "{} bytes are allocated but referenced by nothing (leak); unreferenced at {}",
            allocated - referenced,
            holes.join(", ")
        ));
    } else if allocated < referenced {
        report.problems.push(format!(
            "{} bytes more are referenced than allocated",
            referenced - allocated
        ));
    }
}
