//! Favorites-panel-focus input handling: pin/unpin, per-item local collapse
//! state, and pin metadata recomputation.
//!
//! [`App::handle_favorites_input`] is the focus-scoped counterpart of
//! `handle_thread_list_input` (in `input_thread_list`) and
//! `handle_stack_frames_input` (in `input_stack`). [`App::toggle_pin`],
//! [`App::recompute_pin_metadata`], and [`App::favorites_visible`] are also
//! called from sibling modules (`input_stack`'s `ToggleFavorite` arm and
//! `FocusFavorites` guard, `input_thread_list`'s `FocusFavorites`/`Tab`
//! guards, `async_ops`'s async page polls).

use hprof_engine::NavigationEngine;

use super::{App, AppAction, Focus, MIN_WIDTH_FAVORITES_PANEL};
use crate::favorites::PinnedItem;
use crate::input::InputEvent;
use crate::views::favorites_panel::collect_row_metadata;

impl<E: NavigationEngine> App<E> {
    /// Adds or removes a `PinnedItem` by key (toggle semantics).
    pub(super) fn toggle_pin(&mut self, item: PinnedItem) {
        if let Some(pos) = self.pinned.iter().position(|p| p.key == item.key) {
            self.pinned.remove(pos);
            self.async_ops.pending_pinned_pages.clear();
        } else {
            self.pinned.push(item);
        }
        self.sync_favorites_selection();
        self.recompute_pin_metadata();
    }

    /// Refreshes the favorites list's item count and clamps the selected
    /// index (or clears it) after a pin/unpin mutates `self.pinned`.
    pub(super) fn sync_favorites_selection(&mut self) {
        self.favorites_list_state.set_items_len(self.pinned.len());
        let sel = if self.pinned.is_empty() {
            None
        } else {
            Some(
                self.favorites_list_state
                    .selected_index()
                    .min(self.pinned.len().saturating_sub(1)),
            )
        };
        self.favorites_list_state.set_selected_index(sel);
    }

    /// Rebuilds every pinned item's `RowMetadata` via the metadata walker and
    /// stores it in the favorites panel state. Called on every pinned-snapshot
    /// mutation (pin/unpin, local collapse, hide/reveal, async page arrivals)
    /// so `row_counts` and the per-row lookup maps stay fresh WITHOUT a render
    /// pass — the render body no longer recomputes them (TUI-11).
    pub(super) fn recompute_pin_metadata(&mut self) {
        self.favorites_list_state.set_items_len(self.pinned.len());
        let len = self.pinned.len();
        let mut row_counts = Vec::with_capacity(len);
        let mut row_kind_maps = Vec::with_capacity(len);
        let mut chunk_sentinel_maps = Vec::with_capacity(len);
        let mut field_row_maps = Vec::with_capacity(len);
        let mut path_maps = Vec::with_capacity(len);
        for item in &self.pinned {
            let (rc, km, sm, fm, pm) = collect_row_metadata(item);
            row_counts.push(rc);
            row_kind_maps.push(km);
            chunk_sentinel_maps.push(sm);
            field_row_maps.push(fm);
            path_maps.push(pm);
        }
        self.favorites_list_state.update_row_metadata(
            row_counts,
            row_kind_maps,
            chunk_sentinel_maps,
            field_row_maps,
            path_maps,
        );
    }

    /// Toggles local-collapse state at the cursor path in the current pinned
    /// item. `collapse = true` inserts the path into `local_collapsed` (Left)
    /// and clamps `sub_row`; `collapse = false` removes it (Right/Enter,
    /// expand). Unifies the two arms — they differ only in insert-vs-remove
    /// direction and the collapse-only `clamp_sub_row` call (TUI-02).
    fn fav_toggle_collapse(&mut self, collapse: bool) {
        if !self.pinned.is_empty()
            && self
                .favorites_list_state
                .current_toggleable_object()
                .is_some()
            && let Some(path) = self.favorites_list_state.current_toggleable_path()
        {
            let idx = self
                .favorites_list_state
                .selected_index()
                .min(self.pinned.len().saturating_sub(1));
            let path = path.clone();
            if let Some(item) = self.pinned.get_mut(idx) {
                if collapse {
                    if !item.local_collapsed.contains(&path) {
                        item.local_collapsed.insert(path);
                    }
                } else if item.local_collapsed.contains(&path) {
                    item.local_collapsed.remove(&path);
                }
            }
            self.recompute_pin_metadata();
            if collapse {
                self.favorites_list_state.clamp_sub_row();
            }
        }
    }

    /// Handles `ToggleFavorite` while the favorites panel has focus: unpins
    /// the item at the cursor and re-focuses another panel if the list
    /// becomes empty.
    fn fav_unpin_current(&mut self) {
        if !self.pinned.is_empty() {
            let idx = self
                .favorites_list_state
                .selected_index()
                .min(self.pinned.len().saturating_sub(1));
            let Some(key) = self.pinned.get(idx).map(|item| item.key.clone()) else {
                return;
            };
            self.pinned.retain(|item| item.key != key);
            self.async_ops.pending_pinned_pages.clear();
            self.sync_favorites_selection();
            self.recompute_pin_metadata();
            if self.pinned.is_empty() {
                self.focus = if self.stack_state.is_some() {
                    Focus::StackFrames
                } else {
                    Focus::ThreadList
                };
            }
        }
    }

    /// Handles `NavigateToSource`: jumps the stack panel to the pinned
    /// item's original location. Has early returns (empty list, stale
    /// index, thread no longer present) that the caller must propagate
    /// unchanged via `return self.fav_navigate_to_source()`.
    fn fav_navigate_to_source(&mut self) -> AppAction
    where
        E: Send + Sync + 'static,
    {
        if self.pinned.is_empty() {
            return AppAction::Continue;
        }
        let idx = self
            .favorites_list_state
            .selected_index()
            .min(self.pinned.len().saturating_sub(1));
        let Some(item) = self.pinned.get(idx) else {
            return AppAction::Continue;
        };
        let pin_key = item.key.clone();
        let thread_id = pin_key.thread_id;
        let nav_path = pin_key.nav_path.clone();

        let thread_name = pin_key.thread_name.clone();
        let thread_exists = self
            .engine
            .list_threads()
            .into_iter()
            .any(|t| t.thread_serial == thread_id.0);
        if !thread_exists {
            self.set_status(format!("Thread '{thread_name}' no longer found"));
            return AppAction::Continue;
        }

        // Cancel any in-progress navigation before starting a new one (RT-A1).
        self.pending_navigation = None;
        self.navigate_to_path(thread_id, &nav_path);
        self.focus = Focus::StackFrames;
        AppAction::Continue
    }

    /// Handles `h` — hides or reveals the field under the cursor in the
    /// current pinned item, then clamps `sub_row` since hiding may shorten
    /// the item.
    fn fav_hide_field(&mut self) {
        if let Some((key, is_hidden)) = self.favorites_list_state.field_key_at_cursor() {
            let idx = self.favorites_list_state.selected_index();
            if let Some(item) = self.pinned.get_mut(idx) {
                if is_hidden {
                    item.hidden_fields.remove(&key);
                } else {
                    item.hidden_fields.insert(key);
                }
            }
            self.recompute_pin_metadata();
            // Hiding may shorten the item — clamp so sub_row doesn't
            // point past the (now shorter) item.
            self.favorites_list_state.clamp_sub_row();
        }
    }

    /// Handles `H` — toggles reveal mode for hidden rows in the current
    /// pinned item's snapshot, then clamps `sub_row` since a reveal→hidden
    /// transition may shorten the item.
    fn fav_reveal_hidden(&mut self) {
        let idx = self.favorites_list_state.selected_index();
        let toggled = if let Some(item) = self.pinned.get_mut(idx) {
            item.show_hidden = !item.show_hidden;
            true
        } else {
            false
        };
        if toggled {
            self.recompute_pin_metadata();
            // Transitioning reveal→hidden may shorten the item; clamp.
            self.favorites_list_state.clamp_sub_row();
        }
    }

    /// Handles an input event while the favorites panel holds focus.
    ///
    /// Collapse toggling delegates to [`App::fav_toggle_collapse`], unpinning
    /// to [`App::fav_unpin_current`], source navigation (which has early
    /// returns) to [`App::fav_navigate_to_source`], and field
    /// hide/reveal to [`App::fav_hide_field`] / [`App::fav_reveal_hidden`].
    /// Every other arm is short enough to stay inline.
    pub(super) fn handle_favorites_input(&mut self, event: InputEvent) -> AppAction
    where
        E: Send + Sync + 'static,
    {
        match event {
            InputEvent::Up => {
                if !self.pinned.is_empty() {
                    self.favorites_list_state.move_up();
                }
            }
            InputEvent::Down => {
                if !self.pinned.is_empty() {
                    self.favorites_list_state.move_down();
                }
            }
            InputEvent::Right | InputEvent::Enter => self.fav_toggle_collapse(false),
            // c — batch expand current pinned item
            InputEvent::BatchExpand => {
                let idx = self.favorites_list_state.selected_index();
                if let Some(item) = self.pinned.get_mut(idx) {
                    item.local_collapsed.clear();
                }
                self.recompute_pin_metadata();
            }
            InputEvent::Left => self.fav_toggle_collapse(true),
            InputEvent::ToggleFavorite => self.fav_unpin_current(),
            InputEvent::NavigateToSource => return self.fav_navigate_to_source(),
            // h — hide / show field
            InputEvent::HideField => self.fav_hide_field(),
            // b / n — jump between pinned items
            // FUTURE: guard with is_search_active() if favorites search is added
            InputEvent::PrevPin => {
                self.favorites_list_state.jump_to_prev_pin();
            }
            // FUTURE: guard with is_search_active() if favorites search is added
            InputEvent::NextPin => {
                self.favorites_list_state.jump_to_next_pin();
            }
            // H — toggle reveal mode for hidden rows in current snapshot
            InputEvent::RevealHidden => self.fav_reveal_hidden(),
            InputEvent::FocusFavorites | InputEvent::Escape => {
                self.focus = self.prev_focus;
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

    /// Returns whether the favorites panel is visible given the current state.
    pub(super) fn favorites_visible(&self) -> bool {
        !self.pinned.is_empty() && self.last_area_width >= MIN_WIDTH_FAVORITES_PANEL
    }
}
