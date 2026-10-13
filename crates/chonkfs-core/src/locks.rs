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
//! Lock order: epoch (read) → stripe → redb writer → pages → store. A caller
//! holds at most one stripe at a time.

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
}
