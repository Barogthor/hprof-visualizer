//! Bounded, memory-accounted cache of collection skip-indexes.
//!
//! Pagination checks out a private [`SkipIndex`] clone, walks the chain without
//! holding the global lock, then merges results back. This keeps a long
//! `get_page` walk from blocking `drain_walker` (ENG-16). Task 4 adds the count
//! cap and `MemoryCounter` accounting, and removes the coupling to object-cache
//! eviction (ENG-10): a hot collection's complete index is no longer sacrificed
//! just because cold objects are being evicted from the unrelated object cache.

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use hprof_api::MemorySize;
use lru::LruCache;

use crate::cache::MemoryCounter;
use crate::mutex_ext::MutexExt;
use crate::pagination::{SKIP_INTERVAL, SkipCheckpoint, SkipIndex};

/// Maximum distinct collections with a live skip-index. Beyond this, the
/// least-recently-used index is evicted (and its memory debited). Chosen so the
/// worst-case footprint (cap × a large collection's checkpoints) stays well under
/// a typical budget; skip-index memory is also visible to the counter.
///
/// Accepted gap (MAJ-8, 2026-07-12 review): this count cap is the *only* bound on
/// skip-index memory. Unlike the object cache, skip-indexes are never evicted
/// under memory pressure — the ENG-10 "weighted last-resort eviction" was not
/// implemented. The worst case (cap × a large collection's checkpoints, ~60 MB)
/// is bounded and deemed acceptable.
pub(crate) const SKIP_INDEX_CACHE_CAP: usize = 256;

/// Thread-safe cache mapping `collection_id` to its skip-index.
///
/// Each entry stores its skip-index alongside the number of bytes last credited
/// to `counter` for it, so growth/shrink deltas can be applied without drift.
pub(crate) struct SkipIndexCache {
    inner: Mutex<LruCache<u64, (SkipIndex, usize)>>,
    counter: Arc<MemoryCounter>,
}

impl SkipIndexCache {
    /// Creates a count-capped cache that credits/debits `counter` as entries grow
    /// and are evicted.
    pub(crate) fn new(counter: Arc<MemoryCounter>) -> Self {
        let cap = NonZeroUsize::new(SKIP_INDEX_CACHE_CAP).expect("cap > 0");
        Self {
            inner: Mutex::new(LruCache::new(cap)),
            counter,
        }
    }

    /// Returns `true` if `id`'s skip-index is present and marked complete.
    pub(crate) fn is_complete(&self, id: u64) -> bool {
        self.inner
            .lock_or_recover()
            .get(&id)
            .is_some_and(|(si, _)| si.is_complete())
    }

    /// Returns a clone of `id`'s skip-index, creating (and storing) an empty one
    /// if absent. The clone is walked without holding this lock; call
    /// [`Self::merge_back`] to persist any checkpoints the walk discovered.
    pub(crate) fn checkout(&self, id: u64) -> SkipIndex {
        let mut guard = self.inner.lock_or_recover();
        if guard.get(&id).is_none() {
            self.insert_locked(&mut guard, id, SkipIndex::new(SKIP_INTERVAL));
        }
        guard.get(&id).expect("just inserted").0.clone()
    }

    /// Merges a walked clone back into the stored entry: keeps whichever has more
    /// checkpoints (both are prefixes of the same deterministic sequence) and ORs
    /// the complete flag. A concurrent shorter walk therefore cannot shrink it.
    pub(crate) fn merge_back(&self, id: u64, work: SkipIndex) {
        let mut guard = self.inner.lock_or_recover();
        match guard.get_mut(&id) {
            Some((stored, credited)) => {
                stored.merge_from(work);
                let new = stored.memory_size();
                self.recredit(credited, new);
            }
            None => self.insert_locked(&mut guard, id, work),
        }
    }

    /// Applies walker-discovered checkpoints to `id`, creating the entry if absent.
    pub(crate) fn apply_checkpoints(&self, id: u64, checkpoints: &[(usize, SkipCheckpoint)]) {
        let mut guard = self.inner.lock_or_recover();
        if guard.get(&id).is_none() {
            self.insert_locked(&mut guard, id, SkipIndex::new(SKIP_INTERVAL));
        }
        if let Some((si, credited)) = guard.get_mut(&id) {
            for (idx, cp) in checkpoints {
                si.record(*idx, cp.clone());
            }
            let new = si.memory_size();
            self.recredit(credited, new);
        }
    }

    /// Marks `id`'s skip-index complete, if present.
    pub(crate) fn mark_complete(&self, id: u64) {
        if let Some((si, _)) = self.inner.lock_or_recover().get_mut(&id) {
            si.mark_complete();
        }
    }

    /// Number of cached skip-indexes.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock_or_recover().len()
    }

    /// Inserts `si` under `id`, crediting its size and debiting any entry evicted
    /// by the cap. Must be called with the lock held.
    fn insert_locked(&self, guard: &mut LruCache<u64, (SkipIndex, usize)>, id: u64, si: SkipIndex) {
        let size = si.memory_size();
        self.counter.add(size);
        if let Some((evicted_id, (_, credited))) = guard.push(id, (si, size))
            && evicted_id != id
        {
            self.debit(credited);
        }
    }

    /// Adjusts the counter by the delta between `*credited` and `new`, then stores
    /// `new` as the credited amount.
    fn recredit(&self, credited: &mut usize, new: usize) {
        if new >= *credited {
            self.counter.add(new - *credited);
        } else {
            self.debit(*credited - new);
        }
        *credited = new;
    }

    /// Subtracts `bytes` from the counter. `MemoryCounter::subtract` saturates
    /// at 0 internally, so this never underflows even under concurrent debits.
    fn debit(&self, bytes: usize) {
        self.counter.subtract(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pagination::SkipCheckpoint;

    fn cp(n: u64) -> SkipCheckpoint {
        SkipCheckpoint::LinkedListNode { node_id: n }
    }

    fn cache_with_budget(budget: u64) -> (SkipIndexCache, Arc<MemoryCounter>) {
        let counter = Arc::new(MemoryCounter::new(budget));
        (SkipIndexCache::new(Arc::clone(&counter)), counter)
    }

    #[test]
    fn checkout_creates_empty_and_records_entry() {
        let (cache, _counter) = cache_with_budget(1_000_000);
        let work = cache.checkout(0x100);
        assert!(work.nearest_before(0).is_none());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn merge_back_keeps_longer_checkpoints_and_ors_complete() {
        let (cache, _counter) = cache_with_budget(1_000_000);
        // Stored entry gets 1 checkpoint via a short walk.
        let mut short = cache.checkout(0x100);
        short.record(0, cp(1));
        cache.merge_back(0x100, short);
        // A longer walk (2 checkpoints, complete) merges in.
        let mut long = cache.checkout(0x100);
        // checkout returns the stored clone (1 cp) — extend it.
        long.record(100, cp(2));
        long.mark_complete();
        cache.merge_back(0x100, long);
        // A concurrent shorter walk must NOT shrink the stored entry.
        let mut stale = SkipIndex::new(crate::pagination::SKIP_INTERVAL);
        stale.record(0, cp(9));
        cache.merge_back(0x100, stale);
        let after = cache.checkout(0x100);
        assert_eq!(after.nearest_before(150).map(|(i, _)| i), Some(100));
        assert!(after.is_complete());
    }

    #[test]
    fn merge_back_honours_a_cleared_walk_and_invalidates() {
        // MAJ-3: pagination checks out a clone, finds corrupt metadata, clears it,
        // and merges back. The stale cached checkpoints must be dropped — not
        // resurrected by the keep-longer merge.
        let (cache, _counter) = cache_with_budget(1_000_000);
        let mut work = cache.checkout(0x100);
        for i in 0..3 {
            work.record(i * crate::pagination::SKIP_INTERVAL, cp(i as u64));
        }
        cache.merge_back(0x100, work);

        let mut cleared = cache.checkout(0x100);
        cleared.clear();
        cache.merge_back(0x100, cleared);

        let after = cache.checkout(0x100);
        assert!(
            after
                .nearest_before(crate::pagination::SKIP_INTERVAL * 5)
                .is_none(),
            "a cleared walk must invalidate the cached checkpoints"
        );
    }

    #[test]
    fn apply_checkpoints_and_mark_complete() {
        let (cache, _counter) = cache_with_budget(1_000_000);
        cache.apply_checkpoints(0x100, &[(0, cp(1)), (100, cp(2))]);
        cache.mark_complete(0x100);
        assert!(cache.is_complete(0x100));
    }

    #[test]
    fn merge_back_credits_counter() {
        let (cache, counter) = cache_with_budget(1_000_000);
        let before = counter.current();
        let mut work = cache.checkout(0x100);
        for i in 0..5 {
            work.record(i * crate::pagination::SKIP_INTERVAL, cp(i as u64));
        }
        cache.merge_back(0x100, work);
        assert!(counter.current() > before);
    }

    #[test]
    fn eviction_at_cap_debits_counter_and_bounds_len() {
        let (cache, counter) = cache_with_budget(1_000_000);
        for id in 0..(SKIP_INDEX_CACHE_CAP as u64 + 10) {
            let mut work = cache.checkout(id);
            work.record(0, cp(id));
            cache.merge_back(id, work);
        }
        assert_eq!(cache.len(), SKIP_INDEX_CACHE_CAP);
        // Counter never goes negative and reflects only the retained entries.
        assert!(counter.current() < 1_000_000);
    }
}
