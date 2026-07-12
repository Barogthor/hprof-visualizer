//! Session state shared across the three input handlers: which thread is open,
//! which panel holds focus, and the debounced stack preview.
//!
//! These methods are the `App`'s session core, not thread-list input: their
//! callers are the event loop (`lifecycle`), the go-to-pin walk
//! (`pin_navigation`) and the stack/favorites handlers. The preview-refresh
//! debounce ([`PREVIEW_DEBOUNCE`]) lives here: selection changes mark the
//! preview dirty immediately, but the synchronous `get_stack_frames` call is
//! deferred until the selection has been stable for the debounce window
//! (TUI-17) — avoiding one engine call per key repeat while holding Up/Down.

use std::time::{Duration, Instant};

use hprof_engine::NavigationEngine;

use super::{App, Focus};
use crate::input::InputMode;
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
        // A go-to-pin walk deferred on one of those ops can never resume — its
        // receiver was just dropped. Left alive it would pin the spinner to
        // "Navigating to pin" for the rest of the session; cleared here, it is
        // the same explicit cancellation as Escape, so the spinner goes with it
        // rather than lingering for its minimum-display window. Safe against
        // the walk's own thread switch: `navigate_walk` calls this *before* any
        // step can defer.
        self.pending_navigation = None;
        self.spinner.clear();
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
    pub(super) fn mark_preview_dirty(&mut self) {
        self.preview_dirty_since = Some(Instant::now());
    }

    /// Refreshes the preview stack at most once the selection has been stable
    /// for `PREVIEW_DEBOUNCE`, then clears the dirty flag. No-op otherwise.
    ///
    /// Returns whether the preview was actually rebuilt — the debounce fires
    /// on a tick with no input, so this is a redraw source of its own.
    pub(super) fn maybe_refresh_preview(&mut self) -> bool {
        if let Some(since) = self.preview_dirty_since
            && since.elapsed() >= PREVIEW_DEBOUNCE
        {
            self.preview_dirty_since = None;
            self.refresh_preview_stack();
            return true;
        }
        false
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
}
