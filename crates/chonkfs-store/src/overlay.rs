//! A write overlay over another backing, held in memory.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::backing::{Backing, HostSpace};

/// Bytes the overlay keeps per page. Writes copy whole pages in, so a small
/// write costs one page, not the file.
const PAGE: u64 = 4096;

/// Default for [`OverlayBacking::new`]: overlay bytes held at most.
pub const DEFAULT_OVERLAY_CAP: u64 = 512 << 20;

#[derive(Debug)]
struct State {
    /// Current length as the layer above sees it.
    len: u64,
    /// Bytes `[0, inner_len)` of the inner backing still show through; past
    /// it (after a shrink, or beyond the inner end) unwritten bytes are zero.
    inner_len: u64,
    /// Pages written, by page index.
    pages: BTreeMap<u64, Box<[u8]>>,
}

/// Lets a writable [`Store`](crate::Store) rehearse its writes on top of a
/// backing it must not change: reads see what was written over the inner
/// bytes, while `write_at`, `set_len` and `sync` touch memory only. Nothing
/// reaches the inner backing, so it can be a read-only file.
///
/// Memory use is capped (see [`with_cap`](Self::with_cap)): a rehearsal on a
/// crafted image must not be able to eat the machine, so writes past the cap
/// fail with an `io::Error` as a full disk would.
#[derive(Debug)]
pub struct OverlayBacking {
    inner: Box<dyn Backing>,
    cap: u64,
    state: Mutex<State>,
}

impl OverlayBacking {
    /// An overlay over `inner` holding at most [`DEFAULT_OVERLAY_CAP`] bytes.
    pub fn new(inner: Box<dyn Backing>) -> io::Result<Self> {
        Self::with_cap(inner, DEFAULT_OVERLAY_CAP)
    }

    /// An overlay over `inner` holding at most `cap` written bytes, counted
    /// in whole pages of 4096.
    pub fn with_cap(inner: Box<dyn Backing>, cap: u64) -> io::Result<Self> {
        let len = inner.len()?;
        Ok(Self {
            inner,
            cap,
            state: Mutex::new(State {
                len,
                inner_len: len,
                pages: BTreeMap::new(),
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panic while the lock is held leaves `State` consistent: every
        // update happens after the fallible reads.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What page `index` holds before any overlay write: the inner bytes up
    /// to `inner_len`, zeros after.
    fn base_page(&self, inner_len: u64, index: u64) -> io::Result<Box<[u8]>> {
        let mut page = vec![0u8; PAGE as usize].into_boxed_slice();
        let start = index * PAGE;
        if start < inner_len {
            let n = (inner_len - start).min(PAGE) as usize;
            self.inner.read_at(start, &mut page[..n])?;
        }
        Ok(page)
    }
}

fn out_of_range() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end")
}

impl Backing for OverlayBacking {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or_else(out_of_range)?;
        let s = self.state();
        if end > s.len {
            return Err(out_of_range());
        }
        let mut done = 0;
        while done < buf.len() {
            let at = offset + done as u64;
            let (index, within) = (at / PAGE, (at % PAGE) as usize);
            let n = (buf.len() - done).min(PAGE as usize - within);
            let dst = &mut buf[done..done + n];
            if let Some(page) = s.pages.get(&index) {
                dst.copy_from_slice(&page[within..within + n]);
            } else {
                // Bytes of this stretch below `inner_len` come from the
                // inner backing, the rest are zero.
                let from_inner = s.inner_len.saturating_sub(at).min(n as u64) as usize;
                if from_inner > 0 {
                    self.inner.read_at(at, &mut dst[..from_inner])?;
                }
                dst[from_inner..].fill(0);
            }
            done += n;
        }
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| io::Error::other("write past the maximum offset"))?;
        let mut s = self.state();
        let (first, last) = (offset / PAGE, (end - 1) / PAGE);
        let new_pages = (first..=last).filter(|i| !s.pages.contains_key(i)).count() as u64;
        let held = (s.pages.len() as u64).saturating_add(new_pages);
        if held.saturating_mul(PAGE) > self.cap {
            return Err(io::Error::other(format!(
                "overlay full: {} byte cap",
                self.cap
            )));
        }
        let inner_len = s.inner_len;
        let mut done = 0;
        for index in first..=last {
            let page = match s.pages.entry(index) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => e.insert(self.base_page(inner_len, index)?),
            };
            let at = offset + done as u64;
            let within = (at % PAGE) as usize;
            let n = (data.len() - done).min(PAGE as usize - within);
            page[within..within + n].copy_from_slice(&data[done..done + n]);
            done += n;
        }
        s.len = s.len.max(end);
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.state().len)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        let mut s = self.state();
        if len < s.len {
            s.inner_len = s.inner_len.min(len);
            s.pages.split_off(&len.div_ceil(PAGE));
            // The page the cut falls in keeps its head; its tail must read
            // as zeros if the file grows again.
            if !len.is_multiple_of(PAGE)
                && let Some(page) = s.pages.get_mut(&(len / PAGE))
            {
                page[(len % PAGE) as usize..].fill(0);
            }
        }
        s.len = len;
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn host_space(&self) -> io::Result<Option<HostSpace>> {
        self.inner.host_space()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::SimDisk;

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn overlay_over(image: Vec<u8>) -> (std::sync::Arc<SimDisk>, OverlayBacking) {
        let disk = SimDisk::from_image(image);
        let overlay = OverlayBacking::new(Box::new(disk.clone())).unwrap();
        (disk, overlay)
    }

    fn read(o: &OverlayBacking, offset: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0xAA; len];
        o.read_at(offset, &mut buf).unwrap();
        buf
    }

    #[test]
    fn a_write_then_a_read_returns_the_written_bytes() {
        let (_d, o) = overlay_over(pattern(20_000, 1));
        let data = pattern(5000, 9);
        o.write_at(3000, &data).unwrap();
        assert_eq!(read(&o, 3000, 5000), data);
    }

    #[test]
    fn untouched_ranges_read_the_inner_bytes() {
        let img = pattern(20_000, 1);
        let (_d, o) = overlay_over(img.clone());
        o.write_at(9000, &[1, 2, 3]).unwrap();
        assert_eq!(read(&o, 0, 8192), img[..8192]);
        assert_eq!(read(&o, 12_288, 7712), img[12_288..]);
        assert_eq!(o.len().unwrap(), 20_000);
    }

    #[test]
    fn a_read_straddling_written_and_unwritten_ranges_is_correct() {
        let img = pattern(20_000, 1);
        let (_d, o) = overlay_over(img.clone());
        let data = pattern(100, 5);
        o.write_at(4090, &data).unwrap();
        let mut want = img.clone();
        want[4090..4190].copy_from_slice(&data);
        assert_eq!(read(&o, 4000, 400), want[4000..4400]);
        assert_eq!(read(&o, 0, 20_000), want);
    }

    #[test]
    fn shrinking_then_growing_reads_zeros_past_the_cut() {
        let img = pattern(20_000, 1);
        let (_d, o) = overlay_over(img.clone());
        o.write_at(5000, &pattern(100, 7)).unwrap();
        o.set_len(5050).unwrap();
        assert_eq!(o.len().unwrap(), 5050);
        o.set_len(30_000).unwrap();
        let all = read(&o, 0, 30_000);
        assert_eq!(all[..5000], img[..5000]);
        assert_eq!(all[5000..5050], pattern(100, 7)[..50]);
        assert!(all[5050..].iter().all(|&b| b == 0));
    }

    #[test]
    fn a_write_past_the_end_grows_with_a_zero_gap() {
        let (_d, o) = overlay_over(pattern(1000, 1));
        o.write_at(10_000, &[7; 10]).unwrap();
        assert_eq!(o.len().unwrap(), 10_010);
        assert!(read(&o, 1000, 9000).iter().all(|&b| b == 0));
        assert_eq!(read(&o, 10_000, 10), [7; 10]);
    }

    #[test]
    fn reading_past_the_end_fails() {
        let (_d, o) = overlay_over(pattern(1000, 1));
        assert!(o.read_at(990, &mut [0; 11]).is_err());
        assert!(o.read_at(u64::MAX, &mut [0; 2]).is_err());
    }

    #[test]
    fn the_inner_backing_is_never_changed() {
        let img = pattern(30_000, 3);
        let (disk, o) = overlay_over(img.clone());
        o.write_at(0, &pattern(9000, 2)).unwrap();
        o.set_len(100).unwrap();
        o.write_at(40_000, &[1; 5000]).unwrap();
        o.set_len(10).unwrap();
        o.sync().unwrap();
        assert_eq!(disk.image(), img);
        assert_eq!(disk.ops(), 0);
    }

    #[test]
    fn the_cap_is_enforced_in_pages() {
        let disk = SimDisk::from_image(pattern(100_000, 1));
        let o = OverlayBacking::with_cap(Box::new(disk), 2 * PAGE).unwrap();
        o.write_at(0, &[1; 10]).unwrap();
        o.write_at(10, &[1; 10]).unwrap(); // same page: no new cost
        o.write_at(PAGE, &[1; 10]).unwrap();
        assert!(o.write_at(2 * PAGE, &[1; 10]).is_err());
        // A failed write changes nothing; the held pages still take writes.
        assert_eq!(o.len().unwrap(), 100_000);
        o.write_at(PAGE + 20, &[2; 4]).unwrap();
        // A write spanning one held and one new page counts the new one.
        assert!(o.write_at(2 * PAGE - 2, &[1; 4]).is_err());
        // Shrinking frees pages.
        o.set_len(10).unwrap();
        o.write_at(2 * PAGE, &[1; 10]).unwrap();
    }
}
