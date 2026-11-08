//! What passes remember between them, for as long as the volume stays open:
//! the units and packs they left alone, so that later passes don't read them
//! again. The format doesn't record it, and nothing on disk depends on it: an
//! entry only saves a read.
//!
//! An entry leaves when what it describes is read again and has changed, and
//! what is gone is never read again: a deleted file isn't planned, the cells
//! past a truncate aren't, and inode and pack numbers aren't reused. A mount is
//! a long-lived daemon, so a pass prunes first, once a memo has doubled since
//! its last prune: one snapshot and one lookup per entry, paid for by the
//! entries that made it double. A memo then holds at most twice what its last
//! prune kept, and what the running pass adds.
//!
//! Not a cap on the size: an image with more live entries than a cap would read
//! the rest again on every pass. Only at the start of a pass, never in an
//! apply, which would hold the epoch through the snapshot and the lookups.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Mutex, MutexGuard, PoisonError};

use chonkfs_format::FileKind;

use crate::data::PackedView;
use crate::error::Result;
use crate::schema::{INODE, find_inode, find_pack};
use crate::volume::Shared;

/// Entries that passes keep, and how many the last prune left.
#[derive(Debug)]
pub(crate) struct Memo<K, V> {
    entries: HashMap<K, V>,
    kept: usize,
}

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            kept: 0,
        }
    }
}

impl<K: Eq + Hash, V> Memo<K, V> {
    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    pub fn insert(&mut self, key: K, value: V) {
        self.entries.insert(key, value);
    }

    pub fn remove(&mut self, key: &K) {
        self.entries.remove(key);
    }

    /// How many entries it holds now.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether it has doubled since the last prune.
    fn is_due(&self) -> bool {
        self.entries.len() > self.kept.saturating_mul(2)
    }

    /// Keeps the entries `live` says still describe something.
    fn prune(&mut self, mut live: impl FnMut(&K, &V) -> bool) {
        self.entries.retain(|k, v| live(k, v));
        self.entries.shrink_to_fit();
        self.kept = self.entries.len();
    }
}

fn lock<T>(memo: &Mutex<T>) -> MutexGuard<'_, T> {
    memo.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Prunes each memo that is due, on one snapshot: a unit stays if its file is
/// linked and longer than the unit's offset, a pack if its row is there. A row
/// that doesn't decode says neither, so its entry goes too: that costs one read.
/// The caller holds the engine lock, and only the engine uses the memos.
pub(super) fn prune(shared: &Shared) -> Result<()> {
    let mut units = lock(&shared.units_left_alone);
    let mut packs = lock(&shared.repack_left_alone);
    if !units.is_due() && !packs.is_due() {
        return Ok(());
    }
    let txn = shared.read_txn()?;
    if units.is_due() {
        let inodes = txn.open_table(INODE)?;
        units.prune(|&(ino, offset), _| {
            matches!(find_inode(&inodes, ino), Ok(Some(r))
                if r.kind == FileKind::File && r.nlink > 0 && r.size > offset)
        });
    }
    if packs.is_due() {
        let view = PackedView::open(&txn)?;
        packs.prune(|&id, _| matches!(find_pack(view.pack.as_ref(), id), Ok(Some(_))));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn memo(n: u64) -> Memo<u64, u64> {
        let mut m = Memo::default();
        for i in 0..n {
            m.insert(i, i);
        }
        m
    }

    #[test]
    fn an_empty_memo_is_never_due() {
        assert!(!memo(0).is_due());
    }

    #[test]
    fn a_memo_is_due_once_it_has_doubled_since_the_last_prune() {
        let mut m = memo(1);
        assert!(m.is_due(), "nothing kept yet");
        m.prune(|_, _| true);
        assert_eq!((m.len(), m.kept), (1, 1));
        assert!(!m.is_due());
        m.insert(1, 1);
        assert!(!m.is_due(), "twice what was kept is not more than that");
        m.insert(2, 2);
        assert!(m.is_due());
    }

    #[test]
    fn a_prune_keeps_what_it_is_told_and_starts_over_from_there() {
        let mut m = memo(10);
        m.prune(|k, _| k % 2 == 0);
        assert_eq!((m.len(), m.kept), (5, 5));
        assert_eq!(m.get(&4), Some(&4));
        assert_eq!(m.get(&5), None);
        for i in 10..15 {
            m.insert(i, i);
        }
        assert!(!m.is_due());
    }

    /// The memory goes too: a table keeps its capacity through a `retain`.
    #[test]
    fn a_prune_gives_the_space_back() {
        let mut m = memo(100_000);
        m.prune(|_, _| false);
        assert!(m.entries.capacity() < 100, "{}", m.entries.capacity());
    }

    /// The bound the module states, on a churn that keeps adding what is gone
    /// at once and a live set that comes and goes. `added` per pass, pruned at
    /// each pass's start as the engine does.
    #[test]
    fn a_memo_stays_within_twice_what_was_kept_and_one_pass() {
        let mut m = Memo::default();
        let (added, mut next) = (7u64, 0u64);
        let mut alive = std::collections::HashSet::new();
        for pass in 0..1000u64 {
            if m.is_due() {
                m.prune(|k, _: &u64| alive.contains(k));
            }
            let bound = m.kept * 2 + added as usize;
            for _ in 0..added {
                m.insert(next, next);
                if pass % 10 == 0 {
                    alive.insert(next);
                }
                next += 1;
            }
            assert!(m.len() <= bound, "pass {pass}: {} > {bound}", m.len());
            if pass % 100 == 99 {
                alive.clear();
            }
        }
    }
}
