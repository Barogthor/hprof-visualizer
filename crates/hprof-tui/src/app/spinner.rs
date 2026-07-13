//! Status-bar spinner state machine — single source of truth.
//!
//! [`Spinner::recompute`] is the sole authority over `state` and the
//! `loading_until` minimum-display timer: it runs once per tick, after the
//! polls, and derives the state from the app's pending work. Handlers never
//! write the state directly; the only exception is explicit user cancellation
//! (Escape), which calls [`Spinner::clear`].

use std::time::{Duration, Instant};

use hprof_engine::NavigationEngine;

use super::App;

/// Minimum time the spinner stays visible once shown, preventing
/// sub-frame flicker for operations that complete shortly after
/// the threshold.
const MINIMUM_SPINNER_DURATION: Duration = Duration::from_millis(400);

/// Status bar spinner state — mutual exclusion by construction.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SpinnerState {
    Idle,
    Resolving,
    NavigatingToPin,
}

/// Consolidated spinner state: displayed phase, animation frame, and the
/// anti-flicker minimum-display timer.
pub(crate) struct Spinner {
    /// Current displayed phase; sole authority is [`Spinner::recompute`].
    state: SpinnerState,
    /// Animation frame counter, advanced once per render while non-Idle.
    tick: u8,
    /// Earliest instant at which the spinner may be hidden after going
    /// non-Idle. Armed on `Idle → non-Idle`; reset to `None` on return
    /// to `Idle`.
    loading_until: Option<Instant>,
}

impl Spinner {
    /// Creates an idle spinner with no timer armed.
    pub(crate) fn new() -> Self {
        Self {
            state: SpinnerState::Idle,
            tick: 0,
            loading_until: None,
        }
    }

    /// Sole authority for `state` + `loading_until`. Arms the minimum-display
    /// timer on any `Idle → non-Idle` transition; clears it when work is done
    /// and the timer has expired. Call once per tick after the polls.
    ///
    /// # Parameters
    /// * `nav_active: bool` — a go-to-pin walk is in progress.
    /// * `has_loading: bool` — some pending operation crossed the loading
    ///   threshold.
    pub(crate) fn recompute(&mut self, nav_active: bool, has_loading: bool) {
        let prev = self.state;

        // NavigatingToPin takes priority over Resolving.
        let computed = if nav_active {
            SpinnerState::NavigatingToPin
        } else if has_loading {
            SpinnerState::Resolving
        } else {
            SpinnerState::Idle
        };

        let timer_active = self.loading_until.is_some_and(|t| Instant::now() < t);

        if computed != SpinnerState::Idle {
            if prev == SpinnerState::Idle {
                self.loading_until = Some(Instant::now() + MINIMUM_SPINNER_DURATION);
                self.tick = 0;
            }
            self.state = computed;
        } else if timer_active {
            // Work done but the minimum display has not expired — hold the
            // current frame. It may be non-Idle from a normal timer arm, or
            // already Idle if Escape explicitly cleared it; either renders
            // correctly as-is.
        } else {
            self.state = SpinnerState::Idle;
            self.loading_until = None;
        }
    }

    /// Advances the animation frame; call once per render while non-Idle.
    pub(crate) fn advance(&mut self) {
        if self.state != SpinnerState::Idle {
            self.tick = self.tick.wrapping_add(1);
        }
    }

    /// Immediate reset of state, frame counter and timer. For explicit user
    /// cancellation (Escape), where holding the minimum display would read as
    /// a stuck spinner rather than anti-flicker.
    pub(crate) fn clear(&mut self) {
        self.state = SpinnerState::Idle;
        self.tick = 0;
        self.loading_until = None;
    }

    /// The currently displayed phase.
    pub(crate) fn state(&self) -> SpinnerState {
        self.state
    }

    /// The animation frame counter.
    pub(crate) fn tick(&self) -> u8 {
        self.tick
    }

    /// Whether the spinner is animating, i.e. the status bar must be repainted
    /// every tick to advance the braille frame.
    pub(crate) fn is_animating(&self) -> bool {
        self.state != SpinnerState::Idle
    }

    /// Forces a phase. Test-only: production state is owned by
    /// [`Spinner::recompute`] and [`Spinner::clear`].
    #[cfg(test)]
    pub(crate) fn force_state(&mut self, state: SpinnerState) {
        self.state = state;
    }

    /// Expires the minimum-display timer so the next `recompute` may hide the
    /// spinner immediately. Test-only.
    #[cfg(test)]
    pub(crate) fn expire_min_display(&mut self) {
        self.loading_until = Some(Instant::now() - Duration::from_millis(1));
    }

    /// The armed minimum-display timer, if any. Test-only: production code
    /// never inspects the timer directly, only [`Spinner::recompute`] does.
    #[cfg(test)]
    pub(crate) fn loading_until(&self) -> Option<Instant> {
        self.loading_until
    }
}

impl<E: NavigationEngine> App<E> {
    /// Recomputes the spinner once per tick, after the polls (`run_loop` step 4).
    ///
    /// Returns whether the displayed phase changed. A phase change alters the
    /// status bar (and the help-bar context), so it is a redraw source; the
    /// per-frame animation of an unchanged phase is reported separately by
    /// [`Spinner::is_animating`].
    pub(super) fn update_spinner_state(&mut self) -> bool {
        let nav_active = self.pending_navigation.is_some();
        let has_loading = self.has_loading_shown_pending();
        let before = self.spinner.state();
        self.spinner.recompute(nav_active, has_loading);
        self.spinner.state() != before
    }
}
