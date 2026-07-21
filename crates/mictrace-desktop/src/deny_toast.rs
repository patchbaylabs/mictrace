//! Client-mode "you were denied" toast (spec/03 §3.6, TODO M4.9's design
//! decision: "a non-modal, auto-expiring status line/toast ... for ~5 s").
//! Pure view-model logic — no `egui::Context`, no wall-clock reads of its
//! own — same `alerts_panel.rs`/`network_settings.rs` split as everything
//! else in this crate: `app.rs` calls [`DenyToast::observe`] once per frame
//! with `ClientSession::denial_state()`'s monotonically-increasing
//! `denial_count` and [`DenyToast::is_visible`] to decide whether to paint
//! it, both driven by an injected `now: Instant` so this is deterministically
//! testable without a real clock.

use std::time::{Duration, Instant};

/// How long a denial toast stays visible after it (re-)appears — the design
/// decision's "~5 s".
pub const TOAST_DURATION: Duration = Duration::from_secs(5);

/// Tracks which `denial_count` this toast last showed, and when.
/// `app.rs` holds one of these per active client connection (a fresh
/// `MictraceApp::start_client_connect` naturally starts with a fresh
/// `default()`, same as every other per-connection UI-side scratch field in
/// this crate).
#[derive(Debug, Default)]
pub struct DenyToast {
    shown_count: u64,
    shown_at: Option<Instant>,
}

impl DenyToast {
    /// Called every UI frame with the live session's current
    /// `denial_count`: a count that differs from what this toast last
    /// showed (in either direction — see this struct's doc comment) resets
    /// the visible window to a fresh [`TOAST_DURATION`] starting at `now`,
    /// so a second denial arriving mid-toast restarts the clock rather than
    /// letting the first one's timer cut the new message off early.
    ///
    /// `denial_count` can go *down* too — `ClientSession`'s `DenialState`
    /// resets to `0` on every fresh `Welcome` (TODO M4.9's
    /// reconnect-re-enables-affordances heuristic). That still registers
    /// here as "changed" and starts a visible window, but with no message
    /// to show (`denial_state().last_message` is `None` right after that
    /// same reset) — [`DenyToast::is_visible`] alone doesn't render
    /// anything; the caller only paints when it's visible *and*
    /// `last_message` is `Some`, so this reset case is a harmless
    /// non-event that self-corrects the moment a real denial happens.
    pub fn observe(&mut self, denial_count: u64, now: Instant) {
        if denial_count != self.shown_count {
            self.shown_count = denial_count;
            self.shown_at = Some(now);
        }
    }

    /// Whether the toast should be visible right now — within
    /// [`TOAST_DURATION`] of the last count change [`observe`](Self::observe)
    /// saw. `false` before the first `observe` call ever runs (`shown_at`
    /// still `None`).
    pub fn is_visible(&self, now: Instant) -> bool {
        self.shown_at
            .is_some_and(|shown_at| now.duration_since(shown_at) < TOAST_DURATION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_toast_is_never_visible() {
        let toast = DenyToast::default();
        assert!(!toast.is_visible(Instant::now()));
    }

    #[test]
    fn observing_a_new_count_becomes_visible_immediately() {
        let mut toast = DenyToast::default();
        let now = Instant::now();
        toast.observe(1, now);
        assert!(toast.is_visible(now));
    }

    #[test]
    fn stays_visible_until_just_before_the_duration_elapses() {
        let mut toast = DenyToast::default();
        let now = Instant::now();
        toast.observe(1, now);
        assert!(toast.is_visible(now + TOAST_DURATION - Duration::from_millis(1)));
    }

    #[test]
    fn expires_at_and_after_the_duration() {
        let mut toast = DenyToast::default();
        let now = Instant::now();
        toast.observe(1, now);
        assert!(!toast.is_visible(now + TOAST_DURATION));
        assert!(!toast.is_visible(now + TOAST_DURATION + Duration::from_secs(1)));
    }

    #[test]
    fn observing_the_same_count_again_does_not_restart_the_timer() {
        let mut toast = DenyToast::default();
        let now = Instant::now();
        toast.observe(1, now);
        // A later frame, same count (no new denial) -- must not push the
        // expiry out.
        toast.observe(1, now + Duration::from_secs(3));
        assert!(!toast.is_visible(now + TOAST_DURATION));
    }

    #[test]
    fn a_new_count_mid_toast_restarts_the_window() {
        let mut toast = DenyToast::default();
        let now = Instant::now();
        toast.observe(1, now);
        let second_denial_at = now + Duration::from_secs(3);
        toast.observe(2, second_denial_at);
        // Would have expired relative to the *first* denial's window, but
        // must still be visible since the second one restarted the clock.
        assert!(toast.is_visible(now + TOAST_DURATION));
        assert!(toast.is_visible(second_denial_at + TOAST_DURATION - Duration::from_millis(1)));
        assert!(!toast.is_visible(second_denial_at + TOAST_DURATION));
    }

    #[test]
    fn a_count_moving_backward_still_registers_as_a_change() {
        // `DenialState::denial_count` resets to 0 on a fresh `Welcome`
        // (reconnect) -- this struct's own doc comment covers why that's a
        // harmless non-event rather than something worth special-casing
        // here (the caller gates rendering on `last_message` too).
        let mut toast = DenyToast::default();
        let now = Instant::now();
        toast.observe(3, now);
        toast.observe(0, now + Duration::from_secs(1));
        assert!(toast.is_visible(now + Duration::from_secs(1)));
    }
}
