//! The background squeeze service of a mounted volume (D13).
//!
//! `init` starts one thread (on writable volumes with the `packed` feature,
//! when [`BackgroundSqueeze`] is set). It waits until the volume has served
//! no request but `statfs` for `idle`, then runs one pass: squeeze and repack
//! (`Shared::squeeze_pass`), then relocation (`Shared::relocate_pass`), within
//! `pass_budget` input bytes, and one commit at the end if the pass changed
//! anything (I-RING). A request during a pass stops it before its next apply
//! (or move); what it applied stays, uncommitted until the next commit.
//!
//! Lifecycle, like the committer's: `destroy`, `close` and dropping the
//! volume stop and join the thread *before* the committer. Stopping waits for
//! at most what is running: one apply or move, one commit, and the
//! compressions already started (workers skip jobs they haven't begun).
//!
//! A pass that fails (corrupt metadata, an id collision, a failed commit) is
//! logged once and ends the service for this mount: no retry loop, no
//! repeated commits, and nothing reaches unrelated requests (a failed commit
//! fails the volume as any commit failure does).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chonkfs_codec::CodecRegistry;
use chonkfs_vfs::VfsError;

use crate::commit::Signal;
use crate::error::{CoreError, Result};
use crate::progress::{Progress, ProgressState};
use crate::volume::Shared;

use super::{SqueezeOptions, SqueezeReport, Stop};

/// Settings of the background squeeze service of a mounted volume
/// ([`VolumeOptions::background_squeeze`](crate::VolumeOptions)).
///
/// The defaults are placeholders (DESIGN §11): long enough that squeezing
/// never competes with someone using the volume, short enough that a copied
/// tree gets squeezed within minutes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundSqueeze {
    /// How long the volume must have served no request (but `statfs`, which
    /// Finder and `df` poll) before a pass starts.
    pub idle: Duration,
    /// Only files whose `ctime` is at least this old are squeezed, so a file
    /// still being written isn't squeezed and then rewritten as blocks.
    pub cold_age: Duration,
    /// Compression threads of a pass.
    pub threads: usize,
    /// Input bytes a pass reads at most (squeeze, repack and relocation
    /// together): bounds its work, its memory and the uncommitted state a
    /// crash would lose.
    pub pass_budget: u64,
}

impl Default for BackgroundSqueeze {
    /// 30 s idle, 5 min cold, half the cores, 64 MiB per pass.
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(30),
            cold_age: Duration::from_secs(5 * 60),
            threads: std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)),
            pass_budget: 64 << 20,
        }
    }
}

/// Shortest time between the end of one pass and the start of the next, so
/// zero durations can't make the service spin.
const MIN_PASS_GAP: Duration = Duration::from_millis(100);

/// What the background squeeze of a mounted volume is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundState {
    /// Not running, and why.
    Off(&'static str),
    /// Waiting for the volume to be idle: a pass starts in `ready_in` unless
    /// a request arrives first.
    Waiting {
        /// Time left until the next pass may start.
        ready_in: Duration,
    },
    /// A pass is running.
    Running,
    /// A pass failed: the service stopped for this mount (see the log).
    Failed(String),
}

/// A snapshot of the background squeeze service
/// ([`Volume::background_squeeze`](crate::Volume::background_squeeze)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundStatus {
    /// What it is doing now.
    pub state: BackgroundState,
    /// Its settings; `None` when the mount turned it off.
    pub config: Option<BackgroundSqueeze>,
    /// Time since the volume last served a request other than `statfs`.
    pub idle_for: Duration,
    /// Passes started.
    pub passes: u64,
    /// Passes that ran to their end.
    pub completed: u64,
    /// Passes a request stopped early.
    pub interrupted: u64,
    /// Commits the service made.
    pub commits: u64,
    /// What all passes since the mount did, summed (interrupted passes
    /// included: what they applied stays).
    pub totals: SqueezeReport,
    /// Extents relocation moved down, over all passes.
    pub extents_moved: u64,
    /// Time since the last pass ended, if one did.
    pub since_last_pass: Option<Duration>,
    /// The last pass ran to its end and found nothing to do: everything cold
    /// enough is squeezed.
    pub caught_up: bool,
    /// Progress of the running pass.
    pub current: Option<ProgressState>,
}

/// The service's state as its thread last recorded it.
#[derive(Debug)]
struct Live {
    state: LiveState,
    totals: SqueezeReport,
    extents_moved: u64,
    last_pass_end: Option<Instant>,
    caught_up: bool,
}

#[derive(Debug)]
enum LiveState {
    Off(&'static str),
    /// Waiting; the earliest start, on the activity clock.
    Waiting {
        not_before: Duration,
    },
    Running,
    Failed(String),
}

impl Default for Live {
    fn default() -> Self {
        Self {
            state: LiveState::Off("not started"),
            totals: SqueezeReport::default(),
            extents_moved: 0,
            last_pass_end: None,
            caught_up: false,
        }
    }
}

/// Adds what one pass did to the running totals.
fn add_report(t: &mut SqueezeReport, r: &SqueezeReport) {
    t.files_seen += r.files_seen;
    t.files_squeezed += r.files_squeezed;
    t.units += r.units;
    t.bytes_in += r.bytes_in;
    t.bytes_stored += r.bytes_stored;
    t.parity_bytes += r.parity_bytes;
    t.packs += r.packs;
    t.dedup_hits += r.dedup_hits;
    t.dedup_bytes += r.dedup_bytes;
    t.zero_units += r.zero_units;
    t.skipped_changed += r.skipped_changed;
    t.left_alone += r.left_alone;
    t.skipped_layout += r.skipped_layout;
    t.skipped_damaged += r.skipped_damaged;
    t.poisoned_chunks += r.poisoned_chunks;
    t.failed_packs += r.failed_packs;
    t.repacked_chunks += r.repacked_chunks;
    t.repacked_bytes += r.repacked_bytes;
    t.repack_packs += r.repack_packs;
    t.repack_stored_bytes += r.repack_stored_bytes;
    t.repack_packs_freed += r.repack_packs_freed;
    t.repack_left_alone += r.repack_left_alone;
    t.backfilled_packs += r.backfilled_packs;
    t.backfill_skipped += r.backfill_skipped;
    t.commits += r.commits;
}

/// When the volume last served a request other than `statfs`.
///
/// Stamped by every `Filesystem` method but `statfs` (`fs_impl.rs`); read by
/// the service to decide when the volume is idle and whether a request
/// arrived during a pass. A scheduling hint only, so relaxed atomics.
#[derive(Debug)]
pub(crate) struct Activity {
    base: Instant,
    /// Nanoseconds since `base` of the latest request.
    last: AtomicU64,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            last: AtomicU64::new(0),
        }
    }
}

impl Activity {
    /// A request arrived now.
    pub(crate) fn stamp(&self) {
        let now = u64::try_from(self.now().as_nanos()).unwrap_or(u64::MAX);
        self.last.fetch_max(now, Ordering::Relaxed);
    }

    /// Time since `base`.
    fn now(&self) -> Duration {
        self.base.elapsed()
    }

    /// When the latest request arrived (since `base`).
    fn last(&self) -> Duration {
        Duration::from_nanos(self.last.load(Ordering::Relaxed))
    }
}

/// What the service has done; for tests and the log.
#[derive(Debug, Default)]
struct Stats {
    /// Passes started.
    passes: AtomicU64,
    /// Passes that ran to their end.
    completed: AtomicU64,
    /// Passes a request or shutdown stopped early.
    interrupted: AtomicU64,
    /// Commits the service made.
    commits: AtomicU64,
    /// A pass failed and the service ended.
    failed: AtomicBool,
}

/// The background squeeze thread of one volume. Like the committer: started
/// by `init`, stopped by `destroy`, `close` or dropping the volume.
#[derive(Debug)]
pub(crate) struct Squeezer {
    config: Option<BackgroundSqueeze>,
    signal: Arc<Signal>,
    thread: Mutex<Option<JoinHandle<()>>>,
    stats: Arc<Stats>,
    live: Arc<Mutex<Live>>,
    /// Progress of the running pass.
    progress: Arc<Progress>,
    /// Codecs packs are encoded with instead of the volume's (a test's slow
    /// codec); `None` in normal use.
    codecs: Mutex<Option<Arc<CodecRegistry>>>,
}

impl Squeezer {
    /// A service that runs passes as `config` says once started; `None`
    /// never starts a thread.
    pub(crate) fn new(config: Option<BackgroundSqueeze>) -> Self {
        Self {
            config,
            signal: Arc::default(),
            thread: Mutex::default(),
            stats: Arc::default(),
            live: Arc::default(),
            progress: Arc::default(),
            codecs: Mutex::default(),
        }
    }

    /// What the service is doing; `activity` is the volume's request clock.
    pub(crate) fn status(&self, activity: &Activity) -> BackgroundStatus {
        let now = activity.now();
        let last = activity.last();
        let live = lock(&self.live);
        let state = match &live.state {
            LiveState::Off(why) => BackgroundState::Off(why),
            LiveState::Waiting { not_before } => {
                let idle = self.config.as_ref().map_or(Duration::ZERO, |c| c.idle);
                let ready = last.saturating_add(idle).max(*not_before);
                BackgroundState::Waiting {
                    ready_in: ready.saturating_sub(now),
                }
            }
            LiveState::Running => BackgroundState::Running,
            LiveState::Failed(e) => BackgroundState::Failed(e.clone()),
        };
        let current = matches!(state, BackgroundState::Running).then(|| self.progress.snapshot());
        let s = &self.stats;
        BackgroundStatus {
            state,
            config: self.config.clone(),
            idle_for: now.saturating_sub(last),
            passes: s.passes.load(Ordering::Acquire),
            completed: s.completed.load(Ordering::Acquire),
            interrupted: s.interrupted.load(Ordering::Acquire),
            commits: s.commits.load(Ordering::Acquire),
            totals: live.totals.clone(),
            extents_moved: live.extents_moved,
            since_last_pass: live.last_pass_end.map(|t| t.elapsed()),
            caught_up: live.caught_up,
            current,
        }
    }

    /// Starts the thread, if enabled and the volume can be squeezed (writable,
    /// with the `packed` feature). At most one thread per volume.
    pub(crate) fn start(&self, shared: Arc<Shared>) -> Result<()> {
        let Some(config) = self.config.clone() else {
            lock(&self.live).state = LiveState::Off("turned off for this mount");
            return Ok(());
        };
        if shared.read_only {
            lock(&self.live).state = LiveState::Off("the volume is read-only");
            return Ok(());
        }
        if !shared.packed {
            lock(&self.live).state =
                LiveState::Off("the image lacks the packed feature (run `chonkfs upgrade`)");
            tracing::info!(
                "background squeeze off: the image lacks the packed feature (`chonkfs upgrade`)"
            );
            return Ok(());
        }
        let mut slot = self.thread_slot();
        if slot.is_some() {
            return Ok(());
        }
        let signal = self.signal.clone();
        let stats = self.stats.clone();
        let live = self.live.clone();
        let progress = self.progress.clone();
        let codecs = self
            .codecs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let handle = std::thread::Builder::new()
            .name("chonkfs-squeeze".into())
            .spawn(move || {
                let service = Service {
                    shared: &shared,
                    config: &config,
                    signal: &signal,
                    stats: &stats,
                    live: &live,
                    progress: &progress,
                    codecs: codecs.as_deref().unwrap_or(shared.pipeline.codecs()),
                };
                if catch_unwind(AssertUnwindSafe(|| service.run())).is_err() {
                    // A bug in a pass: stop squeezing, keep serving (D20).
                    // Everything a pass changes is whole per transaction.
                    stats.failed.store(true, Ordering::Release);
                    lock(&live).state = LiveState::Failed("the squeeze thread panicked".into());
                    tracing::error!("background squeeze panicked; stopped for this mount");
                }
            })
            .map_err(CoreError::Thread)?;
        *slot = Some(handle);
        Ok(())
    }

    /// Stops the thread and waits for it (and the apply, move or commit it
    /// is in). Idempotent.
    pub(crate) fn stop(&self) {
        self.signal.raise();
        let handle = self.thread_slot().take();
        if let Some(h) = handle
            && h.join().is_err()
        {
            tracing::error!("background squeeze thread panicked");
        }
    }

    /// Encode packs with `codecs` (a test's slow or faulty codec). Takes
    /// effect at `start`.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn set_codecs(&self, codecs: CodecRegistry) {
        *self.codecs.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(codecs));
    }

    /// What the service has done so far.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn stats(&self) -> crate::testing::BackgroundStats {
        let s = &self.stats;
        crate::testing::BackgroundStats {
            passes: s.passes.load(Ordering::Acquire),
            completed: s.completed.load(Ordering::Acquire),
            interrupted: s.interrupted.load(Ordering::Acquire),
            commits: s.commits.load(Ordering::Acquire),
            failed: s.failed.load(Ordering::Acquire),
            running: self
                .thread_slot()
                .as_ref()
                .is_some_and(|h| !h.is_finished()),
        }
    }

    fn thread_slot(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.thread.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Squeezer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How a pass ended.
enum Ended {
    /// It changed something (and committed it).
    Changed,
    /// It found nothing to do.
    Nothing,
}

/// The service thread's state.
struct Service<'a> {
    shared: &'a Shared,
    config: &'a BackgroundSqueeze,
    signal: &'a Signal,
    stats: &'a Stats,
    live: &'a Mutex<Live>,
    progress: &'a Arc<Progress>,
    codecs: &'a CodecRegistry,
}

impl Service<'_> {
    /// Waits for idle periods and runs passes until stopped or a pass fails.
    fn run(&self) {
        let activity = &self.shared.activity;
        // Starting counts as a request: the first pass waits `idle` after
        // the mount.
        activity.stamp();
        let mut not_before = Duration::ZERO;
        loop {
            lock(self.live).state = LiveState::Waiting { not_before };
            let last = activity.last();
            let ready = last.saturating_add(self.config.idle).max(not_before);
            let now = activity.now();
            if now < ready {
                if self.signal.wait(ready - now) {
                    return;
                }
                continue;
            }
            // Ends the pass early on a request since `last`, or on stop.
            let stop = || self.signal.raised() || activity.last() != last;
            self.stats.passes.fetch_add(1, Ordering::AcqRel);
            lock(self.live).state = LiveState::Running;
            let ended = self.pass(&stop);
            {
                let mut live = lock(self.live);
                live.last_pass_end = Some(Instant::now());
                live.caught_up = matches!(ended, Ok(Ended::Nothing));
            }
            let gap = match ended {
                Ok(Ended::Changed) => {
                    self.stats.completed.fetch_add(1, Ordering::AcqRel);
                    // There may be more: go on after another idle period.
                    self.config.idle
                }
                Ok(Ended::Nothing) => {
                    self.stats.completed.fetch_add(1, Ordering::AcqRel);
                    // Nothing more until a request, or until files that were
                    // too new for this pass have cooled down (I-IDLE: an idle
                    // volume with nothing to squeeze never commits).
                    self.config.idle.max(self.config.cold_age)
                }
                Err(CoreError::Interrupted) => {
                    self.stats.interrupted.fetch_add(1, Ordering::AcqRel);
                    if self.signal.raised() {
                        return;
                    }
                    // A request: the next pass waits `idle` after it.
                    Duration::ZERO
                }
                Err(CoreError::Vfs(VfsError::Busy)) => {
                    // Another engine (an in-process `squeeze` call) holds
                    // the volume: try again later.
                    self.config.idle
                }
                Err(e) => {
                    self.stats.failed.store(true, Ordering::Release);
                    tracing::error!(error = %e, "background squeeze failed; stopped for this mount");
                    lock(self.live).state = LiveState::Failed(e.to_string());
                    return;
                }
            };
            not_before = activity.now().saturating_add(gap.max(MIN_PASS_GAP));
        }
    }

    /// One pass: squeeze and repack, then relocation, within the budget, and
    /// one commit if anything changed.
    fn pass(&self, stop: Stop<'_>) -> Result<Ended> {
        let shared = self.shared;
        let _engine = shared.squeeze_engine()?;
        let opts = SqueezeOptions {
            threads: self.config.threads,
            cold_age: self.config.cold_age,
            level: None,
            input_budget: Some(self.config.pass_budget),
            // One commit per pass, at its end (I-RING).
            commit_every: u64::MAX,
            progress: Some(self.progress.clone()),
            backfill: true,
        };
        self.progress.reset();
        let squeezed = shared.squeeze_pass(&opts, self.codecs, stop);
        // An interrupted pass keeps what it applied: count that too, from
        // the report it published so far.
        let did = match &squeezed {
            Ok(r) => Some(r.clone()),
            Err(_) => self.progress.snapshot().squeeze,
        };
        if let Some(r) = did {
            add_report(&mut lock(self.live).totals, &r);
        }
        let squeezed = squeezed?;
        let used = squeezed.bytes_in.saturating_add(squeezed.repacked_bytes);
        let relocated = match self.config.pass_budget.checked_sub(used) {
            Some(left) if left > 0 => Some(shared.relocate_pass(stop, Some(left))?),
            _ => None,
        };
        let moved = relocated.as_ref().map_or(0, |r| r.extents_moved);
        lock(self.live).extents_moved += moved;
        // Also captures what an interrupted earlier pass left uncommitted.
        let changed = shared.bg_dirty.load(Ordering::Acquire);
        if changed {
            shared.commit_now()?;
            self.stats.commits.fetch_add(1, Ordering::AcqRel);
        }
        let did = squeezed.units
            + squeezed.zero_units
            + squeezed.repacked_chunks
            + squeezed.backfilled_packs
            + moved;
        if did == 0 && !changed {
            tracing::debug!(
                files = squeezed.files_seen,
                "background squeeze: nothing to do"
            );
            return Ok(Ended::Nothing);
        }
        tracing::info!(
            files = squeezed.files_squeezed,
            units = squeezed.units,
            bytes_in = squeezed.bytes_in,
            bytes_stored = squeezed.bytes_stored,
            repacked_chunks = squeezed.repacked_chunks,
            extents_moved = moved,
            committed = changed,
            "background squeeze pass"
        );
        Ok(Ended::Changed)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Plain status data: a panicked holder can't leave it inconsistent in a
    // way that matters.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
