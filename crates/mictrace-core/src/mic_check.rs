//! Per-channel mic-check tri-state (spec/04-data-model.md §4.2, spec/05
//! §5.6, TODO M5.10).
//!
//! > `Channel ... mic_check: Unchecked | Checked { by, at } | Attention`
//! > (spec/04 §4.1)
//!
//! > States: `Unchecked -> Checked { by: ClientName, at: SampleTime }`; a
//! > third state `Attention` marks "checked but has an issue".
//! > "Start mic check" resets all (or one group) to `Unchecked`; a progress
//! > bar shows checked/total. Any client with `mark` permission can check;
//! > state syncs live.
//! > History: last N mic-check sessions with timestamps land in the
//! > Notebook automatically ("Mic check complete 18/18 -- 19:42:05").
//! > (spec/04 §4.2)
//!
//! ## Tap semantics (this task's design decision)
//! Spec/05 §5.6 names the two keyboard actions a mic-check card responds to
//! ("space = check", "a = attention") but not what a *repeated* tap of the
//! same action does. This module resolves that:
//! - [`toggle_checked`] is the "space"/primary-tap action: `Unchecked` or
//!   `Attention` -> `Checked`; an already-`Checked` state goes back to
//!   `Unchecked` -- a plain toggle, so a mis-tap has an undo without
//!   reaching for the group/all reset control.
//! - [`attention`] ("a") always sets `Attention` outright, regardless of the
//!   current state -- flagging an issue is never a toggle (there's no
//!   meaningful "un-flag" gesture that isn't itself "recheck it", i.e.
//!   [`toggle_checked`] or a reset).

use serde::{Deserialize, Serialize};

use crate::alerts::SampleTime;

/// spec/04 §4.2's tri-state, field-for-field with `mictrace_proto::
/// CheckState`'s wire mirror (`crate::wire::mic_check_state_to_proto`/
/// `_from_proto`) -- a plain core type, not `#[non_exhaustive]`, matching
/// every other domain enum in this crate (`crate::alerts::AlertStatus`,
/// `crate::marked_events::FaultClass`, ...): only the wire-facing proto
/// mirror needs forward-compat tolerance.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum CheckState {
    #[default]
    Unchecked,
    Checked {
        by: String,
        at: SampleTime,
    },
    Attention,
}

/// The "space"/primary-tap action (spec/05 §5.6) -- see this module's
/// top-of-file doc comment for the toggle-vs-outright-set design decision.
pub fn toggle_checked(current: &CheckState, by: String, at: SampleTime) -> CheckState {
    match current {
        CheckState::Checked { .. } => CheckState::Unchecked,
        CheckState::Unchecked | CheckState::Attention => CheckState::Checked { by, at },
    }
}

/// The "a" action (spec/05 §5.6): always sets `Attention` outright.
pub fn attention() -> CheckState {
    CheckState::Attention
}

/// spec/04 §4.2's progress bar: "checked/total". `done` counts every
/// channel *not* `Unchecked` -- `Attention` is "checked but has an issue"
/// per spec's own definition, i.e. still a completed check, not a pending
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

impl Progress {
    /// `total == 0` (no channels in scope) is never "complete" -- there is
    /// nothing to report finishing, same "empty scope never claims success"
    /// convention `mictrace_core::groups::apply_snapshot`'s "empty members
    /// list is a no-op" already follows for a similarly degenerate input.
    pub fn is_complete(&self) -> bool {
        self.total > 0 && self.done == self.total
    }
}

/// Computes [`Progress`] over `states` -- the whole project for the global
/// progress readout, or a group's member subset for a scoped one (the
/// caller filters; this function doesn't know about groups, keeping it
/// single-purpose).
pub fn progress<'a>(states: impl IntoIterator<Item = &'a CheckState>) -> Progress {
    let mut total = 0usize;
    let mut done = 0usize;
    for state in states {
        total += 1;
        if !matches!(state, CheckState::Unchecked) {
            done += 1;
        }
    }
    Progress { done, total }
}

/// spec/04 §4.2's auto Notebook entry on a completed mic-check session
/// ("Mic check complete 18/18 -- 19:42:05") -- the tracing-hook-until-
/// Notebook precedent (`crate::mic_inventory::mic_swap_note_text`,
/// `crate::groups::snapshot_recall_note_text`'s identical shape; `Notebook`
/// itself lands M5.11). `timestamp` is caller-formatted wall-clock text
/// (e.g. "19:42:05") -- this module has no wall-clock dependency of its own.
pub fn mic_check_complete_note_text(done: usize, total: usize, timestamp: &str) -> String {
    format!("Mic check complete {done}/{total} — {timestamp}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_is_unchecked() {
        assert_eq!(CheckState::default(), CheckState::Unchecked);
    }

    #[test]
    fn toggle_checked_checks_an_unchecked_channel() {
        let next = toggle_checked(&CheckState::Unchecked, "Cole".into(), 480_000);
        assert_eq!(
            next,
            CheckState::Checked {
                by: "Cole".into(),
                at: 480_000
            }
        );
    }

    #[test]
    fn toggle_checked_checks_an_attention_channel() {
        let next = toggle_checked(&CheckState::Attention, "Cole".into(), 480_000);
        assert_eq!(
            next,
            CheckState::Checked {
                by: "Cole".into(),
                at: 480_000
            }
        );
    }

    #[test]
    fn toggle_checked_unchecks_an_already_checked_channel() {
        let current = CheckState::Checked {
            by: "Cole".into(),
            at: 1,
        };
        assert_eq!(
            toggle_checked(&current, "Anyone".into(), 999),
            CheckState::Unchecked
        );
    }

    #[test]
    fn attention_always_sets_attention() {
        assert_eq!(attention(), CheckState::Attention);
    }

    #[test]
    fn progress_counts_checked_and_attention_as_done_unchecked_as_not() {
        let states = [
            CheckState::Unchecked,
            CheckState::Checked {
                by: "A".into(),
                at: 0,
            },
            CheckState::Attention,
            CheckState::Unchecked,
        ];
        let p = progress(states.iter());
        assert_eq!(p, Progress { done: 2, total: 4 });
    }

    #[test]
    fn progress_of_an_empty_scope_is_zero_of_zero_and_not_complete() {
        let p = progress(std::iter::empty());
        assert_eq!(p, Progress { done: 0, total: 0 });
        assert!(!p.is_complete());
    }

    #[test]
    fn progress_is_complete_only_when_every_channel_is_done() {
        assert!(Progress { done: 3, total: 3 }.is_complete());
        assert!(!Progress { done: 2, total: 3 }.is_complete());
    }

    #[test]
    fn mic_check_complete_note_text_names_the_count_and_timestamp() {
        let text = mic_check_complete_note_text(18, 18, "19:42:05");
        assert_eq!(text, "Mic check complete 18/18 — 19:42:05");
    }

    #[test]
    fn check_state_serde_round_trips_every_variant() {
        for state in [
            CheckState::Unchecked,
            CheckState::Checked {
                by: "Cole".into(),
                at: 480_000,
            },
            CheckState::Attention,
        ] {
            let json = serde_json::to_string(&state).expect("serialize");
            let restored: CheckState = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(state, restored);
        }
    }
}
