//! Terminal setup/teardown and the top-level event loop.
//!
//! [`run_tui`] is the crate's public entry point: it prepares the terminal
//! (raw mode, alternate screen, Kitty keyboard protocol) and hands off to
//! [`run_loop`], which drives the 16ms input/poll/render cycle (60 fps
//! target, NFR4). [`TerminalGuard`] restores terminal state on return or
//! panic via `Drop`.

use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyEventKind};
use hprof_engine::NavigationEngine;
use ratatui::{Terminal, backend::CrosstermBackend};

use super::pin_navigation::AwaitedResource;
use super::{App, AppAction};
use crate::{input, keymap::Keymap};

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
