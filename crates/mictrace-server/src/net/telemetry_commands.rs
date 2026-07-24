//! Pure apply logic for the three telemetry-config `Command`s (spec/03
//! §3.3, spec/04 §4.5/§4.6, TODO M5.4): `SetReceiverBinding`,
//! `UpsertTelemetrySource`, `RemoveTelemetrySource`. Mirrors `net::
//! permissions`'s own shape (that module's doc comment): small, deliberately
//! I/O-free, pure functions — no `Project`, no network runtime — so they're
//! unit-testable on their own and reusable wherever `mictrace-desktop`'s
//! `dispatch_command` chokepoint needs the *apply* step of its own
//! validate (`net::permissions::check`) -> apply (this module) -> broadcast
//! (the returned [`DeltaPayload`]) pipeline, the same three-step shape every
//! other command there already follows (e.g. `dispatch_edit_channel`'s
//! `apply_edit_channel` + `broadcast_delta_via_network`).
//!
//! Every function here takes `&mut` (or `&`) references to the live
//! `Vec<TelemetrySourceConfig>`/`BindingTable` a caller already owns
//! (`Project::telemetry_sources`/`Project::bindings` in practice) rather
//! than a whole `Project`, so this module stays testable without
//! constructing one.

use mictrace_core::telemetry_cfg::{BindingTable, TelemetrySourceConfig};
use mictrace_core::wire;
use mictrace_proto::{DeltaPayload, TelemetrySourceEntry};

/// `Command::SetReceiverBinding`: sets `channel`'s binding to
/// `Some((source_id, rx_channel))`, or clears it entirely on `None`.
/// Returns the delta payload to broadcast — the whole (small) config,
/// full-list-replace, matching [`delta_kind::TELEMETRY_CONFIG`]'s own "not
/// worth per-entry diffing" precedent
/// (`mictrace_proto::delta::delta_kind::TELEMETRY_CONFIG`'s doc comment).
pub fn apply_set_receiver_binding(
    bindings: &mut BindingTable,
    sources: &[TelemetrySourceConfig],
    channel: u16,
    binding: Option<(String, u16)>,
) -> DeltaPayload {
    match binding {
        Some((source_id, rx_channel)) => bindings.set(channel, source_id, rx_channel),
        None => bindings.unbind(channel),
    }
    telemetry_config_delta(sources, bindings)
}

/// `Command::UpsertTelemetrySource`: adds a new source, or replaces the
/// existing one with the same `source_id` in place (preserving its
/// position — an edit, not a remove-then-append). `None` if `entry.kind`
/// doesn't decode (`mictrace_core::wire::telemetry_source_kind_from_proto`'s
/// "skip rather than guess" convention for a future proto variant this
/// build predates) — a no-op, nothing is mutated and nothing is broadcast,
/// since there is no valid config to store.
pub fn apply_upsert_telemetry_source(
    sources: &mut Vec<TelemetrySourceConfig>,
    bindings: &BindingTable,
    entry: TelemetrySourceEntry,
) -> Option<DeltaPayload> {
    let config = wire::telemetry_source_config_from_proto(&entry)?;
    match sources.iter_mut().find(|s| s.source_id == config.source_id) {
        Some(existing) => *existing = config,
        None => sources.push(config),
    }
    Some(telemetry_config_delta(sources, bindings))
}

/// `Command::RemoveTelemetrySource`: removes the source (if any) and every
/// binding-table entry that referenced it (`BindingTable::unbind_source`'s
/// own doc comment — a stale binding must never point at a source that no
/// longer exists).
pub fn apply_remove_telemetry_source(
    sources: &mut Vec<TelemetrySourceConfig>,
    bindings: &mut BindingTable,
    source_id: &str,
) -> DeltaPayload {
    sources.retain(|s| s.source_id != source_id);
    bindings.unbind_source(source_id);
    telemetry_config_delta(sources, bindings)
}

fn telemetry_config_delta(
    sources: &[TelemetrySourceConfig],
    bindings: &BindingTable,
) -> DeltaPayload {
    // Canonical sort order MUST match `build_state_snapshot`'s (sources by
    // source_id, bindings by channel): `state_hash` is computed over the
    // canonical encoding, so shipping insertion order here would make every
    // client mirror's hash diverge from the server's on the next
    // `StateHash` broadcast -- a false desync forcing pointless reconnects.
    let mut source_entries: Vec<_> = sources
        .iter()
        .map(wire::telemetry_source_config_to_proto)
        .collect();
    source_entries.sort_by(|a, b| a.source_id.cmp(&b.source_id));
    let mut binding_entries: Vec<_> = bindings
        .entries()
        .iter()
        .map(wire::binding_entry_to_proto)
        .collect();
    binding_entries.sort_by_key(|e| e.channel);
    DeltaPayload::TelemetryConfigChanged {
        sources: source_entries,
        bindings: binding_entries,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::telemetry_cfg::TelemetrySourceKind as CoreKind;
    use mictrace_proto::{ReceiverBindingEntry, TelemetrySourceKind};

    fn mock_config(source_id: &str, channels: u16) -> TelemetrySourceConfig {
        TelemetrySourceConfig {
            source_id: source_id.into(),
            label: format!("{source_id} label"),
            kind: CoreKind::MockDemo { channels },
        }
    }

    fn mock_entry(source_id: &str, channels: u16) -> TelemetrySourceEntry {
        TelemetrySourceEntry::new(
            source_id.into(),
            format!("{source_id} label"),
            TelemetrySourceKind::MockDemo { channels },
        )
    }

    #[test]
    fn apply_set_receiver_binding_binds_and_emits_the_full_table() {
        let mut bindings = BindingTable::new();
        let sources = vec![mock_config("mock:demo", 4)];
        let delta =
            apply_set_receiver_binding(&mut bindings, &sources, 2, Some(("mock:demo".into(), 1)));
        assert_eq!(bindings.channel_for("mock:demo", 1), Some(2));
        match delta {
            DeltaPayload::TelemetryConfigChanged {
                sources: wire_sources,
                bindings: wire_bindings,
            } => {
                assert_eq!(wire_sources.len(), 1);
                assert_eq!(
                    wire_bindings,
                    vec![ReceiverBindingEntry {
                        channel: 2,
                        source_id: "mock:demo".into(),
                        rx_channel: 1,
                    }]
                );
            }
            other => panic!("expected TelemetryConfigChanged, got {other:?}"),
        }
    }

    #[test]
    fn apply_set_receiver_binding_none_unbinds() {
        let mut bindings = BindingTable::new();
        bindings.set(2, "mock:demo", 1);
        let delta = apply_set_receiver_binding(&mut bindings, &[], 2, None);
        assert_eq!(bindings.binding_for_channel(2), None);
        match delta {
            DeltaPayload::TelemetryConfigChanged { bindings, .. } => assert!(bindings.is_empty()),
            other => panic!("expected TelemetryConfigChanged, got {other:?}"),
        }
    }

    #[test]
    fn apply_upsert_telemetry_source_appends_a_new_source() {
        let mut sources = Vec::new();
        let bindings = BindingTable::new();
        let delta =
            apply_upsert_telemetry_source(&mut sources, &bindings, mock_entry("mock:demo", 4))
                .expect("valid entry");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_id, "mock:demo");
        match delta {
            DeltaPayload::TelemetryConfigChanged { sources, .. } => assert_eq!(sources.len(), 1),
            other => panic!("expected TelemetryConfigChanged, got {other:?}"),
        }
    }

    #[test]
    fn apply_upsert_telemetry_source_replaces_an_existing_source_in_place() {
        let mut sources = vec![
            mock_config("a", 1),
            mock_config("mock:demo", 4),
            mock_config("b", 1),
        ];
        let bindings = BindingTable::new();
        apply_upsert_telemetry_source(&mut sources, &bindings, mock_entry("mock:demo", 8))
            .expect("valid entry");
        assert_eq!(
            sources.len(),
            3,
            "must replace in place, not append a duplicate"
        );
        assert_eq!(sources[1].source_id, "mock:demo");
        match &sources[1].kind {
            CoreKind::MockDemo { channels } => assert_eq!(*channels, 8),
            other => panic!("expected MockDemo, got {other:?}"),
        }
    }

    #[test]
    fn apply_remove_telemetry_source_drops_the_source_and_its_bindings() {
        let mut sources = vec![mock_config("mock:demo", 4), mock_config("other", 2)];
        let mut bindings = BindingTable::new();
        bindings.set(1, "mock:demo", 0);
        bindings.set(2, "other", 0);

        let delta = apply_remove_telemetry_source(&mut sources, &mut bindings, "mock:demo");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_id, "other");
        assert_eq!(bindings.channel_for("mock:demo", 0), None);
        assert_eq!(bindings.channel_for("other", 0), Some(2));
        match delta {
            DeltaPayload::TelemetryConfigChanged {
                sources: wire_sources,
                bindings: wire_bindings,
            } => {
                assert_eq!(wire_sources.len(), 1);
                assert_eq!(wire_bindings.len(), 1);
            }
            other => panic!("expected TelemetryConfigChanged, got {other:?}"),
        }
    }

    /// The delta's lists must come out in `build_state_snapshot`'s canonical
    /// order (sources by source_id, bindings by channel) regardless of
    /// insertion order — `telemetry_config_delta`'s own comment explains the
    /// false-desync failure otherwise.
    #[test]
    fn telemetry_config_delta_is_canonically_sorted_regardless_of_insertion_order() {
        let mut bindings = BindingTable::new();
        bindings.set(5, "b-source", 0);
        bindings.set(1, "a-source", 0);
        let sources = vec![mock_config("b-source", 1), mock_config("a-source", 1)];

        match telemetry_config_delta(&sources, &bindings) {
            DeltaPayload::TelemetryConfigChanged {
                sources: wire_sources,
                bindings: wire_bindings,
            } => {
                let ids: Vec<&str> = wire_sources.iter().map(|s| s.source_id.as_str()).collect();
                assert_eq!(ids, vec!["a-source", "b-source"]);
                let channels: Vec<u16> = wire_bindings.iter().map(|b| b.channel).collect();
                assert_eq!(channels, vec![1, 5]);
            }
            other => panic!("expected TelemetryConfigChanged, got {other:?}"),
        }
    }

    #[test]
    fn apply_remove_telemetry_source_on_an_unknown_id_is_a_harmless_no_op() {
        let mut sources = vec![mock_config("mock:demo", 4)];
        let mut bindings = BindingTable::new();
        bindings.set(1, "mock:demo", 0);
        let _ = apply_remove_telemetry_source(&mut sources, &mut bindings, "nonexistent");
        assert_eq!(sources.len(), 1);
        assert_eq!(bindings.channel_for("mock:demo", 0), Some(1));
    }
}
