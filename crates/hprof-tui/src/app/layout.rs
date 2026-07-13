//! Frame rendering: area layout, panel widgets, and status-line resolution.
//!
//! `App::render` is the single entry point called once per event-loop tick
//! (see `run_loop` in `app::lifecycle`); it owns the area/constraint math and
//! the draw order for all panels. `resolve_status_line` and
//! `format_memory_log` are free functions kept here alongside their only
//! caller.

use std::time::{Duration, Instant};

use ratatui::layout::{Constraint, Layout, Rect};

use hprof_engine::NavigationEngine;

use super::{App, Focus, MIN_WIDTH_FAVORITES_PANEL, STATUS_TTL, SpinnerState};
use crate::views::{
    favorites_panel::FavoritesPanel,
    help_bar::{self, HelpBar, HelpContext},
    stack_view::StackView,
    status_bar::StatusBar,
    thread_list::SearchableList,
};

/// Everything the status bar reads from the engine, in one comparable tuple:
/// warning count, indexing state, indexing ratio, memory (skeleton, cache) and
/// walker progress. The ratio is rounded to the precision the bar actually
/// prints (`{:.0}`), which also keeps the tuple `Eq` without comparing floats.
///
/// `memory_budget()` is deliberately absent: it is configuration, constant
/// after load. Add it here if the budget ever becomes hot-resizable.
pub(super) type EngineStatusKey = (usize, bool, i64, usize, usize, Option<(usize, u64)>);

impl<E: NavigationEngine> App<E> {
    /// Snapshots the engine-owned status-bar inputs.
    pub(super) fn engine_status_key(&self) -> EngineStatusKey {
        (
            self.engine.warnings().len(),
            self.engine.is_fully_indexed(),
            self.engine.indexing_ratio().round() as i64,
            self.engine.skeleton_bytes(),
            self.engine.cache_bytes(),
            self.current_walker_info(),
        )
    }

    /// Whether any engine-owned status-bar input changed since the last tick.
    ///
    /// The status bar reads the engine directly, so these values move without
    /// any `App` mutation — the dirty-flag's structural invariant does not
    /// cover them. This catches the two edges the enumeration would otherwise
    /// miss: a walker finishing, and a runtime warning arriving at rest (R1).
    pub(super) fn engine_status_changed(&mut self) -> bool {
        let key = self.engine_status_key();
        let changed = self.last_status_key.as_ref() != Some(&key);
        self.last_status_key = Some(key);
        changed
    }

    /// Returns walker progress for the first active
    /// walker among currently viewed collections,
    /// or `None` if no walker is active.
    pub(super) fn current_walker_info(&self) -> Option<(usize, u64)> {
        let cc_map = self
            .stack_state
            .as_ref()?
            .expansion
            .collection_chunks
            .iter();
        for (&cid, chunks) in cc_map {
            if let Some(progress) = self.engine.walker_progress(cid) {
                return Some((progress, chunks.total_count));
            }
        }
        None
    }

    /// Renders the current state into a ratatui `Frame`.
    pub(super) fn render(&mut self, frame: &mut ratatui::Frame) {
        self.spinner.advance();
        if self.last_memory_log.elapsed() >= Duration::from_secs(20) {
            #[cfg(feature = "dev-profiling")]
            {
                let skeleton_bytes = self.engine.skeleton_bytes();
                let cache_bytes = self.engine.memory_used().saturating_sub(skeleton_bytes);
                mem_log!(
                    "{}",
                    format_memory_log(cache_bytes, self.engine.memory_budget(), skeleton_bytes,)
                );
            }
            self.last_memory_log = Instant::now();
        }

        let area = frame.area();
        self.last_area_width = area.width;

        // Carve out status bar at the bottom.
        let [content_area, status_area] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);

        // Carve out help bar above status bar when visible.
        let (main_area, help_area) = if self.show_help {
            let [m, h] = Layout::vertical([
                Constraint::Min(0),
                Constraint::Length(help_bar::required_height()),
            ])
            .areas(content_area);
            (m, Some(h))
        } else {
            (content_area, None)
        };

        // Determine if the favorites panel should be shown.
        let show_favorites = !self.pinned.is_empty() && area.width >= MIN_WIDTH_FAVORITES_PANEL;
        if self.focus == Focus::Favorites && !show_favorites {
            self.focus = self.prev_focus;
        }

        // Split main area: 30% thread list | rest for stack (+ optional fav).
        let [list_area, right_area] =
            Layout::horizontal([Constraint::Percentage(30), Constraint::Min(0)]).areas(main_area);

        let (stack_area, fav_area) = if show_favorites {
            let areas = Layout::horizontal([Constraint::Min(0), Constraint::Min(40)])
                .areas::<2>(right_area);
            (areas[0], Some(areas[1]))
        } else {
            (right_area, None)
        };

        // Store visible heights for PageUp/PageDown.
        self.thread_list
            .set_visible_height(list_area.height.saturating_sub(6) as usize);
        if let Some(ref mut ss) = self.stack_state {
            ss.set_visible_height(stack_area.height.saturating_sub(2) as usize);
        }
        self.preview_stack_state
            .set_visible_height(stack_area.height.saturating_sub(2) as usize);

        // Thread list
        let list_focused = self.focus == Focus::ThreadList;
        frame.render_stateful_widget(
            SearchableList {
                focused: list_focused,
            },
            list_area,
            &mut self.thread_list,
        );

        self.render_stack_panel(frame, stack_area);
        self.render_favorites_panel(frame, fav_area);
        self.render_status_bar(frame, status_area, show_favorites);
        self.render_help_bar(frame, help_area);
    }

    /// Renders the favorites panel when `fav_area` is `Some` (i.e. the
    /// panel is wide enough and at least one item is pinned); a no-op
    /// otherwise.
    fn render_favorites_panel(&mut self, frame: &mut ratatui::Frame, fav_area: Option<Rect>) {
        let Some(fav_area) = fav_area else {
            return;
        };
        let fav_focused = self.focus == Focus::Favorites;
        frame.render_stateful_widget(
            FavoritesPanel {
                focused: fav_focused,
                show_object_ids: self.show_object_ids,
                pinned: &self.pinned,
            },
            fav_area,
            &mut self.favorites_list_state,
        );
    }

    /// Renders the keyboard shortcut help bar when `help_area` is `Some`
    /// (i.e. `show_help` is toggled on); a no-op otherwise.
    fn render_help_bar(&mut self, frame: &mut ratatui::Frame, help_area: Option<Rect>) {
        let Some(area) = help_area else {
            return;
        };
        let ctx = if self.spinner.state() != SpinnerState::Idle {
            HelpContext::Navigating
        } else {
            match self.focus {
                Focus::ThreadList => HelpContext::ThreadList,
                Focus::StackFrames => HelpContext::StackFrames,
                Focus::Favorites => HelpContext::Favorites,
            }
        };
        frame.render_widget(
            HelpBar {
                context: ctx,
                keymap: self.keymap.clone(),
            },
            area,
        );
    }

    /// Renders the stack panel: the live `StackState` when a thread is
    /// entered and focused, otherwise the read-only preview state.
    fn render_stack_panel(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let stack_focused = self.focus == Focus::StackFrames;
        if stack_focused {
            if let Some(ref mut ss) = self.stack_state {
                frame.render_stateful_widget(
                    StackView {
                        focused: stack_focused,
                        show_object_ids: self.show_object_ids,
                    },
                    area,
                    ss,
                );
            } else {
                frame.render_stateful_widget(
                    StackView {
                        focused: stack_focused,
                        show_object_ids: self.show_object_ids,
                    },
                    area,
                    &mut self.preview_stack_state,
                );
            }
        } else {
            let state = self
                .stack_state
                .as_mut()
                .unwrap_or(&mut self.preview_stack_state);
            frame.render_stateful_widget(
                StackView {
                    focused: false,
                    show_object_ids: self.show_object_ids,
                },
                area,
                state,
            );
        }
    }

    /// Renders the status bar: filename, thread/warning counts, indexing
    /// progress, spinner, walker progress, and memory stats.
    ///
    /// `show_favorites` controls whether hidden pinned items are counted.
    fn render_status_bar(&mut self, frame: &mut ratatui::Frame, area: Rect, show_favorites: bool) {
        let selected_serial = self.thread_list.selected_serial();
        let selected_thread = selected_serial.and_then(|s| self.engine.select_thread(s));
        let session_warning: Option<String> = self
            .warnings
            .last()
            .map(str::to_string)
            .or_else(|| self.engine.warnings().last().cloned());
        let transient = self
            .ui_status
            .as_deref()
            .zip(self.ui_status_since.map(|t| t.elapsed()));
        let last_warning = resolve_status_line(transient, session_warning.as_deref(), STATUS_TTL);
        // Use is_fully_indexed() (integer comparison) rather than
        // indexing_ratio() == 100.0 to avoid floating-point imprecision.
        let file_indexed_pct = if self.engine.is_fully_indexed() {
            None
        } else {
            Some(self.engine.indexing_ratio())
        };
        let pinned_hidden_count = if !self.pinned.is_empty() && !show_favorites {
            self.pinned.len()
        } else {
            0
        };
        let mem_skeleton = self.engine.skeleton_bytes();
        let mem_cache = self.engine.cache_bytes();
        frame.render_widget(
            StatusBar {
                filename: &self.filename,
                thread_count: self.thread_count,
                selected: selected_thread.as_ref(),
                warning_count: self.warning_count + self.warnings.count(),
                last_warning: last_warning.as_deref(),
                file_indexed_pct,
                pinned_hidden_count,
                spinner_state: self.spinner.state(),
                spinner_tick: self.spinner.tick(),
                walker_info: self.current_walker_info(),
                mem_skeleton,
                mem_cache,
                mem_max: self.engine.memory_budget(),
            },
            area,
        );
    }
}

/// Resolves which message the status bar shows this frame.
///
/// A transient status (e.g. "Terminal too narrow") wins while its age is
/// below `transient_ttl`; after it expires the latest session warning shows.
/// A transient with no competing warning also self-expires after
/// `transient_ttl`. Returns `None` when neither source has a message.
///
/// # Parameters
/// * `transient: Option<(&str, Duration)>` — the transient message and its age.
/// * `session_warning: Option<&str>` — the most recent session warning, if any.
/// * `transient_ttl: Duration` — how long a transient outranks a warning.
pub(crate) fn resolve_status_line(
    transient: Option<(&str, Duration)>,
    session_warning: Option<&str>,
    transient_ttl: Duration,
) -> Option<String> {
    match (transient, session_warning) {
        (Some((msg, age)), Some(warn)) => {
            if age < transient_ttl {
                Some(msg.to_string())
            } else {
                Some(warn.to_string())
            }
        }
        (Some((msg, age)), None) => {
            if age < transient_ttl {
                Some(msg.to_string())
            } else {
                None
            }
        }
        (None, Some(warn)) => Some(warn.to_string()),
        (None, None) => None,
    }
}

/// Formats a periodic memory usage line for stderr emission.
///
/// Returns a string of the form:
/// `[memory] cache N MB / M MB budget | skeleton K MB (non-evictable)`
#[cfg(any(test, feature = "dev-profiling"))]
pub(crate) fn format_memory_log(
    cache_bytes: usize,
    budget_bytes: u64,
    skeleton_bytes: usize,
) -> String {
    let cache_mb = cache_bytes / (1024 * 1024);
    let budget_mb = budget_bytes / 1_048_576;
    let skeleton_mb = skeleton_bytes / (1024 * 1024);
    format!(
        "[memory] cache {cache_mb} MB / {budget_mb} MB budget | skeleton {skeleton_mb} MB \
         (non-evictable)"
    )
}
