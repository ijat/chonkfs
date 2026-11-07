//! Target `repair`: self-healing reads and `scrub` on a damaged image.
//!
//! The input is an image (a whole file, or redb bytes sealed into a valid one
//! as `volume` does) plus damage selectors that flip or fail blocks of it.
//! The target holds the undamaged image as its oracle and runs, on
//! simulated disks, a bounded read walk of the damaged image (self-heal), a
//! dry-run scrub and a repairing scrub. It ends the process with a deliberate
//! abort, as `recovery` does, when a repair promise breaks; any other panic
//! or hang is a finding too.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

use chonkfs_core::{ScrubItem, ScrubOptions, ScrubReport, Volume, scrub as run_scrub};
use chonkfs_format::{BLOCK_SIZE, Checksum, HEADER_SIZE};
use chonkfs_meta::Meta;
use chonkfs_store::testing::SimDisk;
use chonkfs_store::{OpenOptions, Store};
use chonkfs_vfs::{FileKind, Filesystem, Ino};

use super::seal::reseal_image_headers;
use super::volume::{self, seal};

/// Flag bit: the input carries a whole image file (its header copies get
/// their checksums recomputed first, as in `image`); otherwise a features
/// byte and redb bytes follow, sealed into a fresh image as in `volume`.
/// Bit 0 is `volume`'s case-sensitivity bit.
pub(crate) const WHOLE_IMAGE: u8 = 1 << 1;

/// Most damage selectors of an input (the count byte is taken modulo
/// `MAX_DAMAGE + 1`).
const MAX_DAMAGE: u8 = 31;
/// Bytes of an image block, as the damage selectors address it.
const BLOCK: usize = BLOCK_SIZE as usize;
/// Blocks the two header start slots take; damage there can make the open
/// land on an older root, whose contents legitimately differ.
const HEADER_BLOCKS: usize = 2 * HEADER_SIZE / BLOCK;

/// Regular files the read walk reads at most.
const MAX_FILES: usize = 16;
/// Directories the read walk lists at most.
const MAX_DIRS: usize = 32;
/// Bytes the read walk reads from each file at most.
const MAX_FILE_READ: u64 = 512 * 1024;
/// Bytes of one read call of the walk, so a file is read across several packs.
const PIECE: u32 = 128 * 1024;

/// What a run of the target did, so tests can tell a seed that reaches the
/// repair code from one that bounces off an early check.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RepairOutcome {
    /// Reads of the damaged image whose bytes were compared with the
    /// undamaged image's (healed or not).
    pub compared: usize,
    /// Pack reads the damaged image served from recovery data.
    pub healed: u64,
    /// Metadata copies the scrub restored.
    pub copies: usize,
    /// Packs the scrub restored.
    pub packs: usize,
    /// Parity extents the scrub restored.
    pub parity: usize,
    /// Header copies (slot or tail) the scrub rewrote.
    pub headers: usize,
    /// Damaged items the scrub reported it cannot repair or refused.
    pub left: usize,
}

/// `[flags][count][count × (block: u16, kind: u8)][image]`, or with
/// [`WHOLE_IMAGE`] clear `[flags][count][damage][features][redb bytes]`.
/// A selector's block is taken modulo the image's block count; an even `kind`
/// flips a byte of it (at `32 × (kind >> 1)`), an odd one makes `1 +
/// (kind >> 1) % 8` blocks from it unreadable (the first such selector only;
/// a disk has one failing span here).
///
/// Then, on copies of the damaged image: a read-only bounded read walk; a
/// dry-run scrub; a repairing scrub. The abort conditions:
///
/// - a read the damaged image answers returns other bytes than the
///   undamaged image's for the same range (unless a header start slot was
///   hit, which can legitimately select an older root);
/// - the read-only walk or the dry run changed a byte of the image;
/// - the scrub changed a byte outside the header slots, the tail copy and the
///   extents it reports it restored or failed to restore, or lengthened the
///   image past the tail copy;
/// - an extent the scrub reports restored does not read back verified.
pub fn repair(data: &[u8]) {
    repair_op(data);
}

/// Runs the target; see [`RepairOutcome`].
pub fn repair_op(data: &[u8]) -> RepairOutcome {
    let Some(input) = Input::parse(data) else {
        return RepairOutcome::default();
    };
    let Some(image) = input.image() else {
        return RepairOutcome::default();
    };
    if image.len() < BLOCK {
        return RepairOutcome::default();
    }
    let (reference, _) = walk(SimDisk::from_image(image.clone()));
    let damage = Damage::new(&input.hits, image.len());
    let mut damaged = image;
    for &(at, mask) in &damage.flips {
        damaged[at] ^= mask;
    }
    let compare = !damage.touches_header_slots();
    let mut out = RepairOutcome::default();

    // Self-heal: a read-only walk over the damaged image.
    let disk = damage.disk(&damaged);
    let (seen, healed) = walk(disk.clone());
    out.healed = healed;
    if compare {
        out.compared += or_abort(check_reads(
            "a read of the damaged image",
            &reference,
            &seen,
        ));
    }
    if disk.image() != damaged {
        finding("a read-only walk wrote to the image");
    }

    // Dry run: nothing is written.
    let disk = damage.disk(&damaged);
    let _ = run_scrub(Box::new(disk.clone()), ScrubOptions { dry_run: true }, None);
    if disk.image() != damaged {
        finding("a dry-run scrub wrote to the image");
    }

    // Repair.
    let data_end = newest_data_end(&damaged);
    let disk = damage.disk(&damaged);
    let Ok(report) = run_scrub(
        Box::new(disk.clone()),
        ScrubOptions { dry_run: false },
        None,
    ) else {
        return out;
    };
    count(&report, &mut out);
    disk.clear_read_faults();
    let after = disk.image();
    or_abort(check_writes(&damaged, &after, data_end, &report));
    or_abort(check_read_back(&disk, &report));
    if compare {
        out.compared += or_abort(check_reads(
            "a read of the scrubbed image",
            &reference,
            &walk(disk).0,
        ));
    }
    out
}

fn finding(what: &str) -> ! {
    eprintln!("chonkfs-fuzz: repair: {what}");
    std::process::abort()
}

/// The value of a passed check, or a [`finding`] for a failed one.
fn or_abort<T>(checked: Result<T, String>) -> T {
    checked.unwrap_or_else(|what| finding(&what))
}

/// The decoded input.
struct Input<'a> {
    flags: u8,
    hits: Vec<(u16, u8)>,
    rest: &'a [u8],
}

impl<'a> Input<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let (&flags, rest) = data.split_first()?;
        let (&count, mut rest) = rest.split_first()?;
        let mut hits = Vec::new();
        for _ in 0..count % (MAX_DAMAGE + 1) {
            let (head, tail) = rest.split_first_chunk::<3>()?;
            hits.push((u16::from_le_bytes([head[0], head[1]]), head[2]));
            rest = tail;
        }
        Some(Self { flags, hits, rest })
    }

    /// The undamaged image: a whole file with its header checksums
    /// recomputed, or redb bytes sealed into a fresh one.
    fn image(&self) -> Option<Vec<u8>> {
        if self.flags & WHOLE_IMAGE != 0 {
            let mut image = self.rest.to_vec();
            if image.len() >= 3 * HEADER_SIZE {
                reseal_image_headers(&mut image);
            }
            return Some(image);
        }
        let (&features, logical) = self.rest.split_first()?;
        seal(self.flags, features, logical)
    }
}

/// What the selectors do to an image of a given length.
struct Damage {
    /// Bytes to change, as `(offset, xor mask)`.
    flips: Vec<(usize, u8)>,
    /// Blocks that fail to read, like a bad patch of the disk.
    failing: Option<Range<usize>>,
}

impl Damage {
    fn new(hits: &[(u16, u8)], len: usize) -> Self {
        let blocks = len / BLOCK;
        let mut flips = Vec::new();
        let mut failing = None;
        for &(block, kind) in hits {
            let block = usize::from(block) % blocks.max(1);
            if kind & 1 == 0 {
                let at = block * BLOCK + usize::from(kind >> 1) * 32;
                if at < len {
                    flips.push((at, 0xff));
                }
            } else if failing.is_none() {
                let run = 1 + usize::from(kind >> 1) % 8;
                failing = Some(block * BLOCK..((block + run) * BLOCK).min(len));
            }
        }
        Self { flips, failing }
    }

    fn touches_header_slots(&self) -> bool {
        let slots = HEADER_BLOCKS * BLOCK;
        self.flips.iter().any(|&(at, _)| at < slots)
            || self.failing.as_ref().is_some_and(|f| f.start < slots)
    }

    /// A disk holding `image` with the failing span in place.
    fn disk(&self, image: &[u8]) -> Arc<SimDisk> {
        let disk = SimDisk::from_image(image.to_vec());
        if let Some(span) = &self.failing {
            disk.fail_reads(
                span.start as u64..span.end as u64,
                std::io::ErrorKind::Other,
            );
        }
        disk
    }
}

/// The hash of every `(inode, offset)` piece of file data the walk could
/// read; nothing for a piece that errored.
type Reads = BTreeMap<(u64, u64), Checksum>;

/// Opens the image on `disk` read-only and walks it; also how many pack reads
/// the volume healed.
fn walk(disk: Arc<SimDisk>) -> (Reads, u64) {
    let opened = Store::open(
        disk,
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .ok()
    .and_then(|(store, _)| Meta::open(Arc::new(store)).ok())
    .and_then(|meta| Volume::open(meta, volume::options()).ok());
    let Some(vol) = opened else {
        return (Reads::new(), 0);
    };
    let seen = read_walk(&vol);
    let healed = vol.healed_reads();
    let _ = vol.close();
    (seen, healed)
}

fn read_walk(fs: &impl Filesystem) -> Reads {
    let mut seen = Reads::new();
    let (mut dirs, mut files) = (0, 0);
    let mut queue = VecDeque::from([Ino::ROOT]);
    while let Some(dir) = queue.pop_front() {
        if dirs == MAX_DIRS {
            break;
        }
        dirs += 1;
        let mut children = Vec::new();
        let listed = fs.readdir(dir, None, 0, &mut |e| {
            if e.name != b"." && e.name != b".." && children.len() < 512 {
                children.push(e.ino);
            }
            children.len() < 512
        });
        if listed.is_err() {
            continue;
        }
        for ino in children {
            let Ok(attr) = fs.getattr(ino, None) else {
                continue;
            };
            match attr.kind {
                FileKind::Dir => queue.push_back(ino),
                FileKind::File if files < MAX_FILES => {
                    files += 1;
                    let end = attr.size.min(MAX_FILE_READ);
                    let mut at = 0;
                    while at < end {
                        let size = u32::try_from(end - at).map_or(PIECE, |n| n.min(PIECE));
                        if let Ok(bytes) = fs.read(ino, None, at, size) {
                            seen.insert((ino.0, at), Checksum::of(&bytes));
                        }
                        at += u64::from(PIECE);
                    }
                }
                _ => {}
            }
        }
    }
    seen
}

/// How many pieces both images could read, or why one differs.
fn check_reads(what: &str, reference: &Reads, seen: &Reads) -> Result<usize, String> {
    let mut compared = 0;
    for (key, hash) in seen {
        if let Some(wanted) = reference.get(key) {
            compared += 1;
            if hash != wanted {
                return Err(format!(
                    "{what} returned other bytes than the undamaged image's (inode {} offset {})",
                    key.0, key.1
                ));
            }
        }
    }
    Ok(compared)
}

/// The end of the extent area the damaged image's newest root names; where
/// the tail copy sits.
fn newest_data_end(image: &[u8]) -> Option<u64> {
    let (store, _) = Store::open(
        SimDisk::from_image(image.to_vec()),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    )
    .ok()?;
    store.data_end().ok()
}

/// Block-aligned spans of the image a scrub may have written.
fn allowed_spans(data_end: Option<u64>, report: &ScrubReport) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    spans.push(0..HEADER_BLOCKS * BLOCK);
    if let Some(end) = data_end.and_then(|e| usize::try_from(e).ok()) {
        spans.push(end..end.saturating_add(HEADER_SIZE));
    }
    let extents = report
        .repairs
        .iter()
        .map(|r| &r.item)
        .chain(report.unrepairable.iter().map(|u| &u.item))
        .chain(report.refused.iter().map(|r| &r.repair.item))
        .filter_map(ScrubItem::extent);
    for e in extents {
        if let Ok(start) = usize::try_from(e.offset) {
            let len = (e.len as usize).div_ceil(BLOCK) * BLOCK;
            spans.push(start..start.saturating_add(len));
        }
    }
    spans
}

fn check_writes(
    before: &[u8],
    after: &[u8],
    data_end: Option<u64>,
    report: &ScrubReport,
) -> Result<(), String> {
    let spans = allowed_spans(data_end, report);
    let tail_end = data_end
        .and_then(|e| usize::try_from(e).ok())
        .map_or(0, |e| e.saturating_add(HEADER_SIZE));
    if after.len() > before.len().max(tail_end) {
        return Err("the scrub lengthened the image past the tail copy".into());
    }
    let common = before.len().min(after.len());
    for start in (0..common).step_by(BLOCK) {
        let end = (start + BLOCK).min(common);
        if before[start..end] != after[start..end]
            && !spans.iter().any(|s| s.start <= start && start < s.end)
        {
            return Err(format!(
                "the scrub changed bytes at {start}, outside the header slots, the tail copy and what it restored"
            ));
        }
    }
    Ok(())
}

/// Every extent the scrub says it restored reads back verified.
fn check_read_back(disk: &Arc<SimDisk>, report: &ScrubReport) -> Result<(), String> {
    if report.dry_run {
        return Ok(());
    }
    let Ok((store, _)) = Store::open(
        disk.clone(),
        OpenOptions {
            writable: false,
            rollback: 0,
        },
    ) else {
        return Ok(());
    };
    for repair in &report.repairs {
        if let Some(extent) = repair.item.extent()
            && store.read_extent(&extent).is_err()
        {
            return Err(format!(
                "a restored extent does not read back verified: {}",
                repair.item
            ));
        }
    }
    Ok(())
}

fn count(report: &ScrubReport, out: &mut RepairOutcome) {
    for repair in &report.repairs {
        match repair.item {
            ScrubItem::MetaCopy { .. } => out.copies += 1,
            ScrubItem::Pack { .. } => out.packs += 1,
            ScrubItem::Parity { .. } => out.parity += 1,
            ScrubItem::Header(_) => out.headers += 1,
            _ => {}
        }
    }
    out.left = report.unrepairable.len() + report.refused.len();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A report that restored nothing.
    fn nothing() -> ScrubReport {
        ScrubReport::default()
    }

    #[test]
    fn a_read_with_other_bytes_is_caught() {
        let reference = Reads::from([((5, 0), Checksum::of(b"a")), ((5, 1), Checksum::of(b"b"))]);
        let same = Reads::from([((5, 0), Checksum::of(b"a")), ((6, 0), Checksum::of(b"x"))]);
        assert_eq!(check_reads("x", &reference, &same), Ok(1));
        let other = Reads::from([((5, 1), Checksum::of(b"c"))]);
        assert!(check_reads("x", &reference, &other).is_err());
    }

    #[test]
    fn a_write_outside_the_allowed_spans_is_caught() {
        let before = vec![0u8; 20 * BLOCK];
        let data_end = 10 * BLOCK;
        let changed = |at: usize| {
            let mut after = before.clone();
            after[at] = 1;
            check_writes(&before, &after, Some(data_end as u64), &nothing())
        };
        // Header slots and the tail copy.
        assert!(changed(0).is_ok());
        assert!(changed(2 * HEADER_SIZE - 1).is_ok());
        assert!(changed(data_end + 7).is_ok());
        // Anything else.
        assert!(changed(2 * HEADER_SIZE).is_err());
        assert!(changed(data_end - 1).is_err());
        assert!(changed(data_end + HEADER_SIZE).is_err());
        // An image grown past the tail copy.
        let short = vec![0u8; data_end + HEADER_SIZE];
        let mut longer = short.clone();
        longer.push(0);
        assert!(check_writes(&short, &short, Some(data_end as u64), &nothing()).is_ok());
        assert!(check_writes(&short, &longer, Some(data_end as u64), &nothing()).is_err());
    }

    #[test]
    fn damage_selectors_are_taken_modulo_the_image() {
        let damage = Damage::new(&[(u16::MAX, 0), (3, 7)], 4 * BLOCK);
        assert_eq!(damage.flips, [(((u16::MAX as usize) % 4) * BLOCK, 0xff)]);
        assert_eq!(damage.failing, Some(3 * BLOCK..4 * BLOCK));
        assert!(!damage.touches_header_slots());
        assert!(Damage::new(&[(1, 0)], 4 * BLOCK).touches_header_slots());
    }

    #[test]
    fn short_and_empty_inputs_return_at_once() {
        assert_eq!(repair_op(&[]), RepairOutcome::default());
        assert_eq!(repair_op(&[WHOLE_IMAGE, 31]), RepairOutcome::default());
        assert_eq!(
            repair_op(&[WHOLE_IMAGE, 0, 1, 2, 3]),
            RepairOutcome::default()
        );
    }
}
