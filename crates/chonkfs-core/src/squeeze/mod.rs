//! Squeeze: compressing, packing and deduplicating file data off the request
//! path.
//!
//! Writes store raw 64 KiB blocks (kind-1 mappings). A squeeze pass turns the
//! cold ones into chunks of solid, compressed packs (kind-2 mappings), shares
//! identical chunks, and turns all-zero ranges into holes. It changes no
//! inode, directory entry, extended attribute or symlink row and no file's
//! content (I-COHERENT); only `fs.extmap`, `fs.chunk`, `fs.pack`,
//! `fs.recovery` and `next_pack` change.
//!
//! One coordinator (the caller's thread) does everything but compression:
//! - `scan`: regular, linked, cold files in inode order, and their *units*: the
//!   whole file if it is at most 64 KiB, else every 1 MiB grid range holding a
//!   kind-1 row;
//! - `plan`: per unit, its bytes and rows from one snapshot, then a hole, a
//!   reference to an existing (verified) chunk, to a chunk of this pass, or new
//!   bytes for a pack (small files share a solid pack per detected class);
//! - `worker`: N threads compress each pack, prove it decodes back, and
//!   compute its parity;
//! - `apply`: results apply strictly in submission order (so the image doesn't
//!   depend on the thread count, I-DETERMINISTIC), each in one short epoch
//!   section that re-checks every row it replaces (C-CAS).
//!
//! Concurrency with live operations (lock order in `locks.rs`): nothing is
//! held while reading, hashing or compressing. An apply takes the epoch read
//! lock and the stripe locks of its files in ascending order (the stripes
//! writers and truncates hold from planning to commit, so no writer sees its
//! rows change under it), then runs one transaction that compares every row
//! and the file's inode with the plan and skips any file that differs: the
//! user's change always wins, and the unit is retried by a later pass. Only
//! then does it write its pack and parity, inside the transaction. Changes set
//! `bg_dirty`, never arm the committer; the engine commits every `commit_every`
//! input bytes and once at the end, and only if it changed something (I-RING,
//! I-IDLE).
//!
//! A pack is written only if it takes no more blocks than the rows it replaces
//! give back (the growth rule, `apply::gives_back`). A unit is read whole, so its
//! pack holds its holes as zeros and its kind-2 rows as decoded bytes, while only
//! its raw rows and the chunks it takes to no references go: left to run, a
//! sparse file at level None grew 172 times, and a raw block beside a row naming
//! a shared chunk wrote 1 MiB per 4 KiB of image, on images `check` calls clean.
//! The rule compares blocks, parity aside, on the rows of the apply's own
//! transaction, and only blocks in use when the pass began count: a pack written
//! a moment ago must not pay for the next (`claimed::PassStart`). A unit it
//! leaves alone writes nothing and commits nothing, and isn't read again until
//! its rows change or the volume reopens (`plan`, `memo`). Bytes appended to a
//! cell whose chunk another file shares stay raw until that file lets go of it.
//! Measured, with what stays open: DECISIONS.md, "M5 M2".
//!
//! After the files, `repack` moves the live chunks of packs that are at most
//! half live into new packs, through the same workers and in-order applies.
//! Then `backfill` gives parity to the packs that have none or whose row no
//! longer binds; a pass with nothing to backfill changes nothing.
//!
//! A pass claims every extent it could count as freed before it writes
//! anything, and rows that share a block end it with `Corrupt` (`claimed`).
//!
//! `service` runs passes in the background of a mounted volume when it is
//! idle (`BackgroundSqueeze`).

mod apply;
mod backfill;
mod claimed;
mod memo;
mod plan;
mod repack;
mod scan;
mod service;
mod worker;

pub(crate) use self::apply::recovery_row;
pub(crate) use self::claimed::check_rows;
pub(crate) use self::memo::Memo;
pub(crate) use self::service::{Activity, Squeezer};
pub use self::service::{BackgroundSqueeze, BackgroundState, BackgroundStatus};

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Duration;

use chonkfs_codec::CodecRegistry;
use chonkfs_format::{Level, Timestamp};
use chonkfs_vfs::VfsError;

use crate::commit::not_in_epoch;
use crate::error::{CoreError, Result, vfs};
use crate::progress::{Progress, Unit};
use crate::volume::{Shared, Volume};

use self::claimed::PassStart;
use self::plan::Planner;
use self::worker::{Built, Job};

/// Asks a running pass to end early (the background service: a request
/// arrived, or the volume is closing). Checked before each unit is read and
/// before each apply; a pass that sees it fails with
/// [`CoreError::Interrupted`], keeping what it applied.
pub(crate) type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

/// A [`Stop`] for passes that run to their end.
pub(crate) fn never() -> bool {
    false
}

/// Settings for one squeeze pass ([`Volume::squeeze`]).
#[derive(Debug, Clone)]
pub struct SqueezeOptions {
    /// Compression threads (at least one is used).
    pub threads: usize,
    /// Only files whose `ctime` is at least this old are squeezed.
    pub cold_age: Duration,
    /// Compression level; `None` uses the image's setting.
    pub level: Option<Level>,
    /// Stop planning new units after this many input bytes (`None`: no limit).
    pub input_budget: Option<u64>,
    /// Commit after every this many applied input bytes; the pass always
    /// commits once at its end if it changed anything. Each commit takes a
    /// slot of the rollback ring.
    pub commit_every: u64,
    /// Where to publish live progress (phases `"squeezing"`, counting input
    /// bytes read against an estimate of the raw bytes, `"repacking"`, and
    /// `"protecting"` if there are packs to backfill), with the running
    /// report.
    pub progress: Option<Arc<Progress>>,
    /// Give parity to packs without a usable recovery row, at the end of the
    /// pass (images with the `recovery` feature at a nonzero percentage).
    pub backfill: bool,
}

impl Default for SqueezeOptions {
    /// Everything, now, at the image's level, committed once at the end.
    fn default() -> Self {
        Self {
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
            cold_age: Duration::ZERO,
            level: None,
            input_budget: None,
            commit_every: u64::MAX,
            progress: None,
            backfill: true,
        }
    }
}

/// What a squeeze pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqueezeReport {
    /// Regular, linked, cold files the scan looked at.
    pub files_seen: u64,
    /// Files with at least one unit squeezed.
    pub files_squeezed: u64,
    /// Units squeezed (whole small files, 1 MiB ranges of larger ones).
    pub units: u64,
    /// File bytes in the units squeezed.
    pub bytes_in: u64,
    /// Stored bytes of the packs written.
    pub bytes_stored: u64,
    /// Parity bytes this pass wrote and kept (the images with the `recovery`
    /// feature), backfill included.
    pub parity_bytes: u64,
    /// Packs written.
    pub packs: u64,
    /// Units that reference a chunk stored once already.
    pub dedup_hits: u64,
    /// File bytes in those units.
    pub dedup_bytes: u64,
    /// Units of zeros, now holes.
    pub zero_units: u64,
    /// Units left alone because the file changed between plan and apply.
    pub skipped_changed: u64,
    /// Units left alone because their pack would have taken more blocks of the
    /// image than they give back (`apply`, the growth rule). Nothing is written
    /// for them, and they aren't read again until their rows change, for as
    /// long as the volume stays open.
    pub left_alone: u64,
    /// Files (or units) left alone because a mapping crosses a unit boundary.
    pub skipped_layout: u64,
    /// Units left alone because their data couldn't be read.
    pub skipped_damaged: u64,
    /// Existing chunks whose bytes don't hash to their key (not referenced).
    pub poisoned_chunks: u64,
    /// Packs discarded because compressing or the round-trip check failed.
    pub failed_packs: u64,
    /// Chunks repack moved out of mostly dead packs.
    pub repacked_chunks: u64,
    /// Bytes of those chunks.
    pub repacked_bytes: u64,
    /// Packs repack wrote.
    pub repack_packs: u64,
    /// Stored bytes of those packs.
    pub repack_stored_bytes: u64,
    /// Old packs that repack emptied (their space is given back).
    pub repack_packs_freed: u64,
    /// New packs repack didn't write, because they and their parity would
    /// have taken more of the image than the move gives back, and old packs it
    /// didn't take because a chunk can't move, so they could never go. The old
    /// packs stay, and aren't tried again until their live bytes change.
    pub repack_left_alone: u64,
    /// Older packs given parity, or a new row in place of a stale one.
    pub backfilled_packs: u64,
    /// Packs left without parity because they couldn't be read.
    pub backfill_skipped: u64,
    /// Commits the pass made.
    pub commits: u64,
}

impl Volume {
    /// Runs one squeeze pass over the volume and returns what it did.
    ///
    /// Safe while the volume is in use (see the module docs). Fails with
    /// `ReadOnly` on a read-only volume, [`CoreError::NeedsUpgrade`] on an
    /// image without the `packed` feature, `Busy` while another pass runs, and
    /// [`CoreError::LockOrder`] from inside an epoch section. An apply that
    /// meets inconsistent metadata (I-ID: a pack or chunk id that must be new
    /// but exists) fails the pass with that error; its transaction changed
    /// nothing.
    pub fn squeeze(&self, opts: &SqueezeOptions) -> Result<SqueezeReport> {
        self.shared.squeeze(opts, self.shared.pipeline.codecs())
    }
}

impl Shared {
    /// [`Volume::squeeze`] with the codecs packs are encoded with (a test
    /// passes a faulty one).
    pub(crate) fn squeeze(
        &self,
        opts: &SqueezeOptions,
        codecs: &CodecRegistry,
    ) -> Result<SqueezeReport> {
        let _engine = self.squeeze_engine()?;
        let mut report = self.squeeze_pass(opts, codecs, &never)?;
        if self.bg_dirty.load(Ordering::Acquire) {
            self.commit_now()?;
            report.commits += 1;
        }
        Ok(report)
    }

    /// The checks of [`Volume::squeeze`], then the engine lock: one squeeze
    /// or relocation engine per volume.
    pub(crate) fn squeeze_engine(&self) -> Result<MutexGuard<'_, ()>> {
        not_in_epoch("squeeze inside an epoch section")?;
        if self.read_only {
            return vfs(VfsError::ReadOnly);
        }
        self.check_failed()?;
        if !self.packed {
            return Err(CoreError::NeedsUpgrade);
        }
        match self.squeeze_lock.try_lock() {
            Ok(g) => Ok(g),
            // The guard protects no data; a panicked pass left nothing behind.
            Err(TryLockError::Poisoned(p)) => Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) => vfs(VfsError::Busy),
        }
    }

    /// One pass, without its closing commit (commits at `commit_every`
    /// boundaries still happen). The caller holds the engine lock
    /// ([`squeeze_engine`](Self::squeeze_engine)) and commits if `bg_dirty`.
    pub(crate) fn squeeze_pass(
        &self,
        opts: &SqueezeOptions,
        codecs: &CodecRegistry,
        stop: Stop<'_>,
    ) -> Result<SqueezeReport> {
        let level = match opts.level {
            Some(l) => l,
            None => self.meta.store().header()?.settings.level,
        };
        let threads = opts.threads.max(1);
        let transforms = self.pipeline.transforms();
        let percent = self.recovery_percent;
        let (job_tx, job_rx) = std::sync::mpsc::channel::<Job>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<(u64, Built)>();
        let job_rx = Mutex::new(job_rx);
        std::thread::scope(|scope| {
            for i in 0..threads {
                let (jobs, done) = (&job_rx, done_tx.clone());
                std::thread::Builder::new()
                    .name(format!("chonkfs-squeeze-{i}"))
                    .spawn_scoped(scope, move || {
                        worker::run(jobs, &done, codecs, transforms, level, percent, stop);
                    })
                    .map_err(CoreError::Thread)?;
            }
            drop(done_tx);
            let engine = Engine::new(self, opts, level, stop, job_tx, done_rx)?;
            // Returning drops the job sender: idle workers stop, busy ones
            // finish their job and then stop; the scope joins them.
            engine.run()
        })
    }
}

/// What one apply does: swap file rows (squeeze), move chunks (repack), or
/// add a recovery row (backfill).
enum Work {
    Squeeze(plan::Unit),
    Repack(repack::RepackUnit),
    Backfill(backfill::BackfillUnit),
}

impl Work {
    /// The pack to compress, if any: its raw bytes (taken by the worker) and
    /// class.
    fn pack_mut(&mut self) -> Option<&mut plan::PackPlan> {
        match self {
            Self::Squeeze(u) => u.pack.as_mut(),
            Self::Repack(u) => Some(&mut u.pack),
            Self::Backfill(_) => None,
        }
    }
}

/// A unit waiting to be applied: its plan and, for a pack, the worker's result.
struct Pending {
    unit: Work,
    /// `true` while its pack is with a worker.
    waiting: bool,
    built: Option<Built>,
}

/// The coordinator of one pass.
struct Engine<'a> {
    shared: &'a Shared,
    opts: &'a SqueezeOptions,
    stop: Stop<'a>,
    planner: Planner<'a>,
    jobs: Sender<Job>,
    done: Receiver<(u64, Built)>,
    /// Packs with workers at most: bounds memory and keeps workers busy.
    max_in_flight: usize,
    in_flight: usize,
    /// Units by submission number, applied strictly in that order.
    pending: BTreeMap<u64, Pending>,
    next_seq: u64,
    next_apply: u64,
    report: SqueezeReport,
    squeezed: HashSet<u64>,
    since_commit: u64,
    /// What the image held before this pass wrote anything: repack takes only
    /// packs older than the pass, and only this counts as given back.
    start: PassStart,
    /// Whether this pass has checked that no two rows share a block.
    rows_checked: bool,
}

impl<'a> Engine<'a> {
    fn new(
        shared: &'a Shared,
        opts: &'a SqueezeOptions,
        level: Level,
        stop: Stop<'a>,
        jobs: Sender<Job>,
        done: Receiver<(u64, Built)>,
    ) -> Result<Self> {
        let cutoff = cutoff(shared.now()?, opts.cold_age);
        Ok(Self {
            shared,
            opts,
            stop,
            planner: Planner::new(shared, cutoff, level),
            jobs,
            done,
            max_in_flight: opts.threads.max(1).saturating_mul(2),
            in_flight: 0,
            pending: BTreeMap::new(),
            next_seq: 0,
            next_apply: 0,
            report: SqueezeReport::default(),
            squeezed: HashSet::new(),
            since_commit: 0,
            start: PassStart::new(shared.meta.store(), repack::first_new_pack(shared)?)?,
            rows_checked: false,
        })
    }

    fn run(mut self) -> Result<SqueezeReport> {
        memo::prune(self.shared)?;
        if let Some(p) = &self.opts.progress {
            p.phase(
                "squeezing",
                Some(scan::raw_bytes(self.shared)?),
                Unit::Bytes,
            );
        }
        let mut planned = 0u64;
        let mut files = scan::Scan::new();
        'scan: while let Some(file) = files.next(self.shared, self.planner.cutoff())? {
            self.report.files_seen += 1;
            let Some(starts) = file.units else {
                self.report.skipped_layout += 1;
                continue;
            };
            for a in starts {
                if self.opts.input_budget.is_some_and(|b| planned >= b) {
                    break 'scan;
                }
                self.check_stop()?;
                let Some(data) = self.planner.read(file.ino, a, &mut self.report) else {
                    continue;
                };
                self.check_rows()?;
                planned += data.len();
                if let Some(p) = &self.opts.progress {
                    p.set_done(planned);
                }
                if self.planner.must_settle(&data) {
                    self.drain()?;
                    self.planner.settled();
                }
                for unit in self.planner.place(data, &mut self.report)? {
                    self.submit(Work::Squeeze(unit))?;
                }
                self.collect(false)?;
            }
        }
        for unit in self.planner.finish() {
            self.submit(Work::Squeeze(unit))?;
        }
        self.drain()?;
        self.repack(&mut planned)?;
        self.backfill(&mut planned)?;
        self.report.files_squeezed = self.squeezed.len() as u64;
        Ok(self.report)
    }

    /// Once per pass, at its first unit, so before it writes and never on an
    /// idle pass: a unit's apply frees the raw extents it replaces, and through
    /// a kind-2 row can empty a pack and free its parity, and those rows are
    /// gone before repack's scan.
    fn check_rows(&mut self) -> Result<()> {
        if !self.rows_checked {
            let txn = self.shared.read_txn()?;
            check_rows(&txn, self.shared.recovery)?;
            self.rows_checked = true;
        }
        Ok(())
    }

    /// Repacks the packs older than this pass that are at most half live,
    /// after every squeeze unit has applied (so no unit of this pass still
    /// relies on where a chunk is). Counts toward the input budget.
    fn repack(&mut self, planned: &mut u64) -> Result<()> {
        if let Some(p) = &self.opts.progress {
            p.phase("repacking", None, Unit::Bytes);
        }
        let mut repacker = repack::Repacker::new(self.shared);
        for (pack, chunks) in repack::candidates(self.shared, self.start.first_new_pack)? {
            if self.opts.input_budget.is_some_and(|b| *planned >= b) {
                break;
            }
            self.check_stop()?;
            let (units, read) = repacker.add_pack(pack, &chunks, &self.start, &mut self.report)?;
            *planned += read;
            if let Some(p) = &self.opts.progress {
                p.add_done(read);
            }
            for unit in units {
                self.submit(Work::Repack(unit))?;
            }
            self.collect(false)?;
        }
        for unit in repacker.finish() {
            self.submit(Work::Repack(unit))?;
        }
        self.drain()
    }

    /// Gives parity to the packs the scan finds, one unit each, after
    /// everything else of the pass has applied (so this pass's packs are
    /// already protected). Counts toward the input budget; a pack that can't
    /// be read is counted and causes no commit.
    fn backfill(&mut self, planned: &mut u64) -> Result<()> {
        let percent = self.shared.recovery_percent;
        if !self.opts.backfill || percent == 0 {
            return Ok(());
        }
        let candidates = backfill::candidates(self.shared)?;
        if candidates.is_empty() {
            return Ok(());
        }
        if let Some(p) = &self.opts.progress {
            let total = candidates.iter().map(backfill::Candidate::stored_len).sum();
            p.phase("protecting", Some(total), Unit::Bytes);
        }
        for candidate in candidates {
            if self.opts.input_budget.is_some_and(|b| *planned >= b) {
                break;
            }
            self.check_stop()?;
            let read = candidate.stored_len();
            let unit = candidate.prepare(self.shared, percent);
            *planned += read;
            if let Some(p) = &self.opts.progress {
                p.add_done(read);
            }
            match unit {
                Some(unit) => self.submit(Work::Backfill(unit))?,
                None => self.report.backfill_skipped += 1,
            }
        }
        self.drain()
    }

    /// Queues `unit`: its pack goes to a worker (after waiting while too many
    /// are out); a unit without a pack is ready at once.
    fn submit(&mut self, mut unit: Work) -> Result<()> {
        if unit.pack_mut().is_some() {
            while self.in_flight >= self.max_in_flight {
                self.collect(true)?;
            }
        }
        if let Work::Squeeze(u) = &unit {
            self.planner.queued(u);
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        let job = unit.pack_mut().map(|p| Job {
            seq,
            raw: std::mem::take(&mut p.raw),
            class: p.class,
        });
        let waiting = job.is_some();
        self.pending.insert(
            seq,
            Pending {
                unit,
                waiting,
                built: None,
            },
        );
        if let Some(job) = job {
            self.jobs.send(job).map_err(|_| workers_gone())?;
            self.in_flight += 1;
        }
        self.apply_ready()
    }

    /// Takes every finished pack, waits for one more if `block` and the next
    /// unit to apply still needs its pack, then applies what is ready.
    ///
    /// Progress: after `apply_ready`, either nothing is pending or the next
    /// unit is waiting for a worker, so a blocking call always has a result
    /// to wait for.
    fn collect(&mut self, block: bool) -> Result<()> {
        loop {
            match self.done.try_recv() {
                Ok(r) => self.finished(r),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) if self.in_flight == 0 => break,
                Err(TryRecvError::Disconnected) => return Err(workers_gone()),
            }
        }
        self.apply_ready()?;
        if block && self.next_is_waiting() {
            let r = self.done.recv().map_err(|_| workers_gone())?;
            self.finished(r);
        }
        self.apply_ready()
    }

    /// Records a worker's result for unit `seq`.
    fn finished(&mut self, (seq, built): (u64, Built)) {
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(p) = self.pending.get_mut(&seq) {
            p.waiting = false;
            p.built = Some(built);
        }
    }

    /// Applies every queued unit.
    fn drain(&mut self) -> Result<()> {
        while self.next_apply < self.next_seq {
            self.collect(true)?;
        }
        Ok(())
    }

    fn next_is_waiting(&self) -> bool {
        self.pending
            .get(&self.next_apply)
            .is_some_and(|p| p.waiting)
    }

    /// Applies units in submission order while the next one is ready.
    fn apply_ready(&mut self) -> Result<()> {
        while self
            .pending
            .get(&self.next_apply)
            .is_some_and(|p| !p.waiting)
        {
            self.check_stop()?;
            let Some(p) = self.pending.remove(&self.next_apply) else {
                break;
            };
            self.next_apply += 1;
            let built = match p.built {
                Some(Built::Failed(why)) => {
                    tracing::warn!(error = %why, "squeeze: a pack failed to compress or verify; discarded");
                    self.report.failed_packs += 1;
                    if let Work::Squeeze(u) = &p.unit {
                        self.planner.forget(u.entry_ids());
                    }
                    continue;
                }
                Some(Built::Pack(pack)) => Some(pack),
                None => None,
            };
            let unit = match p.unit {
                Work::Squeeze(unit) => unit,
                Work::Repack(unit) => {
                    let Some(built) = built else {
                        return Err(CoreError::Corrupt("repack unit without its pack".into()));
                    };
                    let done = repack::apply(self.shared, &unit, &built)?;
                    self.report.repacked_chunks += done.chunks;
                    self.report.repacked_bytes += done.bytes;
                    self.report.skipped_changed += done.skipped;
                    self.report.repack_packs_freed += done.packs_freed;
                    self.report.repack_left_alone += u64::from(done.left_alone);
                    if done.pack_used {
                        self.report.repack_packs += 1;
                        self.report.repack_stored_bytes += done.stored_bytes;
                        self.report.parity_bytes += done.parity_bytes;
                    }
                    self.after_apply(done.bytes)?;
                    continue;
                }
                Work::Backfill(unit) => {
                    if backfill::apply(self.shared, &unit)? {
                        self.report.backfilled_packs += 1;
                        self.report.parity_bytes += unit.parity_bytes();
                        self.after_apply(unit.stored_len())?;
                    }
                    continue;
                }
            };
            if self.planner.names_left_alone(&unit) {
                self.planner.remember(&unit);
                self.report.left_alone += unit.swaps.len() as u64;
                continue;
            }
            let applied = apply::apply(self.shared, &unit, built, &self.start)?;
            self.planner.forget(applied.unused.iter().copied());
            if applied.left_alone > 0 {
                self.planner.left_alone(&unit);
            }
            self.report.left_alone += applied.left_alone;
            self.report.units += applied.units;
            self.report.bytes_in += applied.bytes_in;
            self.report.zero_units += applied.zero_units;
            self.report.dedup_hits += applied.dedup_hits;
            self.report.dedup_bytes += applied.dedup_bytes;
            self.report.skipped_changed += applied.skipped;
            if applied.pack_used {
                self.report.packs += 1;
                self.report.bytes_stored += applied.stored_bytes;
                self.report.parity_bytes += applied.parity_bytes;
            }
            self.squeezed.extend(applied.inos.iter().copied());
            self.after_apply(applied.bytes_in)?;
        }
        Ok(())
    }

    /// Counts `bytes` toward the next commit, and commits at the boundary.
    fn after_apply(&mut self, bytes: u64) -> Result<()> {
        if let Some(p) = &self.opts.progress {
            p.squeeze(&self.report);
        }
        self.since_commit += bytes;
        if self.since_commit >= self.opts.commit_every
            && self.shared.bg_dirty.load(Ordering::Acquire)
        {
            self.commit()?;
        }
        Ok(())
    }

    /// Fails with `Interrupted` once the pass is asked to stop. Units not
    /// applied yet are dropped: nothing of theirs is on disk (packs are
    /// written by their apply).
    fn check_stop(&self) -> Result<()> {
        if (self.stop)() {
            return Err(CoreError::Interrupted);
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        self.shared.commit_now()?;
        self.report.commits += 1;
        self.since_commit = 0;
        Ok(())
    }
}

/// The worker threads are gone: only possible if one panicked outside its
/// guard, which the pass reports instead of hanging.
fn workers_gone() -> CoreError {
    CoreError::Thread(std::io::Error::other("the squeeze workers stopped"))
}

/// `now − age`: files changed after it are not cold yet.
fn cutoff(now: Timestamp, age: Duration) -> Timestamp {
    let secs = i64::try_from(age.as_secs()).unwrap_or(i64::MAX);
    let mut t = Timestamp {
        secs: now.secs.saturating_sub(secs),
        nanos: now.nanos,
    };
    let nanos = age.subsec_nanos();
    if t.nanos >= nanos {
        t.nanos -= nanos;
    } else {
        t.secs = t.secs.saturating_sub(1);
        t.nanos += 1_000_000_000 - nanos;
    }
    t
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_cutoff_borrows_nanoseconds() {
        let now = Timestamp {
            secs: 100,
            nanos: 100,
        };
        assert_eq!(cutoff(now, Duration::ZERO), now);
        assert_eq!(
            cutoff(now, Duration::new(10, 200)),
            Timestamp {
                secs: 89,
                nanos: 999_999_900
            }
        );
    }

    #[test]
    fn squeeze_from_inside_an_epoch_section_is_refused() {
        let f = crate::testing::fixture(false);
        let s = &f.vol.shared;
        let r = s.epoch_section(|| f.vol.squeeze(&SqueezeOptions::default()));
        assert!(matches!(r, Err(CoreError::LockOrder(_))), "{r:?}");
    }
}
