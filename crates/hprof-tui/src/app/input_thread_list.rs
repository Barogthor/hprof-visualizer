//! Thread-list-focus input handling and the debounced stack preview it drives.
//!
//! [`App::handle_thread_list_input`] is the focus-scoped counterpart of
//! `handle_stack_frames_input` (in `input_stack`) and `handle_favorites_input`
//! (in `input_favorites`). This module also owns the preview-refresh debounce
//! ([`PREVIEW_DEBOUNCE`]): selection changes mark the preview dirty
//! immediately, but the actual `get_stack_frames` engine call is deferred
//! until the selection has been stable for the debounce window (TUI-17) —
//! avoiding one synchronous engine call per key repeat while holding Up/Down.

use std::time::{Duration, Instant};

use hprof_engine::NavigationEngine;

use super::{App, AppAction, Focus};
use crate::input::{InputEvent, InputMode};
use crate::views::stack_view::StackState;

/// How long the thread-list selection must be stable before the stack
/// preview is actually refreshed (TUI-17). Prevents one synchronous
/// `get_stack_frames` engine call per key repeat while holding Up/Down.
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(50);

impl<E: NavigationEngine> App<E> {
    /// Opens the stack view for `serial`, reusing cached state when the
    /// thread is already open. Called from thread-list `Enter` and from
    /// go-to-pin navigation (`pin_navigation::navigate_walk`).
    pub(super) fn open_stack_for_selected_thread(&mut self, serial: u32) {
        self.thread_list.select_serial(serial);
        // Reuse existing stack_state if same thread.
        if self.stack_thread_serial == Some(serial) && self.stack_state.is_some() {
            self.focus = Focus::StackFrames;
            return;
        }
        // Cancel background walkers of the outgoing stack (TUI-20) — they are
        // stack-scoped and would otherwise keep iterating after the switch.
        if let Some(s) = &self.stack_state {
            for &cid in s.expansion.collection_chunks.keys() {
                self.engine.cancel_walker(cid);
            }
        }
        // Discard in-flight work from the previous thread to
        // prevent stale results from polluting the new state.
        self.async_ops.pending_expansions.clear();
        self.async_ops.pending_pages.clear();
        let frames = self.engine.get_stack_frames(serial);
        let mut stack_state = StackState::new(frames);
        stack_state.set_visible_height(0);
        self.stack_state = Some(stack_state);
        self.stack_thread_serial = Some(serial);
        self.focus = Focus::StackFrames;
    }

    /// Cycles keyboard focus across the visible panels (Tab).
    pub(super) fn cycle_focus(&mut self) {
        match self.focus {
            Focus::ThreadList => {
                if self.stack_state.is_some() {
                    self.focus = Focus::StackFrames;
                }
            }
            Focus::StackFrames => {
                if self.favorites_visible() {
                    self.focus = Focus::Favorites;
                } else {
                    self.focus = Focus::ThreadList;
                    self.refresh_preview_stack();
                }
            }
            Focus::Favorites => {
                self.focus = Focus::ThreadList;
                self.refresh_preview_stack();
            }
        }
    }

    /// Synchronously rebuilds `preview_stack_state` from the currently
    /// selected thread.
    pub(super) fn refresh_preview_stack(&mut self) {
        let frames = self
            .thread_list
            .selected_serial()
            .map(|serial| self.engine.get_stack_frames(serial))
            .unwrap_or_default();
        let mut preview_stack_state = StackState::new(frames);
        preview_stack_state.set_visible_height(0);
        self.preview_stack_state = preview_stack_state;
    }

    /// Marks the thread preview as needing a refresh; the actual (synchronous)
    /// engine call is deferred to `maybe_refresh_preview` once the selection
    /// has been stable for `PREVIEW_DEBOUNCE`.
    fn mark_preview_dirty(&mut self) {
        self.preview_dirty_since = Some(Instant::now());
    }

    /// Refreshes the preview stack at most once the selection has been stable
    /// for `PREVIEW_DEBOUNCE`, then clears the dirty flag. No-op otherwise.
    pub(super) fn maybe_refresh_preview(&mut self) {
        if let Some(since) = self.preview_dirty_since
            && since.elapsed() >= PREVIEW_DEBOUNCE
        {
            self.preview_dirty_since = None;
            self.refresh_preview_stack();
        }
    }

    /// Returns the name of the currently active thread, or an empty string.
    pub(super) fn active_thread_name(&self) -> String {
        self.thread_list
            .selected_thread()
            .map(|t| t.name.clone())
            .unwrap_or_default()
    }

    /// Returns the keyboard translation context for the next key event.
    ///
    /// [`InputMode::TextEntry`] iff the thread list holds focus **and** its
    /// search field is active. The focus condition matters: `Tab` moves focus
    /// out of the list without deactivating the search, and text-entry capture
    /// must not leak into the stack or favorites panels.
    pub(super) fn input_mode(&self) -> InputMode {
        if self.focus == Focus::ThreadList && self.thread_list.is_search_active() {
            InputMode::TextEntry
        } else {
            InputMode::Normal
        }
    }

    /// Handles an input event while the thread list holds focus.
    ///
    /// Escape is a short circuit shared by both search and normal modes
    /// (deactivate-before-clear ordering matters); everything else dispatches
    /// to [`App::thread_list_search_input`] or [`App::thread_list_normal_input`]
    /// depending on whether the fuzzy-search field is active, then applies the
    /// debounced preview refresh those return.
    pub(super) fn handle_thread_list_input(&mut self, event: InputEvent) -> AppAction {
        if event == InputEvent::Escape {
            let mut refresh_preview = false;
            // ORDER MATTERS: deactivate before clear
            if self.thread_list.is_search_active() {
                self.thread_list.deactivate_search();
            } else if !self.thread_list.filter().is_empty() {
                self.thread_list.clear_filter();
                refresh_preview = true;
            }
            if refresh_preview {
                self.mark_preview_dirty();
            }
            return AppAction::Continue;
        }

        let (action, refresh_preview) = if self.thread_list.is_search_active() {
            self.thread_list_search_input(event)
        } else {
            self.thread_list_normal_input(event)
        };
        if refresh_preview {
            self.mark_preview_dirty();
        }
        action
    }

    /// Handles thread-list input while the fuzzy-search field is active.
    /// Returns `(action, refresh_preview)`; a `Quit` action always carries
    /// `refresh_preview = false`, matching the original's early return before
    /// the trailing dirty-mark.
    fn thread_list_search_input(&mut self, event: InputEvent) -> (AppAction, bool) {
        let mut refresh_preview = false;
        match event {
            InputEvent::SearchChar(c) => {
                let mut q = self.thread_list.filter().to_string();
                q.push(c);
                self.thread_list.apply_filter(&q);
                refresh_preview = true;
            }
            InputEvent::SearchBackspace => {
                let mut q = self.thread_list.filter().to_string();
                q.pop();
                self.thread_list.apply_filter(&q);
                refresh_preview = true;
            }
            InputEvent::Up => {
                self.thread_list.move_up();
                refresh_preview = true;
            }
            InputEvent::Down => {
                self.thread_list.move_down();
                refresh_preview = true;
            }
            InputEvent::Home => {
                self.thread_list.move_home();
                refresh_preview = true;
            }
            InputEvent::End => {
                self.thread_list.move_end();
                refresh_preview = true;
            }
            InputEvent::PageDown => {
                self.thread_list.page_down();
                refresh_preview = true;
            }
            InputEvent::PageUp => {
                self.thread_list.page_up();
                refresh_preview = true;
            }
            InputEvent::Enter => {
                self.thread_list.deactivate_search();
                if let Some(serial) = self.thread_list.selected_serial() {
                    self.open_stack_for_selected_thread(serial);
                }
            }
            InputEvent::Tab => {
                self.cycle_focus();
            }
            // Ctrl+C only: in TextEntry mode `from_key` never yields Quit
            // for a printable key. This is the unconditional escape hatch.
            InputEvent::Quit => return (AppAction::Quit, false),
            _ => {}
        }
        (AppAction::Continue, refresh_preview)
    }

    /// Handles thread-list input while the fuzzy-search field is inactive.
    /// Returns `(action, refresh_preview)`; see
    /// [`App::thread_list_search_input`] for the `Quit` contract.
    fn thread_list_normal_input(&mut self, event: InputEvent) -> (AppAction, bool) {
        let mut refresh_preview = false;
        match event {
            InputEvent::Up => {
                self.thread_list.move_up();
                refresh_preview = true;
            }
            InputEvent::Down => {
                self.thread_list.move_down();
                refresh_preview = true;
            }
            InputEvent::Home => {
                self.thread_list.move_home();
                refresh_preview = true;
            }
            InputEvent::End => {
                self.thread_list.move_end();
                refresh_preview = true;
            }
            InputEvent::PageDown => {
                self.thread_list.page_down();
                refresh_preview = true;
            }
            InputEvent::PageUp => {
                self.thread_list.page_up();
                refresh_preview = true;
            }
            InputEvent::SearchActivate => {
                self.thread_list.activate_search();
            }
            InputEvent::Enter => {
                if let Some(serial) = self.thread_list.selected_serial() {
                    self.open_stack_for_selected_thread(serial);
                }
            }
            InputEvent::FocusFavorites => {
                if self.favorites_visible() {
                    self.prev_focus = self.focus;
                    self.focus = Focus::Favorites;
                } else if !self.pinned.is_empty() {
                    self.set_status("Terminal trop étroit (< 120 cols)".to_string());
                }
            }
            InputEvent::Tab => {
                self.cycle_focus();
            }
            InputEvent::Quit => return (AppAction::Quit, false),
            _ => {}
        }
        (AppAction::Continue, refresh_preview)
    }
}
