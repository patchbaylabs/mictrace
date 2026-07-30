//! `[Contribute…]` dialog (spec/08-fault-detection.md §8.6 "Consent UX",
//! spec/05-desktop-ui.md §5.8/§5.3, TODO M5.14): the consent-gated
//! `*.mtfixture` export dialog, opened from an alert row or a marked-event
//! row in the alerts panel. Pure dialog state + a thin `show()` painter
//! (mirrors `alerts_panel.rs`'s own ViewModel split) — `app.rs` gathers the
//! live session data into a [`ContributePrefill`] (already PII-stripped
//! through `mictrace_core::mtfixture::sanitize_mic`) and owns the actual
//! `Bundle::build`/Save-As/background-write plumbing, the same shape
//! `export_fd_capture` already established for the FD-capture "Export WAV"
//! button.
//!
//! **Server mode only** — matches `ExportFdCapture`'s own precedent
//! exactly (`app.rs`'s `apply_network_alert_action` doc comment): Stream A
//! needs the local `ReplayStore`, which doesn't exist client-side, and
//! keeping the whole feature server-only (rather than splitting Stream B
//! out as client-legal) is the simplest reading of that precedent.
//!
//! **Listen-through, concretely**: spec/08 §8.6 says including audio
//! "forces a listen-through of the exact clip... before export enables".
//! This build reuses the exact same solo-then-seek pairing the alerts
//! panel's own "▶ replay" action already uses (`AlertAction::ReplayJump`,
//! `app.rs`) to start playing the exact exported range — per
//! `mictrace_engine::transport`'s own documented behavior, a seek away
//! from Live starts playback immediately. Clicking "▶ Play exact clip"
//! (which *is* that solo+seek) is what satisfies
//! [`mictrace_core::mtfixture::ConsentState::mark_listened`] — i.e. this
//! gates on having *triggered* playback of the exact range, not on
//! observing playback run to completion (spec's own "at minimum" bar);
//! tracking completion would need per-frame transport-position polling
//! this dialog doesn't do. Documented scope cut, not a shortcut taken
//! silently.

use std::ops::Range;

use mictrace_core::marked_events::{FeatureSample, MarkedEventId};
use mictrace_core::mtfixture::{ConsentState, Source, TelemetryEntry};

use crate::md3;

/// Which live event this dialog is exporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributeSubject {
    Alert(u64),
    Mark(MarkedEventId),
}

/// Everything gathered once, when the dialog opens, from the live session
/// — already PII-stripped (`mic` has already passed through
/// `mictrace_core::mtfixture::sanitize_mic`; `channel_display` is a bare
/// channel number, never the channel's name).
#[derive(Debug, Clone)]
pub struct ContributePrefill {
    pub channel: u32,
    pub channel_display: String,
    pub mic: String,
    pub fault_class: Option<String>,
    pub source: Source,
    pub sample_rate: u32,
    pub features: Vec<FeatureSample>,
    pub telemetry: Vec<TelemetryEntry>,
    /// The exact range Stream A audio (and the listen-through) covers —
    /// an alert's `replay_range` or a mark's `range` (spec/04 §4.3/§4.8).
    pub range: Range<u64>,
}

/// License choices offered in the dialog — spec/08 §8.6's "license grant
/// (CC0 | CC-BY-4.0)".
pub const LICENSE_CHOICES: [&str; 2] = ["CC0", "CC-BY-4.0"];

pub struct ContributeDialogState {
    pub subject: Option<ContributeSubject>,
    pub prefill: Option<ContributePrefill>,
    pub consent: ConsentState,
    pub license: String,
    pub contributor: String,
}

impl Default for ContributeDialogState {
    fn default() -> Self {
        Self {
            subject: None,
            prefill: None,
            consent: ConsentState::default(),
            license: LICENSE_CHOICES[0].to_string(),
            contributor: String::new(),
        }
    }
}

impl ContributeDialogState {
    /// Opens (or replaces) the dialog for a freshly gathered prefill — a
    /// fresh `ConsentState` every time, per `reset_for_new_clip`'s own doc
    /// comment: a listen-through of a *different* clip must never silently
    /// satisfy this one's gate, and re-clicking `[Contribute…]` while the
    /// dialog is already open for a different alert/mark is exactly that
    /// case.
    pub fn open(&mut self, subject: ContributeSubject, prefill: ContributePrefill) {
        self.subject = Some(subject);
        self.prefill = Some(prefill);
        self.consent = ConsentState::default();
    }

    pub fn close(&mut self) {
        self.subject = None;
        self.prefill = None;
    }

    pub fn is_open(&self) -> bool {
        self.subject.is_some()
    }
}

/// Actions the dialog produces this frame — `show()` collects clicks into
/// this rather than mutating session state itself, same split
/// `alerts_panel::show`'s `AlertAction` follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributeDialogAction {
    /// "▶ Play exact clip" — see this module's doc comment for exactly
    /// what "listen-through" means in this build.
    PlayExactClip,
    /// "Export…" — only reachable once `ConsentState::can_export()` is
    /// true (the button is disabled otherwise, defense in depth alongside
    /// `app.rs` re-checking before it writes anything).
    Export,
    Cancel,
}

/// Renders the dialog if open; no-op (empty result) otherwise. `ui.ctx()`-
/// style egui `Window`, not a deferred OS viewport — the same "sidebar
/// panel/simple dialog stays inline in the Main Window" precedent
/// `alerts_panel.rs`'s own module doc comment set (spec/05 §5.1 reserves
/// separate OS windows for Patch Editor/Settings/Diagnostics-class
/// screens, not small modal dialogs).
pub fn show(ctx: &egui::Context, state: &mut ContributeDialogState) -> Vec<ContributeDialogAction> {
    let mut actions = Vec::new();
    let Some(prefill) = state.prefill.clone() else {
        return actions;
    };

    let mut open = true;
    md3::dialog("Contribute…")
        .id(egui::Id::new("contribute-dialog"))
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(format!("Channel {}", prefill.channel_display));
            if !prefill.mic.is_empty() && prefill.mic != "unknown" {
                ui.small(format!("Mic: {}", prefill.mic));
            }
            match &prefill.fault_class {
                Some(class) => {
                    ui.small(format!("Class: {class}"));
                }
                None => {
                    ui.small("Class: unclassified");
                }
            }
            ui.separator();

            let mut include_audio = state.consent.include_audio();
            // A form choice reviewed as part of the whole dialog, not an
            // immediate-effect state — checkbox, not switch (X.39).
            if ui
                .add(md3::checkbox(
                    &mut include_audio,
                    "Include audio (Stream A)",
                ))
                .changed()
            {
                state.consent.set_include_audio(include_audio);
            }

            if include_audio {
                ui.small(
                    "Full-audio fixtures must come from a rights-safe source (bench recordings, \
                     mic checks) — never a live show's performance audio.",
                );
                // A secondary action with a visible boundary, not the
                // dialog's one recommended action (that's Export) — outlined
                // (X.39).
                if md3::outlined_button(ui, "▶ Play exact clip").clicked() {
                    actions.push(ContributeDialogAction::PlayExactClip);
                }
                if state.consent.listened_through() {
                    ui.small("Played ✓");
                } else {
                    ui.small("Play the exact clip above before you can affirm rights.");
                }
                let mut affirmed = state.consent.rights_affirmed();
                if ui
                    .add_enabled(
                        state.consent.rights_affirmable(),
                        md3::checkbox(&mut affirmed, "I have the right to share this recording"),
                    )
                    .changed()
                {
                    state.consent.set_rights_affirmed(affirmed);
                }
            } else {
                ui.small(
                    "Feature-only (default): the 1 Hz feature series and telemetry context, no \
                     raw audio.",
                );
            }
            ui.separator();

            ui.horizontal(|ui| {
                ui.label("License:");
                md3::select(ui, "contribute-license", state.license.clone()).show_ui(ui, |ui| {
                    for choice in LICENSE_CHOICES {
                        ui.selectable_value(&mut state.license, choice.to_string(), choice);
                    }
                });
            });
            ui.horizontal(|ui| {
                ui.label("Contributor handle (optional):");
                ui.text_edit_singleline(&mut state.contributor);
            });
            ui.separator();
            ui.small(
                "Writes a *.mtfixture file to disk — nothing is ever uploaded. See CONTRIBUTING \
                 for how to submit it to mictrace-fixtures.",
            );

            ui.horizontal(|ui| {
                // The one recommended action in this dialog -- Filled
                // (X.39). `add_enabled` still gates it on `can_export()`;
                // `ui.scope`'s enabled flag dims whatever's inside via
                // `Visuals::disabled_alpha` regardless of which widget it
                // wraps.
                ui.add_enabled_ui(state.consent.can_export(), |ui| {
                    if md3::filled_button(ui, "Export…").clicked() {
                        actions.push(ContributeDialogAction::Export);
                    }
                });
                if md3::text_button(ui, "Cancel").clicked() {
                    actions.push(ContributeDialogAction::Cancel);
                }
            });
        });

    if !open {
        actions.push(ContributeDialogAction::Cancel);
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefill() -> ContributePrefill {
        ContributePrefill {
            channel: 3,
            channel_display: "Ch 4".to_string(),
            mic: "DPA 4061".to_string(),
            fault_class: None,
            source: mictrace_core::mtfixture::source_from_mark(),
            sample_rate: 48_000,
            features: Vec::new(),
            telemetry: Vec::new(),
            range: 0..48_000,
        }
    }

    #[test]
    fn open_resets_consent_state_even_across_two_different_subjects() {
        let mut state = ContributeDialogState::default();
        state.open(ContributeSubject::Alert(1), prefill());
        state.consent.set_include_audio(true);
        state.consent.mark_listened();
        state.consent.set_rights_affirmed(true);
        assert!(state.consent.can_export());

        // Re-opening for a different subject (e.g. clicking Contribute on
        // a second alert while the dialog is still open) must not inherit
        // the previous clip's listen-through/affirmation.
        state.open(ContributeSubject::Mark(7), prefill());
        assert!(!state.consent.listened_through());
        assert!(!state.consent.rights_affirmed());
        assert_eq!(state.subject, Some(ContributeSubject::Mark(7)));
    }

    #[test]
    fn close_clears_subject_and_prefill() {
        let mut state = ContributeDialogState::default();
        state.open(ContributeSubject::Alert(1), prefill());
        assert!(state.is_open());
        state.close();
        assert!(!state.is_open());
        assert!(state.prefill.is_none());
    }

    #[test]
    fn default_license_is_cc0() {
        let state = ContributeDialogState::default();
        assert_eq!(state.license, "CC0");
    }
}
