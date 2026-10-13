//! In-memory reference counts that decide when an unlinked inode may be purged.
//!
//! An inode with no directory entry stays on disk while the kernel still
//! remembers it (a *lookup reference*, added by every reply that hands out an
//! entry and removed by `forget`) or an application has it open. Counts live
//! only in memory: after a crash nothing references anything, so every orphan
//! is purgeable at the next open.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    lookups: u64,
    opens: u64,
}

impl Counts {
    fn is_zero(self) -> bool {
        self.lookups == 0 && self.opens == 0
    }
}

/// Lookup and open counts per inode.
///
/// The mutex is only ever held for a map update; callers never wait for
/// another lock while holding it.
#[derive(Debug, Default)]
pub(crate) struct Refs {
    counts: Mutex<HashMap<u64, Counts>>,
}

impl Refs {
    fn lock(&self) -> MutexGuard<'_, HashMap<u64, Counts>> {
        // The map is consistent after every statement, so a poisoned lock is usable.
        self.counts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Applies `f` to the counts of `ino`; true if that left them at zero
    /// after they weren't (the last reference went away).
    fn update(&self, ino: u64, f: impl FnOnce(&mut Counts)) -> bool {
        let mut map = self.lock();
        let c = map.entry(ino).or_default();
        let was_zero = c.is_zero();
        f(c);
        if c.is_zero() {
            map.remove(&ino);
            return !was_zero;
        }
        false
    }

    /// The kernel was handed a new reference to `ino`.
    pub fn add_lookup(&self, ino: u64) {
        self.update(ino, |c| c.lookups = c.lookups.saturating_add(1));
    }

    /// The kernel dropped `count` references; never goes below zero. True if
    /// nothing refers to `ino` any more.
    pub fn forget(&self, ino: u64, count: u64) -> bool {
        self.update(ino, |c| c.lookups = c.lookups.saturating_sub(count))
    }

    /// A handle on `ino` was opened.
    pub fn add_open(&self, ino: u64) {
        self.update(ino, |c| c.opens = c.opens.saturating_add(1));
    }

    /// A handle on `ino` was released. True if nothing refers to `ino` any
    /// more.
    pub fn drop_open(&self, ino: u64) -> bool {
        self.update(ino, |c| c.opens = c.opens.saturating_sub(1))
    }

    /// Whether anything still refers to `ino`.
    pub fn is_referenced(&self, ino: u64) -> bool {
        self.lock().contains_key(&ino)
    }

    /// Forgets everything: the kernel session is over.
    pub fn clear(&self) {
        self.lock().clear();
    }

    #[cfg(test)]
    pub fn counts(&self, ino: u64) -> (u64, u64) {
        let c = self.lock().get(&ino).copied().unwrap_or_default();
        (c.lookups, c.opens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_rise_and_fall() {
        let r = Refs::default();
        assert!(!r.is_referenced(5));
        r.add_lookup(5);
        r.add_lookup(5);
        r.add_open(5);
        assert_eq!(r.counts(5), (2, 1));
        assert!(!r.forget(5, 1));
        assert!(!r.drop_open(5));
        assert_eq!(r.counts(5), (1, 0));
        assert!(r.is_referenced(5));
        assert!(r.forget(5, 1), "the last reference went away");
        assert!(!r.is_referenced(5));
        assert!(!r.forget(5, 1), "nothing was left to go away");
    }

    #[test]
    fn forget_saturates_at_zero() {
        let r = Refs::default();
        r.add_lookup(7);
        r.forget(7, 100);
        r.forget(7, 1);
        r.drop_open(7);
        assert!(!r.is_referenced(7));
        assert_eq!(r.counts(7), (0, 0));
    }

    #[test]
    fn clear_drops_everything() {
        let r = Refs::default();
        r.add_lookup(1);
        r.add_open(2);
        r.clear();
        assert!(!r.is_referenced(1) && !r.is_referenced(2));
    }
}
