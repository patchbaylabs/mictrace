//! Mic-asset chip + history view (spec/05-desktop-ui.md §5.3): "a
//! **mic-asset chip** (e.g. "H-14") when the channel has a `mic_link` --
//! clicking it opens the asset's history view: fingerprint trend graphs,
//! marked-incident list, and any open advisories." M5.7 landed the data
//! model (`mictrace_core::mic_inventory`'s `MicAsset`/`ShowFingerprint`,
//! drift detection, `evaluate_maintenance_advisories`) and
//! `ChannelEntry::mic_link`, but left "no UI to create/edit assets or set a
//! channel's `mic_link` yet" (`app.rs`'s own `mic_inventory` field doc
//! comment) and advisories "only reach tracing" (`finalize_mic_fingerprints`'s
//! `tracing::warn!`) -- this module is that UI's home.
//!
//! Split as this crate's established convention (`timeline_window.rs`,
//! `telemetry_settings.rs`'s own doc comments): pure, unit-tested logic
//! (chip-label resolution, incident-row extraction, trend normalization)
//! lives here as free functions; `app.rs`'s deferred-viewport closures stay
//! the thin glue wiring them to `MictraceApp`'s state
//! (`Arc<Mutex<..>>`-shared `channels`/`mic_inventory`, `pending_ui_commands`)
//! -- this task's own design brief: "Pure logic ... goes in a helper module
//! with unit tests; painting stays thin." The two `show_*` functions below
//! *do* paint (egui isn't `no_std`/pure), matching `telemetry_settings::show`/
//! `patch_editor::show`'s identical shape (an egui-painting function on top
//! of separately-tested pure helpers) -- "painting stays thin" here means
//! the geometry/mutation logic those paint functions lean on is pulled out
//! and tested, not that this file has zero widget code.
//!
//! **Server-mode only**: `ChannelEntry::mic_link`/`MicInventory` are
//! project-local state, not wire-synced yet (`mic_inventory`'s own doc
//! comment: "There is no UI to create/edit assets or set a channel's
//! `mic_link` yet") -- a client has no way to even know a channel's mic
//! link, so `app.rs::show_network_waveform_window` (the client-mode Timeline
//! window) never calls into this module at all, mirroring that same
//! function's own "**Export is hidden in client mode**" scope-cut precedent
//! rather than rendering a chip that would silently never update.

use mictrace_core::marked_events::{ChannelId, FaultClass, MarkedEvent, SampleTime};
use mictrace_core::mic_inventory::{
    AdvisoryReason, Date, FingerprintStat, MaintenanceAdvisory, MicAsset, MicAssetId, MicInventory,
    ShowFingerprint,
};

use crate::md3;
use crate::theme;
use crate::timeline_window::fault_class_label;

// --- Pure logic (unit-tested below) ----------------------------------------

/// One row in the history view's incident list (spec/05 §5.3:
/// "marked-incident list") -- just enough to render one line per mark; the
/// full `MarkedEvent` (embedded `FeatureSlice`, etc.) stays in
/// `AudioSession::marked_events`, unneeded for this summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncidentRow {
    pub at: SampleTime,
    pub channel: ChannelId,
    pub class: Option<FaultClass>,
}

/// Every `events` entry resolving to `asset` (spec/04 §4.7: "marked
/// incidents count too"), most-recent-first -- the natural read order for an
/// incident list ("what happened lately").
pub fn asset_incidents(events: &[MarkedEvent], asset: MicAssetId) -> Vec<IncidentRow> {
    let mut rows: Vec<IncidentRow> = events
        .iter()
        .filter(|e| e.mic == Some(asset))
        .map(|e| IncidentRow {
            at: e.at,
            channel: e.channel,
            class: e.class,
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.at));
    rows
}

/// Date-stamps every `events` entry resolving to `asset` with `today` --
/// `mictrace_core::mic_inventory::evaluate_maintenance_advisories`'s
/// `marked_dates` parameter wants one resolved calendar `Date` per
/// qualifying mark (this module's own doc comment on why `MarkedEvent`
/// itself can't supply one: it only carries a session-relative sample
/// time). `today` is every entry's date because this v1 wiring has no other
/// calendar anchor for a session-relative sample time -- and it's also the
/// *only* incident data available at all: `AudioSession::marked_events`
/// isn't persisted across shows yet either (`app.rs::build_show_file`'s own
/// "marked_events is left empty" note), so this session's own incidents,
/// dated today, are the complete picture this v1 wiring can offer the
/// marked-incident rule.
pub fn resolve_incident_dates(events: &[MarkedEvent], asset: MicAssetId, today: Date) -> Vec<Date> {
    events
        .iter()
        .filter(|e| e.mic == Some(asset))
        .map(|_| today)
        .collect()
}

/// The Timeline header chip's label (spec/05 §5.3: 'a mic-asset chip (e.g.
/// "H-14") when the channel has a `mic_link`') -- `None` for an unlinked
/// channel, or a `mic_link` pointing at an asset the inventory no longer has
/// (shouldn't happen in practice; stays total rather than panicking).
pub fn chip_label(inventory: &MicInventory, mic_link: Option<MicAssetId>) -> Option<&str> {
    inventory.get(mic_link?).map(|asset| asset.label.as_str())
}

/// One [`FingerprintStat`]'s raw values across `fingerprint`'s show history,
/// oldest-first (matching `MicAsset::fingerprint`'s own storage order) --
/// feed straight into [`normalize_trend`] for plotting.
pub fn trend_values(fingerprint: &[ShowFingerprint], stat: FingerprintStat) -> Vec<f32> {
    fingerprint.iter().map(|fp| stat.pick(fp)).collect()
}

/// Min-max normalizes `values` to `0.0..=1.0` for polyline plotting (spec/05
/// §5.3: "fingerprint trend graphs") -- oldest-first in, oldest-first out,
/// same length. A flat series (every value equal, including the
/// single-value case) reads as a flat *mid-height* line (`0.5`) rather than
/// a divide-by-zero collapsing everything to `0.0`: a mic with zero measured
/// drift should look steady, not like it cratered.
pub fn normalize_trend(values: &[f32]) -> Vec<f32> {
    if values.is_empty() {
        return Vec::new();
    }
    let min = values.iter().copied().fold(f32::INFINITY, f32::min);
    let max = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    if (max - min).abs() < f32::EPSILON {
        return vec![0.5; values.len()];
    }
    values.iter().map(|&v| (v - min) / (max - min)).collect()
}

/// The create-new-asset sub-form's draft state (spec/05 §5.3's "the smallest
/// sane affordance to link/create one"), same mutated-in-place-across-frames
/// shape as `TelemetrySourceForm`/`timeline_window::MarkForm` -- lives on
/// `crate::timeline_window::TimelineDragState` (already the per-channel
/// state `app.rs` clones in/out of the Timeline window's deferred-viewport
/// closure every frame) rather than a new map, since only one channel's
/// Timeline window can be open at a time anyway.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MicLinkForm {
    pub label: String,
    pub kind: String,
}

impl MicLinkForm {
    pub fn reset(&mut self) {
        *self = MicLinkForm::default();
    }

    fn is_valid(&self) -> bool {
        !self.label.trim().is_empty()
    }
}

/// One edit the chip's link/create menu can make to a channel's `mic_link`
/// (spec/04 §4.7: "swapping a mic mid-show is a one-field edit"). `app.rs`
/// applies this directly against `MictraceApp::channels`/`mic_inventory` --
/// no `Command` round trip, since `mic_link` isn't wire-synced yet (this
/// module's own doc comment) -- the same direct-local-mutation path
/// `patch_editor::show`'s device-input `ComboBox` already uses for a
/// different not-wire-synced field.
#[derive(Debug, Clone, PartialEq)]
pub enum MicLinkAction {
    Link(MicAssetId),
    Unlink,
    CreateAndLink { label: String, kind: String },
}

/// What [`show_chip`] produced this frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChipOutcome {
    /// Set when the chip label itself was clicked (spec/05 §5.3: "clicking
    /// it opens the asset's history view").
    pub open_history: Option<MicAssetId>,
    pub action: Option<MicLinkAction>,
}

// --- Painting (thin: leans on the pure helpers above) ----------------------

/// Renders the Timeline header's mic-asset chip + link/create affordance
/// (spec/05 §5.3). A linked channel gets the chip itself (click -> history)
/// plus a small "⋯" menu to change/unlink; an unlinked channel gets just the
/// menu, labeled "+ Mic" ("the smallest sane affordance to link/create one").
/// `form` is the create-new-asset sub-form's draft state, mutated in place
/// like every other per-frame form in this codebase.
pub fn show_chip(
    ui: &mut egui::Ui,
    inventory: &MicInventory,
    mic_link: Option<MicAssetId>,
    form: &mut MicLinkForm,
) -> ChipOutcome {
    let mut outcome = ChipOutcome::default();
    let label = chip_label(inventory, mic_link);
    ui.horizontal(|ui| {
        if let (Some(label), Some(id)) = (label, mic_link) {
            // A chip -- outlined so it reads as its own findable element in
            // the Timeline header rather than another plain toolbar button
            // (X.39).
            if md3::outlined_button(ui, label)
                .on_hover_text("Mic asset -- click for fingerprint history")
                .clicked()
            {
                outcome.open_history = Some(id);
            }
        }
        let menu_label = if label.is_some() {
            "\u{22ef}" // "⋯", change/unlink
        } else {
            "+ Mic"
        };
        ui.menu_button(menu_label, |ui| {
            if label.is_some() && md3::text_button(ui, "Unlink").clicked() {
                outcome.action = Some(MicLinkAction::Unlink);
                ui.close();
            }
            if !inventory.assets.is_empty() {
                ui.separator();
                for asset in &inventory.assets {
                    let selected = mic_link == Some(asset.id);
                    if ui.selectable_label(selected, &asset.label).clicked() && !selected {
                        outcome.action = Some(MicLinkAction::Link(asset.id));
                        ui.close();
                    }
                }
            }
            ui.separator();
            ui.label("New asset");
            ui.horizontal(|ui| {
                ui.label("Label");
                ui.text_edit_singleline(&mut form.label);
            });
            ui.horizontal(|ui| {
                ui.label("Kind");
                ui.text_edit_singleline(&mut form.kind);
            });
            // The sub-form's one recommended action -- Filled (X.39).
            let mut create_clicked = false;
            ui.add_enabled_ui(form.is_valid(), |ui| {
                create_clicked = md3::filled_button(ui, "Create + link").clicked();
            });
            if create_clicked {
                outcome.action = Some(MicLinkAction::CreateAndLink {
                    label: form.label.clone(),
                    kind: form.kind.clone(),
                });
                form.reset();
                ui.close();
            }
        });
    });
    outcome
}

/// One stat's trend row: a label plus a small hand-rolled polyline (the same
/// `egui::Shape::line` idiom `app.rs::draw_occupancy_sparkline` already
/// uses -- "no plotting crate in this dependency-light desktop app").
fn draw_trend_polyline(ui: &mut egui::Ui, label: &str, values: &[f32]) {
    ui.label(label);
    let height = 28.0;
    let width = ui.available_width().max(1.0);
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 2.0, ui.visuals().extreme_bg_color);
    let normalized = normalize_trend(values);
    let stroke = egui::Stroke::new(1.5, egui::Color32::from_rgb(90, 170, 250));
    if normalized.len() < 2 {
        if let Some(&only) = normalized.first() {
            let y = rect.bottom() - only * rect.height();
            painter.line_segment(
                [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
                stroke,
            );
        }
        return;
    }
    let points: Vec<egui::Pos2> = normalized
        .iter()
        .enumerate()
        .map(|(i, &frac)| {
            let x = rect.left() + (i as f32 / (normalized.len() - 1) as f32) * rect.width();
            let y = rect.bottom() - frac.clamp(0.0, 1.0) * rect.height();
            egui::pos2(x, y)
        })
        .collect();
    painter.add(egui::Shape::line(points, stroke));
}

/// Renders the per-asset history view (spec/05 §5.3: "fingerprint trend
/// graphs, marked-incident list, and any open advisories"). `channel_label`
/// resolves an incident row's channel id to a display name -- a plain
/// closure rather than requiring the whole `&[ChannelEntry]` slice here, so
/// this stays decoupled from that type.
pub fn show_history(
    ui: &mut egui::Ui,
    asset: &MicAsset,
    incidents: &[IncidentRow],
    advisories: &[MaintenanceAdvisory],
    channel_label: impl Fn(ChannelId) -> String,
) {
    ui.heading(format!("{} ({})", asset.label, asset.kind));
    ui.separator();

    ui.label("Fingerprint trends");
    if asset.fingerprint.is_empty() {
        ui.small("No finalized shows yet -- fingerprints accrue at show end / project save.");
    } else {
        for stat in FingerprintStat::ALL {
            let values = trend_values(&asset.fingerprint, stat);
            draw_trend_polyline(ui, stat.label(), &values);
        }
    }
    ui.separator();

    ui.label("Advisories");
    if advisories.is_empty() {
        ui.small("No open advisories.");
    } else {
        for advisory in advisories {
            let icon = match advisory.reason {
                AdvisoryReason::FingerprintDrift(_) => "\u{26a0}", // "⚠"
                AdvisoryReason::MarkedIncidents { .. } => "\u{2757}", // "❗"
            };
            // One advisory per row -- md3::list_item's MD3-height row
            // instead of a bare colored_label, so a list of several reads
            // as distinct entries rather than a run-on paragraph (X.39).
            md3::list_item(ui, |ui| {
                ui.colored_label(theme::WARN, format!("{icon} {}", advisory.message));
            });
        }
    }
    ui.separator();

    ui.label("Marked incidents");
    if incidents.is_empty() {
        ui.small("No marked incidents for this asset.");
    } else {
        egui::Grid::new("mic-history-incidents")
            .num_columns(3)
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Channel");
                ui.strong("Class");
                ui.strong("At (sample)");
                ui.end_row();
                for row in incidents {
                    ui.label(channel_label(row.channel));
                    ui.label(fault_class_label(row.class));
                    ui.label(row.at.to_string());
                    ui.end_row();
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Builds a `MarkedEvent` via the real creation path
    /// (`MarkedEvent::create`), resolving `mic` from a one-entry map at
    /// `channel` -- a thin helper purely so every test call site below reads
    /// as "event(id, channel, mic, at)" instead of repeating the map dance.
    fn event(id: u64, channel: ChannelId, mic: Option<MicAssetId>, at: SampleTime) -> MarkedEvent {
        let mut links = HashMap::new();
        if let Some(mic) = mic {
            links.insert(channel, mic);
        }
        MarkedEvent::create(
            id,
            channel,
            0..1,
            None,
            Default::default(),
            "tech".into(),
            at,
            &links,
        )
    }

    #[test]
    fn asset_incidents_filters_by_mic_and_sorts_most_recent_first() {
        let events = vec![
            event(1, 0, Some(7), 1_000),
            event(2, 1, Some(9), 2_000), // different asset
            event(3, 0, Some(7), 3_000),
            event(4, 2, None, 4_000), // unlinked channel
        ];
        let rows = asset_incidents(&events, 7);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].at, 3_000, "most recent must come first");
        assert_eq!(rows[1].at, 1_000);
    }

    #[test]
    fn asset_incidents_empty_when_nothing_resolves_to_the_asset() {
        let events = vec![event(1, 0, Some(9), 1_000)];
        assert!(asset_incidents(&events, 7).is_empty());
    }

    #[test]
    fn resolve_incident_dates_stamps_every_qualifying_mark_with_today() {
        let events = vec![
            event(1, 0, Some(7), 1_000),
            event(2, 1, Some(9), 2_000),
            event(3, 2, Some(7), 3_000),
        ];
        let today = Date::from_ymd(2026, 7, 23);
        let dates = resolve_incident_dates(&events, 7, today);
        assert_eq!(dates, vec![today, today]);
    }

    #[test]
    fn chip_label_reads_the_linked_asset() {
        let mut inventory = MicInventory::default();
        let id = inventory.add("H-14", "DPA 4061");
        assert_eq!(chip_label(&inventory, Some(id)), Some("H-14"));
    }

    #[test]
    fn chip_label_none_when_unlinked() {
        let inventory = MicInventory::default();
        assert_eq!(chip_label(&inventory, None), None);
    }

    #[test]
    fn chip_label_none_when_link_points_at_a_missing_asset() {
        let inventory = MicInventory::default();
        assert_eq!(chip_label(&inventory, Some(99)), None);
    }

    #[test]
    fn normalize_trend_empty_stays_empty() {
        assert!(normalize_trend(&[]).is_empty());
    }

    #[test]
    fn normalize_trend_flat_series_reads_as_mid_height() {
        assert_eq!(normalize_trend(&[0.3, 0.3, 0.3]), vec![0.5, 0.5, 0.5]);
    }

    #[test]
    fn normalize_trend_single_value_reads_as_mid_height() {
        assert_eq!(normalize_trend(&[0.7]), vec![0.5]);
    }

    #[test]
    fn normalize_trend_spans_the_full_0_to_1_range() {
        let normalized = normalize_trend(&[0.40, 0.30, 0.20]);
        assert_eq!(normalized[0], 1.0, "the max value maps to 1.0");
        assert_eq!(normalized[2], 0.0, "the min value maps to 0.0");
        assert!((normalized[1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn trend_values_extracts_one_stat_oldest_first() {
        let fp = |v: f32| ShowFingerprint {
            date: Date(0),
            spectral_tilt: v,
            hf_ratio: v,
            noise_floor_dbfs: -60.0,
            rel_sensitivity_db: 0.0,
            clicks_per_hour: 0.0,
            qualified_secs: 3600,
        };
        let history = vec![fp(0.1), fp(0.2), fp(0.3)];
        assert_eq!(
            trend_values(&history, FingerprintStat::SpectralTilt),
            vec![0.1, 0.2, 0.3]
        );
    }

    #[test]
    fn mic_link_form_reset_clears_a_filled_form() {
        let mut form = MicLinkForm {
            label: "H-14".into(),
            kind: "DPA 4061".into(),
        };
        form.reset();
        assert_eq!(form, MicLinkForm::default());
    }
}
