//! Settings→Telemetry (spec/05-desktop-ui.md §5.9: "add/edit receiver
//! sources (type, IP), binding table, live probe", TODO M5.4's desktop-UI
//! half): (a) a configured-sources list with an add/edit form (kind, host,
//! port defaulted per kind, family, channel count); (b) a channel <-> source
//! binding grid (`egui::Grid`, modeled on `patch_editor.rs`'s two-column
//! mapping grid); (c) a live probe table of the most recent
//! `TelemetryUpdate`s.
//!
//! Same split as `network_settings.rs`/`patch_editor.rs`: pure view-model
//! logic (row/label formatting, the add-source form's default port) lives
//! here unit-testable without an `egui::Context`, and [`show`] — called from
//! Settings' deferred-viewport closure, which can't call `&mut self` methods
//! any more than any other deferred viewport here can — returns the
//! operator's clicks as a `Vec<TelemetryAction>` for the caller to queue and
//! apply next frame (`network_settings::show`'s identical `Vec<NetworkAction>`
//! shape). Unlike Settings→Network's actions (applied directly against
//! `paired_clients`, which has no `Command` of its own), every
//! `TelemetryAction` here maps 1:1 onto one of the three M5.4 `Command`s
//! (`SetReceiverBinding`/`UpsertTelemetrySource`/`RemoveTelemetrySource`) and
//! is dispatched through the identical command path (spec/04 §4.6) —
//! `app.rs`'s `apply_pending_telemetry_actions` is the translation site.
//! [`TelemetrySourceForm`] is the one exception, mutated in place through
//! `&mut` like `ListenSettings`/`AudioSettings` — it's the add/edit form's
//! own draft state, not a discrete operator action to replay.

use mictrace_core::project::ChannelEntry;
use mictrace_core::telemetry_cfg::{
    BindingTable, SennheiserSscFamily, ShureSlpFamily, TelemetrySourceConfig,
    TelemetrySourceKind as CoreKind,
};
use mictrace_proto::{ChannelId, TelemetrySourceEntry, TelemetrySourceKind, TelemetryUpdate};

use patchbay_ui::md3;

/// One operator action from this screen — translated 1:1 into a
/// `Command::{SetReceiverBinding,UpsertTelemetrySource,RemoveTelemetrySource}`
/// by `app.rs`'s `apply_pending_telemetry_actions` (this module's own doc
/// comment).
#[derive(Debug, Clone, PartialEq)]
pub enum TelemetryAction {
    /// The add/edit form's Save button — adds a new source, or (same
    /// `source_id`) replaces an existing one in place.
    UpsertSource(TelemetrySourceEntry),
    /// A configured source's Remove button.
    RemoveSource(String),
    /// The binding grid's per-channel `ComboBox` — `Some((source_id,
    /// rx_channel))` to bind, `None` to unbind (the "Unbound" option).
    SetBinding {
        channel: ChannelId,
        binding: Option<(String, u16)>,
    },
}

/// Which protocol the add/edit form's kind dropdown currently has selected —
/// a plain UI-facing choice distinct from [`TelemetrySourceKind`] itself
/// (that enum's `ShureSlp`/`SennheiserSsc` variants already carry their own
/// `host`/`port`/`family`/`channels` payload, which doesn't fit a
/// `Copy`-friendly dropdown selector as cleanly as this bare discriminant
/// does).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKindChoice {
    MockDemo,
    ShureSlp,
    SennheiserSsc,
}

impl SourceKindChoice {
    const ALL: [Self; 3] = [Self::MockDemo, Self::ShureSlp, Self::SennheiserSsc];

    fn label(self) -> &'static str {
        match self {
            Self::MockDemo => "Mock demo",
            Self::ShureSlp => "Shure SLP",
            Self::SennheiserSsc => "Sennheiser SSC",
        }
    }

    /// The protocol's conventional listen port (spec/05 §5.9's "port
    /// (defaulted per kind: 2202/45)") — `mictrace_telemetry::shure_slp`/
    /// `sennheiser_ssc`'s own `SlpConfig`/`SscConfig` defaults, mirrored here
    /// since this crate can't depend on that heavier, GPL-only crate
    /// (AGENTS.md's `telemetry ← server` dependency direction).
    fn default_port(self) -> u16 {
        match self {
            Self::MockDemo => 0,
            Self::ShureSlp => 2202,
            Self::SennheiserSsc => 45,
        }
    }
}

/// The add/edit source form's draft state (spec/05 §5.9's "add/edit receiver
/// sources (type, IP)... channel count"), mutated in place by [`show`] —
/// this module's own doc comment covers why (a settings *value*, not a
/// discrete action). `editing_source_id: Some(_)` while the form holds an
/// existing source's values (its "Edit" button copies them in here) — `Save`
/// then emits [`TelemetryAction::UpsertSource`] with that exact `source_id`,
/// replacing the source in place per `net::telemetry_commands::
/// apply_upsert_telemetry_source`'s "replaces... in place" contract, rather
/// than adding a duplicate.
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetrySourceForm {
    pub editing_source_id: Option<String>,
    pub kind: SourceKindChoice,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub shure_family: ShureSlpFamily,
    pub sennheiser_family: SennheiserSscFamily,
    pub channels: u16,
}

impl Default for TelemetrySourceForm {
    fn default() -> Self {
        Self {
            editing_source_id: None,
            kind: SourceKindChoice::MockDemo,
            label: String::new(),
            host: String::new(),
            port: SourceKindChoice::MockDemo.default_port(),
            shure_family: ShureSlpFamily::UlxQlx,
            sennheiser_family: SennheiserSscFamily::EwDx,
            channels: 4,
        }
    }
}

impl TelemetrySourceForm {
    /// Populates the form from an existing configured source (the source
    /// list's "Edit" button) — `Save` afterward emits an
    /// [`TelemetryAction::UpsertSource`] with the same `source_id`,
    /// replacing it in place.
    fn edit(config: &TelemetrySourceConfig) -> Self {
        let mut form = Self {
            editing_source_id: Some(config.source_id.clone()),
            label: config.label.clone(),
            ..Self::default()
        };
        match &config.kind {
            CoreKind::MockDemo { channels } => {
                form.kind = SourceKindChoice::MockDemo;
                form.channels = *channels;
            }
            CoreKind::ShureSlp {
                host,
                port,
                family,
                channels,
            } => {
                form.kind = SourceKindChoice::ShureSlp;
                form.host = host.clone();
                form.port = *port;
                form.shure_family = *family;
                form.channels = *channels;
            }
            CoreKind::SennheiserSsc {
                host,
                port,
                family,
                channels,
            } => {
                form.kind = SourceKindChoice::SennheiserSsc;
                form.host = host.clone();
                form.port = *port;
                form.sennheiser_family = *family;
                form.channels = *channels;
            }
        }
        form
    }

    /// `mock:demo` / `shure-slp:{host}:{port}` / `sennheiser-ssc:{host}:{port}`
    /// — mirrors `mictrace_telemetry::shure_slp::source_id_for`/
    /// `sennheiser_ssc::source_id_for` byte-for-byte (this module's own doc
    /// comment on why that crate can't just be imported here) so a source
    /// added from this form resolves against the exact same `source_id` the
    /// real poller's `ReceiverSource` builds for it.
    fn source_id(&self) -> String {
        match self.kind {
            SourceKindChoice::MockDemo => "mock:demo".to_string(),
            SourceKindChoice::ShureSlp => format!("shure-slp:{}:{}", self.host, self.port),
            SourceKindChoice::SennheiserSsc => {
                format!("sennheiser-ssc:{}:{}", self.host, self.port)
            }
        }
    }

    fn proto_kind(&self) -> TelemetrySourceKind {
        match self.kind {
            SourceKindChoice::MockDemo => TelemetrySourceKind::MockDemo {
                channels: self.channels,
            },
            SourceKindChoice::ShureSlp => TelemetrySourceKind::ShureSlp {
                host: self.host.clone(),
                port: self.port,
                family: shure_family_to_proto(self.shure_family),
                channels: self.channels,
            },
            SourceKindChoice::SennheiserSsc => TelemetrySourceKind::SennheiserSsc {
                host: self.host.clone(),
                port: self.port,
                family: sennheiser_family_to_proto(self.sennheiser_family),
                channels: self.channels,
            },
        }
    }

    /// Host/IP is required for the two real network protocols (the mock
    /// source needs none) — gates the Save button so an empty host can't
    /// produce a source no `ReceiverSource` could ever actually reach.
    fn is_valid(&self) -> bool {
        match self.kind {
            SourceKindChoice::MockDemo => true,
            SourceKindChoice::ShureSlp | SourceKindChoice::SennheiserSsc => {
                !self.host.trim().is_empty()
            }
        }
    }

    fn to_entry(&self) -> TelemetrySourceEntry {
        let source_id = self.source_id();
        let label = if self.label.trim().is_empty() {
            default_label(self.kind, &self.host, self.port)
        } else {
            self.label.clone()
        };
        TelemetrySourceEntry::new(source_id, label, self.proto_kind())
    }

    /// The Save button's queued actions (split out from `show_sources_section`
    /// so it's unit-testable without an `egui::Context`). Usually just the
    /// one `UpsertSource` — but editing a source's host/port/kind changes
    /// what [`source_id`](Self::source_id) derives to (it's built from those
    /// fields, this struct's own doc comment), so `Upsert` alone would add a
    /// *second* source under the new id and leave the original — and every
    /// binding referencing it — behind. When the freshly-derived id differs
    /// from `editing_source_id`, a `RemoveSource` for the old id is emitted
    /// first (order matters only in that this is queued before the
    /// `Upsert`, so the old source and its bindings are cleaned up via the
    /// existing `RemoveSource`/`UpsertSource` apply path rather than an
    /// upsert-then-remove race that could drop the binding a same-frame edit
    /// just re-pointed at the new id).
    fn save_actions(&self) -> Vec<TelemetryAction> {
        let entry = self.to_entry();
        let mut actions = Vec::new();
        if let Some(old_id) = &self.editing_source_id {
            if *old_id != entry.source_id {
                actions.push(TelemetryAction::RemoveSource(old_id.clone()));
            }
        }
        actions.push(TelemetryAction::UpsertSource(entry));
        actions
    }
}

fn default_label(kind: SourceKindChoice, host: &str, port: u16) -> String {
    match kind {
        SourceKindChoice::MockDemo => "Demo receiver".to_string(),
        SourceKindChoice::ShureSlp => format!("Shure receiver @ {host}:{port}"),
        SourceKindChoice::SennheiserSsc => format!("Sennheiser receiver @ {host}:{port}"),
    }
}

fn shure_family_to_proto(family: ShureSlpFamily) -> mictrace_proto::ShureSlpFamily {
    match family {
        ShureSlpFamily::UlxQlx => mictrace_proto::ShureSlpFamily::UlxQlx,
        ShureSlpFamily::Ad => mictrace_proto::ShureSlpFamily::Ad,
        ShureSlpFamily::Slx => mictrace_proto::ShureSlpFamily::Slx,
    }
}

fn sennheiser_family_to_proto(family: SennheiserSscFamily) -> mictrace_proto::SennheiserSscFamily {
    match family {
        SennheiserSscFamily::EwDx => mictrace_proto::SennheiserSscFamily::EwDx,
        SennheiserSscFamily::Digital6000 => mictrace_proto::SennheiserSscFamily::Digital6000,
    }
}

fn kind_summary(kind: &CoreKind) -> String {
    match kind {
        CoreKind::MockDemo { channels } => format!("Mock demo ({channels} ch)"),
        CoreKind::ShureSlp {
            host,
            port,
            channels,
            ..
        } => format!("Shure SLP {host}:{port} ({channels} ch)"),
        CoreKind::SennheiserSsc {
            host,
            port,
            channels,
            ..
        } => format!("Sennheiser SSC {host}:{port} ({channels} ch)"),
    }
}

/// The receiver-channel count a source with `kind` exposes — the binding
/// grid's `ComboBox` offers `0..channels` for each configured source.
fn kind_channel_count(kind: &CoreKind) -> u16 {
    match kind {
        CoreKind::MockDemo { channels }
        | CoreKind::ShureSlp { channels, .. }
        | CoreKind::SennheiserSsc { channels, .. } => *channels,
    }
}

/// The first `rx_channel` value a source of this kind actually produces.
///
/// `ReceiverRef::rx_channel` numbering is **source-defined** —
/// `mictrace_telemetry::SourceInfo`'s own doc comment calls it opaque and
/// tells consumers not to assume a base. Both wire protocols keep their
/// native 1-based numbering (`shure_slp`/`sennheiser_ssc` emit
/// `1..=channels`, matching the receiver's front panel); only the mock
/// source counts from 0.
///
/// The binding grid is a consumer that genuinely has to enumerate candidate
/// values, so it needs the base rather than a guess. Offering `0..count` for
/// every kind — which this did — meant a manual binding against real
/// hardware stored `rx_channel` one below what the poller resolves against:
/// "rx 1" never matched a sample at all, "rx 2" quietly fed channel 1's
/// telemetry, and the receiver's last channel was unreachable. The scan
/// path never had the bug (`telemetry_scan::plan_additions` binds
/// `1..=channels`), which is why bindings made by a scan worked and
/// hand-made ones didn't.
fn kind_channel_base(kind: &CoreKind) -> u16 {
    match kind {
        CoreKind::MockDemo { .. } => 0,
        CoreKind::ShureSlp { .. } | CoreKind::SennheiserSsc { .. } => 1,
    }
}

/// The 1-based front-panel number an `rx_channel` value corresponds to, for
/// display. Inverse of [`kind_channel_base`]'s offset.
fn rx_display_number(rx_channel: u16, base: u16) -> u16 {
    rx_channel.saturating_sub(base).saturating_add(1)
}

/// The binding dropdown's candidate receiver channels for a source, as
/// `(rx_channel, front-panel number)` pairs — the value a binding stores
/// paired with the number an operator sees.
///
/// Extracted from the grid closure so the numbering rule is testable
/// without a UI. It's the one thing standing between a hand-made binding
/// and telemetry that silently never resolves, so it's worth asserting
/// mechanically rather than trusting the grid to keep getting it right.
fn binding_candidates(kind: &CoreKind) -> Vec<(u16, u16)> {
    let base = kind_channel_base(kind);
    (0..kind_channel_count(kind))
        .map(|index| (base.saturating_add(index), index + 1))
        .collect()
}

/// A "Fill down" from one binding-table row: the cards below it bound to the
/// receiver channels that follow the row's own, in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FillDownPlan {
    /// `(channel, source_id, rx_channel)` to bind, in apply order.
    pub bindings: Vec<(ChannelId, String, u16)>,
    /// Channels whose existing binding this would change or drop.
    pub displaced_channels: Vec<ChannelId>,
}

impl FillDownPlan {
    pub fn needs_confirmation(&self) -> bool {
        !self.displaced_channels.is_empty()
    }

    pub fn summary(&self) -> String {
        let mut text = format!("bind {} channel(s)", self.bindings.len());
        if !self.displaced_channels.is_empty() {
            text.push_str(&format!(
                ", re-binding {} already-bound channel(s)",
                self.displaced_channels.len()
            ));
        }
        text
    }

    pub fn to_actions(&self) -> Vec<TelemetryAction> {
        self.bindings
            .iter()
            .map(|(channel, source_id, rx)| TelemetryAction::SetBinding {
                channel: *channel,
                binding: Some((source_id.clone(), *rx)),
            })
            .collect()
    }
}

/// Plans "Fill down" from `channel_ids[row]`, which is bound to
/// `(source_id, rx_channel)`: each following card gets the next receiver
/// channel — the rest of that source, then the next sources in listed order
/// (`binding_candidates`). Stops when either the cards or the receiver
/// channels run out. Pure; the displacement rule is `telemetry_scan`'s.
fn plan_fill_down(
    channel_ids: &[ChannelId],
    row: usize,
    source_id: &str,
    rx_channel: u16,
    sources: &[TelemetrySourceConfig],
    bindings: &BindingTable,
) -> FillDownPlan {
    let receivers = sources.iter().flat_map(|source| {
        binding_candidates(&source.kind)
            .into_iter()
            .map(|(rx, _)| (source.source_id.as_str(), rx))
    });
    let planned: Vec<(ChannelId, String, u16)> = receivers
        .skip_while(|&(id, rx)| !(id == source_id && rx == rx_channel))
        .skip(1)
        .zip(channel_ids.iter().skip(row + 1))
        .map(|((id, rx), &channel)| (channel, id.to_string(), rx))
        .collect();
    FillDownPlan {
        displaced_channels: crate::telemetry_scan::displaced_channels(&planned, bindings),
        bindings: planned,
    }
}

fn show_sources_section(
    ui: &mut egui::Ui,
    sources: &[TelemetrySourceConfig],
    form: &mut TelemetrySourceForm,
    actions: &mut Vec<TelemetryAction>,
) {
    md3::section_heading(ui, "Telemetry sources");
    if sources.is_empty() {
        ui.small("No receiver sources configured yet.");
    } else {
        egui::Grid::new("telemetry-sources-grid")
            .num_columns(4)
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Label");
                ui.strong("Kind");
                ui.strong("");
                ui.strong("");
                ui.end_row();

                for source in sources {
                    ui.label(&source.label);
                    ui.label(kind_summary(&source.kind));
                    if md3::outlined_button(ui, "Edit").clicked() {
                        *form = TelemetrySourceForm::edit(source);
                    }
                    // Destructive -- danger, not outlined (X.39), same role
                    // as `network_settings.rs`'s Revoke.
                    if md3::danger_button(ui, "Remove").clicked() {
                        actions.push(TelemetryAction::RemoveSource(source.source_id.clone()));
                    }
                    ui.end_row();
                }
            });
    }

    ui.add_space(4.0);
    ui.label(if form.editing_source_id.is_some() {
        "Edit source"
    } else {
        "Add source"
    });
    egui::Grid::new("telemetry-source-form")
        .num_columns(2)
        .show(ui, |ui| {
            ui.label("Kind");
            md3::select(ui, "telemetry-source-kind", form.kind.label()).show_ui(ui, |ui| {
                for choice in SourceKindChoice::ALL {
                    if ui
                        .selectable_value(&mut form.kind, choice, choice.label())
                        .changed()
                    {
                        // A fresh kind pick resets the port to that
                        // protocol's conventional default (spec/05
                        // §5.9's "port (defaulted per kind: 2202/45)")
                        // rather than leaving the previous kind's port
                        // sitting there looking chosen.
                        form.port = choice.default_port();
                    }
                }
            });
            ui.end_row();

            ui.label("Label");
            ui.add(md3::text_field(&mut form.label));
            ui.end_row();

            if form.kind != SourceKindChoice::MockDemo {
                ui.label("Host / IP");
                ui.add(md3::text_field(&mut form.host));
                ui.end_row();

                ui.label("Port");
                ui.add(egui::DragValue::new(&mut form.port).range(1..=65535));
                ui.end_row();
            }

            if form.kind == SourceKindChoice::ShureSlp {
                ui.label("Family");
                md3::select(
                    ui,
                    "telemetry-shure-family",
                    match form.shure_family {
                        ShureSlpFamily::UlxQlx => "ULX-D / QLX-D",
                        ShureSlpFamily::Ad => "Axient Digital",
                        ShureSlpFamily::Slx => "SLX-D",
                    },
                )
                .show_ui(ui, |ui| {
                    for (family, label) in [
                        (ShureSlpFamily::UlxQlx, "ULX-D / QLX-D"),
                        (ShureSlpFamily::Ad, "Axient Digital"),
                        (ShureSlpFamily::Slx, "SLX-D"),
                    ] {
                        ui.selectable_value(&mut form.shure_family, family, label);
                    }
                });
                ui.end_row();
            }

            if form.kind == SourceKindChoice::SennheiserSsc {
                ui.label("Family");
                md3::select(
                    ui,
                    "telemetry-sennheiser-family",
                    match form.sennheiser_family {
                        SennheiserSscFamily::EwDx => "EW-DX",
                        SennheiserSscFamily::Digital6000 => "Digital 6000",
                    },
                )
                .show_ui(ui, |ui| {
                    for (family, label) in [
                        (SennheiserSscFamily::EwDx, "EW-DX"),
                        (SennheiserSscFamily::Digital6000, "Digital 6000"),
                    ] {
                        ui.selectable_value(&mut form.sennheiser_family, family, label);
                    }
                });
                ui.end_row();
            }

            ui.label("Channels");
            ui.add(egui::DragValue::new(&mut form.channels).range(1..=128));
            ui.end_row();
        });

    ui.horizontal(|ui| {
        // The one recommended action in this form -- Filled (X.39).
        let mut save_clicked = false;
        ui.add_enabled_ui(form.is_valid(), |ui| {
            save_clicked = md3::filled_button(ui, "Save").clicked();
        });
        if save_clicked {
            actions.extend(form.save_actions());
            *form = TelemetrySourceForm::default();
        }
        if form.editing_source_id.is_some() && md3::text_button(ui, "Cancel edit").clicked() {
            *form = TelemetrySourceForm::default();
        }
    });
    if !form.is_valid() {
        ui.small("Host / IP is required for a network receiver source.");
    }
}

fn show_bindings_section(
    ui: &mut egui::Ui,
    channels: &[ChannelEntry],
    sources: &[TelemetrySourceConfig],
    bindings: &BindingTable,
    actions: &mut Vec<TelemetryAction>,
) {
    md3::section_heading(ui, "Binding table");
    if channels.is_empty() {
        ui.small("No channels configured yet.");
        return;
    }
    let channel_ids: Vec<ChannelId> = channels.iter().map(|c| c.id).collect();
    let mut clicked_plan: Option<FillDownPlan> = None;
    egui::Grid::new("telemetry-bindings-grid")
        .num_columns(3)
        .striped(true)
        .show(ui, |ui| {
            ui.strong("Channel");
            ui.strong("Receiver channel");
            ui.label("");
            ui.end_row();

            for (row, channel) in channels.iter().enumerate() {
                ui.label(&channel.name);
                let current = bindings.binding_for_channel(channel.id);
                let selected_text = match current {
                    Some(entry) => {
                        let source = sources.iter().find(|s| s.source_id == entry.source_id);
                        let label = source
                            .map(|s| s.label.as_str())
                            .unwrap_or(entry.source_id.as_str());
                        let base = source.map_or(0, |s| kind_channel_base(&s.kind));
                        format!("{label} rx {}", rx_display_number(entry.rx_channel, base))
                    }
                    None => "Unbound".to_string(),
                };
                md3::select(ui, ("telemetry-binding", channel.id), selected_text).show_ui(
                    ui,
                    |ui| {
                        if ui.selectable_label(current.is_none(), "Unbound").clicked() {
                            actions.push(TelemetryAction::SetBinding {
                                channel: channel.id,
                                binding: None,
                            });
                        }
                        for source in sources {
                            // `rx` is the value the poller resolves against;
                            // `shown` is the front-panel number. They differ for
                            // every real receiver — see `kind_channel_base`.
                            for (rx, shown) in binding_candidates(&source.kind) {
                                let selected = current.is_some_and(|entry| {
                                    entry.source_id == source.source_id && entry.rx_channel == rx
                                });
                                let label = format!("{} rx {}", source.label, shown);
                                if ui.selectable_label(selected, label).clicked() {
                                    actions.push(TelemetryAction::SetBinding {
                                        channel: channel.id,
                                        binding: Some((source.source_id.clone(), rx)),
                                    });
                                }
                            }
                        }
                    },
                );
                // Same widget bound or not (`add_enabled_ui`), so its Id is
                // stable across the toggle.
                ui.push_id(("telemetry-fill-down", channel.id), |ui| {
                    ui.add_enabled_ui(current.is_some(), |ui| {
                        if md3::outlined_button(ui, "Fill down")
                            .on_hover_text(
                                "Bind the cards below to the receiver channels after this one",
                            )
                            .on_disabled_hover_text("Bind this card first")
                            .clicked()
                        {
                            if let Some(entry) = current {
                                let plan = plan_fill_down(
                                    &channel_ids,
                                    row,
                                    &entry.source_id,
                                    entry.rx_channel,
                                    sources,
                                    bindings,
                                );
                                if plan.needs_confirmation() {
                                    clicked_plan = Some(plan);
                                } else {
                                    actions.extend(plan.to_actions());
                                }
                            }
                        }
                    });
                });
                ui.end_row();
            }
        });

    // spec/05 §5.9: a bulk bind that would displace existing bindings is
    // summarized and confirmed first, same as the scan's bulk add.
    let pending_id = ui.scope_id().with("telemetry-fill-down-pending");
    if let Some(plan) = clicked_plan {
        ui.data_mut(|d| d.insert_temp(pending_id, plan));
    }
    if let Some(plan) = ui.data(|d| d.get_temp::<FillDownPlan>(pending_id)) {
        ui.separator();
        ui.label(format!("This will {}.", plan.summary()));
        ui.horizontal(|ui| {
            let mut resolved = false;
            // The confirmation's recommended path forward -- Filled (X.39).
            if md3::filled_button(ui, "Confirm").clicked() {
                actions.extend(plan.to_actions());
                resolved = true;
            }
            if md3::text_button(ui, "Cancel").clicked() {
                resolved = true;
            }
            if resolved {
                ui.data_mut(|d| d.remove::<FillDownPlan>(pending_id));
            }
        });
    }
}

fn show_live_probe_section(
    ui: &mut egui::Ui,
    channels: &[ChannelEntry],
    sources: &[TelemetrySourceConfig],
    telemetry: &[TelemetryUpdate],
) {
    md3::section_heading(ui, "Live probe");
    if telemetry.is_empty() {
        ui.small("No telemetry received yet (start audio, or check your source's host/port).");
        return;
    }
    egui::Grid::new("telemetry-live-probe-grid")
        .num_columns(6)
        .striped(true)
        .show(ui, |ui| {
            ui.strong("Source");
            ui.strong("Rx ch");
            ui.strong("Channel");
            ui.strong("Battery");
            ui.strong("RF A / B (dBm)");
            ui.strong("Q / Carrier");
            ui.end_row();

            for update in telemetry {
                ui.label(&update.source_id);
                // `rx_channel` carries the source's own numbering, so the
                // front-panel number needs that source's base — the wire
                // protocols are already 1-based (see `kind_channel_base`).
                let base = sources
                    .iter()
                    .find(|s| s.source_id == update.source_id)
                    .map_or(0, |s| kind_channel_base(&s.kind));
                ui.label(format!("{}", rx_display_number(update.rx_channel, base)));
                let resolved = update
                    .channel
                    .and_then(|id| channels.iter().find(|c| c.id == id))
                    .map(|c| c.name.as_str())
                    .unwrap_or("unbound");
                ui.label(resolved);
                ui.label(
                    update
                        .battery
                        .map(|b| format!("{b}%"))
                        .unwrap_or_else(|| "—".to_string()),
                );
                ui.label(format!(
                    "{} / {}",
                    update
                        .rf_a_dbm
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".to_string()),
                    update
                        .rf_b_dbm
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".to_string()),
                ));
                ui.label(format!(
                    "{} / {}",
                    update
                        .quality
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "—".to_string()),
                    if update.carrier { "on" } else { "off" },
                ));
                ui.end_row();
            }
        });
}

/// Renders Settings→Telemetry into `ui` (spec/05 §5.9). Returns the
/// operator's clicks as a `Vec<TelemetryAction>` for the caller to queue and
/// apply next frame (this module's own doc comment). `form` is mutated in
/// place (the add/edit form's own draft state); everything else is read
/// fresh each frame from the caller's live project state.
pub fn show(
    ui: &mut egui::Ui,
    sources: &[TelemetrySourceConfig],
    bindings: &BindingTable,
    channels: &[ChannelEntry],
    telemetry: &[TelemetryUpdate],
    form: &mut TelemetrySourceForm,
) -> Vec<TelemetryAction> {
    let mut actions = Vec::new();
    show_sources_section(ui, sources, form, &mut actions);
    ui.separator();
    show_bindings_section(ui, channels, sources, bindings, &mut actions);
    ui.separator();
    show_live_probe_section(ui, channels, sources, telemetry);
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_source(id: &str, channels: u16) -> TelemetrySourceConfig {
        TelemetrySourceConfig {
            source_id: id.to_string(),
            label: id.to_string(),
            kind: CoreKind::ShureSlp {
                host: "10.0.0.5".into(),
                port: 2202,
                family: ShureSlpFamily::UlxQlx,
                channels,
            },
        }
    }

    #[test]
    fn fill_down_continues_across_sources_in_listed_order() {
        let sources = [mock_source("a", 2), mock_source("b", 2)];
        let base = binding_candidates(&sources[0].kind)[0].0;
        let mut table = BindingTable::new();
        table.set(0, "a", base);
        let plan = plan_fill_down(&[0, 1, 2, 3], 0, "a", base, &sources, &table);
        let rx_b = binding_candidates(&sources[1].kind);
        assert_eq!(
            plan.bindings,
            vec![
                (1, "a".to_string(), base + 1),
                (2, "b".to_string(), rx_b[0].0),
                (3, "b".to_string(), rx_b[1].0),
            ]
        );
        assert!(!plan.needs_confirmation());
    }

    #[test]
    fn fill_down_stops_when_receiver_channels_run_out() {
        let sources = [mock_source("a", 2)];
        let base = binding_candidates(&sources[0].kind)[0].0;
        let plan = plan_fill_down(
            &[10, 11, 12, 13],
            1,
            "a",
            base,
            &sources,
            &BindingTable::new(),
        );
        assert_eq!(plan.bindings, vec![(12, "a".to_string(), base + 1)]);
    }

    #[test]
    fn fill_down_counts_displaced_bindings() {
        let sources = [mock_source("a", 4)];
        let base = binding_candidates(&sources[0].kind)[0].0;
        let mut table = BindingTable::new();
        table.set(0, "a", base);
        table.set(1, "a", base + 3); // card 1 re-pointed
        table.set(2, "a", base + 2); // already in place: no change
        let plan = plan_fill_down(&[0, 1, 2, 3], 0, "a", base, &sources, &table);
        assert_eq!(plan.bindings.len(), 3);
        assert_eq!(plan.displaced_channels, vec![1]);
        assert!(plan.summary().contains("re-binding 1"));

        let mut table = BindingTable::new();
        table.set(0, "a", base);
        table.set(9, "a", base + 1); // outside the fill, holds rx 2
        let plan = plan_fill_down(&[0, 1], 0, "a", base, &sources, &table);
        assert_eq!(plan.displaced_channels, vec![9]);
        assert!(plan.needs_confirmation());
    }

    #[test]
    fn default_form_is_mock_demo_with_port_zero() {
        let form = TelemetrySourceForm::default();
        assert_eq!(form.kind, SourceKindChoice::MockDemo);
        assert_eq!(form.port, 0);
        assert!(form.editing_source_id.is_none());
        assert!(form.is_valid());
    }

    #[test]
    fn source_kind_choice_default_ports_match_the_real_protocol_defaults() {
        assert_eq!(SourceKindChoice::ShureSlp.default_port(), 2202);
        assert_eq!(SourceKindChoice::SennheiserSsc.default_port(), 45);
    }

    #[test]
    fn network_kinds_require_a_host() {
        let mut form = TelemetrySourceForm {
            kind: SourceKindChoice::ShureSlp,
            ..TelemetrySourceForm::default()
        };
        assert!(!form.is_valid());
        form.host = "10.0.0.5".into();
        assert!(form.is_valid());
    }

    #[test]
    fn source_id_matches_the_real_receiver_source_convention() {
        let form = TelemetrySourceForm {
            kind: SourceKindChoice::ShureSlp,
            host: "10.0.0.5".into(),
            port: 2202,
            ..TelemetrySourceForm::default()
        };
        assert_eq!(form.source_id(), "shure-slp:10.0.0.5:2202");

        let form = TelemetrySourceForm {
            kind: SourceKindChoice::SennheiserSsc,
            host: "10.0.0.6".into(),
            port: 45,
            ..TelemetrySourceForm::default()
        };
        assert_eq!(form.source_id(), "sennheiser-ssc:10.0.0.6:45");

        let form = TelemetrySourceForm::default();
        assert_eq!(form.source_id(), "mock:demo");
    }

    #[test]
    fn to_entry_falls_back_to_a_default_label_when_blank() {
        let form = TelemetrySourceForm::default();
        let entry = form.to_entry();
        assert_eq!(entry.label, "Demo receiver");
        assert_eq!(entry.source_id, "mock:demo");
    }

    #[test]
    fn to_entry_keeps_an_operator_provided_label() {
        let form = TelemetrySourceForm {
            label: "Stage left rack".into(),
            ..TelemetrySourceForm::default()
        };
        assert_eq!(form.to_entry().label, "Stage left rack");
    }

    #[test]
    fn edit_populates_the_form_from_an_existing_shure_source() {
        let config = TelemetrySourceConfig {
            source_id: "shure-slp:10.0.0.5:2202".into(),
            label: "Rack A".into(),
            kind: CoreKind::ShureSlp {
                host: "10.0.0.5".into(),
                port: 2202,
                family: ShureSlpFamily::Ad,
                channels: 4,
            },
        };
        let form = TelemetrySourceForm::edit(&config);
        assert_eq!(
            form.editing_source_id,
            Some("shure-slp:10.0.0.5:2202".to_string())
        );
        assert_eq!(form.kind, SourceKindChoice::ShureSlp);
        assert_eq!(form.host, "10.0.0.5");
        assert_eq!(form.port, 2202);
        assert_eq!(form.shure_family, ShureSlpFamily::Ad);
        assert_eq!(form.channels, 4);
        // Saving this form must resolve to the exact same source_id, so
        // apply_upsert_telemetry_source replaces it in place.
        assert_eq!(form.source_id(), config.source_id);
    }

    #[test]
    fn save_actions_for_a_fresh_add_is_just_an_upsert() {
        let form = TelemetrySourceForm {
            kind: SourceKindChoice::ShureSlp,
            host: "10.0.0.5".into(),
            port: 2202,
            ..TelemetrySourceForm::default()
        };
        let actions = form.save_actions();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], TelemetryAction::UpsertSource(_)));
    }

    #[test]
    fn save_actions_for_an_edit_with_an_unchanged_id_is_just_an_upsert() {
        let config = TelemetrySourceConfig {
            source_id: "shure-slp:10.0.0.5:2202".into(),
            label: "Rack A".into(),
            kind: CoreKind::ShureSlp {
                host: "10.0.0.5".into(),
                port: 2202,
                family: ShureSlpFamily::UlxQlx,
                channels: 4,
            },
        };
        // Editing only the label/channel count leaves host/port/kind (and
        // therefore the derived source_id) unchanged.
        let mut form = TelemetrySourceForm::edit(&config);
        form.label = "Rack A (renamed)".into();
        let actions = form.save_actions();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], TelemetryAction::UpsertSource(_)));
    }

    #[test]
    fn save_actions_for_an_edit_that_changes_the_host_removes_the_old_source_first() {
        let config = TelemetrySourceConfig {
            source_id: "shure-slp:10.0.0.5:2202".into(),
            label: "Rack A".into(),
            kind: CoreKind::ShureSlp {
                host: "10.0.0.5".into(),
                port: 2202,
                family: ShureSlpFamily::UlxQlx,
                channels: 4,
            },
        };
        let mut form = TelemetrySourceForm::edit(&config);
        form.host = "10.0.0.6".into();
        let actions = form.save_actions();
        assert_eq!(
            actions.len(),
            2,
            "must remove the stale id, not just add a new one"
        );
        assert_eq!(
            actions[0],
            TelemetryAction::RemoveSource("shure-slp:10.0.0.5:2202".to_string())
        );
        assert!(
            matches!(actions[1], TelemetryAction::UpsertSource(ref e) if e.source_id == "shure-slp:10.0.0.6:2202")
        );
    }

    #[test]
    fn kind_channel_count_reads_every_kind() {
        assert_eq!(kind_channel_count(&CoreKind::MockDemo { channels: 6 }), 6);
        assert_eq!(
            kind_channel_count(&CoreKind::ShureSlp {
                host: "x".into(),
                port: 1,
                family: ShureSlpFamily::UlxQlx,
                channels: 8,
            }),
            8
        );
    }

    fn ulxd4q() -> CoreKind {
        CoreKind::ShureSlp {
            host: "10.249.2.39".into(),
            port: 2202,
            family: ShureSlpFamily::UlxQlx,
            channels: 4,
        }
    }

    /// The regression this exists for. `shure_slp::to_samples` emits
    /// `rx_channel` in `1..=channels`, so a dropdown offering `0..channels`
    /// stored a value the poller could never resolve — and left the
    /// receiver's last channel unreachable. Hard-codes the wire's numbering
    /// rather than deriving it, so a change on either side fails here.
    #[test]
    fn binding_candidates_match_the_wire_numbering_for_a_real_receiver() {
        assert_eq!(
            binding_candidates(&ulxd4q()),
            vec![(1, 1), (2, 2), (3, 3), (4, 4)],
            "Shure SLP is 1-based; stored value and shown number agree"
        );
    }

    /// Sennheiser SSC is 1-based too — both wire protocols are.
    #[test]
    fn a_sennheiser_source_is_also_one_based() {
        let kind = CoreKind::SennheiserSsc {
            host: "10.0.0.9".into(),
            port: 45,
            family: SennheiserSscFamily::EwDx,
            channels: 2,
        };
        assert_eq!(binding_candidates(&kind), vec![(1, 1), (2, 2)]);
    }

    /// The mock source really does count from 0, so the base is per-kind
    /// rather than a blanket "+1" — and the operator still sees 1..=n.
    #[test]
    fn the_mock_source_keeps_its_zero_based_numbering() {
        assert_eq!(
            binding_candidates(&CoreKind::MockDemo { channels: 3 }),
            vec![(0, 1), (1, 2), (2, 3)],
        );
    }

    /// Every candidate must survive the round trip through the display
    /// helper, or the grid would show a different channel than the one a
    /// binding actually feeds.
    #[test]
    fn display_number_round_trips_every_candidate() {
        for kind in [ulxd4q(), CoreKind::MockDemo { channels: 4 }] {
            let base = kind_channel_base(&kind);
            for (rx, shown) in binding_candidates(&kind) {
                assert_eq!(rx_display_number(rx, base), shown, "rx {rx}");
            }
        }
    }

    /// A binding made in the grid must resolve against the sample the
    /// source actually produces. This is the end-to-end property the bug
    /// broke: `channel_for` returned `None` for every hand-made binding.
    #[test]
    fn a_hand_made_binding_resolves_the_sample_it_names() {
        let source_id = "shure-slp:DDA1C0DD";
        let mut bindings = BindingTable::new();
        for (rx, shown) in binding_candidates(&ulxd4q()) {
            // Front-panel channel N feeds logical channel N.
            bindings.set(ChannelId::from(shown), source_id, rx);
        }
        // `to_samples` emits 1..=4 for a ULXD4Q; each must find its channel.
        for wire_rx in 1..=4u16 {
            assert_eq!(
                bindings.channel_for(source_id, wire_rx),
                Some(ChannelId::from(wire_rx)),
                "wire rx {wire_rx} must resolve"
            );
        }
    }
}
