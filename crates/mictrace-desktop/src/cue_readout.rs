//! Transport-strip live-cue readout (spec/05-desktop-ui.md §5.4, spec/03-
//! network-protocol.md §3.8, TODO M5.15): "the most recent `/mictrace/cue`
//! name, rendered mini beside the LTC readout, dimmed once stale (> 2 min
//! since the last `CueFired`) — the A2 always knows what cue is live without
//! looking at the A1's desk." Pure view-model, no egui — same
//! `ltc_window::build_ltc_readout` convention this crate uses everywhere a
//! transport-strip mini readout needs testable formatting logic.

use std::time::{Duration, Instant};

/// spec/05 §5.4's staleness threshold.
const STALE_AFTER: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq)]
pub enum CueReadoutState {
    /// No `/mictrace/cue` has ever arrived this session — nothing is
    /// painted (unlike the LTC readout, there is no "no signal" dash state
    /// to show for a feature that's simply never been used).
    None,
    /// Within [`STALE_AFTER`] of the last `CueFired`.
    Fresh,
    /// Past [`STALE_AFTER`] — still shown, dimmed, per spec (never cleared
    /// outright: the A2 should still be able to see the last cue that
    /// fired, just know it's old).
    Stale,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CueReadoutVm {
    pub state: CueReadoutState,
    /// The cue name, empty when `state` is `None`.
    pub text: String,
}

/// Builds the readout from `MictraceApp::last_cue` (`(name, source,
/// received_at)` — `source` isn't rendered here, only used upstream for the
/// Notebook author). `now` is a plain parameter (not `Instant::now()`
/// internally) so this stays deterministically testable, same convention
/// `ltc_window`'s age-label helpers already follow.
pub fn build_cue_readout(
    last_cue: Option<&(String, String, Instant)>,
    now: Instant,
) -> CueReadoutVm {
    let Some((name, _source, at)) = last_cue else {
        return CueReadoutVm {
            state: CueReadoutState::None,
            text: String::new(),
        };
    };
    let state = if now.saturating_duration_since(*at) > STALE_AFTER {
        CueReadoutState::Stale
    } else {
        CueReadoutState::Fresh
    };
    CueReadoutVm {
        state,
        text: name.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_cue_yet_is_none() {
        let vm = build_cue_readout(None, Instant::now());
        assert_eq!(vm.state, CueReadoutState::None);
        assert_eq!(vm.text, "");
    }

    #[test]
    fn a_recent_cue_is_fresh() {
        let now = Instant::now();
        let cue = ("12".to_string(), "console".to_string(), now);
        let vm = build_cue_readout(Some(&cue), now);
        assert_eq!(vm.state, CueReadoutState::Fresh);
        assert_eq!(vm.text, "12");
    }

    #[test]
    fn just_under_the_threshold_is_still_fresh() {
        let at = Instant::now();
        let cue = ("12".to_string(), "console".to_string(), at);
        let now = at + STALE_AFTER - Duration::from_millis(1);
        let vm = build_cue_readout(Some(&cue), now);
        assert_eq!(vm.state, CueReadoutState::Fresh);
    }

    #[test]
    fn past_the_threshold_is_stale_but_still_shows_the_name() {
        let at = Instant::now();
        let cue = ("12".to_string(), "console".to_string(), at);
        let now = at + STALE_AFTER + Duration::from_secs(1);
        let vm = build_cue_readout(Some(&cue), now);
        assert_eq!(vm.state, CueReadoutState::Stale);
        assert_eq!(vm.text, "12");
    }
}
