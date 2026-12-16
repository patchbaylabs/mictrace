//! Settings→Telemetry's **Scan** sub-panel (spec/05 §5.9, TODO X.17):
//! find receivers on the network and add them to the show file with their
//! channels already bound.
//!
//! Same split as its sibling settings modules: the planning logic here is
//! pure and unit-tested without an `egui::Context`, and [`show`] returns
//! the operator's clicks as `Vec<TelemetryAction>` for `app.rs` to queue
//! and apply next frame.
//!
//! ## No new commands
//!
//! Adding discovered devices emits the *existing* M5.4 actions —
//! `UpsertSource` and `SetBinding` — so persistence to the show file and
//! the telemetry poller's source rebuild both come for free, and nothing
//! in `mictrace-proto` changes. Discovery is a faster way to produce
//! configuration an operator could have typed by hand, not a new kind of
//! state (spec/04 §4.5.1).
//!
//! ## Server mode only
//!
//! A scan enumerates this machine's NICs and talks directly to receivers,
//! so it's meaningless on a remote client. `app.rs` hides the panel in
//! client mode, matching the M5.8 precedent.

use std::net::Ipv4Addr;

use mictrace_core::telemetry_cfg::{BindingTable, TelemetrySourceConfig};
use mictrace_proto::{ChannelId, TelemetrySourceEntry, TelemetrySourceKind};
use mictrace_server::net::interfaces::enumerate_interfaces;
use mictrace_server::telemetry_discovery::{
    DiscoveredKind, DiscoveredSource, DiscoveryMethod, ScanHandle, ScanOptions, ScanPhase,
    ScanReport, ScanState,
};

use crate::telemetry_settings::TelemetryAction;
use crate::theme;
use patchbay_ui::md3;

/// How a bulk add maps discovered receiver channels onto logical channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AssignMode {
    /// Bind each receiver channel to the logical channel its own
    /// `CHAN_NAME` names. On a rig whose receivers are already labelled
    /// with the house channel numbers this needs no operator input at all,
    /// which is why it's the default.
    #[default]
    NameMatch,
    /// Fill upward from an operator-chosen channel, in discovery order.
    Sequential,
    /// Add the sources only; the operator binds by hand afterwards.
    Unbound,
}

impl AssignMode {
    pub const ALL: [Self; 3] = [Self::NameMatch, Self::Sequential, Self::Unbound];

    pub fn label(self) -> &'static str {
        match self {
            Self::NameMatch => "Match channel names",
            Self::Sequential => "Fill sequentially from",
            Self::Unbound => "Leave unbound",
        }
    }
}

/// One row in the results table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRow {
    pub source: DiscoveredSource,
    pub selected: bool,
    /// Already present in the show file under this exact `source_id`.
    /// Pre-checked and disabled — re-adding it would be a no-op.
    pub already_configured: bool,
    /// A *different* configured source already points at this host/port.
    /// Adding this one would double-poll one receiver, so the row offers
    /// replacement instead (spec/05 §5.9).
    pub conflicting_source_id: Option<String>,
}

/// A planned bulk add, before it's turned into actions — so the UI can
/// summarize what will change and get confirmation first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AddPlan {
    pub sources: Vec<TelemetrySourceEntry>,
    /// `(channel, source_id, rx_channel)` triples to bind.
    pub bindings: Vec<(ChannelId, String, u16)>,
    /// Configured sources to remove first because a selected device
    /// replaces them (same host/port, different id).
    pub replaced_source_ids: Vec<String>,
    /// Existing bindings this plan would displace. Surfaced before applying
    /// because `BindingTable::set` is exclusive on both sides and would
    /// otherwise steal them silently — a real hazard mid-show.
    pub displaced_channels: Vec<ChannelId>,
    /// Per-row problems that didn't stop the plan, e.g. a channel name that
    /// doesn't resolve. The device is still added, just unbound.
    pub warnings: Vec<String>,
}

impl AddPlan {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Whether applying this needs an explicit confirmation step.
    pub fn needs_confirmation(&self) -> bool {
        !self.displaced_channels.is_empty() || !self.replaced_source_ids.is_empty()
    }

    /// One-line summary for the confirmation prompt.
    pub fn summary(&self) -> String {
        let mut parts = vec![format!("adds {} source(s)", self.sources.len())];
        if !self.bindings.is_empty() {
            parts.push(format!("binds {} channel(s)", self.bindings.len()));
        }
        if !self.displaced_channels.is_empty() {
            parts.push(format!(
                "re-binds {} already-bound channel(s)",
                self.displaced_channels.len()
            ));
        }
        if !self.replaced_source_ids.is_empty() {
            parts.push(format!(
                "replaces {} existing source(s)",
                self.replaced_source_ids.len()
            ));
        }
        parts.join(", ")
    }

    /// The plan as the existing M5.4 actions, in apply order: removals
    /// first so a replaced source and its bindings are gone before the new
    /// one claims the same channels.
    pub fn to_actions(&self) -> Vec<TelemetryAction> {
        let mut actions = Vec::new();
        for source_id in &self.replaced_source_ids {
            actions.push(TelemetryAction::RemoveSource(source_id.clone()));
        }
        for entry in &self.sources {
            actions.push(TelemetryAction::UpsertSource(entry.clone()));
        }
        for (channel, source_id, rx_channel) in &self.bindings {
            actions.push(TelemetryAction::SetBinding {
                channel: *channel,
                binding: Some((source_id.clone(), *rx_channel)),
            });
        }
        actions
    }
}

/// Builds the [`AddPlan`] for the currently-checked rows.
///
/// Pure, and the part worth testing: everything about which channel a
/// receiver lands on is decided here.
pub fn plan_additions(
    rows: &[ScanRow],
    mode: AssignMode,
    sequential_start: ChannelId,
    channels: &[u16],
    bindings: &BindingTable,
) -> AddPlan {
    let mut plan = AddPlan::default();
    let mut next_sequential = sequential_start;
    // Channels this plan has already claimed — a logical channel can be fed
    // by only one receiver channel, so the first claim wins and later ones
    // become warnings rather than silently overwriting.
    let mut claimed: Vec<ChannelId> = Vec::new();

    for row in rows.iter().filter(|r| r.selected && !r.already_configured) {
        let device = &row.source;
        let source_id = device.source_id();
        plan.sources.push(TelemetrySourceEntry::new(
            source_id.clone(),
            device.label(),
            TelemetrySourceKind::ShureSlp {
                host: device.addr.to_string(),
                port: device.port,
                family: mictrace_proto::ShureSlpFamily::UlxQlx,
                channels: device.channels,
            },
        ));
        if let Some(conflicting) = &row.conflicting_source_id {
            if !plan.replaced_source_ids.contains(conflicting) {
                plan.replaced_source_ids.push(conflicting.clone());
            }
        }

        // Chargers have bays, not RF channels — never bindable.
        if device.kind == DiscoveredKind::Charger || mode == AssignMode::Unbound {
            continue;
        }

        for rx_channel in 1..=device.channels {
            let target = match mode {
                AssignMode::NameMatch => match resolve_name(device, rx_channel, channels) {
                    Ok(channel) => Some(channel),
                    Err(reason) => {
                        plan.warnings.push(format!("{}: {reason}", device.label()));
                        None
                    }
                },
                AssignMode::Sequential => {
                    let candidate = next_sequential;
                    next_sequential = next_sequential.saturating_add(1);
                    if channels.contains(&candidate) {
                        Some(candidate)
                    } else {
                        plan.warnings.push(format!(
                            "{}: channel {candidate} doesn't exist in this show",
                            device.label()
                        ));
                        None
                    }
                }
                AssignMode::Unbound => None,
            };

            let Some(channel) = target else { continue };
            if claimed.contains(&channel) {
                plan.warnings.push(format!(
                    "{}: channel {channel} was already claimed by an earlier receiver",
                    device.label()
                ));
                continue;
            }
            claimed.push(channel);
            plan.bindings.push((channel, source_id.clone(), rx_channel));
        }
    }

    plan.displaced_channels = displaced_channels(&plan.bindings, bindings);

    // Removing a source we're also adding would be self-defeating.
    let added: Vec<String> = plan.sources.iter().map(|s| s.source_id.clone()).collect();
    plan.replaced_source_ids.retain(|id| !added.contains(id));
    plan
}

/// Channels whose existing binding `planned` would change or drop, in order
/// of first appearance (so the confirmation can say "re-binds N").
///
/// `BindingTable::set` is exclusive on both sides, so a planned
/// `(channel, source, rx)` disturbs two things: whatever `channel` was bound
/// to before, and whichever *other* channel currently holds that receiver
/// channel. Re-asserting a binding that is already in place is no change.
/// Shared by the scan's bulk add and the binding table's "Fill down" so both
/// apply spec/05 §5.9's confirm-before-displacing rule identically.
pub fn displaced_channels(
    planned: &[(ChannelId, String, u16)],
    table: &BindingTable,
) -> Vec<ChannelId> {
    let mut out: Vec<ChannelId> = Vec::new();
    let mut note = |channel: ChannelId| {
        if !out.contains(&channel) {
            out.push(channel);
        }
    };
    for (channel, source_id, rx) in planned {
        if let Some(existing) = table.binding_for_channel(*channel) {
            if existing.source_id != *source_id || existing.rx_channel != *rx {
                note(*channel);
            }
        }
        if let Some(holder) = table.channel_for(source_id, *rx) {
            if holder != *channel && !planned.iter().any(|(c, ..)| *c == holder) {
                note(holder);
            }
        }
    }
    out
}

/// Resolves a receiver channel's own name to a logical channel.
fn resolve_name(
    device: &DiscoveredSource,
    rx_channel: u16,
    channels: &[u16],
) -> Result<ChannelId, String> {
    let name = device
        .channel_names
        .get(usize::from(rx_channel - 1))
        .map(String::as_str)
        .unwrap_or("");
    if name.is_empty() {
        return Err(format!("rx {rx_channel} has no channel name to match on"));
    }
    let parsed: ChannelId = name.trim().parse().map_err(|_| {
        format!("rx {rx_channel} is named \"{name}\", which isn't a channel number")
    })?;
    if !channels.contains(&parsed) {
        return Err(format!(
            "rx {rx_channel} names channel {parsed}, which doesn't exist in this show"
        ));
    }
    Ok(parsed)
}

/// Annotates freshly-scanned devices against what's already configured.
pub fn rows_for(
    sources: &[DiscoveredSource],
    configured: &[TelemetrySourceConfig],
) -> Vec<ScanRow> {
    sources
        .iter()
        .map(|source| {
            let source_id = source.source_id();
            let already_configured = configured.iter().any(|c| c.source_id == source_id);
            let conflicting_source_id = configured
                .iter()
                .find(|c| c.source_id != source_id && points_at(&c.kind, source))
                .map(|c| c.source_id.clone());
            ScanRow {
                // Everything new is checked by default: the common case is
                // "add the rack I just found", not "pick three of twelve".
                selected: !already_configured,
                already_configured,
                conflicting_source_id,
                source: source.clone(),
            }
        })
        .collect()
}

/// Whether a configured source already talks to this device's host/port.
fn points_at(
    kind: &mictrace_core::telemetry_cfg::TelemetrySourceKind,
    device: &DiscoveredSource,
) -> bool {
    use mictrace_core::telemetry_cfg::TelemetrySourceKind as CoreKind;
    match kind {
        CoreKind::ShureSlp { host, port, .. } | CoreKind::SennheiserSsc { host, port, .. } => {
            host == &device.addr.to_string() && *port == device.port
        }
        CoreKind::MockDemo { .. } => false,
    }
}

/// The scan panel's own state, owned by `app.rs` across frames.
#[derive(Default)]
pub struct ScanPanel {
    pub interface: Option<Ipv4Addr>,
    pub sweep_subnet: bool,
    pub assign_mode: AssignMode,
    pub sequential_start: ChannelId,
    pub rows: Vec<ScanRow>,
    pub report: Option<ScanReport>,
    pub error: Option<String>,
    /// A plan awaiting operator confirmation because it would displace
    /// existing bindings or sources.
    pub pending: Option<AddPlan>,
    handle: Option<ScanHandle>,
}

impl ScanPanel {
    /// Whether a scan is currently running.
    pub fn is_scanning(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }

    /// Pulls the running scan's state into the panel. Called once per frame
    /// before drawing, so results land without the UI blocking on the scan.
    pub fn poll(&mut self, configured: &[TelemetrySourceConfig]) {
        let Some(handle) = &self.handle else { return };
        match handle.state() {
            ScanState::Done(report) => {
                self.rows = rows_for(&report.sources, configured);
                self.report = Some(report);
                self.error = None;
                self.handle = None;
            }
            ScanState::Failed(message) => {
                self.error = Some(message);
                self.handle = None;
            }
            ScanState::Idle | ScanState::Running { .. } => {}
        }
    }

    fn start(&mut self) {
        let Some(interface) = self.interface else {
            self.error = Some("pick the network interface facing the receivers".to_string());
            return;
        };
        self.rows.clear();
        self.report = None;
        self.error = None;
        self.pending = None;
        self.handle = Some(ScanHandle::start(ScanOptions {
            interface,
            sweep_subnet: self.sweep_subnet,
            ..ScanOptions::new(interface)
        }));
    }

    fn progress_text(&self) -> String {
        match self.handle.as_ref().map(|h| h.state()) {
            Some(ScanState::Running { phase, found }) => match phase {
                ScanPhase::Listening => format!("Listening for announcements… ({found} found)"),
                ScanPhase::Sweeping { done, total } => {
                    format!("Probing subnet… {done}/{total}")
                }
                ScanPhase::Confirming { done, total } => {
                    format!("Identifying devices… {done}/{total}")
                }
            },
            _ => String::new(),
        }
    }
}

/// Which interface a fresh scan should start on.
///
/// **Not simply the first one** (X.51): interface enumeration order is the
/// OS's, which on a Mac puts Wi-Fi (`en0`) first, while a wireless rig lives
/// on a dedicated wired NIC on its own subnet — so the default scanned the
/// one network the receivers are guaranteed *not* to be on, reported "no
/// network traffic was received at all", and read as telemetry being
/// completely broken. The show already knows where its receivers are, so
/// prefer the interface sharing a /24 with one of them.
///
/// /24 rather than the interface's real netmask because `InterfaceInfo`
/// doesn't carry one (`net::interfaces`), and every rig this targets is a
/// flat /24. A wrong guess is not costly — it only picks which entry the
/// picker starts on, and the operator can still choose any interface.
///
/// Falls back to the first non-loopback IPv4 when nothing is configured yet
/// (a genuinely first-run scan, where there's nothing better to go on).
fn default_scan_interface(
    interfaces: &[(String, Ipv4Addr)],
    configured: &[TelemetrySourceConfig],
) -> Option<Ipv4Addr> {
    // The *core* kind (what `TelemetrySourceConfig` holds), not the proto
    // one this module imports unqualified — same aliasing `source_label`
    // below already needs.
    use mictrace_core::telemetry_cfg::TelemetrySourceKind as CoreKind;
    let receivers: Vec<Ipv4Addr> = configured
        .iter()
        .filter_map(|source| match &source.kind {
            CoreKind::ShureSlp { host, .. } | CoreKind::SennheiserSsc { host, .. } => {
                host.parse().ok()
            }
            // The mock has no host to match against.
            CoreKind::MockDemo { .. } => None,
        })
        .collect();
    interfaces
        .iter()
        .map(|(_, addr)| *addr)
        .find(|addr| {
            receivers
                .iter()
                .any(|rx| addr.octets()[..3] == rx.octets()[..3])
        })
        .or_else(|| interfaces.first().map(|(_, addr)| *addr))
}

/// Draws the Scan sub-panel, returning any actions the operator triggered.
pub fn show(
    ui: &mut egui::Ui,
    panel: &mut ScanPanel,
    configured: &[TelemetrySourceConfig],
    channels: &[u16],
    bindings: &BindingTable,
) -> Vec<TelemetryAction> {
    let mut actions = Vec::new();
    panel.poll(configured);

    md3::section_heading(ui, "Scan for receivers");

    // --- interface picker + scan controls -------------------------------
    let interfaces: Vec<_> = enumerate_interfaces()
        .into_iter()
        .filter_map(|i| match i.addr {
            std::net::IpAddr::V4(v4) if !i.is_loopback => Some((i.name, v4)),
            _ => None,
        })
        .collect();
    if panel.interface.is_none() {
        panel.interface = default_scan_interface(&interfaces, configured);
    }

    ui.horizontal(|ui| {
        ui.label("Interface:");
        let selected = panel
            .interface
            .map(|addr| {
                interfaces
                    .iter()
                    .find(|(_, a)| *a == addr)
                    .map(|(name, a)| format!("{name} — {a}"))
                    .unwrap_or_else(|| addr.to_string())
            })
            .unwrap_or_else(|| "none".to_string());
        md3::select(ui, "telemetry-scan-interface", selected).show_ui(ui, |ui| {
            for (name, addr) in &interfaces {
                ui.selectable_value(
                    &mut panel.interface,
                    Some(*addr),
                    format!("{name} — {addr}"),
                );
            }
        });
    });

    ui.horizontal(|ui| {
        let scanning = panel.is_scanning();
        // Outlined, not Filled: this panel's Filled slot belongs to the
        // confirmation prompt's Confirm button below when one is showing
        // (a scan's results and a pending confirmation can be on screen
        // at the same time), and "at most one Filled per view" (X.39)
        // means picking one, not letting both light up together.
        let mut start_clicked = false;
        ui.add_enabled_ui(!scanning, |ui| {
            start_clicked = md3::outlined_button(ui, "Scan network").clicked();
        });
        if start_clicked {
            panel.start();
        }
        if scanning && md3::outlined_button(ui, "Stop").clicked() {
            if let Some(handle) = &panel.handle {
                handle.cancel();
            }
        }
        // Part of the scan's own config, reviewed together with the Scan
        // button click -- checkbox, not switch (X.39).
        ui.add(md3::checkbox(
            &mut panel.sweep_subnet,
            "Also probe this subnet",
        ));
    });
    if panel.sweep_subnet {
        ui.small(
            "⚠ Probing sends packets to every address on the selected subnet. \
             Passive scanning alone finds receivers on this network segment.",
        );
    }

    if panel.is_scanning() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(panel.progress_text());
        });
    }
    if let Some(error) = &panel.error {
        ui.colored_label(theme::DANGER, error);
    }

    // --- results --------------------------------------------------------
    if let Some(report) = &panel.report {
        if panel.rows.is_empty() {
            if report.heard_nothing() {
                ui.small(
                    "No network traffic was received at all. Either nothing is announcing on \
                     this interface, or this app lacks permission to receive on the local \
                     network (macOS: System Settings → Privacy & Security → Local Network).",
                );
            } else {
                ui.small(format!(
                    "Scanned and heard {} packet(s), but found no supported receivers.",
                    report.datagrams_seen
                ));
            }
        } else if report.unrecognized > 0 {
            ui.small(format!(
                "{} other device(s) on this network aren't supported receivers and were skipped.",
                report.unrecognized
            ));
        }
    }

    if !panel.rows.is_empty() {
        show_results_table(ui, panel);
        ui.add_space(4.0);
        show_assign_controls(ui, panel);

        let plan = plan_additions(
            &panel.rows,
            panel.assign_mode,
            panel.sequential_start,
            channels,
            bindings,
        );
        for warning in &plan.warnings {
            ui.small(format!("⚠ {warning}"));
        }

        ui.horizontal(|ui| {
            let label = format!("Add {} selected", plan.sources.len());
            // Outlined, not Filled: a click here can itself open the
            // confirmation prompt below (`needs_confirmation`), which has
            // its own Filled Confirm -- both would be on screen at once if
            // this were Filled too, breaking the one-recommended-action
            // convention (X.39).
            let mut add_clicked = false;
            ui.add_enabled_ui(!plan.is_empty(), |ui| {
                add_clicked = md3::outlined_button(ui, label).clicked();
            });
            if add_clicked {
                if plan.needs_confirmation() {
                    panel.pending = Some(plan.clone());
                } else {
                    actions.extend(plan.to_actions());
                    panel.rows.clear();
                }
            }
        });
    }

    // --- confirmation for destructive adds ------------------------------
    let mut resolved = false;
    if let Some(pending) = &panel.pending {
        ui.separator();
        ui.label(format!("This will {}.", pending.summary()));
        ui.horizontal(|ui| {
            // The confirmation's recommended path forward -- Filled;
            // Cancel is the lowest emphasis available (X.39).
            if md3::filled_button(ui, "Confirm").clicked() {
                actions.extend(pending.to_actions());
                resolved = true;
            }
            if md3::text_button(ui, "Cancel").clicked() {
                resolved = true;
            }
        });
    }
    if resolved {
        panel.pending = None;
        panel.rows.clear();
    }

    actions
}

fn show_results_table(ui: &mut egui::Ui, panel: &mut ScanPanel) {
    let (receivers, chargers): (Vec<usize>, Vec<usize>) =
        (0..panel.rows.len()).partition(|i| panel.rows[*i].source.kind == DiscoveredKind::Receiver);

    egui::Grid::new("telemetry-scan-results")
        .num_columns(6)
        .striped(true)
        .show(ui, |ui| {
            ui.strong("");
            ui.strong("Name");
            ui.strong("Model");
            ui.strong("Address");
            ui.strong("Ch");
            ui.strong("Status");
            ui.end_row();
            for index in receivers {
                show_row(ui, &mut panel.rows[index]);
            }
        });

    if !chargers.is_empty() {
        egui::CollapsingHeader::new(format!("Chargers and other devices ({})", chargers.len()))
            .default_open(false)
            .show(ui, |ui| {
                ui.small("These report battery health but have no RF channels to bind.");
                egui::Grid::new("telemetry-scan-chargers")
                    .num_columns(6)
                    .striped(true)
                    .show(ui, |ui| {
                        for index in chargers {
                            show_row(ui, &mut panel.rows[index]);
                        }
                    });
            });
    }
}

fn show_row(ui: &mut egui::Ui, row: &mut ScanRow) {
    ui.add_enabled(
        !row.already_configured,
        egui::Checkbox::without_text(&mut row.selected),
    );
    ui.label(row.source.label());
    ui.label(&row.source.model);
    ui.label(row.source.addr.to_string());
    ui.label(row.source.channels.to_string());
    let status = if row.already_configured {
        "Already added".to_string()
    } else if row.conflicting_source_id.is_some() {
        "Replaces existing".to_string()
    } else if row.source.method == DiscoveryMethod::Swept {
        "New (probed)".to_string()
    } else {
        "New".to_string()
    };
    ui.label(status);
    ui.end_row();
}

fn show_assign_controls(ui: &mut egui::Ui, panel: &mut ScanPanel) {
    ui.horizontal(|ui| {
        ui.label("Assign channels:");
        // A row of mutually-exclusive choices -- md3::tabs, same as
        // `settings.rs`'s zoom/photo-style pickers (X.39).
        let labels: Vec<&str> = AssignMode::ALL.iter().map(|m| m.label()).collect();
        let selected = AssignMode::ALL
            .iter()
            .position(|&m| m == panel.assign_mode)
            .unwrap_or(0);
        if let Some(i) = md3::tabs(ui, selected, &labels) {
            panel.assign_mode = AssignMode::ALL[i];
        }
        if panel.assign_mode == AssignMode::Sequential {
            ui.add(egui::DragValue::new(&mut panel.sequential_start).range(1..=128));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slp_source(host: &str) -> TelemetrySourceConfig {
        TelemetrySourceConfig {
            source_id: format!("shure-slp:{host}"),
            label: host.to_string(),
            kind: mictrace_core::telemetry_cfg::TelemetrySourceKind::ShureSlp {
                host: host.to_string(),
                port: 2202,
                family: mictrace_core::telemetry_cfg::ShureSlpFamily::UlxQlx,
                channels: 4,
            },
        }
    }

    fn iface(name: &str, addr: [u8; 4]) -> (String, Ipv4Addr) {
        (
            name.to_string(),
            Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]),
        )
    }

    /// The scan must start on the NIC the show's receivers are actually on,
    /// not whichever one the OS enumerated first (X.51) — on a Mac that's
    /// Wi-Fi, which is the one network a wired rig is guaranteed not to be
    /// reachable on.
    #[test]
    fn scan_defaults_to_the_interface_the_receivers_are_on() {
        let interfaces = [
            iface("en0", [172, 21, 18, 216]),
            iface("utun10", [100, 115, 98, 2]),
            iface("en7", [10, 249, 2, 171]),
        ];
        let configured = [slp_source("10.249.2.39"), slp_source("10.249.2.40")];
        assert_eq!(
            default_scan_interface(&interfaces, &configured),
            Some(Ipv4Addr::new(10, 249, 2, 171))
        );
    }

    /// Nothing configured yet (a genuine first run) — there's no better
    /// signal than enumeration order, so the old behaviour stands.
    #[test]
    fn scan_falls_back_to_the_first_interface_with_nothing_configured() {
        let interfaces = [
            iface("en0", [172, 21, 18, 216]),
            iface("en7", [10, 249, 2, 171]),
        ];
        assert_eq!(
            default_scan_interface(&interfaces, &[]),
            Some(Ipv4Addr::new(172, 21, 18, 216))
        );
        // ...and likewise when the only source is one with no host at all.
        let mock = TelemetrySourceConfig {
            source_id: "mock".to_string(),
            label: "Mock".to_string(),
            kind: mictrace_core::telemetry_cfg::TelemetrySourceKind::MockDemo { channels: 4 },
        };
        assert_eq!(
            default_scan_interface(&interfaces, &[mock]),
            Some(Ipv4Addr::new(172, 21, 18, 216))
        );
    }

    fn device(name: &str, key: &str, chan_names: &[&str]) -> DiscoveredSource {
        DiscoveredSource {
            device_key: key.to_string(),
            name: name.to_string(),
            model: "ULXD4Q".to_string(),
            firmware: "2.8.6.0".to_string(),
            addr: Ipv4Addr::new(10, 249, 2, 39),
            port: 2202,
            channels: chan_names.len() as u16,
            channel_names: chan_names.iter().map(|s| s.to_string()).collect(),
            kind: DiscoveredKind::Receiver,
            method: DiscoveryMethod::Announced,
        }
    }

    fn selected(source: DiscoveredSource) -> ScanRow {
        ScanRow {
            source,
            selected: true,
            already_configured: false,
            conflicting_source_id: None,
        }
    }

    fn show_channels(n: u16) -> Vec<u16> {
        (1..=n).collect()
    }

    /// The default mode, and the one that needs no operator input on a rig
    /// whose receivers are labelled with house channel numbers.
    #[test]
    fn name_match_binds_each_rx_to_the_channel_it_names() {
        let rows = vec![selected(device("Y005", "K1", &["1", "2", "3", "4"]))];
        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert_eq!(plan.sources.len(), 1);
        assert_eq!(
            plan.bindings,
            vec![
                (1, "shure-slp:K1".to_string(), 1),
                (2, "shure-slp:K1".to_string(), 2),
                (3, "shure-slp:K1".to_string(), 3),
                (4, "shure-slp:K1".to_string(), 4),
            ]
        );
        assert!(plan.warnings.is_empty());
    }

    /// A receiver labelled with something that isn't a channel number must
    /// still be added — just unbound, with the reason surfaced.
    #[test]
    fn unresolvable_names_warn_instead_of_claiming_a_channel() {
        let rows = vec![selected(device("Y005", "K1", &["Lead Vox", "2"]))];
        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert_eq!(plan.sources.len(), 1, "the device is still added");
        assert_eq!(plan.bindings, vec![(2, "shure-slp:K1".to_string(), 2)]);
        assert_eq!(plan.warnings.len(), 1);
        assert!(plan.warnings[0].contains("Lead Vox"));
    }

    #[test]
    fn a_name_outside_the_shows_channel_range_warns() {
        let rows = vec![selected(device("Y005", "K1", &["99"]))];
        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert!(plan.bindings.is_empty());
        assert!(plan.warnings[0].contains("doesn't exist"));
    }

    /// Two receivers both claiming channel 1: first wins, second warns.
    /// Without this the later one would silently steal the binding.
    #[test]
    fn colliding_names_let_the_first_win_and_warn_about_the_second() {
        let rows = vec![
            selected(device("Y005", "K1", &["1"])),
            selected(device("Y006", "K2", &["1"])),
        ];
        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert_eq!(plan.bindings, vec![(1, "shure-slp:K1".to_string(), 1)]);
        assert_eq!(plan.warnings.len(), 1);
        assert!(plan.warnings[0].contains("already claimed"));
    }

    #[test]
    fn sequential_fills_upward_across_receivers() {
        let rows = vec![
            selected(device("Y005", "K1", &["a", "b"])),
            selected(device("Y006", "K2", &["c", "d"])),
        ];
        let plan = plan_additions(
            &rows,
            AssignMode::Sequential,
            5,
            &show_channels(16),
            &BindingTable::new(),
        );
        assert_eq!(
            plan.bindings,
            vec![
                (5, "shure-slp:K1".to_string(), 1),
                (6, "shure-slp:K1".to_string(), 2),
                (7, "shure-slp:K2".to_string(), 1),
                (8, "shure-slp:K2".to_string(), 2),
            ]
        );
    }

    #[test]
    fn unbound_mode_adds_sources_without_touching_bindings() {
        let rows = vec![selected(device("Y005", "K1", &["1", "2"]))];
        let plan = plan_additions(
            &rows,
            AssignMode::Unbound,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert_eq!(plan.sources.len(), 1);
        assert!(plan.bindings.is_empty());
        assert!(!plan.needs_confirmation());
    }

    /// Chargers are addable for battery health but have no RF channels.
    #[test]
    fn a_charger_is_added_but_never_bound() {
        let mut charger = device("SBRC 1", "K9", &[]);
        charger.kind = DiscoveredKind::Charger;
        charger.channels = 8;
        let plan = plan_additions(
            &[selected(charger)],
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert_eq!(plan.sources.len(), 1);
        assert!(
            plan.bindings.is_empty(),
            "a charger has no channels to bind"
        );
    }

    /// `BindingTable::set` is exclusive on both sides, so a bulk add can
    /// quietly steal a channel already bound to something else. It must be
    /// confirmed, not silent.
    #[test]
    fn displacing_an_existing_binding_requires_confirmation() {
        let mut bindings = BindingTable::new();
        bindings.set(1, "shure-slp:OLD", 3);
        let rows = vec![selected(device("Y005", "K1", &["1"]))];
        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &bindings,
        );
        assert_eq!(plan.displaced_channels, vec![1]);
        assert!(plan.needs_confirmation());
        assert!(plan.summary().contains("re-binds 1"));
    }

    #[test]
    fn rebinding_a_channel_to_what_already_feeds_it_is_not_a_displacement() {
        let mut bindings = BindingTable::new();
        bindings.set(1, "shure-slp:K1", 1);
        let rows = vec![selected(device("Y005", "K1", &["1"]))];
        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &bindings,
        );
        assert!(plan.displaced_channels.is_empty());
        assert!(!plan.needs_confirmation());
    }

    /// A second source pointed at one receiver would double-poll it.
    #[test]
    fn a_device_at_a_configured_host_is_flagged_as_a_replacement() {
        let configured = vec![TelemetrySourceConfig {
            source_id: "shure-slp:10.249.2.39:2202".to_string(),
            label: "typed by hand".to_string(),
            kind: mictrace_core::telemetry_cfg::TelemetrySourceKind::ShureSlp {
                host: "10.249.2.39".to_string(),
                port: 2202,
                family: mictrace_core::telemetry_cfg::ShureSlpFamily::UlxQlx,
                channels: 4,
            },
        }];
        let rows = rows_for(&[device("Y005", "K1", &["1"])], &configured);
        assert_eq!(
            rows[0].conflicting_source_id.as_deref(),
            Some("shure-slp:10.249.2.39:2202")
        );

        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert_eq!(
            plan.replaced_source_ids,
            vec!["shure-slp:10.249.2.39:2202".to_string()]
        );
        assert!(plan.needs_confirmation());
        // Removal must be queued before the new source claims the channels.
        let actions = plan.to_actions();
        assert!(matches!(actions[0], TelemetryAction::RemoveSource(_)));
    }

    #[test]
    fn an_already_configured_device_is_checked_but_not_re_added() {
        let configured = vec![TelemetrySourceConfig {
            source_id: "shure-slp:K1".to_string(),
            label: "Y005".to_string(),
            kind: mictrace_core::telemetry_cfg::TelemetrySourceKind::ShureSlp {
                host: "10.249.2.39".to_string(),
                port: 2202,
                family: mictrace_core::telemetry_cfg::ShureSlpFamily::UlxQlx,
                channels: 4,
            },
        }];
        let rows = rows_for(&[device("Y005", "K1", &["1"])], &configured);
        assert!(rows[0].already_configured);
        assert!(!rows[0].selected, "nothing to do, so nothing is checked");

        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn unchecked_rows_are_ignored() {
        let mut row = selected(device("Y005", "K1", &["1"]));
        row.selected = false;
        let plan = plan_additions(
            &[row],
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        assert!(plan.is_empty());
    }

    #[test]
    fn actions_are_ordered_removals_then_sources_then_bindings() {
        let rows = vec![selected(device("Y005", "K1", &["1", "2"]))];
        let plan = plan_additions(
            &rows,
            AssignMode::NameMatch,
            1,
            &show_channels(8),
            &BindingTable::new(),
        );
        let actions = plan.to_actions();
        assert!(matches!(actions[0], TelemetryAction::UpsertSource(_)));
        assert!(actions[1..]
            .iter()
            .all(|a| matches!(a, TelemetryAction::SetBinding { .. })));
    }
}
