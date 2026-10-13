//! Where timestamps come from.
//!
//! Every time the volume records goes through a [`Clock`], so tests control it
//! and never compare against the real one.

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chonkfs_vfs::Timestamp;

/// A source of "now".
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// The current time.
    fn now(&self) -> Timestamp;
}

/// The host's wall clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    /// A clock set before 1970 reads as the epoch itself.
    fn now(&self) -> Timestamp {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        Timestamp {
            secs: i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
            nanos: since.subsec_nanos(),
        }
    }
}

/// A clock that only moves when told to, for tests.
#[derive(Debug)]
pub struct ManualClock(Mutex<Timestamp>);

impl ManualClock {
    /// A clock stopped at `start`.
    pub fn new(start: Timestamp) -> Self {
        Self(Mutex::new(start))
    }

    /// Moves the clock forward by `by`.
    pub fn advance(&self, by: Duration) {
        let mut t = self.lock();
        let total = u64::from(t.nanos) + u64::from(by.subsec_nanos());
        t.secs += i64::try_from(by.as_secs()).unwrap_or(0) + (total / 1_000_000_000) as i64;
        t.nanos = (total % 1_000_000_000) as u32;
    }

    /// Stops the clock at `to`.
    pub fn set(&self, to: Timestamp) {
        *self.lock() = to;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Timestamp> {
        // A poisoned clock still holds a valid timestamp.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        *self.lock()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_moves_only_when_told() {
        let c = ManualClock::new(Timestamp {
            secs: 10,
            nanos: 900_000_000,
        });
        assert_eq!(c.now(), c.now());
        c.advance(Duration::from_millis(250));
        assert_eq!(
            c.now(),
            Timestamp {
                secs: 11,
                nanos: 150_000_000
            }
        );
        c.set(Timestamp { secs: 3, nanos: 0 });
        assert_eq!(c.now().secs, 3);
    }

    #[test]
    fn system_clock_is_after_2020() {
        // Not an exact comparison: only guards against reading the wrong unit.
        assert!(SystemClock.now().secs > 1_577_836_800);
    }
}
