//! In-flight async job bookkeeping: pending expansions, pending page loads,
//! and the background-job spawner.
//!
//! [`AsyncOps`] groups the three in-flight `pending_*` maps with the
//! [`TaskSpawner`] that populates them. `start_object_expansion`,
//! `start_collection_page_load` and `start_collection` are the sole
//! producers; `poll_pages`/`poll_expansions` in `mod.rs` remain the
//! consumers until later tasks relocate them here too.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        mpsc::{self, Receiver},
    },
    time::{Duration, Instant},
};

use hprof_engine::{CollectionPage, FieldInfo, NavigationEngine};

use super::App;
use super::spawner::{JobHandle, JobPriority, TaskSpawner};
use crate::views::stack_view::{
    ChunkState, CollectionChunks, ExpansionPhase, NavigationPath, compute_chunk_ranges,
};

/// Delay before showing the loading spinner for expansions/page loads.
/// Operations completing before this threshold show no spinner.
pub(super) const EXPANSION_LOADING_THRESHOLD: Duration = Duration::from_millis(200);

/// Maximum number of additional chunk pages loaded into a single pinned snapshot.
pub(super) const SNAPSHOT_CHUNK_PAGE_LIMIT: usize = 10;

pub(super) struct PendingExpansion {
    pub(super) rx: Receiver<Option<Vec<FieldInfo>>>,
    pub(super) object_id: u64,
    #[allow(dead_code)]
    pub(super) path: NavigationPath,
    pub(super) started: Instant,
    pub(super) loading_shown: bool,
    /// Cancels the spawned job when this entry is dropped (removed from the
    /// pending map on completion or teardown). Never read directly — its
    /// effect is entirely through `Drop`.
    #[allow(dead_code)]
    pub(super) handle: JobHandle,
}

pub(super) struct PendingPage {
    pub(super) rx: Receiver<Option<CollectionPage>>,
    pub(super) started: Instant,
    pub(super) loading_shown: bool,
    /// Path of the collection node (set for offset-0 eager loads
    /// so the node can be marked Loading after threshold).
    pub(super) parent_path: Option<NavigationPath>,
    /// Cancels the spawned job when this entry is dropped. Never read
    /// directly — its effect is entirely through `Drop`.
    #[allow(dead_code)]
    pub(super) handle: JobHandle,
    /// Priority the page was submitted at; the `poll_pages` fallback
    /// resubmission inherits it (a batch retry must not jump its own batch).
    pub(super) priority: JobPriority,
}

/// In-flight async job state: the three pending-operation maps and the
/// spawner that populates them.
pub(crate) struct AsyncOps {
    /// In-flight object expansion receivers keyed by `NavigationPath`.
    pub(crate) pending_expansions: HashMap<NavigationPath, PendingExpansion>,
    /// In-flight collection page load receivers keyed by
    /// `(collection_id, chunk_offset)`.
    pub(crate) pending_pages: HashMap<(u64, usize), PendingPage>,
    /// In-flight collection page load receivers for pinned snapshots keyed by
    /// `(pinned_item_idx, collection_id, chunk_offset)`.
    pub(crate) pending_pinned_pages: HashMap<(usize, u64, usize), PendingPage>,
    /// Spawns background expansion/page jobs (pool in prod, manual in tests).
    pub(crate) spawner: Arc<dyn TaskSpawner>,
}

impl AsyncOps {
    /// Creates an empty `AsyncOps` bound to `spawner`.
    ///
    /// # Parameters
    /// * `spawner: Arc<dyn TaskSpawner>` — background-job spawner.
    pub(crate) fn new(spawner: Arc<dyn TaskSpawner>) -> Self {
        Self {
            pending_expansions: HashMap::new(),
            pending_pages: HashMap::new(),
            pending_pinned_pages: HashMap::new(),
            spawner,
        }
    }
}

impl<E: NavigationEngine> App<E> {
    /// Spawns a worker thread to expand `object_id` and registers a receiver.
    ///
    /// If the same path is already pending, this is a no-op. Keyed by path
    /// so the same object can be expanded at different paths concurrently.
    pub(super) fn start_object_expansion(
        &mut self,
        object_id: u64,
        path: NavigationPath,
        priority: JobPriority,
    ) where
        E: Send + Sync + 'static,
    {
        if self.async_ops.pending_expansions.contains_key(&path) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let engine = Arc::clone(&self.engine);
        let handle = self.async_ops.spawner.spawn(
            Box::new(move || {
                let _ = tx.send(engine.expand_object(object_id));
            }),
            priority,
        );
        self.async_ops.pending_expansions.insert(
            path.clone(),
            PendingExpansion {
                rx,
                object_id,
                path,
                started: Instant::now(),
                loading_shown: false,
                handle,
            },
        );
    }

    /// Spawns a worker to load a collection page.
    ///
    /// If the `(collection_id, offset)` key is already
    /// pending, this is a no-op. The loading indicator is
    /// deferred until [`EXPANSION_LOADING_THRESHOLD`] elapses.
    pub(super) fn start_collection_page_load(
        &mut self,
        collection_id: u64,
        offset: usize,
        limit: usize,
        parent_path: Option<NavigationPath>,
        priority: JobPriority,
    ) where
        E: Send + Sync + 'static,
    {
        let key = (collection_id, offset);
        if self.async_ops.pending_pages.contains_key(&key) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let engine = Arc::clone(&self.engine);
        let handle = self.async_ops.spawner.spawn(
            Box::new(move || {
                let _ = tx.send(engine.get_page(collection_id, offset, limit));
            }),
            priority,
        );
        self.async_ops.pending_pages.insert(
            key,
            PendingPage {
                rx,
                started: Instant::now(),
                loading_shown: false,
                parent_path,
                handle,
                priority,
            },
        );
    }

    /// Begins an async expansion of collection `cid` (`entry_count` entries)
    /// rooted at `parent_path`: seeds the chunk map, marks the parent node
    /// `Expanded`, enqueues page 0 (carrying `parent_path`), and spawns the
    /// entry walker. Single source of truth for the three interactive/batch
    /// collection-expand sites.
    pub(super) fn start_collection(
        &mut self,
        cid: u64,
        entry_count: u64,
        parent_path: NavigationPath,
        priority: JobPriority,
    ) where
        E: Send + Sync + 'static,
    {
        let limit = (entry_count as usize).min(100);
        let chunks = CollectionChunks {
            total_count: entry_count,
            eager_page: None,
            chunk_pages: compute_chunk_ranges(entry_count)
                .into_iter()
                .map(|(o, _)| (o, ChunkState::Collapsed))
                .collect(),
        };
        if let Some(s) = &mut self.stack_state {
            s.expansion.insert_collection_chunk(cid, chunks);
            s.expansion
                .expansion_phases
                .insert(parent_path.clone(), ExpansionPhase::Expanded);
        }
        self.start_collection_page_load(cid, 0, limit, Some(parent_path), priority);
        self.engine.spawn_walker(cid);
    }

    /// Returns `true` if any pending operation has crossed the
    /// loading threshold (`loading_shown == true`).
    ///
    /// Scans all three pending HashMaps. With at most ~100 concurrent
    /// operations the O(n) scan is < 0.01ms. If Epic 11.3 introduces
    /// concurrency beyond ~1000 entries, replace with an `AtomicUsize`
    /// counter incremented when `loading_shown` is first set and
    /// decremented when the pending entry is removed.
    pub(super) fn has_loading_shown_pending(&self) -> bool {
        self.async_ops
            .pending_expansions
            .values()
            .any(|pe| pe.loading_shown)
            || self
                .async_ops
                .pending_pages
                .values()
                .any(|pp| pp.loading_shown)
            || self
                .async_ops
                .pending_pinned_pages
                .values()
                .any(|pp| pp.loading_shown)
    }
}
