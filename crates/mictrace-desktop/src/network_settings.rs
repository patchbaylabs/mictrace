//! Settings→Network (spec/05-desktop-ui.md §5.9: "server name, port, paired
//! clients list with permission toggles + revoke, pairing-code display",
//! TODO M4.3): pending pairing requests (name/kind/addr + the live
//! six-digit code + Cancel), the paired-clients list (fingerprint prefix,
//! last seen, per-row `mark`/`edit` checkboxes + Revoke), and this server's
//! own SPKI fingerprint so a technician can cross-check it against what a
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
//! idea).
//!
//! **Permission checkboxes only edit the stored bits.** Enforcement (M4.9)
//! isn't wired to anything here — see `net::pairing`'s module doc comment.

use mictrace_proto::ClientKind;
use mictrace_server::net::pairing::{PairedClient, PendingPairing};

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

/// Renders Settings→Network into `ui`. `server_fingerprint_hex` is `None`
/// when the server's TLS identity failed to load at startup (Diagnostics
/// already surfaces why — see `MictraceApp::network_identity_error`).
/// `now_unix_s` backs [`relative_time_label`]'s "last seen" column.
pub fn show(
    ui: &mut egui::Ui,
    pending: &[PendingPairing],
    paired: &[PairedClient],
    server_fingerprint_hex: Option<&str>,
    now_unix_s: u64,
) -> Vec<NetworkAction> {
    let mut actions = Vec::new();

    ui.heading("Settings — Network");
    ui.separator();

    ui.label("This server's fingerprint (cross-check it against what a connecting client shows):");
    match server_fingerprint_hex {
        Some(hex) => {
            ui.add(egui::Label::new(egui::RichText::new(hex).monospace().small()).selectable(true));
        }
        None => {
            ui.small("unavailable — see Diagnostics for why");
        }
    }

    ui.separator();
    ui.label("Pending pairing requests");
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
                if ui.button("Cancel").clicked() {
                    actions.push(NetworkAction::CancelPending(request.id));
                }
            });
        }
    }

    ui.separator();
    ui.label("Paired clients");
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
                        ui.add_enabled(false, egui::Checkbox::new(&mut listen, "listen"));

                        let mut mark = client.permissions.mark;
                        if ui.checkbox(&mut mark, "mark").changed() {
                            actions.push(NetworkAction::SetPermissions {
                                fingerprint_hex: client.fingerprint_hex.clone(),
                                mark,
                                edit: client.permissions.edit,
                            });
                        }
                        let mut edit = client.permissions.edit;
                        if ui.checkbox(&mut edit, "edit").changed() {
                            actions.push(NetworkAction::SetPermissions {
                                fingerprint_hex: client.fingerprint_hex.clone(),
                                mark: client.permissions.mark,
                                edit,
                            });
                        }
                    });
                    if ui.button("Revoke").clicked() {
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
