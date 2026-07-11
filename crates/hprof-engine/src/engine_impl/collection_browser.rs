//! [`CollectionBrowser`] implementation for [`Engine`]
//! and walker lifecycle management.

use std::sync::Arc;

use crate::engine::CollectionBrowser;
use crate::hprof_accessor::HprofAccessor;
use crate::mutex_ext::MutexExt;

use super::Engine;

impl Engine {
    /// Drains pending walker messages for a collection
    /// and applies checkpoints to the skip-index.
    ///
    /// Lock ordering: `walkers` first, then
    /// `skip_indexes`. Never reverse.
    pub(super) fn drain_walker(&self, collection_id: u64) {
        // Phase 1: drain messages from walker handle
        let (messages, should_remove) = {
            let walkers = self.walkers.lock_or_recover();
            let Some(handle) = walkers.get(&collection_id) else {
                return;
            };
            let (msgs, disconnected) = handle.try_drain();
            let has_complete = msgs
                .iter()
                .any(|m| matches!(m, crate::pagination::WalkMessage::Complete));
            let remove = has_complete || disconnected;
            (msgs, remove)
        };

        if messages.is_empty() && !should_remove {
            return;
        }

        // Remove handle if walker completed or
        // disconnected
        if should_remove {
            let mut walkers = self.walkers.lock_or_recover();
            let removed = walkers.remove(&collection_id);
            // Log unexpected termination (disconnect
            // without Complete)
            let has_complete = messages
                .iter()
                .any(|m| matches!(m, crate::pagination::WalkMessage::Complete));
            if !has_complete {
                if let Some(mut handle) = removed {
                    self.runtime_warnings.push(
                        crate::runtime_warning::RuntimeWarning::WalkerTerminatedUnexpectedly {
                            collection_id,
                        },
                    );
                    if let Some(jh) = handle.join_handle.take() {
                        let _ = jh.join();
                    }
                }
            } else if let Some(mut handle) = removed
                && let Some(jh) = handle.join_handle.take()
            {
                let _ = jh.join();
            }
        }

        // Phase 2: apply checkpoints to skip-index
        // Walker checkpoints may be dropped by record()
        // if an on-demand walk already extended the
        // skip-index further. This is expected.
        let mut guard = self.skip_indexes.lock_or_recover();
        for msg in &messages {
            match msg {
                crate::pagination::WalkMessage::Batch { checkpoints } => {
                    if guard.get_mut(&collection_id).is_none() {
                        guard.put(
                            collection_id,
                            crate::pagination::SkipIndex::new(crate::pagination::SKIP_INTERVAL),
                        );
                    }
                    if let Some(si) = guard.get_mut(&collection_id) {
                        for (idx, cp) in checkpoints {
                            si.record(*idx, cp.clone());
                        }
                    }
                }
                crate::pagination::WalkMessage::Complete => {
                    if let Some(si) = guard.get_mut(&collection_id) {
                        si.mark_complete();
                    }
                    dbg_log!("walker completed for 0x{:X}", collection_id,);
                }
            }
        }
    }

    /// Spawns a background walker for the given
    /// collection. No-op if already walking, already
    /// complete, or walker cap reached.
    pub fn spawn_walker(&self, collection_id: u64) {
        use crate::pagination::{MAX_WALKERS, walk_collection_background};

        let mut walkers = self.walkers.lock_or_recover();

        // Dedup: already has a walker
        if walkers.contains_key(&collection_id) {
            return;
        }

        // Degraded (corrupt, cyclic metadata): no skip-index to build, and
        // walking it again would just re-hit the cycle.
        if self.degraded.contains(collection_id) {
            return;
        }

        // Already complete: skip re-walk
        {
            let mut si_guard = self.skip_indexes.lock_or_recover();
            if let Some(si) = si_guard.get(&collection_id)
                && si.is_complete()
            {
                return;
            }
        }

        // Cap reached
        if walkers.len() >= MAX_WALKERS {
            return;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let progress = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let accessor: Arc<dyn HprofAccessor + Send + Sync> =
            Arc::clone(&self.hfile) as Arc<dyn HprofAccessor + Send + Sync>;
        let p = Arc::clone(&progress);
        let c = Arc::clone(&cancel);
        let counter = Arc::clone(&self.memory_counter);

        let jh = std::thread::spawn(move || {
            walk_collection_background(accessor, collection_id, tx, p, c, counter);
        });

        dbg_log!("walker spawned for collection 0x{:X}", collection_id,);

        walkers.insert(
            collection_id,
            crate::pagination::WalkerHandle::new(rx, jh, progress, cancel),
        );
    }

    /// Cancels an active walker, joining its thread.
    pub fn cancel_walker(&self, collection_id: u64) {
        let mut walkers = self.walkers.lock_or_recover();
        if let Some(mut handle) = walkers.remove(&collection_id) {
            handle.cancel();
            if let Some(jh) = handle.join_handle.take() {
                let _ = jh.join();
            }
        }
    }

    /// Returns the walker progress for the given
    /// collection, or `None` if no walker is active.
    pub fn walker_progress(&self, collection_id: u64) -> Option<usize> {
        let walkers = self.walkers.lock_or_recover();
        walkers.get(&collection_id).map(|h| h.progress())
    }
}

impl CollectionBrowser for Engine {
    fn get_page(
        &self,
        collection_id: u64,
        offset: usize,
        limit: usize,
    ) -> Option<crate::engine::CollectionPage> {
        // Phase 1: drain walker (acquires+releases
        // both walkers AND skip_indexes locks).
        // Intentional two-phase approach for deadlock
        // prevention. TOCTOU between phases is safe --
        // both skip-index operations are monotonically
        // additive and record() is idempotent.
        self.drain_walker(collection_id);

        // Phase 2: existing pagination (acquires
        // skip_indexes lock independently)
        let mut guard = self.skip_indexes.lock_or_recover();
        if offset > 0 && guard.get_mut(&collection_id).is_none() {
            guard.put(
                collection_id,
                crate::pagination::SkipIndex::new(crate::pagination::SKIP_INTERVAL),
            );
        }
        let si = guard.get_mut(&collection_id);
        crate::pagination::get_page(
            self,
            collection_id,
            crate::pagination::PaginationContext::new(offset, limit, si)
                .with_warnings(&self.runtime_warnings)
                .with_degraded(&self.degraded),
        )
    }

    fn drain_walkers(&self) {
        let ids: Vec<u64> = {
            let walkers = self.walkers.lock_or_recover();
            walkers.keys().copied().collect()
        };
        for id in ids {
            self.drain_walker(id);
        }
    }

    fn spawn_walker(&self, collection_id: u64) {
        Engine::spawn_walker(self, collection_id);
    }

    fn cancel_walker(&self, collection_id: u64) {
        Engine::cancel_walker(self, collection_id);
    }

    fn walker_progress(&self, collection_id: u64) -> Option<usize> {
        Engine::walker_progress(self, collection_id)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Ok(mut walkers) = self.walkers.lock() {
            for (_, mut handle) in walkers.drain() {
                handle.cancel();
                if let Some(jh) = handle.join_handle.take() {
                    let _ = jh.join();
                }
            }
        }
    }
}
