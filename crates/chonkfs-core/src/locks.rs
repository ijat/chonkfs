//! Per-inode write serialisation.
//!
//! A write rebuilds partial blocks from the old ones and then swaps the
//! mappings, and a truncate rewrites the tail mappings. Two of those on one
//! file would lose an update, so they run one at a time per file. Files are
//! hashed onto a fixed set of locks (`ino % 64`) instead of keeping one lock
//! per inode: unrelated files rarely share a stripe, and nothing has to be
//! created or cleaned up per inode.
//!
//! Reads take no stripe lock: they read a redb snapshot, and extents are never
//! overwritten in place.
//!
//! Lock order: epoch (read) → stripes, ascending → store mutex (brief, for an
//! allocation) → redb writer → pages → store. Every caller but squeeze holds
//! at most one stripe and never waits for a second one while holding it.
//! Squeeze's apply holds the stripes of every file in its pack at once and
//! takes them through [`InodeLocks::lock_many`], in ascending stripe order and
//! each stripe once; so a squeeze waiting for a stripe only ever waits for a
//! holder that needs nothing squeeze holds, and no cycle can form. It writes its
//! pack inside the transaction, so it also allocates under the redb writer: the
//! store mutex is a leaf, held for the allocation and not for the write.

use std::sync::{Mutex, MutexGuard};

/// Number of stripes.
const STRIPES: usize = 64;

/// The stripe locks of one volume.
#[derive(Debug)]
pub(crate) struct InodeLocks {
    stripes: [Mutex<()>; STRIPES],
}

impl Default for InodeLocks {
    fn default() -> Self {
        Self {
            stripes: std::array::from_fn(|_| Mutex::new(())),
        }
    }
}

impl InodeLocks {
    /// The stripe `ino` belongs to.
    fn index(ino: u64) -> usize {
        // The remainder is below 64, so the conversion can't lose bits.
        (ino % STRIPES as u64) as usize
    }

    /// Waits for the stripe of `ino`. The guard protects no data, so a lock
    /// poisoned by a panicking holder is still usable.
    pub fn lock(&self, ino: u64) -> MutexGuard<'_, ()> {
        let _span = tracing::trace_span!("core.inode_lock_wait").entered();
        self.stripes[Self::index(ino)]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for the stripes of every inode in `inos`, in ascending stripe
    /// order, each stripe once (two inodes can share one; std's mutex would
    /// deadlock on a second lock of the same stripe). Only squeeze's apply
    /// holds more than one stripe; see the lock order above.
    pub fn lock_many(&self, inos: impl IntoIterator<Item = u64>) -> Vec<MutexGuard<'_, ()>> {
        let _span = tracing::trace_span!("core.inode_lock_wait").entered();
        let mut stripes: Vec<usize> = inos.into_iter().map(Self::index).collect();
        stripes.sort_unstable();
        stripes.dedup();
        stripes
            .into_iter()
            .map(|i| self.stripes[i].lock().unwrap_or_else(|e| e.into_inner()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inodes_share_a_stripe_every_64() {
        assert_eq!(InodeLocks::index(1), InodeLocks::index(65));
        assert_ne!(InodeLocks::index(1), InodeLocks::index(2));
        assert_eq!(InodeLocks::index(u64::MAX), 63);
    }

    #[test]
    fn different_stripes_do_not_block_each_other() {
        let l = InodeLocks::default();
        let a = l.lock(1);
        let b = l.lock(2);
        drop((a, b));
        let _again = l.lock(1);
    }

    #[test]
    fn lock_many_takes_a_shared_stripe_once() {
        let l = InodeLocks::default();
        // 1 and 65 share a stripe: locking it twice would deadlock.
        let held = l.lock_many([65, 3, 1, 3]);
        assert_eq!(held.len(), 2);
        drop(held);
        let _again = l.lock_many([1, 65]);
    }
}
