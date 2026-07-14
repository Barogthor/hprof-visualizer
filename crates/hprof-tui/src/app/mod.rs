//! TUI application loop and top-level state machine.
//!
//! `App` owns the navigation engine and all UI state. `run_tui` (in
//! [`lifecycle`]) sets up the terminal and drives the 16ms event loop
//! (60 fps target, NFR4).

mod async_ops;
pub(crate) mod cursor_command;
mod input_favorites;
mod input_stack;
mod input_thread_list;
mod layout;
mod lifecycle;
mod pin_navigation;
mod session;
mod spawner;
mod spinner;

pub use lifecycle::run_tui;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use async_ops::AsyncOps;
#[cfg(test)]
use async_ops::{EXPANSION_LOADING_THRESHOLD, PendingExpansion, PendingPage};
use hprof_api::NavigationEngine;
#[cfg(test)]
use pin_navigation::AwaitedResource;
use pin_navigation::PendingNavigation;
use spawner::{TaskSpawner, ThreadPoolSpawner};
use spinner::Spinner;
pub use spinner::SpinnerState;
#[cfg(test)]
use std::sync::mpsc;

use crate::{
    favorites::PinnedItem,
    input::InputEvent,
    keymap::Keymap,
    views::{
        favorites_panel::FavoritesPanelState, stack_view::StackState, thread_list::ThreadListState,
    },
    warnings::WarningLog,
};

// Re-exported only for `tests.rs`'s `use super::*;` — `layout::render` calls
// these free fns directly within its own module and needs no re-export.
#[cfg(test)]
pub(crate) use layout::{format_memory_log, resolve_status_line};

#[cfg(test)]
use crate::favorites::PinnedSnapshot;
#[cfg(test)]
use crate::input::InputMode;
#[cfg(test)]
use crate::views::stack_view::{
    ChunkState, CollectionId, EntryIdx, ExpansionPhase, FieldIdx, FrameId, NavigationPathBuilder,
    PathSegment, RenderCursor, StaticFieldIdx, ThreadId, VarIdx, compute_chunk_ranges,
};

/// How long a transient status message (e.g. "Terminal too narrow")
/// outranks the latest session warning on the status bar (TUI-13).
const STATUS_TTL: Duration = Duration::from_secs(3);

/// How often a running walker's progress counter may force a repaint.
///
/// The counter is an animation, not a mutation: 4 Hz reads as live to a human,
/// while the 60 Hz the tick loop would otherwise demand pins the event loop
/// against a console flush that costs ~80 ms under walker load on Windows.
const WALKER_PROGRESS_REDRAW_INTERVAL: Duration = Duration::from_millis(250);

/// Minimum terminal width to show the favorites panel.
const MIN_WIDTH_FAVORITES_PANEL: u16 = 120;

/// Which panel currently holds keyboard focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    ThreadList,
    StackFrames,
    Favorites,
}

/// Action returned by `App::handle_input` to drive the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    Continue,
    Quit,
}

/// Top-level TUI application state.
pub struct App<E: NavigationEngine> {
    engine: Arc<E>,
    thread_list: ThreadListState,
    focus: Focus,
    filename: String,
    /// Total thread count, captured once at construction (threads never change).
    thread_count: usize,
    /// Preview state shown in the stack panel while focus is on thread list.
    preview_stack_state: StackState,
    /// Stack frame state — `Some` when a thread is entered, `None` otherwise.
    stack_state: Option<StackState>,
    /// Serial of the thread whose stack is in `stack_state`.
    stack_thread_serial: Option<u32>,
    /// In-flight async job state: pending expansions, pending page loads
    /// (both regular and pinned-snapshot), and the background-job spawner.
    async_ops: AsyncOps,
    /// Warnings accumulated during the session (e.g. unresolved string backing arrays).
    warnings: WarningLog,
    /// Timestamp of the last periodic memory log emission.
    last_memory_log: Instant,
    /// Pinned items in the favorites panel.
    pinned: Vec<PinnedItem>,
    /// ratatui list state for the favorites panel scroll position.
    favorites_list_state: FavoritesPanelState,
    /// Focus before entering `Focus::Favorites`, restored on `Esc` / `F`.
    prev_focus: Focus,
    /// Transient status bar message (e.g. "Terminal too narrow").
    ui_status: Option<String>,
    /// When `ui_status` was last set — drives transient-status expiry.
    ui_status_since: Option<Instant>,
    /// Terminal width as of the last render call.
    last_area_width: u16,
    /// Whether the keyboard shortcut help panel is visible.
    show_help: bool,
    /// Whether object IDs are displayed in stack frame rows.
    show_object_ids: bool,
    /// In-progress go-to-pin navigation state (async walk deferred).
    pending_navigation: Option<PendingNavigation>,
    /// Consolidated status-bar spinner. State and timer are written only by
    /// `update_spinner_state` (once per tick) and by the two nav-cancel sites
    /// via `Spinner::clear` (Escape, thread switch); `render` advances the
    /// animation frame.
    spinner: Spinner,
    /// Earliest instant the preview may be refreshed after a selection change.
    preview_dirty_since: Option<Instant>,
    /// Instant of the last repaint requested by a running walker's progress
    /// counter, or `None` while no walker is active. Doubles as the "a walker
    /// was active last tick" flag, so both edges are detectable.
    last_walker_redraw: Option<Instant>,
    /// Last-seen engine status-bar inputs, for the dirty-flag's engine-edge
    /// detection (R1).
    last_status_key: Option<layout::EngineStatusKey>,
    /// Active keyboard layout mapping for configurable key bindings.
    keymap: Keymap,
}

impl<E: NavigationEngine> App<E> {
    /// Constructs the app from a ready engine. Loads thread list immediately.
    /// Uses the production [`ThreadPoolSpawner`].
    pub fn new(engine: E, filename: String, keymap: Keymap) -> Self {
        Self::with_spawner(engine, filename, keymap, Arc::new(ThreadPoolSpawner::new()))
    }

    /// Like [`App::new`] but with an injected spawner. Async tests pass a
    /// [`spawner::ManualSpawner`] to drive background work deterministically.
    ///
    /// # Parameters
    /// * `engine: E` — the ready navigation engine.
    /// * `filename: String` — dump filename, shown in the status bar.
    /// * `keymap: Keymap` — key bindings.
    /// * `spawner: Arc<dyn TaskSpawner>` — background-job spawner.
    pub fn with_spawner(
        engine: E,
        filename: String,
        keymap: Keymap,
        spawner: Arc<dyn TaskSpawner>,
    ) -> Self {
        let engine = Arc::new(engine);
        let threads = engine.list_threads();
        let thread_count = threads.len();
        let mut warnings = WarningLog::default();
        for w in engine.warnings() {
            warnings.add(format!("[load] {w}"));
        }
        let mut thread_list = ThreadListState::new(threads);
        thread_list.set_visible_height(0);
        let preview_frames = thread_list
            .selected_serial()
            .map(|serial| engine.get_stack_frames(serial))
            .unwrap_or_default();
        let mut preview_stack_state = StackState::new(preview_frames);
        preview_stack_state.set_visible_height(0);
        Self {
            engine,
            thread_list,
            focus: Focus::ThreadList,
            filename,
            thread_count,
            preview_stack_state,
            stack_state: None,
            stack_thread_serial: None,
            async_ops: AsyncOps::new(spawner),
            warnings,
            last_memory_log: Instant::now(),
            pinned: Vec::new(),
            favorites_list_state: FavoritesPanelState::default(),
            prev_focus: Focus::ThreadList,
            ui_status: None,
            ui_status_since: None,
            last_area_width: 0,
            show_help: false,
            show_object_ids: false,
            pending_navigation: None,
            spinner: Spinner::new(),
            preview_dirty_since: None,
            last_walker_redraw: None,
            last_status_key: None,
            keymap,
        }
    }

    /// Sets a transient status bar message and stamps its creation time.
    ///
    /// # Parameters
    /// * `msg: String` — the message to display on the status bar.
    fn set_status(&mut self, msg: String) {
        self.ui_status = Some(msg);
        self.ui_status_since = Some(Instant::now());
    }

    /// Drops the transient status once its TTL has elapsed. Returns `true` on
    /// the tick that clears it — the one draw that erases the message. Without
    /// this, an expired message would stay on screen: the status line is only
    /// re-derived on a draw, and a draw only happens when something is dirty.
    fn expire_transient_status(&mut self) -> bool {
        if self
            .ui_status_since
            .is_some_and(|since| since.elapsed() >= STATUS_TTL)
        {
            self.ui_status = None;
            self.ui_status_since = None;
            return true;
        }
        false
    }

    /// Processes one input event and returns the next `AppAction`.
    pub fn handle_input(&mut self, event: InputEvent) -> AppAction
    where
        E: Send + Sync + 'static,
    {
        if event == InputEvent::ToggleHelp {
            self.show_help = !self.show_help;
            return AppAction::Continue;
        }
        match self.focus {
            Focus::ThreadList => self.handle_thread_list_input(event),
            Focus::StackFrames => self.handle_stack_frames_input(event),
            Focus::Favorites => self.handle_favorites_input(event),
        }
    }
}

#[cfg(test)]
mod tests;
