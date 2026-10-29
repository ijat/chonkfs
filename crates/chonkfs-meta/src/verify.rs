//! Deep verification for `chonkfs check`: every metadata copy, every
//! compressed block decoded, allocator consistency, and redb's own integrity
//! check.

use std::collections::BTreeMap;

use chonkfs_format::{BLOCK_SIZE as EXTENT_BLOCK, DATA_START, ExtentRef, MetaBlock, MirrorRef};

use crate::Meta;
use crate::coding::Coding;
use crate::error::{MetaError, Result, db_err};

/// What [`Meta::verify`] found. Problems are listed, not returned as errors,
/// so `check` can report everything in one pass.
#[derive(Debug, Default)]
pub struct VerifyReport {
    /// Logical size of the redb file.
    pub logical_len: u64,
    /// Metadata blocks holding data (holes excluded).
    pub blocks: usize,
    /// Of those, the ones stored compressed or transformed.
    pub coded_blocks: usize,
    /// Bytes the metadata occupies in the image: both copies of every
    /// block and of the page table, each rounded up to the extent block
    /// (the allocator state is the store's, not counted).
    pub stored_len: u64,
    /// The part of `stored_len` the blocks take (both copies, no page
    /// table): against `blocks` × 2 × [`BLOCK_SIZE`](crate::BLOCK_SIZE) it
    /// gives the metadata compression ratio.
    pub blocks_stored_len: u64,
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
    /// Reads and checksums both copies of every metadata extent, decodes
    /// both copies of every compressed block, checks no live extent overlaps
    /// another or a free range, that no allocated space is unaccounted for,
    /// then runs redb's integrity check (skipped, as a problem, when a block
    /// doesn't decode: redb would only fail on it).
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

    /// Runs redb's integrity check alone: every page of the metadata
    /// database, no file data (unlike [`verify`](Self::verify), which
    /// checksum-reads every extent). `Ok(false)` means redb found damage (and repaired it in
    /// memory only); an `Err` means the check could not run.
    ///
    /// On a crafted image redb may panic or abort here instead of
    /// returning; callers that cannot afford that run it in a child process.
    pub fn check_integrity(&mut self) -> Result<bool> {
        self.db
            .as_mut()
            .ok_or(MetaError::Poisoned)?
            .check_integrity()
            .map_err(db_err)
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
        let coding = Coding::builtin();
        let mut coded: Vec<(u64, MetaBlock)> = Vec::new();
        {
            let pages = self.backend.pages()?;
            report.logical_len = pages.len_for_verify();
            if let Some(root) = pages.root() {
                mirror("page table", &root);
            }
            for (idx, b) in pages.blocks().iter().enumerate() {
                let Some(b) = b else { continue };
                report.blocks += 1;
                mirror("metadata block", &b.mirror);
                // Load checked the table it read; this also covers blocks
                // written since, with the same limits.
                if let Err(e) = coding.check(b) {
                    report.problems.push(format!("metadata block {idx}: {e}"));
                } else if !b.is_raw() {
                    coded.push((idx as u64, *b));
                }
            }
            report.coded_blocks = coded.len();
            let occupied = |m: &MirrorRef| {
                m.copies
                    .iter()
                    .map(|c| u64::from(c.len).div_ceil(EXTENT_BLOCK) * EXTENT_BLOCK)
                    .sum::<u64>()
            };
            report.blocks_stored_len = pages
                .blocks()
                .iter()
                .flatten()
                .map(|b| occupied(&b.mirror))
                .sum();
            report.stored_len =
                report.blocks_stored_len + pages.root().as_ref().map_or(0, occupied);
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

        // Each copy on its own: the reader falls back to the second copy,
        // so it has to decode too. A copy that failed its checksum is
        // reported above already.
        let mut undecodable = false;
        for (idx, b) in &coded {
            for c in &b.mirror.copies {
                let Ok(stored) = self.store.read_extent(c) else {
                    continue;
                };
                if let Err(e) = coding.decode(*idx, b, &stored) {
                    report.problems.push(format!("copy at {}: {e}", c.offset));
                    undecodable = true;
                }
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

        check_space(&live, &alloc, data_end, &spans, &mut report);

        if undecodable {
            report
                .problems
                .push("redb integrity check skipped: metadata blocks don't decode".into());
        } else if !self.check_integrity()? {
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
