//! Go-to-pin navigation: the async, cache-only path walk.
//!
//! [`App::navigate_to_path`] resolves a pinned [`NavigationPath`] one segment
//! at a time using cached state only. On a cache miss it spawns the async work
//! (object expansion or collection page load) and suspends the walk in
//! [`PendingNavigation`]; `poll_expansions` / `poll_pages` (in `async_ops`)
//! resume it through [`App::resume_pending_navigation`] once the awaited
//! resource lands.

use hprof_engine::{FieldValue, NavigationEngine, VariableValue};

use super::App;
use super::spawner::JobPriority;
use crate::views::stack_view::{
    ChunkState, CollectionChunks, CollectionId, EntryIdx, ExpansionPhase, FieldIdx, FrameId,
    NavigationPath, NavigationPathBuilder, PathSegment, RenderCursor, StaticFieldIdx, ThreadId,
    VarIdx, compute_chunk_ranges,
};

/// Outcome of a [`App::navigate_to_path`] walk.
#[derive(Debug)]
#[allow(dead_code)]
pub(super) enum WalkOutcome {
    /// All segments resolved; cursor placed at the given path.
    Success(NavigationPath),
    /// Walk deferred on an async operation; cursor on last resolved step.
    PartialAt(NavigationPath),
}

/// Resource being awaited by an in-progress go-to-pin walk.
#[derive(Debug, PartialEq)]
pub(super) enum AwaitedResource {
    /// Waiting for async object expansion of the given `object_id`.
    ObjectExpansion(u64),
    /// Waiting for async collection page load for the given `collection_id`.
    CollectionPage(u64),
    /// In-frame step cap reached — resume on the next event-loop tick.
    Continue,
}

/// State for an in-progress go-to-pin navigation.
pub(super) struct PendingNavigation {
    /// Unresolved tail of the walk (including the step that triggered defer).
    pub(super) remaining_path: Vec<PathSegment>,
    /// Full original path, kept for stale-context restart (AC9).
    pub(super) original_path: NavigationPath,
    /// Thread serial that owns the walk (authoritative over selection state).
    pub(super) thread_id: u32,
    /// What we are waiting for before the walk can continue.
    pub(super) awaited: AwaitedResource,
    /// Object IDs already expanded in the materialised prefix.
    ///
    /// Checked on resume: if any is no longer `Expanded`, the context is
    /// stale and the walk restarts from `original_path`.
    pub(super) prereq_expanded: Vec<NavigationPath>,
}

/// What a per-segment stepper tells the [`App::navigate_walk`] loop to do next.
enum StepOutcome {
    /// Segment resolved and pushed onto `materialised`; keep looping with this
    /// object id as the walk context (`None` resets it, as a frame does).
    Advanced { current_object_id: Option<u64> },
    /// Segment not resolvable from the current state; stop the walk and
    /// finalise on the materialised prefix.
    Break,
    /// Walk suspended on an async resource. The stepper has already set
    /// `pending_navigation`; the loop returns this outcome unchanged.
    Deferred(WalkOutcome),
}

/// The walk state a stepper needs to suspend itself into a
/// [`PendingNavigation`], grouped into one borrow so the stepper signatures
/// stay within clippy's argument-count budget.
struct DeferCtx<'a> {
    /// Raw thread serial that owns the walk.
    thread_id: u32,
    /// Full original path, kept for stale-context restart (AC9).
    original_path: &'a NavigationPath,
    /// Unresolved tail of the walk, starting at the segment being stepped.
    remaining_from_i: &'a [PathSegment],
    /// Prefix paths proven `Expanded` so far; taken on defer.
    prereq: &'a mut Vec<NavigationPath>,
}

impl<E: NavigationEngine> App<E> {
    #[allow(dead_code)]
    fn expand_object_sync(&mut self, object_id: u64, path: &NavigationPath) -> bool {
        let Some(fields) = self.engine.expand_object(object_id) else {
            return false;
        };
        let static_fields = self
            .engine
            .class_of_object(object_id)
            .map(|cid| self.engine.get_static_fields(cid))
            .unwrap_or_default();
        let Some(stack_state) = &mut self.stack_state else {
            return false;
        };
        stack_state.set_expansion_done_at_path(path, object_id, fields);
        stack_state.set_static_fields(object_id, static_fields);
        true
    }

    fn root_object_id_for_var(&self, frame_id: u64, var_idx: usize) -> Option<u64> {
        self.stack_state.as_ref().and_then(|stack_state| {
            stack_state
                .vars()
                .get(&frame_id)
                .and_then(|vars| vars.get(var_idx))
                .and_then(|var| {
                    if let VariableValue::ObjectRef { id, .. } = var.value {
                        Some(id)
                    } else {
                        None
                    }
                })
        })
    }

    fn child_object_id_at(&self, object_id: u64, field_idx: usize) -> Option<u64> {
        self.stack_state.as_ref().and_then(|stack_state| {
            stack_state
                .object_fields()
                .get(&object_id)
                .and_then(|fields| fields.get(field_idx))
                .and_then(|field| {
                    if let FieldValue::ObjectRef { id, .. } = field.value {
                        Some(id)
                    } else {
                        None
                    }
                })
        })
    }

    #[allow(dead_code)]
    fn ensure_collection_entry_loaded(&mut self, collection_id: u64, entry_index: usize) -> bool {
        let mut needs_init = false;
        let mut total_count = 0u64;

        if let Some(stack_state) = &self.stack_state {
            if let Some(cc) = stack_state.expansion.collection_chunks.get(&collection_id) {
                total_count = cc.total_count;
                if cc.find_entry(entry_index).is_some() {
                    return true;
                }
            } else {
                needs_init = true;
            }
        } else {
            return false;
        }

        if needs_init {
            let Some(first_page) = self.engine.get_page(collection_id, 0, 100) else {
                return false;
            };
            total_count = first_page.total_count;
            let chunks = CollectionChunks {
                total_count,
                eager_page: Some(first_page),
                chunk_pages: compute_chunk_ranges(total_count)
                    .into_iter()
                    .map(|(o, _)| (o, ChunkState::Collapsed))
                    .collect(),
            };
            if let Some(stack_state) = &mut self.stack_state {
                stack_state
                    .expansion
                    .collection_chunks
                    .insert(collection_id, chunks);
            }
        }

        if let Some(stack_state) = &self.stack_state
            && let Some(cc) = stack_state.expansion.collection_chunks.get(&collection_id)
        {
            if cc.find_entry(entry_index).is_some() {
                return true;
            }
            total_count = cc.total_count;
        }

        let (offset, limit) = if entry_index < 100 {
            (0usize, (total_count as usize).min(100))
        } else if let Some((offset, limit)) = compute_chunk_ranges(total_count)
            .into_iter()
            .find(|(offset, limit)| entry_index >= *offset && entry_index < *offset + *limit)
        {
            (offset, limit)
        } else {
            return false;
        };

        let Some(page) = self.engine.get_page(collection_id, offset, limit) else {
            return false;
        };
        if let Some(stack_state) = &mut self.stack_state
            && let Some(cc) = stack_state
                .expansion
                .collection_chunks
                .get_mut(&collection_id)
        {
            if offset == 0 {
                cc.eager_page = Some(page);
            } else {
                cc.chunk_pages.insert(offset, ChunkState::Loaded(page));
            }
            return cc.find_entry(entry_index).is_some();
        }
        false
    }

    fn collection_entry_object_id(&self, collection_id: u64, entry_index: usize) -> Option<u64> {
        self.stack_state.as_ref().and_then(|stack_state| {
            let cc = stack_state
                .expansion
                .collection_chunks
                .get(&collection_id)?;
            let entry = cc.find_entry(entry_index)?;
            if let FieldValue::ObjectRef { id, .. } = entry.value {
                Some(id)
            } else {
                None
            }
        })
    }

    /// Navigates to `path` within the thread identified by `thread_id`.
    ///
    /// Each segment is resolved using cached state only — no blocking engine
    /// calls. When a cache miss occurs the async work is spawned and the walk
    /// is suspended via [`PendingNavigation`]. Resumed by [`poll_expansions`]
    /// or [`poll_pages`] when the awaited resource is ready.
    pub(super) fn navigate_to_path(
        &mut self,
        thread_id: ThreadId,
        path: &NavigationPath,
    ) -> WalkOutcome
    where
        E: Send + Sync + 'static,
    {
        let segs = path.segments().to_vec();
        self.navigate_walk(thread_id.0, path.clone(), vec![], &segs, 0)
    }

    /// Internal incremental walker.
    ///
    /// - `thread_id`: raw thread serial (authoritative even after thread switch)
    /// - `original_path`: full path, kept for stale-context restart
    /// - `materialised`: segments already resolved (prefix)
    /// - `remaining`: segments still to process (may overlap with end of orig)
    /// - `in_frame_steps`: cached steps taken so far (cap = 10)
    ///
    /// Each segment is resolved by its stepper, which reports back through
    /// [`StepOutcome`]: advance, stop, or suspend on an async resource.
    fn navigate_walk(
        &mut self,
        thread_id: u32,
        original_path: NavigationPath,
        materialised: Vec<PathSegment>,
        remaining: &[PathSegment],
        in_frame_steps: usize,
    ) -> WalkOutcome
    where
        E: Send + Sync + 'static,
    {
        let target_serial = self
            .engine
            .list_threads()
            .into_iter()
            .find(|t| t.thread_serial == thread_id)
            .map(|t| t.thread_serial);
        let Some(serial) = target_serial else {
            return WalkOutcome::PartialAt(NavigationPathBuilder::frame_only(FrameId(0)));
        };
        let current_serial = self.thread_list.selected_serial();
        if current_serial != Some(serial) || self.stack_state.is_none() {
            self.open_stack_for_selected_thread(serial);
        }

        if remaining.is_empty() {
            self.position_cursor_and_scroll(&materialised);
            self.pending_navigation = None;
            return WalkOutcome::Success(NavigationPath::from_segments(materialised));
        }

        // Reconstruct current_object_id from already-resolved prefix.
        let mut current_object_id = self.object_id_at_path_end(&materialised);

        let mut materialised = materialised;
        let mut step_count = in_frame_steps;
        let mut prereq_expanded: Vec<NavigationPath> = Vec::new();

        for (i, seg) in remaining.iter().enumerate() {
            if step_count >= 10 {
                let new_remaining = remaining[i..].to_vec();
                let partial = NavigationPath::from_segments(materialised.clone());
                self.pending_navigation = Some(PendingNavigation {
                    remaining_path: new_remaining,
                    original_path,
                    thread_id,
                    awaited: AwaitedResource::Continue,
                    prereq_expanded,
                });
                return WalkOutcome::PartialAt(partial);
            }

            let ctx = DeferCtx {
                thread_id,
                original_path: &original_path,
                remaining_from_i: &remaining[i..],
                prereq: &mut prereq_expanded,
            };
            match self.step_segment(seg, current_object_id, &mut materialised, ctx) {
                StepOutcome::Advanced {
                    current_object_id: oid,
                } => {
                    current_object_id = oid;
                    step_count += 1;
                }
                StepOutcome::Break => break,
                StepOutcome::Deferred(outcome) => return outcome,
            }
        }

        let final_path = NavigationPath::from_segments(materialised.clone());
        self.position_cursor_and_scroll(&materialised);
        self.pending_navigation = None;
        WalkOutcome::Success(final_path)
    }

    /// Dispatches one path segment to its stepper.
    fn step_segment(
        &mut self,
        seg: &PathSegment,
        current_oid: Option<u64>,
        materialised: &mut Vec<PathSegment>,
        ctx: DeferCtx<'_>,
    ) -> StepOutcome
    where
        E: Send + Sync + 'static,
    {
        match *seg {
            PathSegment::Frame(fid) => self.step_frame(fid, materialised),
            PathSegment::Var(vi) => self.step_var(vi, materialised),
            PathSegment::Field(fi) => self.step_field(fi, current_oid, materialised, ctx),
            PathSegment::StaticField(si) => self.step_static(si, current_oid, materialised, ctx),
            PathSegment::CollectionEntry(cid, ei) => {
                self.step_collection_entry(cid, ei, materialised, ctx)
            }
        }
    }

    /// Steps onto a frame: expands it if collapsed, then places the cursor.
    ///
    /// Breaks the walk when the frame is absent from the current stack.
    /// Resets the object context (`current_object_id = None`), as a frame is
    /// the root of a path.
    fn step_frame(&mut self, fid: FrameId, materialised: &mut Vec<PathSegment>) -> StepOutcome {
        let frame_exists = self
            .stack_state
            .as_ref()
            .is_some_and(|s| s.frames().iter().any(|f| f.frame_id == fid.0));
        if !frame_exists {
            return StepOutcome::Break;
        }
        if self
            .stack_state
            .as_ref()
            .is_some_and(|s| !s.is_expanded(fid.0))
        {
            let vars = self.engine.get_local_variables(fid.0);
            if let Some(s) = &mut self.stack_state {
                s.toggle_expand(fid.0, vars);
            }
        }
        materialised.push(PathSegment::Frame(fid));
        self.position_cursor_and_scroll(materialised);
        StepOutcome::Advanced {
            current_object_id: None,
        }
    }

    /// Steps onto a local variable of the frame at the head of `materialised`.
    ///
    /// Breaks the walk when `materialised` does not start with a frame. The
    /// variable's object id (if it holds a reference) becomes the new context.
    fn step_var(&mut self, vi: VarIdx, materialised: &mut Vec<PathSegment>) -> StepOutcome {
        let frame_id = match materialised.first() {
            Some(PathSegment::Frame(fid)) => fid.0,
            _ => return StepOutcome::Break,
        };
        let oid = self.root_object_id_for_var(frame_id, vi.0);
        materialised.push(PathSegment::Var(vi));
        self.position_cursor_and_scroll(materialised);
        StepOutcome::Advanced {
            current_object_id: oid,
        }
    }

    /// Steps onto an instance field of the current object.
    ///
    /// Defers (spawning the expansion) when the owning object is not yet
    /// `Expanded`; breaks when there is no current object.
    fn step_field(
        &mut self,
        fi: FieldIdx,
        current_oid: Option<u64>,
        materialised: &mut Vec<PathSegment>,
        ctx: DeferCtx<'_>,
    ) -> StepOutcome
    where
        E: Send + Sync + 'static,
    {
        let Some(oid) = current_oid else {
            return StepOutcome::Break;
        };
        let mat_path = NavigationPath::from_segments(materialised.clone());
        let expanded = self
            .stack_state
            .as_ref()
            .is_some_and(|s| s.expansion_state_for_path(&mat_path) == ExpansionPhase::Expanded);
        if !expanded {
            let exp_path = NavigationPath::from_segments(materialised.clone());
            self.start_object_expansion(oid, exp_path, JobPriority::Interactive);
            let new_remaining = ctx.remaining_from_i.to_vec();
            let partial = NavigationPath::from_segments(materialised.clone());
            self.pending_navigation = Some(PendingNavigation {
                remaining_path: new_remaining,
                original_path: ctx.original_path.clone(),
                thread_id: ctx.thread_id,
                awaited: AwaitedResource::ObjectExpansion(oid),
                prereq_expanded: std::mem::take(ctx.prereq),
            });
            self.position_cursor_and_scroll(materialised);
            return StepOutcome::Deferred(WalkOutcome::PartialAt(partial));
        }
        ctx.prereq.push(mat_path);
        materialised.push(PathSegment::Field(fi));
        let current_object_id = self.child_object_id_at(oid, fi.0);
        self.position_cursor_and_scroll(materialised);
        StepOutcome::Advanced { current_object_id }
    }

    /// Steps onto a static field of the current object's class.
    ///
    /// Shares the defer-on-unexpanded shape with [`App::step_field`] but reads
    /// different state: it additionally requires the object's static fields to
    /// be present, and resolves the next object id from them.
    fn step_static(
        &mut self,
        si: StaticFieldIdx,
        current_oid: Option<u64>,
        materialised: &mut Vec<PathSegment>,
        ctx: DeferCtx<'_>,
    ) -> StepOutcome
    where
        E: Send + Sync + 'static,
    {
        let Some(oid) = current_oid else {
            return StepOutcome::Break;
        };
        let mat_path = NavigationPath::from_segments(materialised.clone());
        let expanded = self
            .stack_state
            .as_ref()
            .is_some_and(|s| s.expansion_state_for_path(&mat_path) == ExpansionPhase::Expanded);
        if !expanded {
            let exp_path = NavigationPath::from_segments(materialised.clone());
            self.start_object_expansion(oid, exp_path, JobPriority::Interactive);
            let new_remaining = ctx.remaining_from_i.to_vec();
            let partial = NavigationPath::from_segments(materialised.clone());
            self.pending_navigation = Some(PendingNavigation {
                remaining_path: new_remaining,
                original_path: ctx.original_path.clone(),
                thread_id: ctx.thread_id,
                awaited: AwaitedResource::ObjectExpansion(oid),
                prereq_expanded: std::mem::take(ctx.prereq),
            });
            self.position_cursor_and_scroll(materialised);
            return StepOutcome::Deferred(WalkOutcome::PartialAt(partial));
        }
        if !self
            .stack_state
            .as_ref()
            .is_some_and(|s| s.object_static_fields().contains_key(&oid))
        {
            return StepOutcome::Break;
        }
        ctx.prereq.push(mat_path);
        materialised.push(PathSegment::StaticField(si));
        let current_object_id = self.stack_state.as_ref().and_then(|s| {
            let fields = s.object_static_fields().get(&oid)?;
            let field = fields.get(si.0)?;
            if let hprof_engine::FieldValue::ObjectRef { id, .. } = field.value {
                Some(id)
            } else {
                None
            }
        });
        self.position_cursor_and_scroll(materialised);
        StepOutcome::Advanced { current_object_id }
    }

    /// Steps onto a collection entry, marking the collection node `Expanded`.
    ///
    /// Defers (kicking off the page load) when the entry's page is not cached.
    fn step_collection_entry(
        &mut self,
        cid: CollectionId,
        ei: EntryIdx,
        materialised: &mut Vec<PathSegment>,
        ctx: DeferCtx<'_>,
    ) -> StepOutcome
    where
        E: Send + Sync + 'static,
    {
        let collection_path = NavigationPath::from_segments(materialised.clone());
        if let Some(s) = &mut self.stack_state {
            s.expansion
                .expansion_phases
                .insert(collection_path, ExpansionPhase::Expanded);
        }
        let loaded = self.stack_state.as_ref().is_some_and(|s| {
            s.expansion
                .collection_chunks
                .get(&cid.0)
                .is_some_and(|cc| cc.find_entry(ei.0).is_some())
        });
        if !loaded {
            self.ensure_collection_initialized_async(cid.0, ei.0);
            let new_remaining = ctx.remaining_from_i.to_vec();
            let partial = NavigationPath::from_segments(materialised.clone());
            self.pending_navigation = Some(PendingNavigation {
                remaining_path: new_remaining,
                original_path: ctx.original_path.clone(),
                thread_id: ctx.thread_id,
                awaited: AwaitedResource::CollectionPage(cid.0),
                prereq_expanded: std::mem::take(ctx.prereq),
            });
            self.position_cursor_and_scroll(materialised);
            return StepOutcome::Deferred(WalkOutcome::PartialAt(partial));
        }
        materialised.push(PathSegment::CollectionEntry(cid, ei));
        let current_object_id = self.collection_entry_object_id(cid.0, ei.0);
        self.position_cursor_and_scroll(materialised);
        StepOutcome::Advanced { current_object_id }
    }

    /// Resumes a deferred go-to-pin walk after its awaited resource is ready.
    ///
    /// Checks stale context (AC9): if any prerequisite object is no longer
    /// expanded, restarts the full walk from `original_path`.
    pub(super) fn resume_pending_navigation(&mut self, pending: PendingNavigation)
    where
        E: Send + Sync + 'static,
    {
        // Stale context check: prerequisites must still be Expanded (AC9).
        let stale = pending.prereq_expanded.iter().any(|p| {
            self.stack_state
                .as_ref()
                .is_some_and(|s| s.expansion_state_for_path(p) != ExpansionPhase::Expanded)
        });
        if stale {
            self.set_status("Pin context changed, retrying...".to_string());
            let original = pending.original_path.clone();
            let segs = original.segments().to_vec();
            self.navigate_walk(pending.thread_id, original, vec![], &segs, 0);
            return;
        }

        // Invariant: `remaining_path` is always a suffix of
        // `original_path.segments()`. We reconstruct `materialised`
        // as the prefix that has already been resolved.
        let all_segs = pending.original_path.segments().to_vec();
        let remaining_len = pending.remaining_path.len();
        let done_count = all_segs.len().saturating_sub(remaining_len);
        let materialised = all_segs[..done_count].to_vec();
        let remaining = pending.remaining_path.clone();
        self.navigate_walk(
            pending.thread_id,
            pending.original_path,
            materialised,
            &remaining,
            0,
        );
    }

    /// Positions the cursor at the last segment in `materialised` and scrolls.
    ///
    /// Falls back to the first `At(_)` cursor when the exact path is not yet
    /// rendered (e.g. expansion not yet reflected in `flat_items`).
    fn position_cursor_and_scroll(&mut self, materialised: &[PathSegment]) {
        if materialised.is_empty() {
            return;
        }
        let target_path = NavigationPath::from_segments(materialised.to_vec());
        let target = RenderCursor::At(target_path);
        if let Some(s) = &mut self.stack_state {
            let flat = s.flat_items();
            if flat.contains(&target) {
                s.set_cursor(target);
            } else if let Some(fb) = flat.into_iter().find(|c| matches!(c, RenderCursor::At(_))) {
                s.set_cursor(fb);
            }
            s.scroll_to_cursor();
        }
    }

    /// Reconstructs the `current_object_id` by walking the materialised prefix.
    ///
    /// Used on walk resume to re-derive object context without re-expanding.
    fn object_id_at_path_end(&self, materialised: &[PathSegment]) -> Option<u64> {
        let mut current: Option<u64> = None;
        let frame_id = match materialised.first() {
            Some(PathSegment::Frame(fid)) => fid.0,
            _ => return None,
        };
        for seg in materialised {
            match seg {
                PathSegment::Frame(_) => {
                    current = None;
                }
                PathSegment::Var(vi) => {
                    current = self.root_object_id_for_var(frame_id, vi.0);
                }
                PathSegment::Field(fi) => {
                    current = current.and_then(|oid| self.child_object_id_at(oid, fi.0));
                }
                PathSegment::StaticField(si) => {
                    current = current.and_then(|oid| {
                        self.stack_state.as_ref().and_then(|s| {
                            let fields = s.object_static_fields().get(&oid)?;
                            let field = fields.get(si.0)?;
                            if let hprof_engine::FieldValue::ObjectRef { id, .. } = field.value {
                                Some(id)
                            } else {
                                None
                            }
                        })
                    });
                }
                PathSegment::CollectionEntry(cid, ei) => {
                    current = self.collection_entry_object_id(cid.0, ei.0);
                }
            }
        }
        current
    }

    /// Initialises async loading for a collection entry when cache misses.
    ///
    /// Creates a deferred `CollectionChunks` entry (total_count=0 placeholder)
    /// and spawns the appropriate page load. `total_count` is updated when the
    /// page arrives in `poll_pages`.
    fn ensure_collection_initialized_async(&mut self, collection_id: u64, entry_index: usize)
    where
        E: Send + Sync + 'static,
    {
        let has_chunks = self
            .stack_state
            .as_ref()
            .is_some_and(|s| s.expansion.collection_chunks.contains_key(&collection_id));

        if !has_chunks {
            let chunks = CollectionChunks {
                total_count: 0,
                eager_page: None,
                chunk_pages: std::collections::HashMap::new(),
            };
            if let Some(s) = &mut self.stack_state {
                s.expansion.insert_collection_chunk(collection_id, chunks);
            }
            self.start_collection_page_load(collection_id, 0, 100, None, JobPriority::Interactive);
            self.engine.spawn_walker(collection_id);
            return;
        }

        // Collection exists but the specific entry isn't loaded yet.
        let chunk_info = self.stack_state.as_ref().and_then(|s| {
            let cc = s.expansion.collection_chunks.get(&collection_id)?;
            let total = cc.total_count;
            if total == 0 {
                return None;
            }
            if entry_index < 100 && cc.eager_page.is_none() {
                return Some((0usize, (total as usize).min(100)));
            }
            compute_chunk_ranges(total)
                .into_iter()
                .find(|(offset, limit)| entry_index >= *offset && entry_index < *offset + *limit)
        });
        if let Some((offset, limit)) = chunk_info {
            self.start_collection_page_load(
                collection_id,
                offset,
                limit,
                None,
                JobPriority::Interactive,
            );
        }
    }
}
