//! A byte-bounded LRU of decoded packs, so a run of small reads inside one
//! pack decodes it once.
//!
//! Entries are keyed by what the decoded bytes are a pure function of: the
//! checksum of the pack's stored bytes (BLAKE3, collision resistant), the codec
//! and transform ids and the raw length. A pack id or an extent offset never
//! enters the key, so a pack id reused for different bytes, or an extent
//! reused after a free, can't serve stale data.
//!
//! The mutex is a leaf: it is held only to look up or insert (never while
//! decoding or doing I/O) and nothing is acquired under it, so reads, which
//! take no other lock, can't deadlock on it. Two readers that miss the same
//! pack at once both decode it; the second insert just refreshes the entry.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chonkfs_format::PackRecord;

use crate::error::Result;

/// Checksum of the stored bytes, codec id, transform id, raw length.
type Key = ([u8; 32], u16, u16, u32);

fn key_of(pack: &PackRecord) -> Key {
    (
        pack.extent.checksum.0,
        pack.codec.0,
        pack.transform.0,
        pack.raw_len,
    )
}

struct Entry {
    data: Arc<Vec<u8>>,
    /// Position in `order`: larger is more recently used.
    stamp: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<Key, Entry>,
    /// Entries oldest first, by stamp.
    order: BTreeMap<u64, Key>,
    next_stamp: u64,
    bytes: u64,
}

/// The decoded-pack cache; a budget of 0 turns it off.
pub(crate) struct PackCache {
    budget: u64,
    inner: Mutex<Inner>,
    hits: AtomicU64,
    misses: AtomicU64,
    decode_bytes: AtomicU64,
}

/// What the cache has done so far, for tests.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackCacheStats {
    /// Lookups answered from the cache.
    pub hits: u64,
    /// Lookups that decoded a pack.
    pub misses: u64,
    /// The sum of `raw_len` over every decode started: the most bytes those
    /// decoders could have produced, since each is capped at its `raw_len`.
    pub decode_bytes: u64,
    /// Bytes of decoded packs held now.
    pub cached_bytes: u64,
    /// Packs held now.
    pub entries: usize,
}

impl PackCache {
    pub(crate) fn new(budget: u64) -> Self {
        Self {
            budget,
            inner: Mutex::new(Inner::default()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            decode_bytes: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic under this lock can't leave `Inner` half-updated in a way
        // that matters: it only ever holds recomputable data.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The decoded bytes of `pack`: from the cache, or from `decode` (which
    /// runs outside the lock) and then cached.
    pub(crate) fn get_or_decode(
        &self,
        pack: &PackRecord,
        decode: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Arc<Vec<u8>>> {
        let key = key_of(pack);
        if self.budget > 0
            && let Some(hit) = self.touch(&key)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        self.decode_bytes
            .fetch_add(u64::from(pack.raw_len), Ordering::Relaxed);
        let data = Arc::new(decode()?);
        if self.budget > 0 {
            self.insert(key, &data);
        }
        Ok(data)
    }

    /// The entry for `key`, now the most recently used.
    fn touch(&self, key: &Key) -> Option<Arc<Vec<u8>>> {
        let mut g = self.lock();
        let inner = &mut *g;
        let entry = inner.entries.get_mut(key)?;
        inner.order.remove(&entry.stamp);
        entry.stamp = inner.next_stamp;
        inner.next_stamp += 1;
        inner.order.insert(entry.stamp, *key);
        Some(entry.data.clone())
    }

    fn insert(&self, key: Key, data: &Arc<Vec<u8>>) {
        let len = data.len() as u64;
        if len > self.budget {
            return;
        }
        let mut g = self.lock();
        let inner = &mut *g;
        if let Some(old) = inner.entries.remove(&key) {
            inner.order.remove(&old.stamp);
            inner.bytes -= old.data.len() as u64;
        }
        let stamp = inner.next_stamp;
        inner.next_stamp += 1;
        inner.order.insert(stamp, key);
        inner.entries.insert(
            key,
            Entry {
                data: data.clone(),
                stamp,
            },
        );
        inner.bytes += len;
        while inner.bytes > self.budget {
            let Some((_, oldest)) = inner.order.pop_first() else {
                break;
            };
            if let Some(gone) = inner.entries.remove(&oldest) {
                inner.bytes -= gone.data.len() as u64;
            }
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn stats(&self) -> PackCacheStats {
        let g = self.lock();
        PackCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            decode_bytes: self.decode_bytes.load(Ordering::Relaxed),
            cached_bytes: g.bytes,
            entries: g.entries.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use chonkfs_format::{Checksum, CodecId, ExtentRef, TransformId};

    use super::*;
    use crate::error::CoreError;

    fn pack(tag: u8, raw_len: u32) -> PackRecord {
        PackRecord {
            extent: ExtentRef {
                slice_id: 0,
                len: raw_len,
                offset: 8192,
                checksum: Checksum([tag; 32]),
            },
            codec: CodecId::RAW,
            transform: TransformId::NONE,
            raw_len,
            live_bytes: raw_len,
        }
    }

    fn get(cache: &PackCache, p: &PackRecord) -> Arc<Vec<u8>> {
        cache
            .get_or_decode(p, || Ok(vec![p.extent.checksum.0[0]; p.raw_len as usize]))
            .unwrap()
    }

    #[test]
    fn a_hit_skips_the_decode_and_refreshes_the_entry() {
        let cache = PackCache::new(100);
        let (a, b, c) = (pack(1, 40), pack(2, 40), pack(3, 40));
        get(&cache, &a);
        get(&cache, &b);
        get(&cache, &a);
        assert_eq!((cache.stats().hits, cache.stats().misses), (1, 2));
        // `b` is now the oldest, so `c` pushes it out, not `a`.
        get(&cache, &c);
        let s = cache.stats();
        assert_eq!((s.entries, s.cached_bytes), (2, 80));
        get(&cache, &a);
        assert_eq!(cache.stats().hits, 2, "a is still cached");
        get(&cache, &b);
        assert_eq!(cache.stats().misses, 4, "b was evicted");
    }

    #[test]
    fn the_key_ignores_ids_and_offsets_but_not_content_codec_or_length() {
        let cache = PackCache::new(1000);
        let a = pack(1, 10);
        get(&cache, &a);
        let moved = PackRecord {
            extent: ExtentRef {
                offset: 99 * 4096,
                ..a.extent
            },
            live_bytes: 3,
            ..a
        };
        get(&cache, &moved);
        assert_eq!(cache.stats().hits, 1, "same bytes elsewhere: same entry");
        for other in [
            PackRecord {
                codec: CodecId::ZSTD,
                ..a
            },
            PackRecord {
                transform: TransformId(7),
                ..a
            },
            PackRecord { raw_len: 11, ..a },
            pack(2, 10),
        ] {
            get(&cache, &other);
        }
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().entries, 5);
    }

    #[test]
    fn a_pack_larger_than_the_budget_is_not_kept() {
        let cache = PackCache::new(50);
        get(&cache, &pack(1, 51));
        assert_eq!(cache.stats().entries, 0);
        get(&cache, &pack(2, 50));
        assert_eq!(cache.stats().cached_bytes, 50);
    }

    #[test]
    fn a_budget_of_zero_caches_nothing_and_counts_every_decode() {
        let cache = PackCache::new(0);
        let p = pack(1, 10);
        get(&cache, &p);
        get(&cache, &p);
        let s = cache.stats();
        assert_eq!((s.hits, s.misses, s.entries, s.decode_bytes), (0, 2, 0, 20));
    }

    #[test]
    fn a_failed_decode_is_not_cached_and_is_still_counted() {
        let cache = PackCache::new(100);
        let p = pack(1, 10);
        let err = cache.get_or_decode(&p, || Err(CoreError::Corrupt("x".into())));
        assert!(err.is_err());
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().decode_bytes, 10);
        get(&cache, &p);
        assert_eq!(cache.stats().entries, 1);
    }
}
