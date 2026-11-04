//! A simulated disk for crash tests (enabled by the `testing` feature).
//!
//! [`SimDisk`] keeps two views: what the program sees, and what would survive
//! a power cut. Writes become durable only at [`Backing::sync`]. Between
//! syncs a real drive may persist any subset of writes, in any order, and may
//! tear a write at sector boundaries; [`SimDisk::crash_images`] enumerates a
//! representative set of those outcomes.

use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::backing::Backing;

/// Sector size assumed for torn writes.
const SECTOR: usize = 512;

#[derive(Debug, Clone)]
enum Op {
    Write { offset: u64, data: Vec<u8> },
    SetLen(u64),
}

#[derive(Debug, Default)]
struct SimState {
    durable: Vec<u8>,
    current: Vec<u8>,
    pending: Vec<Op>,
    ops: u64,
    crash_at: Option<u64>,
    crashed: bool,
    /// `(writes to let through first, error kind)`; see `fail_write`.
    fail_write: Option<(u64, io::ErrorKind)>,
    /// Reads overlapping this byte range fail with this kind; see `fail_reads`.
    fail_reads: Option<(Range<u64>, io::ErrorKind)>,
    /// Bytes requested by `read_at` so far, including failed reads.
    read_bytes: u64,
}

/// In-memory image that can lose power on demand.
#[derive(Debug, Default)]
pub struct SimDisk {
    state: Mutex<SimState>,
}

fn apply(img: &mut Vec<u8>, op: &Op) {
    match op {
        Op::Write { offset, data } => {
            let start = *offset as usize;
            let end = start + data.len();
            if img.len() < end {
                img.resize(end, 0);
            }
            img[start..end].copy_from_slice(data);
        }
        Op::SetLen(len) => img.resize(*len as usize, 0),
    }
}

fn power_cut() -> io::Error {
    io::Error::other("simulated power cut")
}

impl SimDisk {
    /// An empty disk.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A disk whose durable contents are `image`.
    pub fn from_image(image: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SimState {
                durable: image.clone(),
                current: image,
                ..SimState::default()
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, SimState> {
        // Test-only code: a poisoned lock means a test already panicked.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Cuts power at the `n`-th mutating call (write, set_len or sync,
    /// counted from 0 over the disk's lifetime): that call and every later
    /// one fail, and none of them takes effect.
    pub fn crash_at(&self, n: u64) {
        self.state().crash_at = Some(n);
    }

    /// Makes one future `write_at` fail with `kind`, without cutting power:
    /// `skip` writes succeed first, the next one returns the error and has no
    /// effect (it isn't counted by [`ops`](Self::ops) either), and later
    /// writes succeed again.
    pub fn fail_write(&self, skip: u64, kind: io::ErrorKind) {
        self.state().fail_write = Some((skip, kind));
    }

    /// Makes every read that overlaps `range` fail with `kind` until
    /// [`clear_read_faults`](Self::clear_read_faults), like a bad sector. The
    /// failed read still counts in [`read_bytes`](Self::read_bytes).
    pub fn fail_reads(&self, range: Range<u64>, kind: io::ErrorKind) {
        self.state().fail_reads = Some((range, kind));
    }

    /// Lifts the fault set by [`fail_reads`](Self::fail_reads).
    pub fn clear_read_faults(&self) {
        self.state().fail_reads = None;
    }

    /// Mutating calls so far.
    pub fn ops(&self) -> u64 {
        self.state().ops
    }

    /// Bytes requested by reads over the disk's lifetime, counted before the
    /// read is checked against the image (a reader allocates its buffer
    /// first, so this is also what reads cost in memory). Lets tests count
    /// work instead of timing it.
    pub fn read_bytes(&self) -> u64 {
        self.state().read_bytes
    }

    /// Whether power has been cut.
    pub fn crashed(&self) -> bool {
        self.state().crashed
    }

    /// What the program currently sees.
    pub fn image(&self) -> Vec<u8> {
        self.state().current.clone()
    }

    /// Possible disk contents after a power cut now: nothing unsynced,
    /// everything, every prefix, everything but one write, and each write
    /// torn after its first sector, deduplicated.
    pub fn crash_images(&self) -> Vec<Vec<u8>> {
        let s = self.state();
        let n = s.pending.len();
        let build = |keep: &dyn Fn(usize) -> bool, torn: Option<usize>| {
            let mut img = s.durable.clone();
            for (i, op) in s.pending.iter().enumerate() {
                if !keep(i) {
                    continue;
                }
                match (op, torn) {
                    (Op::Write { offset, data }, Some(t)) if t == i && data.len() > SECTOR => {
                        apply(
                            &mut img,
                            &Op::Write {
                                offset: *offset,
                                data: data[..SECTOR].to_vec(),
                            },
                        );
                    }
                    _ => apply(&mut img, op),
                }
            }
            img
        };
        let mut out = vec![build(&|_| false, None), build(&|_| true, None)];
        for i in 0..n {
            out.push(build(&|j| j < i, None));
            out.push(build(&|j| j != i, None));
            out.push(build(&|_| true, Some(i)));
        }
        out.sort();
        out.dedup();
        out
    }

    fn mutate(&self, op: Option<Op>) -> io::Result<()> {
        let mut s = self.state();
        if s.crashed || s.crash_at == Some(s.ops) {
            s.crashed = true;
            return Err(power_cut());
        }
        s.ops += 1;
        match op {
            Some(op) => {
                apply(&mut s.current, &op);
                s.pending.push(op);
            }
            None => {
                s.durable = s.current.clone();
                s.pending.clear();
            }
        }
        Ok(())
    }
}

impl Backing for SimDisk {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut s = self.state();
        s.read_bytes = s.read_bytes.saturating_add(buf.len() as u64);
        if let Some((range, kind)) = &s.fail_reads {
            let end = offset.saturating_add(buf.len() as u64);
            if offset < range.end && range.start < end {
                return Err(io::Error::from(*kind));
            }
        }
        let start = offset as usize;
        let end = start + buf.len();
        let src = s
            .current
            .get(start..end)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        buf.copy_from_slice(src);
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        {
            let mut s = self.state();
            match s.fail_write {
                Some((0, kind)) => {
                    s.fail_write = None;
                    return Err(io::Error::from(kind));
                }
                Some((skip, kind)) => s.fail_write = Some((skip - 1, kind)),
                None => {}
            }
        }
        self.mutate(Some(Op::Write {
            offset,
            data: data.to_vec(),
        }))
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.state().current.len() as u64)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.mutate(Some(Op::SetLen(len)))
    }

    fn sync(&self) -> io::Result<()> {
        self.mutate(None)
    }
}
