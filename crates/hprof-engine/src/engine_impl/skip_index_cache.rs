//! Bounded, memory-accounted cache of collection skip-indexes.
//!
//! Pagination checks out a private [`SkipIndex`] clone, walks the chain without
//! holding the global lock, then merges results back. This keeps a long
//! `get_page` walk from blocking `drain_walker` (ENG-16). Task 4 adds the count
//! cap and `MemoryCounter` accounting.

use std::sync::Mutex;

use lru::LruCache;

use crate::mutex_ext::MutexExt;
use crate::pagination::{SKIP_INTERVAL, SkipCheckpoint, SkipIndex};

/// Thread-safe cache mapping `collection_id` to its skip-index.
pub(crate) struct SkipIndexCache {
    inner: Mutex<LruCache<u64, SkipIndex>>,
}

impl SkipIndexCache {
    /// Creates an unbounded cache. (Task 4 replaces this with a capped variant.)
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(LruCache::unbounded()),
        }
    }

    /// Returns `true` if `id`'s skip-index is present and marked complete.
    pub(crate) fn is_complete(&self, id: u64) -> bool {
        self.inner
            .lock_or_recover()
            .get(&id)
            .is_some_and(|si| si.is_complete())
    }

    /// Returns a clone of `id`'s skip-index, creating (and storing) an empty one
    /// if absent. The clone is walked without holding this lock; call
    /// [`Self::merge_back`] to persist any checkpoints the walk discovered.
    pub(crate) fn checkout(&self, id: u64) -> SkipIndex {
        let mut guard = self.inner.lock_or_recover();
        if guard.get(&id).is_none() {
            guard.put(id, SkipIndex::new(SKIP_INTERVAL));
        }
        guard.get(&id).expect("just inserted").clone()
    }

    /// Merges a walked clone back into the stored entry: keeps whichever has more
    /// checkpoints (both are prefixes of the same deterministic sequence) and ORs
    /// the complete flag. A concurrent shorter walk therefore cannot shrink it.
    pub(crate) fn merge_back(&self, id: u64, work: SkipIndex) {
        let mut guard = self.inner.lock_or_recover();
        match guard.get_mut(&id) {
            Some(stored) => stored.merge_from(work),
            None => {
                guard.put(id, work);
            }
        }
    }

    /// Applies walker-discovered checkpoints to `id`, creating the entry if absent.
    pub(crate) fn apply_checkpoints(&self, id: u64, checkpoints: &[(usize, SkipCheckpoint)]) {
        let mut guard = self.inner.lock_or_recover();
        if guard.get(&id).is_none() {
            guard.put(id, SkipIndex::new(SKIP_INTERVAL));
        }
        if let Some(si) = guard.get_mut(&id) {
            for (idx, cp) in checkpoints {
                si.record(*idx, cp.clone());
            }
        }
    }

    /// Marks `id`'s skip-index complete, if present.
    pub(crate) fn mark_complete(&self, id: u64) {
        if let Some(si) = self.inner.lock_or_recover().get_mut(&id) {
            si.mark_complete();
        }
    }

    /// Evicts the least-recently-used entry (object-eviction coupling; Task 4
    /// removes the caller).
    pub(crate) fn pop_lru(&self) {
        self.inner.lock_or_recover().pop_lru();
    }

    /// Number of cached skip-indexes.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock_or_recover().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pagination::SkipCheckpoint;

    fn cp(n: u64) -> SkipCheckpoint {
        SkipCheckpoint::LinkedListNode { node_id: n }
    }

    #[test]
    fn checkout_creates_empty_and_records_entry() {
        let cache = SkipIndexCache::new();
        let work = cache.checkout(0x100);
        assert!(work.nearest_before(0).is_none());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn merge_back_keeps_longer_checkpoints_and_ors_complete() {
        let cache = SkipIndexCache::new();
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
    fn apply_checkpoints_and_mark_complete() {
        let cache = SkipIndexCache::new();
        cache.apply_checkpoints(0x100, &[(0, cp(1)), (100, cp(2))]);
        cache.mark_complete(0x100);
        assert!(cache.is_complete(0x100));
    }
}
