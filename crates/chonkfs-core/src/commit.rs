//! Commits: when changes become durable, and the background committer.
//!
//! A commit (`Meta::commit`: flush redb's pages, then one store commit with
//! its `F_FULLFSYNC` barriers) runs under the epoch *write* lock, so it only
//! ever captures whole operations (I-EPOCH). Orphans are purged inside the
//! same exclusive section.
//!
//! Three things ask for commits:
//! - [`Shared::commit_now`]: `fsync`, `fsyncdir`, `sync` mounts and tests. A
//!   group commit: callers that arrive while a commit is running share the
//!   next one (tickets), and each returns only after a commit that began
//!   after its call did (I-DURABLE).
//! - The committer thread, started by `init`: commits `settle` after the
//!   last change or `interval` after the first uncommitted one, whichever
//!   comes first (I-WINDOW), and never when nothing changed (I-IDLE).
//! - `Volume::close`, through `Meta::close`.
//!
//! Lock discipline (H5): commit code takes the epoch write lock itself and is
//! never called with the epoch read lock held. A thread-local flag records
//! that a thread is inside an epoch section; entering a second one, or asking
//! for a commit from inside one, returns [`CoreError::LockOrder`] instead of
//! deadlocking behind std's writer-preferring `RwLock`.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLockReadGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chonkfs_vfs::VfsError;

use crate::error::{CoreError, Result, vfs};
use crate::volume::Shared;

thread_local! {
    /// Whether this thread holds the epoch read lock.
    static IN_EPOCH: Cell<bool> = const { Cell::new(false) };
}

/// The epoch read lock, held for one operation. Marks the thread so that a
/// nested section or a commit from inside it fails instead of deadlocking.
pub(crate) struct EpochGuard<'a> {
    _lock: RwLockReadGuard<'a, ()>,
}

impl Drop for EpochGuard<'_> {
    fn drop(&mut self) {
        IN_EPOCH.with(|f| f.set(false));
    }
}

/// Fails if this thread already holds the epoch read lock.
pub(crate) fn not_in_epoch(what: &'static str) -> Result<()> {
    if IN_EPOCH.with(Cell::get) {
        tracing::error!(
            what,
            "lock-order violation: already inside an epoch section"
        );
        return Err(CoreError::LockOrder(what));
    }
    Ok(())
}

/// A test's callback at a named point inside a race window (see
/// `Shared::race_point`).
#[cfg(any(test, feature = "testing"))]
pub(crate) type RaceHook = Arc<dyn Fn(&'static str) + Send + Sync>;

/// Group-commit bookkeeping. A caller takes a ticket; the commit that runs
/// next records the highest ticket issued before it began, and every ticket up
/// to that one is covered once it succeeds.
#[derive(Debug, Default)]
pub(crate) struct Tickets {
    requested: u64,
    completed: u64,
}

impl Tickets {
    /// A new ticket: covered only by a commit that begins after this call.
    pub fn take(&mut self) -> u64 {
        self.requested += 1;
        self.requested
    }

    /// Whether a commit that covers `ticket` has already succeeded.
    pub fn covered(&self, ticket: u64) -> bool {
        self.completed >= ticket
    }

    /// Called just before a commit begins: the tickets it will cover.
    pub fn begin(&self) -> u64 {
        self.requested
    }

    /// The commit begun with `begin() == target` succeeded.
    pub fn finish(&mut self, target: u64) {
        self.completed = self.completed.max(target);
    }
}

/// When the volume changed since its last commit, for the committer's
/// deadlines. Times are nanoseconds since `base`, plus one so 0 means "none".
///
/// Mutations note changes inside their epoch section and commits reset the
/// window under the epoch write lock, so for mutations the window is exact.
/// Purge hints (`Shared::note_unreferenced`) note outside the lock; for them
/// it is a scheduling hint only.
#[derive(Debug)]
pub(crate) struct Window {
    base: Instant,
    first: AtomicU64,
    last: AtomicU64,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            base: Instant::now(),
            first: AtomicU64::new(0),
            last: AtomicU64::new(0),
        }
    }
}

impl Window {
    /// Time since `base`.
    fn elapsed(&self) -> Duration {
        self.base.elapsed()
    }

    fn stamp(&self) -> u64 {
        u64::try_from(self.elapsed().as_nanos())
            .unwrap_or(u64::MAX - 1)
            .saturating_add(1)
    }

    /// Something changed now.
    pub fn note(&self) {
        let now = self.stamp();
        self.last.fetch_max(now, Ordering::Relaxed);
        // Only the first change since the last commit sets `first`.
        let _ = self
            .first
            .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// A commit is capturing everything noted so far.
    fn reset(&self) {
        self.first.store(0, Ordering::Relaxed);
        self.last.store(0, Ordering::Relaxed);
    }

    /// `(first, last)` change since the last commit, if any was noted.
    fn get(&self) -> Option<(Duration, Duration)> {
        let first = self.first.load(Ordering::Relaxed);
        let last = self.last.load(Ordering::Relaxed);
        if first == 0 || last == 0 {
            return None;
        }
        Some((
            Duration::from_nanos(first - 1),
            Duration::from_nanos(last.max(first) - 1),
        ))
    }
}

/// When a commit is due (I-WINDOW): `settle` after the last change, but no
/// later than `interval` after the first uncommitted one.
pub(crate) fn due(
    first: Duration,
    last: Duration,
    settle: Duration,
    interval: Duration,
) -> Duration {
    last.saturating_add(settle)
        .min(first.saturating_add(interval))
}

/// How often an idle committer looks for a first change. At most half the
/// shorter period, so a change is noticed well before its deadline; at least
/// a millisecond, so zero periods don't spin.
pub(crate) fn tick(settle: Duration, interval: Duration) -> Duration {
    (settle.min(interval) / 2).max(Duration::from_millis(1))
}

/// What the committer should do next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// Commit now.
    Commit,
    /// Sleep at most this long, then look again.
    Wait(Duration),
}

/// The committer's decision at `now`, given the change window (`None` when
/// the volume is clean).
pub(crate) fn next(
    window: Option<(Duration, Duration)>,
    now: Duration,
    settle: Duration,
    interval: Duration,
) -> Next {
    match window {
        None => Next::Wait(tick(settle, interval)),
        Some((first, last)) => {
            let at = due(first, last, settle, interval);
            if now >= at {
                Next::Commit
            } else {
                // A later change only moves `last + settle` further out and
                // `first + interval` is fixed, so waking at `at` is never late.
                Next::Wait(at - now)
            }
        }
    }
}

impl Shared {
    /// Calls the test's race hook, if one is set: lets a test run another
    /// operation inside a race window (between a read and the reference it
    /// registers, or between a commit and its ticket bookkeeping) instead of
    /// hoping a stress loop hits it. Compiled out of non-test builds.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn race_point(&self, at: &'static str) {
        let hook = self
            .race_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook(at);
        }
    }

    #[cfg(not(any(test, feature = "testing")))]
    #[inline(always)]
    pub(crate) fn race_point(&self, _at: &'static str) {}

    /// Takes the epoch read lock for one operation (see `epoch_section`).
    /// Fails instead of deadlocking if this thread already holds it.
    pub(crate) fn enter_epoch(&self) -> Result<EpochGuard<'_>> {
        not_in_epoch("nested epoch section")?;
        let lock = tracing::trace_span!("core.epoch_wait")
            .in_scope(|| self.epoch.read())
            .unwrap_or_else(PoisonError::into_inner);
        IN_EPOCH.with(|f| f.set(true));
        Ok(EpochGuard { _lock: lock })
    }

    /// Runs `body`, which reads state and then registers a lookup reference
    /// or a handle, so that no purge can fall in between.
    ///
    /// Invariant (H1): a reference or handle is registered only for an inode
    /// whose rows a read inside the same epoch section found. Purges run only
    /// under the epoch write lock, so a purge either finished before the
    /// section (the read finds nothing: `NotFound`) or starts after it (and
    /// sees the reference, so it keeps the inode). Unlike `epoch_section` this
    /// works on read-only and failed volumes: it changes nothing on disk.
    pub(crate) fn ref_section<T>(&self, body: impl FnOnce() -> Result<T>) -> Result<T> {
        let _epoch = self.enter_epoch()?;
        body()
    }

    /// Fails with the recorded error once a commit has failed.
    pub(crate) fn check_failed(&self) -> Result<()> {
        match self.failed.get() {
            Some(why) => Err(CoreError::Failed(why.clone())),
            None => Ok(()),
        }
    }

    /// Records that the volume can no longer commit. The store is poisoned
    /// as well; from now on mutations return `Io` and reads keep working.
    pub(crate) fn fail(&self, why: String) {
        if self.failed.set(why.clone()).is_ok() {
            tracing::error!(error = %why, "commit failed; the volume is now read-only until remounted");
        }
    }

    /// Records a change for the committer; called inside the epoch section
    /// right after the change's transaction committed.
    pub(crate) fn note_change(&self) {
        self.dirty.store(true, Ordering::Release);
        self.window.note();
    }

    /// Records a squeeze change: the next commit, whoever asks for it,
    /// captures it, but the committer isn't woken for it (I-RING).
    pub(crate) fn note_background_change(&self) {
        self.bg_dirty.store(true, Ordering::Release);
    }

    /// An inode lost its last lookup reference or open handle. If it is an
    /// orphan, the next commit can purge it.
    ///
    /// No race with the unlink that orphaned it: if the unlink's transaction
    /// committed before this read, the read sees the orphan row; otherwise
    /// the unlink's own hint (set in the same epoch section) makes the next
    /// commit look, and by then nothing refers to the inode.
    pub(crate) fn note_unreferenced(&self, ino: u64) {
        if self.read_only {
            return;
        }
        let is_orphan = self.read_txn().and_then(|txn| {
            let orphans = txn.open_table(crate::schema::ORPHAN)?;
            crate::schema::is_orphan(&orphans, ino)
        });
        // On a read error, look anyway: a purge attempt is harmless.
        if is_orphan.unwrap_or(true) {
            self.hint_purge();
        }
    }

    /// Asks the next commit to purge orphans.
    pub(crate) fn hint_purge(&self) {
        self.purge_pending.store(true, Ordering::Release);
        self.window.note();
    }

    /// Whether a commit has anything to do.
    fn needs_commit(&self) -> bool {
        self.dirty.load(Ordering::Acquire) || self.purge_pending.load(Ordering::Acquire)
    }

    fn tickets(&self) -> MutexGuard<'_, Tickets> {
        // Two counters, consistent after every statement: usable when poisoned.
        self.tickets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes every change applied before this call durable: returns only
    /// after a commit that began after the call did, or after finding that
    /// one already covered it (I-DURABLE). Concurrent callers share commits.
    ///
    /// Must not be called inside an epoch section (H5); doing so returns
    /// [`CoreError::LockOrder`]. A read-only volume has nothing to commit.
    pub(crate) fn commit_now(&self) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        not_in_epoch("commit inside an epoch section")?;
        self.check_failed()?;
        let ticket = self.tickets().take();
        let _serial = self
            .commit_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // A commit may have failed while this caller waited.
        self.check_failed()?;
        if self.tickets().covered(ticket) {
            return Ok(());
        }
        let target = self.tickets().begin();
        match self.commit_exclusive() {
            Ok(()) => {
                self.race_point("commit:finish");
                self.tickets().finish(target);
                Ok(())
            }
            Err(e) => {
                self.fail(e.to_string());
                Err(e)
            }
        }
    }

    /// One commit under the epoch write lock: purge orphans if asked, then a
    /// store commit if anything changed, in the foreground or by squeeze
    /// (I-IDLE). Caller holds `commit_mutex`.
    fn commit_exclusive(&self) -> Result<()> {
        let _span = tracing::trace_span!("core.commit").entered();
        let _exclusive = tracing::trace_span!("core.commit_lock_wait")
            .in_scope(|| self.epoch.write())
            .unwrap_or_else(PoisonError::into_inner);
        self.window.reset();
        if self.purge_pending.swap(false, Ordering::AcqRel) {
            // Marks the volume dirty if it purged anything.
            tracing::trace_span!("core.purge_orphans").in_scope(|| self.purge_orphans())?;
        }
        // Both flags are cleared, whichever is set: short-circuiting would
        // leave `bg_dirty` set and make a later commit capture nothing new.
        let dirty = self.dirty.swap(false, Ordering::AcqRel);
        let background = self.bg_dirty.swap(false, Ordering::AcqRel);
        if dirty || background {
            self.meta.commit()?;
        }
        Ok(())
    }

    /// A commit for compaction (`Volume::compact`), which needs commits
    /// even when no row changed: only a commit trims the free tail off the
    /// file, and moving metadata blocks down happens inside one. With
    /// `relocate_above`, every metadata block with a copy at or above it is
    /// rewritten (see `Meta::commit_relocating`).
    ///
    /// Like `commit_now` otherwise: serialised with other commits, under the
    /// epoch write lock, purging orphans if asked; a failure fails the volume.
    pub(crate) fn commit_compacting(&self, relocate_above: Option<u64>) -> Result<()> {
        not_in_epoch("commit inside an epoch section")?;
        self.check_failed()?;
        let _serial = self
            .commit_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.check_failed()?;
        let target = self.tickets().begin();
        match self.commit_exclusive_always(relocate_above) {
            Ok(()) => {
                self.tickets().finish(target);
                Ok(())
            }
            Err(e) => {
                self.fail(e.to_string());
                Err(e)
            }
        }
    }

    /// The body of `commit_compacting`: `commit_exclusive`, but committing
    /// whether or not anything changed. Caller holds `commit_mutex`.
    fn commit_exclusive_always(&self, relocate_above: Option<u64>) -> Result<()> {
        let _exclusive = self.epoch.write().unwrap_or_else(PoisonError::into_inner);
        self.window.reset();
        if self.purge_pending.swap(false, Ordering::AcqRel) {
            self.purge_orphans()?;
        }
        self.dirty.store(false, Ordering::Release);
        self.bg_dirty.store(false, Ordering::Release);
        match relocate_above {
            Some(above) => self.meta.commit_relocating(above)?,
            None => self.meta.commit()?,
        };
        Ok(())
    }

    /// The committer thread's loop; returns when `signal` is raised or a
    /// commit fails.
    fn run_committer(&self, signal: &Signal) {
        loop {
            let window = if self.needs_commit() {
                // A purge hint can race a commit's reset and leave no
                // window; stamp one, so the deadline doesn't keep moving.
                if self.window.get().is_none() {
                    self.window.note();
                }
                self.window.get()
            } else {
                None
            };
            match next(window, self.window.elapsed(), self.settle, self.interval) {
                Next::Commit => {
                    if let Err(e) = self.commit_now() {
                        tracing::error!(error = %e, "periodic commit failed; committer stopped");
                        return;
                    }
                }
                Next::Wait(d) => {
                    if signal.wait(d) {
                        return;
                    }
                }
            }
        }
    }
}

/// Stop flag and wake-up for a volume thread (the committer, the background
/// squeeze service).
#[derive(Debug, Default)]
pub(crate) struct Signal {
    stop: Mutex<bool>,
    cv: Condvar,
    /// How often the thread finished a wait; lets tests wait for "the
    /// thread looked at least n times" instead of sleeping.
    wakeups: AtomicU64,
}

impl Signal {
    /// Waits up to `d`; true once stopping.
    pub(crate) fn wait(&self, d: Duration) -> bool {
        let stop = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        if *stop {
            return true;
        }
        let (stop, _) = self
            .cv
            .wait_timeout(stop, d)
            .unwrap_or_else(PoisonError::into_inner);
        self.wakeups.fetch_add(1, Ordering::Relaxed);
        *stop
    }

    /// Asks the thread to stop and wakes it.
    pub(crate) fn raise(&self) {
        *self.stop.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.cv.notify_all();
    }

    /// Whether `raise` was called.
    pub(crate) fn raised(&self) -> bool {
        *self.stop.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How many waits the thread has finished.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn wakeups(&self) -> u64 {
        self.wakeups.load(Ordering::Relaxed)
    }
}

/// The background committer: started by `init`, stopped by `destroy`,
/// `close`, or dropping the volume.
#[derive(Debug, Default)]
pub(crate) struct Committer {
    signal: Arc<Signal>,
    thread: Mutex<Option<JoinHandle<()>>>,
    started: AtomicBool,
}

impl Committer {
    /// Starts the thread. Fails with `Busy` on a second call, even after
    /// `stop`: one volume serves one session.
    pub fn start(&self, shared: Arc<Shared>) -> Result<()> {
        if self.started.swap(true, Ordering::AcqRel) {
            return vfs(VfsError::Busy);
        }
        let signal = self.signal.clone();
        let spawned = std::thread::Builder::new()
            .name("chonkfs-commit".into())
            .spawn(move || {
                let ran = catch_unwind(AssertUnwindSafe(|| shared.run_committer(&signal)));
                if ran.is_err() {
                    // Never abort the serving process (D20): the volume stops
                    // accepting changes, reads go on, unmount still works.
                    shared.fail("the committer thread panicked".into());
                }
            });
        match spawned {
            Ok(handle) => {
                *self.thread_slot() = Some(handle);
                Ok(())
            }
            Err(e) => {
                self.started.store(false, Ordering::Release);
                Err(CoreError::Thread(e))
            }
        }
    }

    /// Whether `start` ever ran: the volume serves (or served) a session.
    pub fn was_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    /// Stops the thread and waits for it (and any commit it is running).
    /// Idempotent.
    pub fn stop(&self) {
        self.signal.raise();
        let handle = self.thread_slot().take();
        if let Some(h) = handle
            && h.join().is_err()
        {
            tracing::error!("committer thread panicked");
        }
    }

    /// How many waits the thread has finished.
    #[cfg(any(test, feature = "testing"))]
    pub fn wakeups(&self) -> u64 {
        self.signal.wakeups()
    }

    fn thread_slot(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.thread.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Committer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[allow(clippy::panic)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_commit_is_due_settle_after_the_last_change() {
        let (settle, interval) = (100 * MS, 1000 * MS);
        assert_eq!(due(10 * MS, 10 * MS, settle, interval), 110 * MS);
        assert_eq!(due(10 * MS, 500 * MS, settle, interval), 600 * MS);
    }

    #[test]
    fn a_busy_volume_commits_interval_after_its_first_change() {
        let (settle, interval) = (100 * MS, 1000 * MS);
        assert_eq!(due(10 * MS, 950 * MS, settle, interval), 1010 * MS);
        assert_eq!(due(10 * MS, 5000 * MS, settle, interval), 1010 * MS);
    }

    #[test]
    fn the_committer_waits_until_due_then_commits() {
        let (settle, interval) = (100 * MS, 1000 * MS);
        let w = Some((10 * MS, 10 * MS));
        assert_eq!(next(w, 30 * MS, settle, interval), Next::Wait(80 * MS));
        assert_eq!(next(w, 110 * MS, settle, interval), Next::Commit);
        assert_eq!(next(w, 9000 * MS, settle, interval), Next::Commit);
        assert_eq!(next(None, 9000 * MS, settle, interval), Next::Wait(50 * MS));
    }

    #[test]
    fn idle_ticks_are_at_most_half_the_shorter_period_and_never_zero() {
        assert_eq!(tick(1000 * MS, 5000 * MS), 500 * MS);
        assert_eq!(tick(1000 * MS, 600 * MS), 300 * MS);
        assert_eq!(tick(Duration::ZERO, Duration::ZERO), MS);
    }

    #[test]
    fn a_ticket_is_covered_only_by_a_commit_that_began_after_it() {
        let mut t = Tickets::default();
        let a = t.take();
        let target = t.begin();
        // Taken while that commit runs: its operation may not be captured.
        let b = t.take();
        t.finish(target);
        assert!(t.covered(a));
        assert!(
            !t.covered(b),
            "a ticket issued mid-commit must wait for the next"
        );
        let target = t.begin();
        t.finish(target);
        assert!(t.covered(b));
    }

    #[test]
    fn finishing_an_older_commit_never_uncovers_tickets() {
        let mut t = Tickets::default();
        t.take();
        let old = t.begin();
        t.take();
        let new = t.begin();
        t.finish(new);
        t.finish(old);
        assert!(t.covered(2));
    }

    fn lock_order<T: std::fmt::Debug>(r: Result<T>) -> bool {
        matches!(r, Err(CoreError::LockOrder(_)))
    }

    #[test]
    fn a_commit_from_inside_an_epoch_section_is_refused_not_deadlocked() {
        let f = crate::testing::fixture(false);
        let s = &f.vol.shared;
        assert!(lock_order(s.epoch_section(|| s.commit_now())));
        assert!(lock_order(s.mutate(|_| s.commit_now())));
        // The guard is gone afterwards: commits and sections work again.
        s.commit_now().unwrap_or_else(|e| panic!("{e}"));
        assert!(s.epoch_section(|| Ok(())).is_ok());
    }

    #[test]
    fn nested_epoch_sections_are_refused_not_deadlocked() {
        let f = crate::testing::fixture(false);
        let s = &f.vol.shared;
        assert!(lock_order(s.epoch_section(|| s.epoch_section(|| Ok(())))));
        assert!(lock_order(s.mutate(|_| s.ref_section(|| Ok(())))));
        assert!(lock_order(s.ref_section(|| s.mutate(|_| Ok(())))));
        assert!(s.ref_section(|| Ok(())).is_ok());
    }

    #[test]
    fn the_window_records_first_and_last_change_until_reset() {
        let w = Window::default();
        assert_eq!(w.get(), None);
        w.note();
        let (first, last) = w.get().unwrap_or_default();
        assert_eq!(first, last);
        w.note();
        let (first2, last2) = w.get().unwrap_or_default();
        assert_eq!(first2, first);
        assert!(last2 >= last);
        w.reset();
        assert_eq!(w.get(), None);
    }
}
