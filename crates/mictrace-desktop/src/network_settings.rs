//! Settings→Network (spec/05-desktop-ui.md §5.9: "server name, port, paired
//! clients list with permission toggles + revoke, pairing-code display",
//! TODO M4.3): a "Listen on" interface picker ([`ListenSettings`]), pending
//! pairing requests (name/kind/addr + the live six-digit code + Cancel),
//! the paired-clients list (fingerprint prefix, last seen, per-row
//! `mark`/`edit` checkboxes + Revoke), and this server's own SPKI
//! fingerprint so a technician can cross-check it against what a
//! connecting client shows.
//!
//! Pure view-model logic (row formatting) lives here, unit-testable without
//! an `egui::Context` — same split `alerts_panel.rs`/`patch_editor.rs`
//! already establish. [`show`] is the one function that actually paints,
//! and — because it's called from the Settings window's *deferred
//! viewport* closure (`app.rs`), which can't call `&mut self` methods any
//! more than `patch_editor`/`timeline_window`'s deferred viewports can —
//! it returns the operator's clicks as a `Vec<NetworkAction>` for the
//! caller to queue and apply next frame, rather than mutating anything
//! directly (`alerts_panel::show`'s `Vec<AlertAction>` return shape, same
//! idea). [`ListenSettings`] is the one exception: it's a settings value
//! edited in place through `&mut`, same convention `settings::show` uses
//! for `AudioSettings` — see that struct's doc comment for why.
//!
//! **Permission checkboxes only edit the stored bits.** Enforcement (M4.9)
//! isn't wired to anything here — see `net::pairing`'s module doc comment.

use std::net::{IpAddr, SocketAddr};

use mictrace_proto::ClientKind;
use mictrace_server::net::interfaces::InterfaceInfo;
use mictrace_server::net::pairing::{PairedClient, PendingPairing};
use serde::{Deserialize, Serialize};

use crate::theme;
use patchbay_ui::md3;

/// One operator action from this screen — applied by `app.rs` against
/// `MictraceApp::paired_clients` (and, if a session is running, the live
/// `NetworkServer`) after this frame's rendering finishes.
#[derive(Debug, Clone, PartialEq)]
pub enum NetworkAction {
    /// Settings→Network's per-row Revoke button.
    Revoke(String),
    /// A `mark`/`edit` checkbox toggle — always carries both bits (not just
    /// the one that changed) so the apply site is a single
    /// `set_permissions` call rather than a read-modify-write.
    SetPermissions {
        fingerprint_hex: String,
        mark: bool,
        edit: bool,
    },
    /// The operator-side refusal Cancel button on a pending row.
    CancelPending(u64),
    /// The Apply button (spec/05 §5.9): restart the server with the edited
    /// port, interfaces and OSC settings (TODO M4.20).
    Apply,
}

/// What the Apply row needs from the app each frame (TODO M4.20).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetworkApplyView {
    /// Apply is clickable: the server should be running and either the
    /// edits differ from what it was started with or it is not running
    /// (a failed bind, retried by clicking Apply).
    pub enabled: bool,
    /// The edits differ from what the running server was started with.
    pub pending: bool,
    /// The last bind failure, shown next to the button.
    pub error: Option<String>,
    /// Why there is no server to apply to (`--no-network`, client mode, no
    /// identity), if so.
    pub note: Option<String>,
}

/// Settings→Network's "Listen on" interface picker (spec/05 §5.9): which
/// address(es) the QUIC server binds. Persisted in the show file
/// (`show_file::ShowFile::network_listen`) the same way `AudioSettings`
/// is — machine-specific like a device name, re-validated against a live
/// `enumerate_interfaces()` call every time Settings→Network renders rather
/// than trusted blindly, so a `selected` address from a show file opened on
/// a different machine just doesn't show as checked instead of erroring.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListenSettings {
    /// `true` (the default) = ignore `selected` and bind every interface —
    /// today's only behavior before this setting existed. `false` reveals
    /// the per-interface checkboxes and restricts the bind to `selected`.
    pub all_interfaces: bool,
    pub selected: Vec<IpAddr>,
}

impl Default for ListenSettings {
    fn default() -> Self {
        Self {
            all_interfaces: true,
            selected: Vec::new(),
        }
    }
}

/// Settings→Network's OSC bridge sub-section (spec/03 §3.8, spec/05 §5.9
/// line 183-185, TODO M5.15): "enable toggle, port, optional source-IP
/// allowlist, and the outbound alert-target list; the bridge is off until
/// explicitly enabled." Persisted in the show file
/// (`show_file::ShowFile::osc_bridge`) alongside [`ListenSettings`] — per-show,
/// same "machine-specific but still shown-file-scoped" reasoning spec/05
/// §5.9 gives that setting, since the bridge binds "per the same 'Listen on'
/// interface selection as the QUIC server" (spec/03 §3.8) at session start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OscBridgeSettings {
    pub enabled: bool,
    pub port: u16,
    /// Empty = accept a peer on any bound interface (spec/03 §3.8).
    pub allowlist: Vec<IpAddr>,
    /// Outbound `/mictrace/alert/<kind>` targets, default empty (spec/03
    /// §3.8: "Best-effort UDP: a dead target logs periodically").
    pub alert_targets: Vec<SocketAddr>,
}

impl Default for OscBridgeSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            port: mictrace_server::net::osc::DEFAULT_PORT,
            allowlist: Vec::new(),
            alert_targets: Vec::new(),
        }
    }
}

/// The OSC bridge's message reference (spec/03 §3.8) — collapsed by default
/// (`telemetry_scan.rs`'s "Chargers and other devices" disclosure is the
/// precedent for this shape), so an operator deciding whether to enable the
/// bridge can see exactly what it listens for/emits without leaving the app
/// or reading `spec/03-network-protocol.md` — mictrace owns this address
/// namespace, so any sender must emit these exact strings.
fn show_osc_message_reference(ui: &mut egui::Ui) {
    egui::CollapsingHeader::new("Messages")
        .default_open(false)
        .show(ui, |ui| {
            ui.small(
                "Channel numbers are mictrace's own 1-based channels — a \
                 console-channel mapping is the sender's job.",
            );
            egui::Grid::new("osc-bridge-message-reference")
                .num_columns(3)
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Address");
                    ui.strong("Args");
                    ui.strong("Meaning");
                    ui.end_row();

                    ui.monospace("/mictrace/focus");
                    ui.monospace("i32 ch, [string source]");
                    ui.label("\"Look at this channel now\" — flashes/pins the card.");
                    ui.end_row();

                    ui.monospace("/mictrace/cue");
                    ui.monospace("string name, [string source]");
                    ui.label("Active cue changed — Notebook entry (tag \"cue\") + live-cue readout.");
                    ui.end_row();

                    ui.monospace("/mictrace/note");
                    ui.monospace("string text, [string source]");
                    ui.label("Free-form note — Notebook entry.");
                    ui.end_row();

                    ui.monospace("/mictrace/alert/<kind>");
                    ui.monospace("i32 ch, f32 at, string id");
                    ui.label("Outbound only — sent to every alert target on each alert's Active transition.");
                    ui.end_row();
                });
            ui.small(
                "kind ∈ peak | fd | silence | battery | low_rf. [source], where given, \
                 becomes the Notebook entry's author (falls back to \"osc\").",
            );
        });
}

/// The OSC bridge sub-section — enable toggle, port, and the two add/remove
/// list editors (allowlist IPs, `host:port` alert targets). `allowlist_input`/
/// `alert_target_input` are transient per-frame text-entry scratch (not
/// persisted, unlike `osc` itself) — `app.rs` holds them alongside the
/// Settings window's other deferred-viewport scratch state and passes them
/// in by `&mut`, same "settings value edited in place" convention
/// [`show_listen_settings`] already uses, rather than routing a keystroke
/// through a queued `Vec<NetworkAction>`. An entry that fails to parse on
/// "Add" is left in the input box rather than silently discarded, so the
/// operator can see and fix it.
pub(crate) fn show_osc_bridge_settings(
    ui: &mut egui::Ui,
    osc: &mut OscBridgeSettings,
    allowlist_input: &mut String,
    alert_target_input: &mut String,
) {
    md3::section_heading(ui, "OSC bridge");
    ui.small(
        "Third-party show-control tools (a cue engine, QLab/SCS, a Stream \
         Deck) can focus a channel and drop cue/note annotations without \
         pairing. Unauthenticated convenience tier — off by default.",
    );
    ui.add(md3::switch(&mut osc.enabled, "Enable OSC bridge"));
    show_osc_message_reference(ui);
    if !osc.enabled {
        return;
    }

    ui.horizontal(|ui| {
        ui.label("Port");
        ui.add(egui::DragValue::new(&mut osc.port).range(1..=65535));
    });

    ui.add_space(4.0);
    ui.label("Source-IP allowlist (empty = accept any peer)");
    let mut remove_allowlist: Option<usize> = None;
    for (i, addr) in osc.allowlist.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.monospace(addr.to_string());
            if md3::outlined_button(ui, "Remove").clicked() {
                remove_allowlist = Some(i);
            }
        });
    }
    if let Some(i) = remove_allowlist {
        osc.allowlist.remove(i);
    }
    ui.horizontal(|ui| {
        ui.add(md3::text_field(allowlist_input));
        if md3::outlined_button(ui, "Add").clicked() {
            if let Ok(addr) = allowlist_input.trim().parse::<IpAddr>() {
                if !osc.allowlist.contains(&addr) {
                    osc.allowlist.push(addr);
                }
                allowlist_input.clear();
            }
        }
    });

    ui.add_space(4.0);
    ui.label("Outbound alert targets (host:port)");
    let mut remove_target: Option<usize> = None;
    for (i, target) in osc.alert_targets.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.monospace(target.to_string());
            if md3::outlined_button(ui, "Remove").clicked() {
                remove_target = Some(i);
            }
        });
    }
    if let Some(i) = remove_target {
        osc.alert_targets.remove(i);
    }
    ui.horizontal(|ui| {
        ui.add(md3::text_field(alert_target_input));
        if md3::outlined_button(ui, "Add").clicked() {
            if let Ok(target) = alert_target_input.trim().parse::<SocketAddr>() {
                if !osc.alert_targets.contains(&target) {
                    osc.alert_targets.push(target);
                }
                alert_target_input.clear();
            }
        }
    });
}

/// The first 8 hex characters of a SPKI fingerprint — spec/05 §5.9's
/// "fingerprint prefix (first 8 hex chars)". Falls back to the whole string
/// if it's ever shorter than that (shouldn't happen for a real SHA-256 hex
/// digest, but a pure display helper should never panic/index out of
/// bounds on unexpected input).
pub fn fingerprint_prefix(fingerprint_hex: &str) -> &str {
    match fingerprint_hex.char_indices().nth(8) {
        Some((byte_index, _)) => &fingerprint_hex[..byte_index],
        None => fingerprint_hex,
    }
}

/// A short "how long ago" label for a `last_seen`/`first_paired` Unix
/// timestamp, given the caller's notion of "now" (a plain parameter, not
/// `SystemTime::now()` internally, so this stays a pure, deterministically
/// testable function). `0` — [`PairedClient`]'s zero value for a field a
/// forward-compat `#[serde(default)]` filled in — reads as "never" rather
/// than a nonsensical multi-decade-old timestamp.
pub fn relative_time_label(unix_s: u64, now_unix_s: u64) -> String {
    if unix_s == 0 {
        return "never".to_string();
    }
    let elapsed = now_unix_s.saturating_sub(unix_s);
    if elapsed < 60 {
        "just now".to_string()
    } else if elapsed < 3_600 {
        format!("{}m ago", elapsed / 60)
    } else if elapsed < 86_400 {
        format!("{}h ago", elapsed / 3_600)
    } else {
        format!("{}d ago", elapsed / 86_400)
    }
}

fn kind_label(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Desktop => "Desktop",
        ClientKind::Ios => "iOS",
        // `ClientKind` is `#[non_exhaustive]` — a future kind still renders
        // as something rather than failing to compile against.
        _ => "Unknown",
    }
}

/// The "Listen on" section: an "All interfaces" toggle (on by default,
/// today's only behavior) that, when unchecked, reveals a checkbox per
/// `InterfaceInfo` — see [`ListenSettings`]'s doc comment for why this
/// mutates `listen` directly rather than returning actions.
///
/// `pub(crate)`, not private: the first-run setup wizard's Server
/// Connection step (spec/05 §5.13, TODO X.48) embeds just this sub-panel
/// rather than the full [`show`] below (which also renders the paired-
/// clients/pending-pairing lists — meaningless before a session has ever
/// accepted a client).
pub(crate) fn show_listen_settings(
    ui: &mut egui::Ui,
    listen: &mut ListenSettings,
    interfaces: &[InterfaceInfo],
) {
    md3::section_heading(ui, "Listen on");
    // Immediate-effect state (it reveals/hides the per-interface list the
    // instant it's toggled), not a selection reviewed as part of a form --
    // switch, not checkbox (X.39), same reasoning as `settings.rs`'s Auto/
    // All rows.
    ui.add(md3::switch(
        &mut listen.all_interfaces,
        "All interfaces (default)",
    ));

    if !listen.all_interfaces {
        if interfaces.is_empty() {
            ui.small("No interfaces found — falling back to all interfaces.");
        } else {
            for iface in interfaces {
                let mut checked = listen.selected.contains(&iface.addr);
                let label = if iface.is_loopback {
                    format!("{} — {} (loopback)", iface.name, iface.addr)
                } else {
                    format!("{} — {}", iface.name, iface.addr)
                };
                // Picking which of a set of interfaces to bind -- a
                // multi-select reviewed as a group, not an independent
                // on/off -- checkbox (X.39).
                if ui.add(md3::checkbox(&mut checked, label)).changed() {
                    if checked {
                        listen.selected.push(iface.addr);
                    } else {
                        listen.selected.retain(|addr| addr != &iface.addr);
                    }
                }
            }
        }
    }
}

/// Renders Settings→Network into `ui`. `server_fingerprint_hex` is `None`
/// when the server's TLS identity failed to load at startup (Diagnostics
/// already surfaces why — see `MictraceApp::network_identity_error`).
/// `now_unix_s` backs [`relative_time_label`]'s "last seen" column.
///
/// `listen`/`interfaces` back the "Listen on" picker: `listen` is mutated
/// directly (same same-frame `&mut`-param convention `settings::show` uses
/// for `AudioSettings`, not the deferred `Vec<NetworkAction>` this
/// function's other rows use — this is a settings *value*, not a discrete
/// operator action to replay), `interfaces` is a fresh
/// `interfaces::enumerate_interfaces()` call the caller makes once per
/// frame this window is open.
///
/// `port`, `listen` and `osc` are edits that reach the running server only
/// through the **Apply** button (TODO M4.20, spec/05 §5.9): it queues
/// [`NetworkAction::Apply`] and `apply` says whether it is clickable and
/// shows the last bind failure beside it. The button is one widget kind in
/// every state (disabled via `add_enabled_ui`, never swapped for a different
/// widget), so its egui `Id` stays stable.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    pending: &[PendingPairing],
    paired: &[PairedClient],
    server_fingerprint_hex: Option<&str>,
    now_unix_s: u64,
    port: &mut u16,
    listen: &mut ListenSettings,
    interfaces: &[InterfaceInfo],
    osc: &mut OscBridgeSettings,
    osc_allowlist_input: &mut String,
    osc_alert_target_input: &mut String,
    apply: &NetworkApplyView,
) -> Vec<NetworkAction> {
    let mut actions = Vec::new();

    show_listen_settings(ui, listen, interfaces);
    ui.horizontal(|ui| {
        ui.label("Port");
        ui.add(egui::DragValue::new(port).range(1..=65535));
    });
    ui.separator();

    show_osc_bridge_settings(ui, osc, osc_allowlist_input, osc_alert_target_input);
    ui.separator();

    ui.horizontal(|ui| {
        let clicked = ui
            .add_enabled_ui(apply.enabled, |ui| {
                md3::filled_button(ui, "Apply")
                    .on_hover_text("Restart the server with these port, interface and OSC settings")
                    .clicked()
            })
            .inner;
        if clicked {
            actions.push(NetworkAction::Apply);
        }
        if let Some(error) = &apply.error {
            ui.colored_label(theme::DANGER, format!("Server failed to start: {error}"));
        } else if apply.pending {
            ui.colored_label(
                theme::WARN,
                "Pending: Apply restarts the server; connected clients reconnect.",
            );
        } else if let Some(note) = &apply.note {
            ui.small(note);
        }
    });
    ui.small(
        "The server runs from app launch, so none of these need audio stopped. \
         Audio keeps running if the server fails to bind.",
    );
    ui.separator();

    md3::section_heading(ui, "Server fingerprint");
    ui.small("Cross-check this against what a connecting client shows.");
    match server_fingerprint_hex {
        Some(hex) => {
            ui.add(egui::Label::new(egui::RichText::new(hex).monospace().small()).selectable(true));
        }
        None => {
            ui.small("unavailable — see Diagnostics for why");
        }
    }

    ui.separator();
    md3::section_heading(ui, "Pending pairing requests");
    if pending.is_empty() {
        ui.small("No clients are currently waiting to pair.");
    } else {
        for request in pending {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} ({}) — {}",
                    request.name,
                    kind_label(request.kind),
                    request.remote_addr
                ));
                ui.add(egui::Label::new(
                    egui::RichText::new(&request.code)
                        .monospace()
                        .heading()
                        .strong(),
                ));
                if md3::outlined_button(ui, "Cancel").clicked() {
                    actions.push(NetworkAction::CancelPending(request.id));
                }
            });
        }
    }

    ui.separator();
    md3::section_heading(ui, "Paired clients");
    if paired.is_empty() {
        ui.small("No clients have paired yet.");
    } else {
        egui::Grid::new("network-paired-clients")
            .num_columns(6)
            .striped(true)
            .show(ui, |ui| {
                ui.label("Name");
                ui.label("Kind");
                ui.label("Fingerprint");
                ui.label("Last seen");
                ui.label("Permissions");
                ui.label("");
                ui.end_row();

                for client in paired {
                    ui.label(&client.name);
                    ui.label(kind_label(client.kind));
                    ui.monospace(fingerprint_prefix(&client.fingerprint_hex));
                    ui.label(relative_time_label(client.last_seen_unix_s, now_unix_s));
                    ui.horizontal(|ui| {
                        // Always true, always disabled (spec/03 §3.6:
                        // "listen (always)") — see
                        // `mictrace_server::net::pairing::Permissions`'s doc
                        // comment for why it isn't even a stored bit.
                        let mut listen = true;
                        ui.add_enabled(false, md3::checkbox(&mut listen, "listen"));

                        let mut mark = client.permissions.mark;
                        if ui.add(md3::checkbox(&mut mark, "mark")).changed() {
                            actions.push(NetworkAction::SetPermissions {
                                fingerprint_hex: client.fingerprint_hex.clone(),
                                mark,
                                edit: client.permissions.edit,
                            });
                        }
                        let mut edit = client.permissions.edit;
                        if ui.add(md3::checkbox(&mut edit, "edit")).changed() {
                            actions.push(NetworkAction::SetPermissions {
                                fingerprint_hex: client.fingerprint_hex.clone(),
                                mark: client.permissions.mark,
                                edit,
                            });
                        }
                    });
                    // The destructive action this screen is named for in
                    // the X.39 plan -- danger-outlined, not filled (several
                    // rows each carry one, so none of them is "the one
                    // recommended action" a Filled button marks).
                    if md3::danger_button(ui, "Revoke").clicked() {
                        actions.push(NetworkAction::Revoke(client.fingerprint_hex.clone()));
                    }
                    ui.end_row();
                }
            });
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_prefix_takes_the_first_eight_hex_chars() {
        let hex = "0123456789abcdef".repeat(4);
        assert_eq!(fingerprint_prefix(&hex), "01234567");
    }

    #[test]
    fn fingerprint_prefix_does_not_panic_on_a_short_string() {
        assert_eq!(fingerprint_prefix("ab"), "ab");
        assert_eq!(fingerprint_prefix(""), "");
    }

    #[test]
    fn relative_time_label_zero_reads_as_never() {
        assert_eq!(relative_time_label(0, 1_000_000), "never");
    }

    #[test]
    fn relative_time_label_buckets_by_elapsed_time() {
        let now = 1_000_000u64;
        assert_eq!(relative_time_label(now - 5, now), "just now");
        assert_eq!(relative_time_label(now - 120, now), "2m ago");
        assert_eq!(relative_time_label(now - 7_200, now), "2h ago");
        assert_eq!(relative_time_label(now - 172_800, now), "2d ago");
    }

    #[test]
    fn relative_time_label_never_panics_if_last_seen_is_after_now() {
        // A clock skew edge case: `saturating_sub` must keep this at
        // "just now" rather than underflowing.
        assert_eq!(relative_time_label(2_000_000, 1_000_000), "just now");
    }

    #[test]
    fn kind_label_covers_both_known_kinds() {
        assert_eq!(kind_label(ClientKind::Desktop), "Desktop");
        assert_eq!(kind_label(ClientKind::Ios), "iOS");
    }
}
