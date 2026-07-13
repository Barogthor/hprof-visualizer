//! Stack-panel-focus input handling: cursor navigation, camera controls,
//! and the classify → command_for → execute expand/collapse pipeline.
//!
//! [`App::handle_stack_frames_input`] is the focus-scoped counterpart of
//! `handle_thread_list_input` (in `input_thread_list`) and
//! `handle_favorites_input` (in `input_favorites`). [`App::execute`] is the sole
//! impure half of the `classify_cursor` → `command_for` → `execute`
//! pipeline defined in `cursor_command`.

use std::collections::HashSet;

use hprof_engine::NavigationEngine;

use super::pin_navigation::{AwaitedResource, PendingNavigation};
use super::spawner::JobPriority;
use super::{App, AppAction, Focus};
use crate::favorites::snapshot_from_cursor;
use crate::input::InputEvent;
use crate::messages;
use crate::views::stack_view::{
    ChunkState, ExpandTarget, NavigationPath, PathSegment, RenderCursor, ThreadId,
};

use super::cursor_command::{Intent, NodeCommand, classify_cursor, command_for};

impl<E: NavigationEngine> App<E> {
    /// Handles an input event while the stack-frames panel holds focus.
    ///
    /// `Escape` and `c` (batch expand) delegate to [`App::on_stack_escape`]
    /// and [`App::on_stack_batch_expand`]; cursor/camera movement delegates
    /// to [`App::on_stack_cursor_move`]; every other arm is short enough to
    /// stay inline.
    pub(super) fn handle_stack_frames_input(&mut self, event: InputEvent) -> AppAction
    where
        E: Send + Sync + 'static,
    {
        match event {
            InputEvent::Escape => return self.on_stack_escape(),
            InputEvent::Up
            | InputEvent::Down
            | InputEvent::PageDown
            | InputEvent::PageUp
            | InputEvent::CameraScrollUp
            | InputEvent::CameraScrollDown
            | InputEvent::CameraPageUp
            | InputEvent::CameraPageDown
            | InputEvent::CameraCenterSelection => self.on_stack_cursor_move(event),
            InputEvent::Right => {
                // Resolve the command while `stack_state` is borrowed, then drop
                // the borrow before `execute` takes `&mut self`.
                let cmd = self
                    .stack_state
                    .as_ref()
                    .and_then(|s| command_for(classify_cursor(s), Intent::Expand));
                if let Some(cmd) = cmd {
                    self.execute(cmd);
                }
            }
            InputEvent::Left => {
                let cmd = self
                    .stack_state
                    .as_ref()
                    .and_then(|s| command_for(classify_cursor(s), Intent::Collapse));
                if let Some(cmd) = cmd {
                    self.execute(cmd);
                }
            }
            InputEvent::Enter => {
                let cmd = self
                    .stack_state
                    .as_ref()
                    .and_then(|s| command_for(classify_cursor(s), Intent::Toggle));
                if let Some(cmd) = cmd {
                    self.execute(cmd);
                }
            }
            // c — progressive expand from cursor position
            InputEvent::BatchExpand => self.on_stack_batch_expand(),
            InputEvent::ToggleFavorite => {
                if let Some(state) = &self.stack_state {
                    let thread_name = self.active_thread_name();
                    let thread_id = ThreadId(self.thread_list.selected_serial().unwrap_or(0));
                    if let Some(item) =
                        snapshot_from_cursor(state.cursor(), state, &thread_name, thread_id)
                    {
                        self.toggle_pin(item);
                    }
                }
            }
            InputEvent::FocusFavorites => {
                if self.favorites_visible() {
                    self.prev_focus = self.focus;
                    self.focus = Focus::Favorites;
                } else if !self.pinned.is_empty() {
                    self.set_status(messages::TERMINAL_TOO_NARROW.to_string());
                }
            }
            InputEvent::Tab => {
                self.cycle_focus();
            }
            InputEvent::ToggleObjectIds => {
                self.show_object_ids = !self.show_object_ids;
            }
            InputEvent::Quit => return AppAction::Quit,
            _ => {}
        }
        AppAction::Continue
    }

    /// Handles `Escape` while the stack panel holds focus.
    ///
    /// Three mutually exclusive, priority-ordered short circuits: cancel an
    /// in-progress go-to-pin navigation (AC6); else cancel an in-flight
    /// expansion of the node under the cursor; else drop focus back to the
    /// thread list. Each of the first two returns immediately so the third
    /// never runs once either has fired.
    fn on_stack_escape(&mut self) -> AppAction {
        // Priority: cancel any in-progress go-to-pin navigation (AC6).
        if let Some(nav) = self.pending_navigation.take() {
            // Undo everything the deferring step put in place, not just the
            // pending entry: the phase it wrote, and the walker and chunk
            // placeholder it may have spawned.
            match nav.awaited {
                AwaitedResource::ObjectExpansion(oid) => self.cancel_awaited_expansion(oid),
                AwaitedResource::CollectionPage(cid) => {
                    self.cancel_awaited_collection_page(cid, &nav);
                }
                AwaitedResource::Continue => {}
            }
            // Explicit cancellation: clear instantly rather than holding
            // the minimum-display timer (which would read as a stuck
            // spinner). The same tick's `update_spinner_state` restores
            // `Resolving` if unrelated loads are still pending.
            self.spinner.clear();
            return AppAction::Continue;
        }
        // Cancel any in-flight expansion of the node under the cursor,
        // even sub-threshold (still `At`, no phase set yet). Dropping the
        // pending entry cancels the job; consume the event so focus stays.
        let cancel = self.stack_state.as_ref().and_then(|s| {
            let path = match s.cursor() {
                RenderCursor::At(p)
                | RenderCursor::LoadingNode(p)
                | RenderCursor::FailedNode(p) => p.clone(),
                _ => return None,
            };
            let oid = s.selected_loading_object_id();
            let pending = self.async_ops.pending_expansions.contains_key(&path)
                || oid.is_some_and(|id| {
                    self.async_ops
                        .pending_expansions
                        .values()
                        .any(|pe| pe.object_id == id)
                });
            pending.then_some((path, oid))
        });
        if let Some((path, oid)) = cancel {
            self.async_ops
                .pending_expansions
                .retain(|p, pe| p != &path && oid != Some(pe.object_id));
            if let Some(s) = &mut self.stack_state {
                s.cancel_expansion(&path);
            }
            return AppAction::Continue;
        }
        // Keep stack_state so re-entering the same
        // thread preserves expansion state.
        self.focus = Focus::ThreadList;
        self.refresh_preview_stack();
        AppAction::Continue
    }

    /// Cancels the object expansion a deferred go-to-pin walk was waiting on:
    /// drops every pending entry for `oid` and clears the phase each one set.
    ///
    /// Clearing the phase is the load-bearing half. Past the loading threshold
    /// the poll writes `Loading` on the path, and nothing else would ever take
    /// it back — no pending entry is left to deliver, and `command_for` answers
    /// `None` to Expand and Toggle on a `Loading` node, so it would render
    /// "~ Loading..." forever and refuse to open.
    fn cancel_awaited_expansion(&mut self, oid: u64) {
        let paths: Vec<NavigationPath> = self
            .async_ops
            .pending_expansions
            .iter()
            .filter(|(_, pe)| pe.object_id == oid)
            .map(|(path, _)| path.clone())
            .collect();
        self.async_ops
            .pending_expansions
            .retain(|_, pe| pe.object_id != oid);
        if let Some(s) = &mut self.stack_state {
            for path in &paths {
                s.cancel_expansion(path);
            }
        }
    }

    /// Cancels the collection page a deferred go-to-pin walk was waiting on.
    ///
    /// What the walk owns depends on whether it opened the collection itself.
    /// `ensure_collection_initialized_async` seeds a `total_count == 0`
    /// placeholder chunk map and spawns the walker when the collection was
    /// closed — that pair is the walk's, and both go, along with the
    /// `Expanded` phase `step_collection_entry` wrote on the node. A populated
    /// chunk map predates the walk (the user expanded the collection), so it
    /// and its walker stay; only the chunk this walk left in `Loading` falls
    /// back to `Collapsed`, since no pending page will fill it now.
    fn cancel_awaited_collection_page(&mut self, cid: u64, nav: &PendingNavigation) {
        let cancelled_offsets: Vec<usize> = self
            .async_ops
            .pending_pages
            .keys()
            .filter(|(id, _)| *id == cid)
            .map(|(_, offset)| *offset)
            .collect();
        self.async_ops.pending_pages.retain(|&(id, _), _| id != cid);

        let opened_by_walk = self.stack_state.as_ref().is_some_and(|s| {
            s.expansion
                .collection_chunks
                .get(&cid)
                .is_some_and(|cc| cc.total_count == 0)
        });
        if opened_by_walk {
            self.engine.cancel_walker(cid);
        }
        let node_path = deferred_node_path(nav);
        let Some(s) = &mut self.stack_state else {
            return;
        };
        if opened_by_walk {
            s.expansion.remove_collection_chunk(cid);
            s.expansion.collapse_at_path(&node_path);
            return;
        }
        if let Some(cc) = s.expansion.collection_chunks.get_mut(&cid) {
            for offset in cancelled_offsets {
                if matches!(cc.chunk_pages.get(&offset), Some(ChunkState::Loading)) {
                    cc.chunk_pages.insert(offset, ChunkState::Collapsed);
                }
            }
        }
    }

    /// Handles cursor navigation (`Up`/`Down`/paging) and viewport camera
    /// controls while the stack panel holds focus. A no-op when
    /// `stack_state` is `None`; `event` is guaranteed to be one of the
    /// nine variants matched here by [`App::handle_stack_frames_input`].
    fn on_stack_cursor_move(&mut self, event: InputEvent) {
        let Some(s) = &mut self.stack_state else {
            return;
        };
        match event {
            InputEvent::Up => s.move_up(),
            InputEvent::Down => s.move_down(),
            InputEvent::PageDown => s.move_page_down(),
            InputEvent::PageUp => s.move_page_up(),
            InputEvent::CameraScrollUp => s.scroll_view_up(),
            InputEvent::CameraScrollDown => s.scroll_view_down(),
            InputEvent::CameraPageUp => s.scroll_view_page_up(),
            InputEvent::CameraPageDown => s.scroll_view_page_down(),
            InputEvent::CameraCenterSelection => s.center_view_on_selection(),
            _ => {}
        }
    }

    /// Handles `c` (progressive batch expand) while the stack panel holds
    /// focus: expands the frame under the cursor if it is collapsed;
    /// otherwise starts background walkers for every collapsed expandable
    /// node beneath the cursor (collections capped at 100 entries skip the
    /// walker entirely — same as the pre-split behavior).
    fn on_stack_batch_expand(&mut self)
    where
        E: Send + Sync + 'static,
    {
        let cursor_info = self.stack_state.as_ref().and_then(|s| {
            let path = match s.cursor().clone() {
                RenderCursor::At(p) | RenderCursor::LoadingNode(p) => p,
                _ => return None,
            };
            let PathSegment::Frame(fid) = path.segments().first()? else {
                return None;
            };
            Some((fid.0, path))
        });
        if let Some((fid, cursor_path)) = cursor_info {
            if !self
                .stack_state
                .as_ref()
                .is_some_and(|s| s.is_expanded(fid))
            {
                // Frame collapsed → expand it.
                let vars = self.engine.get_local_variables(fid);
                if let Some(s) = &mut self.stack_state {
                    s.toggle_expand(fid, vars);
                }
            } else if cursor_path.segments().len() >= 2 {
                // Expand collapsed objects under cursor
                // (only when on a specific node, not the
                // frame header).
                let targets = self
                    .stack_state
                    .as_ref()
                    .map(|s| s.collapsed_expandable_at(&cursor_path))
                    .unwrap_or_default();
                let mut seen_oids = HashSet::new();
                let pending_oids: HashSet<u64> = self
                    .async_ops
                    .pending_expansions
                    .values()
                    .map(|pe| pe.object_id)
                    .collect();
                let mut needs_sync = false;
                for (target, path) in targets {
                    match target {
                        ExpandTarget::Object(oid) => {
                            if !seen_oids.contains(&oid) && !pending_oids.contains(&oid) {
                                seen_oids.insert(oid);
                                self.start_object_expansion(oid, path, JobPriority::Batch);
                            }
                        }
                        ExpandTarget::Collection(cid, ec) => {
                            if seen_oids.contains(&cid) || pending_oids.contains(&cid) || ec > 100 {
                                continue;
                            }
                            seen_oids.insert(cid);
                            self.start_collection(cid, ec, path, JobPriority::Batch);
                            needs_sync = true;
                        }
                    }
                }
                if needs_sync && let Some(s) = &mut self.stack_state {
                    s.sync_nav();
                }
            }
        }
    }

    /// Performs a resolved [`NodeCommand`]. The only impure half of the
    /// classify → command_for → execute pipeline (engine calls, spawns,
    /// pending-map mutations).
    fn execute(&mut self, cmd: NodeCommand)
    where
        E: Send + Sync + 'static,
    {
        match cmd {
            NodeCommand::ExpandFrame(fid) => {
                let vars = self.engine.get_local_variables(fid);
                if let Some(s) = &mut self.stack_state {
                    s.toggle_expand(fid, vars);
                }
            }
            NodeCommand::CollapseFrame(fid) => {
                if let Some(s) = &mut self.stack_state {
                    s.toggle_expand(fid, vec![]);
                }
            }
            NodeCommand::StartObject { oid, path } => {
                self.start_object_expansion(oid, path, JobPriority::Interactive);
            }
            NodeCommand::CollapseObject {
                oid,
                path,
                recursive,
            } => {
                if recursive {
                    self.async_ops
                        .pending_expansions
                        .retain(|p, _| !p.starts_with(&path));
                    if let Some(s) = &mut self.stack_state {
                        s.collapse_object_recursive(&path);
                    }
                } else {
                    self.async_ops
                        .pending_expansions
                        .retain(|_, pe| pe.object_id != oid);
                    if let Some(s) = &mut self.stack_state {
                        s.collapse_object(&path);
                    }
                }
            }
            NodeCommand::StartCollection {
                cid,
                entry_count,
                path,
            } => {
                self.start_collection(cid, entry_count, path, JobPriority::Interactive);
            }
            NodeCommand::CollapseCollection { cid, path } => {
                self.engine.cancel_walker(cid);
                if let Some(s) = &mut self.stack_state {
                    s.expansion.remove_collection_chunk(cid);
                    s.expansion.collapse_at_path(&path);
                }
                self.async_ops.pending_pages.retain(|&(id, _), _| id != cid);
            }
            NodeCommand::LoadChunk { cid, offset, limit } => {
                self.start_collection_page_load(cid, offset, limit, None, JobPriority::Interactive);
            }
            NodeCommand::ToggleChunk { cid, offset } => {
                if let Some(s) = &mut self.stack_state
                    && let Some(cc) = s.expansion.collection_chunks.get_mut(&cid)
                {
                    cc.chunk_pages.insert(offset, ChunkState::Collapsed);
                }
            }
            NodeCommand::ToggleStaticSection(path) => {
                if let Some(s) = &mut self.stack_state {
                    s.toggle_static_section(&path);
                }
            }
            NodeCommand::NavigateToParent => {
                let parent = self.stack_state.as_ref().and_then(|s| s.parent_cursor());
                if let (Some(p), Some(s)) = (parent, self.stack_state.as_mut()) {
                    s.set_cursor(p);
                }
            }
        }
    }
}

/// The path of the node a walk suspended on — the one whose phase the
/// deferring step wrote.
///
/// `remaining_path` is by construction a suffix of `original_path`, so the
/// already-resolved prefix is what is left when it is cut off. Same
/// reconstruction as [`App::resume_pending_navigation`], which is what makes
/// the cancel land on exactly the node the resume would have continued from.
fn deferred_node_path(nav: &PendingNavigation) -> NavigationPath {
    let segments = nav.original_path.segments();
    let resolved = segments.len().saturating_sub(nav.remaining_path.len());
    NavigationPath::from_segments(segments[..resolved].to_vec())
}
