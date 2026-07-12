//! TUI application loop and top-level state machine.
//!
//! `App` owns the navigation engine and all UI state. `run_tui` sets up
//! the terminal and drives the 16ms event loop (60 fps target, NFR4).

mod async_ops;
pub(crate) mod cursor_command;
mod input_favorites;
mod input_stack;
mod input_thread_list;
mod layout;
mod pin_navigation;
mod spawner;
mod spinner;

use std::{
    io,
    sync::Arc,
    time::{Duration, Instant},
};

use async_ops::AsyncOps;
#[cfg(test)]
use async_ops::{
    EXPANSION_LOADING_THRESHOLD, PendingExpansion, PendingPage, SNAPSHOT_CHUNK_PAGE_LIMIT,
};
use crossterm::event::{self, Event, KeyEventKind};
use hprof_engine::NavigationEngine;
use pin_navigation::{AwaitedResource, PendingNavigation};
use ratatui::{Terminal, backend::CrosstermBackend};
use spawner::{TaskSpawner, ThreadPoolSpawner};
use spinner::Spinner;
pub use spinner::SpinnerState;
#[cfg(test)]
use std::sync::mpsc;

use crate::{
    favorites::PinnedItem,
    input::{self, InputEvent},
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
    /// Number of parse warnings, captured once at construction.
    warning_count: usize,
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
    /// Transient status bar message (e.g. "Terminal trop étroit").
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
    /// `update_spinner_state` (once per tick) and by the Escape nav-cancel arm
    /// via `Spinner::clear`; `render` advances the animation frame.
    spinner: Spinner,
    /// Earliest instant the preview may be refreshed after a selection change.
    preview_dirty_since: Option<Instant>,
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
        let warning_count = engine.warnings().len();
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
            warning_count,
            preview_stack_state,
            stack_state: None,
            stack_thread_serial: None,
            async_ops: AsyncOps::new(spawner),
            warnings: WarningLog::default(),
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

/// RAII guard ensuring terminal cleanup on drop, even if a panic occurs.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        let mut stdout = io::stdout();
        // Non-fatal: terminals that don't support Kitty protocol ignore this.
        let _ = crossterm::execute!(stdout, crossterm::event::PopKeyboardEnhancementFlags);
        let _ = crossterm::execute!(
            stdout,
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::cursor::Show,
        );
    }
}

/// Sets up the terminal and runs the TUI event loop.
///
/// Terminal state is always restored on return or panic via [`TerminalGuard`].
///
/// ## Errors
/// Propagates any `io::Error` from terminal setup or the event loop.
pub fn run_tui<E: NavigationEngine + Send + Sync + 'static>(
    engine: E,
    filename: String,
    keymap: Keymap,
) -> io::Result<()> {
    crossterm::terminal::enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = crossterm::execute!(stdout, crossterm::terminal::EnterAlternateScreen) {
        let _ = crossterm::terminal::disable_raw_mode();
        return Err(err);
    }
    // Enable Kitty keyboard protocol for modifier+arrow support (Ctrl+Up/Down).
    // Non-fatal: terminals that don't support it silently ignore the sequence.
    let _ = crossterm::execute!(
        stdout,
        crossterm::event::PushKeyboardEnhancementFlags(
            crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
        ),
    );
    // Guard created before `Terminal::new`: if terminal init fails,
    // raw mode and alternate screen are still restored.
    let _guard = TerminalGuard;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    run_loop(&mut terminal, engine, filename, keymap)
}

fn run_loop<E: NavigationEngine + Send + Sync + 'static>(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    engine: E,
    filename: String,
    keymap: Keymap,
) -> io::Result<()> {
    let mut app = App::new(engine, filename, keymap);

    loop {
        // 1. Input handling — Escape clears pending nav before polls can resume.
        if event::poll(Duration::from_millis(16))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
            && let Some(ev) = input::from_key(key, &app.keymap, app.input_mode())
            && app.handle_input(ev) == AppAction::Quit
        {
            return Ok(());
        }

        // 2. Polls — must run after input so Escape can cancel before resume.
        app.engine.drain_walkers();
        app.poll_expansions();
        app.poll_pages();

        // 3. Resume cap-yielded navigation (AwaitedResource::Continue).
        if app
            .pending_navigation
            .as_ref()
            .is_some_and(|p| p.awaited == AwaitedResource::Continue)
            && let Some(pending) = app.pending_navigation.take()
        {
            app.resume_pending_navigation(pending);
        }

        // 4. Recompute consolidated spinner state once per tick.
        app.update_spinner_state();

        // Debounced synchronous preview refresh (TUI-17).
        app.maybe_refresh_preview();

        // 5. Render.
        terminal.draw(|f| app.render(f))?;
    }
}

#[cfg(test)]
mod tests;
