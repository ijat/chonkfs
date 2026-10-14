//! Live progress of a long operation (squeeze, compact, check), for a user
//! interface that polls it from another thread.
//!
//! The operation publishes into a [`Progress`]; it never calls out, so a slow
//! or stuck reader can't stall it, and publishing costs one uncontended leaf
//! lock (never held with any other lock, so it is outside the lock order of
//! `locks.rs`).

use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::squeeze::SqueezeReport;

/// What a progress count counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Unit {
    /// Bytes (shown as sizes).
    #[default]
    Bytes,
    /// Items (rows, extents, files).
    Items,
}

/// A snapshot of a [`Progress`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgressState {
    /// The current phase, e.g. `"squeezing"`; empty before the first one.
    pub phase: &'static str,
    /// Work done in this phase.
    pub done: u64,
    /// Work this phase expects, if known (an estimate: `done` may pass it).
    pub total: Option<u64>,
    /// What `done` and `total` count.
    pub unit: Unit,
    /// The running squeeze report, while squeezing or repacking.
    pub squeeze: Option<SqueezeReport>,
    /// A short line about what the phase is doing, if it has one.
    pub note: Option<String>,
}

/// Progress of one operation, shared with whoever displays it.
#[derive(Debug, Default)]
pub struct Progress {
    state: Mutex<ProgressState>,
}

impl Progress {
    /// A progress with no phase yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The current state.
    pub fn snapshot(&self) -> ProgressState {
        self.lock().clone()
    }

    /// Starts `phase`: `done` goes back to 0.
    pub fn phase(&self, phase: &'static str, total: Option<u64>, unit: Unit) {
        let mut s = self.lock();
        s.phase = phase;
        s.done = 0;
        s.total = total;
        s.unit = unit;
        s.note = None;
    }

    /// Sets the short line about what the phase is doing.
    pub fn note(&self, note: impl Into<String>) {
        self.lock().note = Some(note.into());
    }

    /// Sets the work done in the current phase.
    pub fn set_done(&self, done: u64) {
        self.lock().done = done;
    }

    /// Sets the work expected and done in the current phase.
    pub fn set_total_done(&self, total: u64, done: u64) {
        let mut s = self.lock();
        s.total = Some(total);
        s.done = done;
    }

    /// Adds to the work done in the current phase.
    pub fn add_done(&self, n: u64) {
        let mut s = self.lock();
        s.done = s.done.saturating_add(n);
    }

    /// Back to no phase and no report (a new background pass).
    pub(crate) fn reset(&self) {
        *self.lock() = ProgressState::default();
    }

    /// Publishes the running squeeze report.
    pub(crate) fn squeeze(&self, report: &SqueezeReport) {
        self.lock().squeeze = Some(report.clone());
    }

    fn lock(&self) -> MutexGuard<'_, ProgressState> {
        // The state is plain counters: a panic while holding the lock can't
        // leave it inconsistent in a way that matters to a display.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_new_phase_restarts_the_count() {
        let p = Progress::new();
        p.phase("one", Some(10), Unit::Items);
        p.add_done(4);
        p.add_done(3);
        assert_eq!(p.snapshot().done, 7);
        p.phase("two", None, Unit::Bytes);
        let s = p.snapshot();
        assert_eq!(
            (s.phase, s.done, s.total, s.unit),
            ("two", 0, None, Unit::Bytes)
        );
        p.set_done(u64::MAX);
        p.add_done(1);
        assert_eq!(p.snapshot().done, u64::MAX);
    }
}
