//! Open-handle state keyed by an opaque id.
//!
//! A layer keeps one machine word per open file (Dokany's `Context`). Giving it a raw pointer
//! would make a stale or doubled close memory-unsafe; an id makes it a lookup that fails. Ids
//! start at 1, are never reused, and the table holds each entry in an [`Arc`], so a request still
//! running on a handle keeps the entry alive past a close, and the entry's `Drop` (the core's
//! `release`) runs exactly once, when the last user lets go.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// An open file as the layer knows it. Never 0, which layers use for "no context".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HandleId(pub u64);

/// Open handles by id: one lock around the map, held only for the map operation itself.
///
/// The lock is never held while the caller uses an entry or while an entry is dropped, so a
/// slow core call on one handle cannot block another handle's lookup.
#[derive(Debug)]
pub struct HandleTable<T> {
    next: AtomicU64,
    entries: Mutex<HashMap<u64, Arc<T>>>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(1),
            entries: Mutex::default(),
        }
    }
}

impl<T> HandleTable<T> {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, Arc<T>>> {
        // A panic elsewhere cannot leave the map half-updated: every operation is one call.
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stores `value` and returns its id.
    pub fn insert(&self, value: T) -> HandleId {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(id, Arc::new(value));
        HandleId(id)
    }

    /// The entry for `id`, if it is open.
    #[must_use]
    pub fn get(&self, id: HandleId) -> Option<Arc<T>> {
        self.lock().get(&id.0).cloned()
    }

    /// Takes the entry out; `None` the second time, so a double close does nothing.
    ///
    /// The returned entry is dropped by the caller, outside the lock.
    #[must_use]
    pub fn remove(&self, id: HandleId) -> Option<Arc<T>> {
        self.lock().remove(&id.0)
    }

    /// Every open entry, by ascending id: what a stop still has to release.
    #[must_use]
    pub fn entries(&self) -> Vec<(HandleId, Arc<T>)> {
        let mut all: Vec<_> = self
            .lock()
            .iter()
            .map(|(id, v)| (HandleId(*id), Arc::clone(v)))
            .collect();
        all.sort_by_key(|(id, _)| *id);
        all
    }

    /// How many entries are open.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether no entry is open.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Counts its own drops.
    struct Probe(Arc<AtomicUsize>);

    impl Drop for Probe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn an_id_is_released_exactly_once_and_a_double_close_does_nothing() {
        let drops = Arc::new(AtomicUsize::new(0));
        let table = HandleTable::new();
        let id = table.insert(Probe(drops.clone()));
        assert_ne!(id.0, 0);
        assert!(table.get(id).is_some());
        drop(table.remove(id));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(table.remove(id).is_none(), "second close finds nothing");
        assert!(table.get(id).is_none());
        assert_eq!(drops.load(Ordering::SeqCst), 1, "and releases nothing more");
        assert!(table.is_empty());
    }

    #[test]
    fn ids_are_never_reused_and_leftovers_list_what_is_open() {
        let table = HandleTable::new();
        let a = table.insert(1u8);
        let b = table.insert(2u8);
        let c = table.insert(3u8);
        drop(table.remove(b));
        let d = table.insert(4u8);
        assert!(d > c && ![a, b, c].contains(&d));
        assert_eq!(
            table
                .entries()
                .iter()
                .map(|(id, v)| (*id, **v))
                .collect::<Vec<_>>(),
            [(a, 1), (c, 3), (d, 4)]
        );
        assert_eq!(table.len(), 3);
        for (id, _) in table.entries() {
            drop(table.remove(id));
        }
        assert!(table.entries().is_empty());
    }

    #[test]
    fn a_request_in_flight_keeps_the_entry_past_the_close() {
        let drops = Arc::new(AtomicUsize::new(0));
        let table = HandleTable::new();
        let id = table.insert(Probe(drops.clone()));
        let in_flight = table.get(id).unwrap();
        drop(table.remove(id));
        assert_eq!(drops.load(Ordering::SeqCst), 0, "still in use");
        drop(in_flight);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn many_threads_open_use_and_close_without_losing_or_doubling_an_entry() {
        let drops = Arc::new(AtomicUsize::new(0));
        let table = Arc::new(HandleTable::new());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (table, drops) = (table.clone(), drops.clone());
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        let id = table.insert(Probe(drops.clone()));
                        assert!(table.get(id).is_some());
                        assert!(table.remove(id).is_some());
                        assert!(table.remove(id).is_none());
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(drops.load(Ordering::SeqCst), 8 * 500);
        assert!(table.is_empty());
    }

    fn _assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn the_table_is_send_and_sync() {
        _assert_send_sync::<HandleTable<Probe>>();
    }
}
