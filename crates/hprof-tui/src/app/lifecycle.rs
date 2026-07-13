//! Terminal setup/teardown and the top-level event loop.
//!
//! [`run_tui`] is the crate's public entry point: it prepares the terminal
//! (raw mode, alternate screen, Kitty keyboard protocol) and hands off to
//! [`run_loop`], which drives the 16ms input/poll/render cycle (60 fps
//! target, NFR4) and redraws only on the ticks something changed — an input
//! was translated, a resize arrived, or [`App::poll_cycle`] reported a
//! mutation (TUI-06). [`TerminalGuard`] restores terminal state on return or
//! panic via `Drop`.

use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, KeyEventKind};
use hprof_engine::NavigationEngine;
use ratatui::{Terminal, backend::CrosstermBackend};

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
    // The first frame always draws.
    let mut dirty = true;

    loop {
        // 1. Input — Escape clears pending nav before polls can resume.
        if event::poll(Duration::from_millis(16))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if let Some(ev) = input::from_key(key, &app.keymap, app.input_mode()) {
                        // A translated input ⇒ redraw, without presuming what
                        // the handler did with it: the flag is conservative by
                        // design (TUI-06).
                        dirty = true;
                        if app.handle_input(ev) == AppAction::Quit {
                            return Ok(());
                        }
                    }
                }
                // Without this arm a resize would never be repainted — today it
                // only is because the draw is unconditional.
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }

        // 2. Polls, nav resume, spinner, preview — after input, by contract.
        dirty |= app.poll_cycle();

        // 3. Render, only when something changed (TUI-06).
        if dirty {
            terminal.draw(|f| app.render(f))?;
            dirty = false;
        }
    }
}

impl<E: NavigationEngine + Send + Sync + 'static> App<E> {
    /// One poll cycle: drains finished background work, resumes a cap-yielded
    /// navigation, expires the transient status, and recomputes the spinner.
    /// Runs AFTER input handling — an Escape must be able to cancel a deferred
    /// walk before a poll resumes it. Extracted from `run_loop` so tests can
    /// execute the real ordering instead of replicating it.
    ///
    /// Returns whether anything changed that the next frame would show — the
    /// dirty-flag's poll-side half (TUI-06). Every step is accumulated with
    /// `|=`, never `||`: each one mutates and must always run.
    pub(super) fn poll_cycle(&mut self) -> bool {
        self.engine.drain_walkers();
        let mut dirty = self.poll_expansions();
        dirty |= self.poll_pages();
        dirty |= self.resume_continue_navigation();
        dirty |= self.expire_transient_status();
        dirty |= self.update_spinner_state();
        dirty |= self.maybe_refresh_preview();
        dirty |= self.spinner.is_animating();
        dirty |= self.current_walker_info().is_some();
        dirty |= self.engine_status_changed();
        dirty
    }
}
