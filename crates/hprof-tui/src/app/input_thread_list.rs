//! Thread-list-focus input handling.
//!
//! [`App::handle_thread_list_input`] is the focus-scoped counterpart of
//! `handle_stack_frames_input` (in `input_stack`) and `handle_favorites_input`
//! (in `input_favorites`). The session state these handlers drive — focus,
//! open thread, preview debounce — lives in `session`.

use hprof_engine::NavigationEngine;

use super::{App, AppAction, Focus};
use crate::input::InputEvent;
use crate::messages;

impl<E: NavigationEngine> App<E> {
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

    /// The six navigation keys shared by both thread-list modes. Returns
    /// `true` when the selection moved and the preview must be marked dirty.
    fn thread_list_navigation(&mut self, event: InputEvent) -> bool {
        match event {
            InputEvent::Up => self.thread_list.move_up(),
            InputEvent::Down => self.thread_list.move_down(),
            InputEvent::Home => self.thread_list.move_home(),
            InputEvent::End => self.thread_list.move_end(),
            InputEvent::PageDown => self.thread_list.page_down(),
            InputEvent::PageUp => self.thread_list.page_up(),
            _ => return false,
        }
        true
    }

    /// Handles thread-list input while the fuzzy-search field is active.
    /// Returns `(action, refresh_preview)`; a `Quit` action always carries
    /// `refresh_preview = false`, matching the original's early return before
    /// the trailing dirty-mark.
    fn thread_list_search_input(&mut self, event: InputEvent) -> (AppAction, bool) {
        if self.thread_list_navigation(event) {
            return (AppAction::Continue, true);
        }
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
        if self.thread_list_navigation(event) {
            return (AppAction::Continue, true);
        }
        let refresh_preview = false;
        match event {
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
                    self.set_status(messages::TERMINAL_TOO_NARROW.to_string());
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
