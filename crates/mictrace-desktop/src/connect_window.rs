//! Connect window (spec/03 §3.1, spec/05 §5.1 window map, TODO M4.4):
//! mDNS browse list + manual `host:port` fallback + connection status, all
//! wired through `mictrace_server::net::client_session::ClientSession`.
//! Split the same way `network_settings.rs`/`alerts_panel.rs` are: pure
//! view-model logic (row/status formatting, address parsing) lives here and
//! is unit-testable without an `egui::Context`; [`show`] is the one
//! function that actually paints and — because it's called from the
//! Connect window's *deferred viewport* closure (`app.rs`), which can't
//! call `&mut self` methods any more than any other deferred viewport here
//! can — it returns the operator's clicks as a `Vec<ConnectAction>` for the
//! caller to queue and apply next frame (`network_settings::show`'s
//! `Vec<NetworkAction>` return shape, same idea).
//!
//! [`MdnsBrowser`] is the one *impure* piece here (it owns a real
//! `mdns_sd::ServiceDaemon`): it's meant to live directly on `MictraceApp`
//! (created when the window opens, dropped — which stops browsing — when
//! it closes) and be polled from `app.rs`'s `&mut self` context each frame,
//! same as every other live handle this codebase snapshots into a deferred
//! viewport closure rather than handing over directly.

use std::collections::HashMap;
use std::net::SocketAddr;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use mictrace_server::net::client_session::ClientSessionState;
use mictrace_server::net::mdns;

use crate::theme;
use patchbay_ui::md3;

/// One operator action from this screen — applied by `app.rs` against
/// `MictraceApp::client_session` (and, for `Connect*`, the client identity/
/// TOFU store needed to build a new one) after this frame's rendering
/// finishes.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectAction {
    /// A discovered row's "Connect" button — `advertised_fingerprint_hex`
    /// feeds `client_session::resolve_verifier` (pinned if the TOFU store
    /// already knows it, first-use otherwise).
    Connect {
        addr: SocketAddr,
        name_hint: Option<String>,
        advertised_fingerprint_hex: Option<String>,
    },
    /// The manual-entry "Connect" button, raw text — parsed (and, for a
    /// hostname, DNS-resolved) at apply time in `app.rs`; `parse_manual_target`
    /// below is the pure half of that (format-only) validation, unit-tested
    /// on its own.
    ConnectManualText(String),
    SubmitPairingCode(String),
    Disconnect,
}

/// One discovered server, decoded from an `mdns_sd::ResolvedService` (the
/// impure conversion lives in [`MdnsBrowser::poll`]) into a plain, `Clone`-
/// able row this module's pure functions and `app.rs`'s deferred-viewport
/// snapshot can both work with.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredServerRow {
    pub fullname: String,
    pub name: String,
    pub addr: Option<SocketAddr>,
    pub channel_count: Option<u16>,
    pub proto_ver: Option<u16>,
    pub cert_fingerprint_hex: Option<String>,
    /// The server's `audio` TXT key (spec/03 §3.1, TODO M4.17): `None` for an
    /// older announce that doesn't carry it.
    pub audio_running: Option<bool>,
}

/// The compact audio-state tag shown beside a discovered server's channel
/// count (spec/05 §5.9, TODO M4.21): `None` — nothing shown at all — when the
/// announce has no `audio` key. Pure so the three cases are testable without
/// an `egui::Ui`.
pub fn audio_indicator(row: &DiscoveredServerRow) -> Option<&'static str> {
    row.audio_running.map(|running| {
        if running {
            "audio running"
        } else {
            "audio stopped"
        }
    })
}

/// spec/03 §3.3's "mDNS `ver` lets the client warn before connecting" —
/// thin wrapper over `mdns::is_version_mismatch` kept here so the desktop
/// view-model layer has its own unit-testable entry point, matching this
/// crate's convention of testing predicates at the layer that renders them
/// (`network_settings::relative_time_label`'s tests, for instance).
pub fn row_has_version_mismatch(row: &DiscoveredServerRow) -> bool {
    mdns::is_version_mismatch(row.proto_ver)
}

/// Splits `host:port` manual entry text into its two parts, validating the
/// port is a real `u16` — pure and total, so every malformed input a
/// technician might type (empty, no colon, non-numeric port, out-of-range
/// port) is unit-testable without a socket or DNS lookup. Hostname
/// *resolution* (`ToSocketAddrs`) is deliberately not done here — that's an
/// I/O operation, left to `app.rs`'s apply site (TODO M4.4's doc-noted
/// scope: "manual connections have no advertised cert").
pub fn parse_manual_target(text: &str) -> Result<(String, u16), String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("enter a host:port to connect to".to_string());
    }
    let Some((host, port_str)) = trimmed.rsplit_once(':') else {
        return Err(format!("\"{trimmed}\" is missing a :port"));
    };
    if host.is_empty() {
        return Err("missing host before the ':'".to_string());
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("\"{port_str}\" is not a valid port (1-65535)"))?;
    if port == 0 {
        return Err("port must be nonzero".to_string());
    }
    Ok((host.to_string(), port))
}

/// A one-line summary of `state` — the "state → status-line mapping" this
/// module's view logic is built around, factored out so it's directly
/// unit-testable without painting anything.
pub fn status_line(state: Option<&ClientSessionState>) -> String {
    match state {
        None => "Not connected.".to_string(),
        Some(ClientSessionState::Connecting) => "Connecting…".to_string(),
        Some(ClientSessionState::PairingRequired) => "Waiting for the pairing code…".to_string(),
        Some(ClientSessionState::Connected {
            server_name,
            sample_rate,
            audio_running,
            ..
        }) => {
            let name = server_name.as_deref().unwrap_or("server");
            // A stopped server reports `sample_rate: 0` (spec/03 §3.3): say
            // so instead of printing "0 Hz".
            if *audio_running && *sample_rate > 0 {
                format!("Connected to {name} ({sample_rate} Hz)")
            } else {
                format!("Connected to {name} — audio stopped")
            }
        }
        Some(ClientSessionState::Reconnecting {
            attempt,
            last_error,
        }) => format!("Reconnecting… (attempt {attempt}, last error: {last_error})"),
        Some(ClientSessionState::Failed { reason }) => format!("Connection failed: {reason}"),
        Some(ClientSessionState::IdentityMismatch { expected, observed }) => format!(
            "Connection refused: a different server answered at the saved address \
             (expected {expected}…, got {observed}…)"
        ),
        Some(ClientSessionState::Closed) => "Disconnected.".to_string(),
    }
}

/// Renders the Connect window into `ui`. `connect_error` is set by
/// `app.rs`'s apply site (a manual-entry parse/DNS-resolution failure, or a
/// `ClientSession::connect` failure) — shown until the next successful
/// connect attempt clears it.
pub fn show(
    ui: &mut egui::Ui,
    rows: &[DiscoveredServerRow],
    manual_text: &mut String,
    session_state: Option<&ClientSessionState>,
    pairing_code_input: &mut String,
    connect_error: Option<&str>,
) -> Vec<ConnectAction> {
    let mut actions = Vec::new();

    ui.heading("Connect to a server");
    ui.separator();

    if let Some(err) = connect_error {
        ui.colored_label(theme::DANGER, err);
        ui.separator();
    }

    ui.label("Discovered servers");
    if rows.is_empty() {
        ui.small(
            "No servers found yet — mDNS discovery can take a few seconds, or may be blocked \
             on this network (VLANs on show networks often block multicast); use manual entry \
             below in that case.",
        );
    } else {
        egui::Grid::new("connect-discovered-servers")
            .num_columns(5)
            .striped(true)
            .show(ui, |ui| {
                ui.label("Name");
                ui.label("Address");
                ui.label("Channels");
                ui.label("");
                ui.label("");
                ui.end_row();

                for row in rows {
                    ui.label(&row.name);
                    match row.addr {
                        Some(addr) => ui.label(addr.to_string()),
                        None => ui.label("(no address)"),
                    };
                    ui.horizontal(|ui| {
                        ui.label(
                            row.channel_count
                                .map(|c| c.to_string())
                                .unwrap_or_else(|| "?".to_string()),
                        );
                        if let Some(tag) = audio_indicator(row) {
                            // Stopped is a normal state, not a fault: dim,
                            // never a warning colour.
                            let color = if row.audio_running == Some(true) {
                                theme::OK
                            } else {
                                theme::TEXT_DIM
                            };
                            ui.label(egui::RichText::new(tag).small().color(color));
                        }
                    });
                    if row_has_version_mismatch(row) {
                        ui.colored_label(
                            theme::WARN,
                            format!(
                                "⚠ server is v{} (this client is v{})",
                                row.proto_ver.map(|v| v.to_string()).unwrap_or_default(),
                                mictrace_proto::PROTO_VER
                            ),
                        );
                    } else {
                        ui.label("");
                    }
                    let can_connect = row.addr.is_some();
                    // Outlined, not filled: every row offers the same
                    // action, so none of them is "the one recommended
                    // action" a Filled button marks (X.39's per-view
                    // convention).
                    let mut clicked = false;
                    ui.add_enabled_ui(can_connect, |ui| {
                        clicked = md3::outlined_button(ui, "Connect").clicked();
                    });
                    if clicked {
                        if let Some(addr) = row.addr {
                            actions.push(ConnectAction::Connect {
                                addr,
                                name_hint: Some(row.name.clone()),
                                advertised_fingerprint_hex: row.cert_fingerprint_hex.clone(),
                            });
                        }
                    }
                    ui.end_row();
                }
            });
    }

    ui.separator();
    ui.label("Manual entry (host:port) — for networks that block mDNS (spec/03 §3.1)");
    ui.horizontal(|ui| {
        ui.add(md3::text_field(manual_text));
        // Same reasoning as the per-row Connect buttons above -- outlined,
        // not the one filled action, since this is just another way to
        // reach the same "connect" outcome (X.39).
        if md3::outlined_button(ui, "Connect").clicked() {
            actions.push(ConnectAction::ConnectManualText(manual_text.clone()));
        }
    });

    ui.separator();
    ui.label("Connection status");
    ui.label(status_line(session_state));
    match session_state {
        Some(ClientSessionState::PairingRequired) => {
            ui.label("Enter the 6-digit code shown on the server's screen:");
            ui.horizontal(|ui| {
                ui.add(md3::text_field(pairing_code_input));
                // The one recommended action while this state is showing --
                // nothing else on screen competes with it, so Filled (X.39).
                if md3::filled_button(ui, "Submit").clicked() {
                    actions.push(ConnectAction::SubmitPairingCode(pairing_code_input.clone()));
                }
            });
        }
        Some(ClientSessionState::Connected { .. }) => {
            if md3::outlined_button(ui, "Disconnect").clicked() {
                actions.push(ConnectAction::Disconnect);
            }
        }
        // TODO M4.8: the reconnect supervisor is mid-backoff — "Cancel"
        // here is the same `Disconnect` action (dropping the
        // `ClientSession`), which the supervisor checks for at every await
        // point including mid-backoff-sleep (`ClientSession::drop`'s doc
        // comment), so this stops the retry loop immediately rather than
        // waiting out the current backoff.
        Some(ClientSessionState::Reconnecting { .. }) => {
            if md3::outlined_button(ui, "Cancel").clicked() {
                actions.push(ConnectAction::Disconnect);
            }
        }
        Some(ClientSessionState::Failed { .. } | ClientSessionState::IdentityMismatch { .. })
            if md3::outlined_button(ui, "Dismiss").clicked() =>
        {
            actions.push(ConnectAction::Disconnect);
        }
        _ => {}
    }

    actions
}

/// Which address a launch reconnect should dial from the current mDNS rows
/// (spec/03 §3.7, TODO M4.22): the first row (rows are name-sorted) that
/// announces the saved fingerprint in its `cert` TXT and has an address.
/// Comparison ignores hex case. `None` when the saved server is not (yet)
/// visible, in which case only the saved address is dialed.
pub fn launch_address_for(
    rows: &[DiscoveredServerRow],
    saved_fingerprint_hex: &str,
) -> Option<SocketAddr> {
    rows.iter()
        .filter(|row| {
            row.cert_fingerprint_hex
                .as_deref()
                .is_some_and(|cert| cert.eq_ignore_ascii_case(saved_fingerprint_hex))
        })
        .find_map(|row| row.addr)
}

/// What the "Connecting to <name>…" screen shows (spec/05 §5.9, TODO M4.22).
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchScreenVm {
    pub title: String,
    /// Secondary line: the last error while retrying, or the failure reason.
    pub detail: Option<String>,
    /// A terminal failure: the button is Dismiss (keeps the remembered
    /// server) instead of Cancel (forgets it).
    pub terminal: bool,
}

/// The operator's click on the launch screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchAction {
    Cancel,
    Dismiss,
}

/// `None` once the session is `Connected` (the screen is over).
pub fn launch_screen_vm(name: &str, state: Option<&ClientSessionState>) -> Option<LaunchScreenVm> {
    let connecting = |detail: Option<String>| LaunchScreenVm {
        title: format!("Connecting to {name}…"),
        detail,
        terminal: false,
    };
    let failed = |detail: String| LaunchScreenVm {
        title: format!("Could not reconnect to {name}"),
        detail: Some(detail),
        terminal: true,
    };
    match state {
        Some(ClientSessionState::Connected { .. }) => None,
        None | Some(ClientSessionState::Connecting) | Some(ClientSessionState::PairingRequired) => {
            Some(connecting(None))
        }
        Some(ClientSessionState::Reconnecting {
            attempt,
            last_error,
        }) => Some(connecting(Some(format!(
            "Still trying (attempt {attempt}): {last_error}"
        )))),
        Some(ClientSessionState::Failed { reason }) => Some(failed(reason.clone())),
        Some(ClientSessionState::IdentityMismatch { expected, observed }) => Some(failed(format!(
            "A different server answered at the saved address (expected {expected}…, got \
                 {observed}…). If the server was replaced, connect manually from the Connect \
                 window."
        ))),
        Some(ClientSessionState::Closed) => Some(failed("Disconnected.".to_string())),
    }
}

/// Renders the launch screen in place of the channel grid. One button, one
/// widget kind (`outlined_button`) whether it reads Cancel or Dismiss, so
/// its egui Id never changes across the toggle.
pub fn show_launch_screen(ui: &mut egui::Ui, vm: &LaunchScreenVm) -> Option<LaunchAction> {
    let mut action = None;
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.3);
        ui.heading(&vm.title);
        if let Some(detail) = &vm.detail {
            let color = if vm.terminal {
                theme::DANGER
            } else {
                theme::TEXT_DIM
            };
            ui.add_space(8.0);
            ui.label(egui::RichText::new(detail).color(color));
        }
        ui.add_space(16.0);
        let label = if vm.terminal { "Dismiss" } else { "Cancel" };
        if md3::outlined_button(ui, label).clicked() {
            action = Some(if vm.terminal {
                LaunchAction::Dismiss
            } else {
                LaunchAction::Cancel
            });
        }
    });
    action
}

/// Live mDNS browse (spec/03 §3.1) for `_mictrace._udp.local.`, meant to
/// live on `MictraceApp` for exactly as long as the Connect window is open
/// (`app.rs`'s "an mDNS browser running while the window is open"): created
/// when the window opens, [`poll`](Self::poll)ed once per frame from
/// `&mut self` context (never from inside the deferred viewport closure —
/// this module's own doc comment), dropped (which stops browsing) when the
/// window closes.
pub struct MdnsBrowser {
    daemon: ServiceDaemon,
    receiver: mdns_sd::Receiver<ServiceEvent>,
    rows: HashMap<String, DiscoveredServerRow>,
}

impl MdnsBrowser {
    pub fn start() -> Result<Self, mdns_sd::Error> {
        let daemon = ServiceDaemon::new()?;
        let receiver = daemon.browse(mdns::SERVICE_TYPE)?;
        Ok(Self {
            daemon,
            receiver,
            rows: HashMap::new(),
        })
    }

    /// Drains whatever's arrived on the browse channel since the last
    /// poll — `mdns-sd`'s channel never blocks a `try_recv()`, so this is
    /// safe to call unconditionally every UI frame the Connect window is
    /// open.
    pub fn poll(&mut self) {
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                ServiceEvent::ServiceResolved(resolved) => {
                    let txt = mdns::parse_txt(resolved.get_properties());
                    let addr = resolved
                        .get_addresses_v4()
                        .into_iter()
                        .next()
                        .map(|ip| SocketAddr::new(ip.into(), resolved.get_port()));
                    let row = DiscoveredServerRow {
                        fullname: resolved.get_fullname().to_string(),
                        name: txt
                            .name
                            .unwrap_or_else(|| resolved.get_fullname().to_string()),
                        addr,
                        channel_count: txt.channel_count,
                        proto_ver: txt.proto_ver,
                        cert_fingerprint_hex: txt.cert_fingerprint_hex,
                        audio_running: txt.audio_running,
                    };
                    self.rows.insert(row.fullname.clone(), row);
                }
                ServiceEvent::ServiceRemoved(_service_type, fullname) => {
                    self.rows.remove(&fullname);
                }
                _ => {}
            }
        }
    }

    /// A point-in-time snapshot, sorted by name — same "never hand the live
    /// handle across a viewport boundary, hand a `Vec` snapshot instead"
    /// convention as `ClientRegistry::snapshot`/`PairedClientsStore::snapshot`.
    pub fn rows(&self) -> Vec<DiscoveredServerRow> {
        let mut rows: Vec<DiscoveredServerRow> = self.rows.values().cloned().collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }
}

impl Drop for MdnsBrowser {
    /// Stops browsing and shuts the daemon down — best-effort/logged, same
    /// nonfatal convention as `mictrace_server::net::mdns::MdnsAnnounce::stop`.
    fn drop(&mut self) {
        if let Err(err) = self.daemon.stop_browse(mdns::SERVICE_TYPE) {
            tracing::debug!(error = %err, "mDNS stop_browse failed (daemon likely already gone)");
        }
        if let Err(err) = self.daemon.shutdown() {
            tracing::debug!(error = %err, "mDNS browse daemon shutdown failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, proto_ver: Option<u16>) -> DiscoveredServerRow {
        DiscoveredServerRow {
            fullname: format!("{name}._mictrace._udp.local."),
            name: name.to_string(),
            addr: Some("127.0.0.1:48620".parse().unwrap()),
            channel_count: Some(16),
            proto_ver,
            cert_fingerprint_hex: Some("abc123".to_string()),
            audio_running: Some(true),
        }
    }

    #[test]
    fn version_mismatch_warns_only_when_versions_differ() {
        assert!(!row_has_version_mismatch(&row(
            "A",
            Some(mictrace_proto::PROTO_VER)
        )));
        assert!(row_has_version_mismatch(&row(
            "B",
            Some(mictrace_proto::PROTO_VER + 1)
        )));
        assert!(!row_has_version_mismatch(&row("C", None)));
    }

    fn cert_row(name: &str, cert: Option<&str>, addr: Option<&str>) -> DiscoveredServerRow {
        DiscoveredServerRow {
            cert_fingerprint_hex: cert.map(str::to_string),
            addr: addr.map(|a| a.parse().unwrap()),
            ..row(name, Some(mictrace_proto::PROTO_VER))
        }
    }

    #[test]
    fn launch_address_is_the_row_whose_cert_matches_the_saved_fingerprint() {
        // The server moved: the saved address is gone, the announce shows the
        // new one.
        let rows = vec![
            cert_row("A other", Some("ffff"), Some("10.0.0.9:48620")),
            cert_row("B foh", Some("ABC123"), Some("10.0.0.7:48620")),
        ];
        assert_eq!(
            launch_address_for(&rows, "abc123"),
            Some("10.0.0.7:48620".parse().unwrap())
        );
    }

    #[test]
    fn launch_address_is_none_without_a_matching_or_addressed_row() {
        assert_eq!(launch_address_for(&[], "abc123"), None);
        let rows = vec![
            cert_row("A", Some("ffff"), Some("10.0.0.9:48620")),
            cert_row("B", None, Some("10.0.0.8:48620")),
            cert_row("C", Some("abc123"), None),
        ];
        assert_eq!(launch_address_for(&rows, "abc123"), None);
    }

    #[test]
    fn launch_address_skips_a_matching_row_with_no_address_for_one_with() {
        let rows = vec![
            cert_row("A", Some("abc123"), None),
            cert_row("B", Some("abc123"), Some("10.0.0.7:48620")),
        ];
        assert_eq!(
            launch_address_for(&rows, "abc123"),
            Some("10.0.0.7:48620".parse().unwrap())
        );
    }

    #[test]
    fn launch_screen_vm_covers_progress_failure_mismatch_and_done() {
        let connecting = launch_screen_vm("FOH", Some(&ClientSessionState::Connecting)).unwrap();
        assert_eq!(connecting.title, "Connecting to FOH…");
        assert!(!connecting.terminal);

        let retrying = launch_screen_vm(
            "FOH",
            Some(&ClientSessionState::Reconnecting {
                attempt: 3,
                last_error: "no answer".into(),
            }),
        )
        .unwrap();
        assert!(!retrying.terminal);
        assert!(retrying.detail.unwrap().contains("attempt 3"));

        let failed = launch_screen_vm(
            "FOH",
            Some(&ClientSessionState::Failed {
                reason: "revoked".into(),
            }),
        )
        .unwrap();
        assert!(failed.terminal);
        assert_eq!(failed.detail.as_deref(), Some("revoked"));

        let mismatch = launch_screen_vm(
            "FOH",
            Some(&ClientSessionState::IdentityMismatch {
                expected: "aaaaaaaa".into(),
                observed: "bbbbbbbb".into(),
            }),
        )
        .unwrap();
        assert!(mismatch.terminal);
        assert!(mismatch.detail.unwrap().contains("different server"));

        assert!(launch_screen_vm(
            "FOH",
            Some(&ClientSessionState::Connected {
                server_name: None,
                sample_rate: 48_000,
                clock: 0,
                audio_running: true,
                link_lost: false,
            })
        )
        .is_none());
    }

    #[test]
    fn audio_indicator_covers_running_stopped_and_unknown() {
        let mut r = row("A", Some(mictrace_proto::PROTO_VER));
        assert_eq!(audio_indicator(&r), Some("audio running"));
        r.audio_running = Some(false);
        assert_eq!(audio_indicator(&r), Some("audio stopped"));
        // An older server's announce has no `audio` key: show nothing.
        r.audio_running = None;
        assert_eq!(audio_indicator(&r), None);
    }

    #[test]
    fn parse_manual_target_accepts_host_colon_port() {
        assert_eq!(
            parse_manual_target("192.168.1.50:48620"),
            Ok(("192.168.1.50".to_string(), 48620))
        );
        assert_eq!(
            parse_manual_target("foh-server.local:48620"),
            Ok(("foh-server.local".to_string(), 48620))
        );
    }

    #[test]
    fn parse_manual_target_trims_whitespace() {
        assert_eq!(
            parse_manual_target("  10.0.0.5:9999  "),
            Ok(("10.0.0.5".to_string(), 9999))
        );
    }

    #[test]
    fn parse_manual_target_rejects_empty_input() {
        assert!(parse_manual_target("").is_err());
        assert!(parse_manual_target("   ").is_err());
    }

    #[test]
    fn parse_manual_target_rejects_missing_colon() {
        let err = parse_manual_target("localhost").unwrap_err();
        assert!(err.contains(":port"), "got: {err}");
    }

    #[test]
    fn parse_manual_target_rejects_missing_host() {
        assert!(parse_manual_target(":48620").is_err());
    }

    #[test]
    fn parse_manual_target_rejects_a_non_numeric_or_zero_port() {
        assert!(parse_manual_target("host:not-a-port").is_err());
        assert!(parse_manual_target("host:0").is_err());
        assert!(parse_manual_target("host:99999999").is_err());
    }

    #[test]
    fn status_line_covers_every_state() {
        assert_eq!(status_line(None), "Not connected.");
        assert_eq!(
            status_line(Some(&ClientSessionState::Connecting)),
            "Connecting…"
        );
        assert_eq!(
            status_line(Some(&ClientSessionState::PairingRequired)),
            "Waiting for the pairing code…"
        );
        assert_eq!(
            status_line(Some(&ClientSessionState::Connected {
                server_name: Some("FOH Server".to_string()),
                sample_rate: 48_000,
                clock: 0,
                audio_running: true,
                link_lost: false,
            })),
            "Connected to FOH Server (48000 Hz)"
        );
        // Audio stopped: the server reports rate 0; never print "0 Hz".
        assert_eq!(
            status_line(Some(&ClientSessionState::Connected {
                server_name: Some("FOH Server".to_string()),
                sample_rate: 0,
                clock: 0,
                audio_running: false,
                link_lost: false,
            })),
            "Connected to FOH Server — audio stopped"
        );
        assert_eq!(
            status_line(Some(&ClientSessionState::Connected {
                server_name: None,
                sample_rate: 0,
                clock: 0,
                audio_running: false,
                link_lost: false,
            })),
            "Connected to server — audio stopped"
        );
        assert_eq!(
            status_line(Some(&ClientSessionState::Connected {
                server_name: None,
                sample_rate: 48_000,
                clock: 0,
                audio_running: true,
                link_lost: false,
            })),
            "Connected to server (48000 Hz)"
        );
        assert_eq!(
            status_line(Some(&ClientSessionState::Reconnecting {
                attempt: 2,
                last_error: "link lost".to_string(),
            })),
            "Reconnecting… (attempt 2, last error: link lost)"
        );
        assert_eq!(
            status_line(Some(&ClientSessionState::Failed {
                reason: "revoked".to_string()
            })),
            "Connection failed: revoked"
        );
        assert_eq!(
            status_line(Some(&ClientSessionState::Closed)),
            "Disconnected."
        );
    }
}
