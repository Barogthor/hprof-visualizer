//! In-flight async job bookkeeping: pending expansions, pending page loads,
//! and the background-job spawner.
//!
//! [`AsyncOps`] groups the three in-flight `pending_*` maps with the
//! [`TaskSpawner`] that populates them. `start_object_expansion`,
//! `start_collection_page_load` and `start_collection` are the sole
//! producers; `poll_pages` and `poll_expansions` (both here) are the
//! consumers.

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
use super::PendingNavigation;
use super::pin_navigation::AwaitedResource;
use super::spawner::{JobHandle, JobPriority, TaskSpawner};
use crate::favorites::PinnedSnapshot;
use crate::views::stack_view::{
    ChunkState, CollectionChunks, ExpansionPhase, NavigationPath, StackState, compute_chunk_ranges,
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

/// Result of one drain pass over `pending_pages`, reported back to
/// `poll_pages` since finished entries can't be removed from the map while
/// it is still borrowed by the `iter_mut()` that produced this result.
struct PagesDrain {
    /// Keys to remove from `pending_pages` (loaded, failed, or disconnected).
    done: Vec<(u64, usize)>,
    /// Collection ids whose page failed and need a fallback object-expand
    /// retry, with the retry's parent path and inherited priority.
    fallback: Vec<(u64, Option<NavigationPath>, JobPriority)>,
    /// Collection id whose page arrival should resume a pending go-to-pin
    /// navigation, if any.
    nav_resume_cid: Option<u64>,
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

    /// Polls in-flight collection page receivers.
    ///
    /// Delegates the drain to [`Self::drain_pending_pages`] (regular pages)
    /// and [`Self::drain_pinned_pages`] (pinned-snapshot pages). Handles
    /// fallback object expansions internally (no return value). Resumes any
    /// pending navigation whose awaited `CollectionPage` just loaded.
    pub(super) fn poll_pages(&mut self)
    where
        E: Send + Sync + 'static,
    {
        let PagesDrain {
            done,
            fallback,
            nav_resume_cid,
        } = self.drain_pending_pages();
        for key in done {
            self.async_ops.pending_pages.remove(&key);
        }

        // Resume pending navigation if the awaited collection page just loaded (1.6).
        if let Some(cid) = nav_resume_cid {
            let still_pending = self
                .pending_navigation
                .as_ref()
                .is_some_and(|p| p.awaited == AwaitedResource::CollectionPage(cid));
            if still_pending {
                let pending = self.pending_navigation.take().unwrap();
                self.resume_pending_navigation(pending);
            }
        }

        for (cid, parent_path, priority) in fallback {
            // Fallback: collection page failed, try a regular object expand
            // keyed on the collection's OWN path (captured at request time),
            // never the live cursor — the user may have moved it during the load.
            // Inherits the failed page's own priority so a batch-originated
            // retry does not jump ahead of its own batch (R5).
            if let Some(path) = parent_path {
                self.start_object_expansion(cid, path, priority);
            }
        }

        self.drain_pinned_pages();
    }

    /// Polls all in-flight expansion receivers and updates `StackState`.
    ///
    /// Completed or failed expansions are removed from `pending_expansions`.
    /// The loading spinner is shown only after [`EXPANSION_LOADING_THRESHOLD`]
    /// has elapsed. Resumes any pending navigation whose awaited object just
    /// expanded (AC1, task 1.7).
    pub(super) fn poll_expansions(&mut self)
    where
        E: Send + Sync + 'static,
    {
        let (done, nav_resume_oid) = self.drain_pending_expansions();
        for path in &done {
            self.async_ops.pending_expansions.remove(path);
        }

        // Resume navigation after expansion completed (1.7).
        if let Some(oid) = nav_resume_oid {
            let still_pending = self
                .pending_navigation
                .as_ref()
                .is_some_and(|p| p.awaited == AwaitedResource::ObjectExpansion(oid));
            if still_pending {
                let pending = self.pending_navigation.take().unwrap();
                self.resume_pending_navigation(pending);
            }
        }
    }

    /// Polls every `pending_expansions` receiver once and reports the outcome.
    ///
    /// Returns the paths whose expansion finished (loaded, failed, or
    /// disconnected) so the caller can remove them from `pending_expansions`
    /// once this returns — they can't be removed here while the map is still
    /// borrowed by the `iter_mut()` below — paired with the object id (if
    /// any) whose completed expansion should resume a pending navigation.
    fn drain_pending_expansions(&mut self) -> (Vec<NavigationPath>, Option<u64>) {
        let mut done: Vec<NavigationPath> = Vec::new();
        let mut nav_resume_oid: Option<u64> = None;
        for (path, pe) in self.async_ops.pending_expansions.iter_mut() {
            let object_id = pe.object_id;
            match pe.rx.try_recv() {
                Ok(Some(fields)) => {
                    if let Some(oid) = apply_pending_expansion(
                        self.engine.as_ref(),
                        &mut self.stack_state,
                        &self.pending_navigation,
                        path,
                        object_id,
                        fields,
                    ) {
                        nav_resume_oid = Some(oid);
                    }
                    done.push(path.clone());
                }
                Ok(None) => {
                    dbg_log!("expand_object(0x{:X}) → None", object_id);
                    if let Some(s) = &mut self.stack_state {
                        s.set_expansion_failed(path, object_id, "Failed to resolve object".into());
                    }
                    if self
                        .pending_navigation
                        .as_ref()
                        .is_some_and(|p| p.awaited == AwaitedResource::ObjectExpansion(object_id))
                    {
                        self.pending_navigation = None;
                        self.ui_status =
                            Some("Failed to navigate — object not resolvable".to_string());
                        self.ui_status_since = Some(Instant::now());
                    }
                    self.warnings
                        .add(format!("Object 0x{object_id:X} could not be resolved"));
                    done.push(path.clone());
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !pe.loading_shown && pe.started.elapsed() >= EXPANSION_LOADING_THRESHOLD {
                        if let Some(s) = &mut self.stack_state {
                            s.set_expansion_loading(path);
                        }
                        pe.loading_shown = true;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(s) = &mut self.stack_state {
                        s.set_expansion_failed(
                            path,
                            object_id,
                            "Worker thread disconnected".into(),
                        );
                    }
                    self.warnings
                        .add(format!("Worker disconnected for object 0x{object_id:X}"));
                    done.push(path.clone());
                }
            }
        }
        (done, nav_resume_oid)
    }

    /// Polls every `pending_pages` receiver once and reports the outcome.
    ///
    /// Does not mutate `pending_pages` itself — entries can't be removed
    /// while still borrowed by the `iter_mut()` below, so finished keys are
    /// reported via [`PagesDrain::done`] for the caller to remove after this
    /// returns. The `Ok(Some(page))` arm is factored into
    /// [`apply_pending_page`] (a free function, not a method) so it can run
    /// while `pp` is still borrowed from `pending_pages.iter_mut()` — a
    /// method call would need a fresh `&mut self` and conflict with that
    /// borrow.
    fn drain_pending_pages(&mut self) -> PagesDrain {
        let mut done = Vec::new();
        let mut fallback: Vec<(u64, Option<NavigationPath>, JobPriority)> = Vec::new();
        let mut nav_resume_cid: Option<u64> = None;
        for (&(cid, offset), pp) in self.async_ops.pending_pages.iter_mut() {
            match pp.rx.try_recv() {
                Ok(Some(page)) => {
                    if let Some(cid) = apply_pending_page(
                        &mut self.stack_state,
                        &self.pending_navigation,
                        cid,
                        offset,
                        &pp.parent_path,
                        page,
                    ) {
                        nav_resume_cid = Some(cid);
                    }
                    done.push((cid, offset));
                }
                Ok(None) => {
                    dbg_log!("poll_pages: 0x{:X}+{} → None (fallback)", cid, offset);
                    if let Some(s) = &mut self.stack_state {
                        s.expansion.remove_collection_chunk(cid);
                        if offset == 0 {
                            s.collapse_object_by_id(cid);
                        }
                    }
                    // Async failure: clear pending nav with failure message (AC8).
                    if self
                        .pending_navigation
                        .as_ref()
                        .is_some_and(|p| p.awaited == AwaitedResource::CollectionPage(cid))
                    {
                        self.pending_navigation = None;
                        self.ui_status =
                            Some("Failed to navigate — object not resolvable".to_string());
                        self.ui_status_since = Some(Instant::now());
                    }
                    fallback.push((cid, pp.parent_path.clone(), pp.priority));
                    done.push((cid, offset));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !pp.loading_shown && pp.started.elapsed() >= EXPANSION_LOADING_THRESHOLD {
                        if offset == 0 {
                            // Mark the collection node as Loading so it
                            // renders with the loading indicator color.
                            if let Some(ref path) = pp.parent_path
                                && let Some(s) = &mut self.stack_state
                            {
                                s.set_expansion_loading(path);
                            }
                        } else if let Some(s) = &mut self.stack_state
                            && let Some(cc) = s.expansion.collection_chunks.get_mut(&cid)
                        {
                            cc.chunk_pages.insert(offset, ChunkState::Loading);
                        }
                        pp.loading_shown = true;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    if let Some(s) = &mut self.stack_state {
                        s.expansion.remove_collection_chunk(cid);
                        if offset == 0 {
                            s.collapse_object_by_id(cid);
                        }
                    }
                    done.push((cid, offset));
                }
            }
        }
        PagesDrain {
            done,
            fallback,
            nav_resume_cid,
        }
    }

    /// Polls every in-flight pinned-snapshot page receiver once, applying
    /// loaded/loading state directly to `self.pinned` and recomputing pin
    /// metadata if any snapshot's chunk map changed.
    ///
    /// NOTE (R8b): this whole pinned branch is currently unreachable in
    /// production — `pending_pinned_pages` is never inserted into (verified
    /// in the L2 review), so no test exercises this recompute today. Wired
    /// anyway: it is correct and future-proofs TUI-21/L6.
    fn drain_pinned_pages(&mut self) {
        let mut pinned_done = Vec::new();
        let mut pinned_dirty = false;
        for (&(item_idx, collection_id, chunk_offset), pp) in
            self.async_ops.pending_pinned_pages.iter_mut()
        {
            match pp.rx.try_recv() {
                Ok(Some(page)) => {
                    if let Some(item) = self.pinned.get_mut(item_idx) {
                        match &mut item.snapshot {
                            PinnedSnapshot::Frame {
                                collection_chunks, ..
                            }
                            | PinnedSnapshot::Subtree {
                                collection_chunks, ..
                            } => {
                                if let Some(cc) = collection_chunks.get_mut(&collection_id)
                                    && cc.chunk_pages.len() < SNAPSHOT_CHUNK_PAGE_LIMIT
                                {
                                    cc.chunk_pages
                                        .insert(chunk_offset, ChunkState::Loaded(page));
                                    pinned_dirty = true;
                                }
                            }
                            _ => {}
                        }
                    }
                    pinned_done.push((item_idx, collection_id, chunk_offset));
                }
                Ok(None) => {
                    pinned_done.push((item_idx, collection_id, chunk_offset));
                }
                Err(mpsc::TryRecvError::Empty) => {
                    if !pp.loading_shown && pp.started.elapsed() >= EXPANSION_LOADING_THRESHOLD {
                        if let Some(item) = self.pinned.get_mut(item_idx) {
                            match &mut item.snapshot {
                                PinnedSnapshot::Frame {
                                    collection_chunks, ..
                                }
                                | PinnedSnapshot::Subtree {
                                    collection_chunks, ..
                                } => {
                                    if let Some(cc) = collection_chunks.get_mut(&collection_id) {
                                        cc.chunk_pages.insert(chunk_offset, ChunkState::Loading);
                                        pinned_dirty = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                        pp.loading_shown = true;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.warnings.add(format!(
                        "pinned page load failed for collection 0x{:X}",
                        collection_id
                    ));
                    pinned_done.push((item_idx, collection_id, chunk_offset));
                }
            }
        }
        for key in pinned_done {
            self.async_ops.pending_pinned_pages.remove(&key);
        }
        if pinned_dirty {
            self.recompute_pin_metadata();
        }
    }
}

/// Applies a successfully-loaded collection page to `stack_state`: restores
/// the parent node to `Expanded` (if it was set to `Loading` during the
/// threshold wait), then seeds the eager page or fills the addressed chunk.
///
/// Returns `Some(collection_id)` if a pending go-to-pin navigation is
/// waiting on this exact collection page, so the caller can resume it.
///
/// A free function rather than an `App` method: [`App::drain_pending_pages`]
/// calls this while `pp` is still borrowed from
/// `self.async_ops.pending_pages.iter_mut()`, so it takes the two fields it
/// needs (`stack_state`, `pending_navigation`) directly instead of `&mut
/// self` — a method call would require re-borrowing all of `self` and
/// conflict with the still-live `pp` borrow.
fn apply_pending_page(
    stack_state: &mut Option<StackState>,
    pending_navigation: &Option<PendingNavigation>,
    collection_id: u64,
    offset: usize,
    parent_path: &Option<NavigationPath>,
    page: CollectionPage,
) -> Option<u64> {
    dbg_log!(
        "poll_pages: 0x{:X}+{} → {} entries",
        collection_id,
        offset,
        page.entries.len()
    );
    // Restore parent node to Expanded if it was
    // set to Loading during the threshold wait.
    if offset == 0
        && let Some(path) = parent_path
        && let Some(s) = stack_state
    {
        s.expansion
            .expansion_phases
            .insert(path.clone(), ExpansionPhase::Expanded);
    }
    if let Some(s) = stack_state
        && let Some(cc) = s.expansion.collection_chunks.get_mut(&collection_id)
    {
        if offset == 0 {
            if cc.total_count == 0 {
                cc.total_count = page.total_count;
                cc.chunk_pages = compute_chunk_ranges(page.total_count)
                    .into_iter()
                    .map(|(o, _)| (o, ChunkState::Collapsed))
                    .collect();
            }
            cc.eager_page = Some(page);
            s.collapse_object_by_id(collection_id);
        } else {
            cc.chunk_pages.insert(offset, ChunkState::Loaded(page));
        }
    }
    // Check if pending nav is waiting for this collection.
    let is_nav_cid = pending_navigation
        .as_ref()
        .is_some_and(|p| p.awaited == AwaitedResource::CollectionPage(collection_id));
    is_nav_cid.then_some(collection_id)
}

/// Applies a successfully-loaded object expansion to `stack_state`: writes
/// the resolved fields and the owning class's static fields at `path`.
///
/// Returns `Some(object_id)` if a pending go-to-object navigation is
/// waiting on this exact object, so the caller can resume it.
///
/// A free function rather than an `App` method: [`App::drain_pending_expansions`]
/// calls this while `pe`/`path` are still borrowed from
/// `self.async_ops.pending_expansions.iter_mut()`, so it takes the fields it
/// needs (`engine`, `stack_state`, `pending_navigation`) directly instead of
/// `&mut self` — a method call would require re-borrowing all of `self` and
/// conflict with the still-live borrow.
fn apply_pending_expansion<E: NavigationEngine>(
    engine: &E,
    stack_state: &mut Option<StackState>,
    pending_navigation: &Option<PendingNavigation>,
    path: &NavigationPath,
    object_id: u64,
    fields: Vec<FieldInfo>,
) -> Option<u64> {
    let class_id = engine.class_of_object(object_id);
    let static_fields = class_id
        .map(|cid| engine.get_static_fields(cid))
        .unwrap_or_default();
    #[cfg(feature = "dev-profiling")]
    match class_id {
        Some(cid) => dbg_log!(
            "poll_expansions(0x{:X}): class=0x{:X} fields={} statics={}",
            object_id,
            cid,
            fields.len(),
            static_fields.len()
        ),
        None => dbg_log!(
            "poll_expansions(0x{:X}): class=<none> fields={}",
            object_id,
            fields.len()
        ),
    }
    if let Some(s) = stack_state {
        s.set_expansion_done_at_path(path, object_id, fields);
        s.set_static_fields(object_id, static_fields);
    }
    let is_nav_oid = pending_navigation
        .as_ref()
        .is_some_and(|p| p.awaited == AwaitedResource::ObjectExpansion(object_id));
    is_nav_oid.then_some(object_id)
}
