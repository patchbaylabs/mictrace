//! Telemetry source config + receiver-binding table (spec/04-data-model.md
//! §4.5-4.6, TODO M5.4): the project-persisted twin of `mictrace-telemetry`'s
//! `SourceId`/`ReceiverRef` shapes, plus the `channel <-> receiver channel`
//! binding table spec/05 §5.9's Settings→Telemetry binding UI edits.
//!
//! `mictrace-core` must never depend on `mictrace-telemetry`
//! (AGENTS.md's dependency direction: `telemetry ← server` only) — every
//! type here mirrors that crate's shapes by construction (plain
//! `String`/`u16` fields, a hand-mirrored family enum), never by importing
//! it. Wire conversions to/from `mictrace-proto`'s own mirror of these same
//! shapes live in `wire.rs`, matching every other core<->proto pair.

use serde::{Deserialize, Serialize};

use crate::patch::ChannelId;

/// One binding-table row: which logical channel a receiver channel
/// (`source_id` + `rx_channel`, mirroring `mictrace_telemetry::ReceiverRef`
/// by shape — this module's own doc comment) feeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingEntry {
    pub channel: ChannelId,
    pub source_id: String,
    pub rx_channel: u16,
}

/// Bidirectional channel<->receiver-channel binding table (spec/04 §4.5's
/// binding UI), mirroring [`crate::patch::Patch`]'s own shape and
/// conflict-resolution rule: at most one receiver channel bound to any
/// logical channel, and at most one logical channel fed by any one receiver
/// channel — [`set`](Self::set) replaces on conflict from either side, the
/// same "any existing entry claiming either side is dropped first" rule
/// `Patch::set`'s own doc comment documents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BindingTable {
    entries: Vec<BindingEntry>,
}

impl BindingTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> &[BindingEntry] {
        &self.entries
    }

    /// This channel's current binding, if any.
    pub fn binding_for_channel(&self, channel: ChannelId) -> Option<&BindingEntry> {
        self.entries.iter().find(|e| e.channel == channel)
    }

    /// The logical channel `(source_id, rx_channel)` is bound to, if any —
    /// what the telemetry poller resolves every sample against (spec/04
    /// §4.5, TODO M5.4).
    pub fn channel_for(&self, source_id: &str, rx_channel: u16) -> Option<ChannelId> {
        self.entries
            .iter()
            .find(|e| e.source_id == source_id && e.rx_channel == rx_channel)
            .map(|e| e.channel)
    }

    /// Sets (or replaces) the binding `(source_id, rx_channel) -> channel`.
    /// A receiver channel feeds at most one logical channel and a logical
    /// channel is fed by at most one receiver channel, so any existing
    /// entry claiming either side is dropped first (mirrors
    /// `Patch::set`'s identical rule).
    pub fn set(&mut self, channel: ChannelId, source_id: impl Into<String>, rx_channel: u16) {
        let source_id = source_id.into();
        self.entries.retain(|e| {
            e.channel != channel && !(e.source_id == source_id && e.rx_channel == rx_channel)
        });
        self.entries.push(BindingEntry {
            channel,
            source_id,
            rx_channel,
        });
    }

    /// Removes `channel`'s binding, if any, leaving it unbound.
    pub fn unbind(&mut self, channel: ChannelId) {
        self.entries.retain(|e| e.channel != channel);
    }

    /// Removes every binding referencing `source_id` — called when that
    /// telemetry source itself is removed (`Command::RemoveTelemetrySource`,
    /// spec/04 §4.5/§4.6), so a stale binding can never point at a source
    /// that no longer exists.
    pub fn unbind_source(&mut self, source_id: &str) {
        self.entries.retain(|e| e.source_id != source_id);
    }
}

/// Which Shure receiver family a [`TelemetrySourceKind::ShureSlp`] source
/// talks to — mirrors `mictrace_telemetry::shure_slp::SlpFamily`
/// variant-for-variant (this module's own "no import" doc comment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShureSlpFamily {
    /// ULX-D / QLX-D.
    UlxQlx,
    /// Axient Digital.
    Ad,
    /// SLX-D.
    Slx,
}

/// Which Sennheiser SSC address tree a [`TelemetrySourceKind::SennheiserSsc`]
/// source talks to — mirrors `mictrace_telemetry::sennheiser_ssc::SscFamily`
/// variant-for-variant, same "no import" rationale as [`ShureSlpFamily`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SennheiserSscFamily {
    /// EW-DX (e.g. EW-DX EM 2).
    EwDx,
    /// Digital 6000 (e.g. EM 6000).
    Digital6000,
}

/// A configured telemetry source's protocol + connection details — the
/// core-side source of truth (spec/04 §4.5/§4.6), persisted in the project
/// file. Serde twin of `mictrace_proto::TelemetrySourceKind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TelemetrySourceKind {
    /// The deterministic dev/demo source (`mictrace_telemetry::mock`).
    MockDemo { channels: u16 },
    ShureSlp {
        host: String,
        port: u16,
        family: ShureSlpFamily,
        channels: u16,
    },
    SennheiserSsc {
        host: String,
        port: u16,
        family: SennheiserSscFamily,
        channels: u16,
    },
}

/// Core-side source of truth for one configured telemetry source (spec/04
/// §4.5/§4.6), persisted in the project file. Serde twin of
/// `mictrace_proto::TelemetrySourceEntry` — conversions live in `wire.rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySourceConfig {
    pub source_id: String,
    pub label: String,
    pub kind: TelemetrySourceKind,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbound_channel_and_receiver_are_none() {
        let table = BindingTable::new();
        assert_eq!(table.binding_for_channel(3), None);
        assert_eq!(table.channel_for("mock:demo", 0), None);
    }

    #[test]
    fn set_maps_both_directions() {
        let mut table = BindingTable::new();
        table.set(1, "mock:demo", 0);
        assert_eq!(
            table.binding_for_channel(1),
            Some(&BindingEntry {
                channel: 1,
                source_id: "mock:demo".into(),
                rx_channel: 0,
            })
        );
        assert_eq!(table.channel_for("mock:demo", 0), Some(1));
    }

    #[test]
    fn set_replaces_conflicting_entries_on_either_side() {
        let mut table = BindingTable::new();
        table.set(1, "mock:demo", 0);
        // Channel 1 now fed by rx 1 instead of rx 0.
        table.set(1, "mock:demo", 1);
        assert_eq!(table.channel_for("mock:demo", 0), None);
        assert_eq!(table.channel_for("mock:demo", 1), Some(1));

        // rx 1 now feeds channel 2 instead of channel 1.
        table.set(2, "mock:demo", 1);
        assert_eq!(table.channel_for("mock:demo", 1), Some(2));
        assert_eq!(table.binding_for_channel(1), None);
    }

    #[test]
    fn unbind_removes_only_that_channels_entry() {
        let mut table = BindingTable::new();
        table.set(1, "mock:demo", 0);
        table.set(2, "mock:demo", 1);
        table.unbind(1);
        assert_eq!(table.binding_for_channel(1), None);
        assert_eq!(table.channel_for("mock:demo", 1), Some(2));
    }

    #[test]
    fn unbind_source_removes_every_entry_for_that_source_only() {
        let mut table = BindingTable::new();
        table.set(1, "mock:demo", 0);
        table.set(2, "mock:demo", 1);
        table.set(3, "shure-slp:10.0.0.5:2202", 1);
        table.unbind_source("mock:demo");
        assert_eq!(table.entries().len(), 1);
        assert_eq!(table.channel_for("shure-slp:10.0.0.5:2202", 1), Some(3));
    }

    #[test]
    fn serde_round_trips() {
        let mut table = BindingTable::new();
        table.set(1, "mock:demo", 0);
        let json = serde_json::to_string(&table).expect("serialize");
        let restored: BindingTable = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(table, restored);
    }

    #[test]
    fn telemetry_source_config_serde_round_trips_every_kind() {
        for kind in [
            TelemetrySourceKind::MockDemo { channels: 4 },
            TelemetrySourceKind::ShureSlp {
                host: "10.0.0.5".into(),
                port: 2202,
                family: ShureSlpFamily::Ad,
                channels: 4,
            },
            TelemetrySourceKind::SennheiserSsc {
                host: "10.0.0.6".into(),
                port: 45,
                family: SennheiserSscFamily::Digital6000,
                channels: 2,
            },
        ] {
            let config = TelemetrySourceConfig {
                source_id: "src-1".into(),
                label: "Rack A".into(),
                kind,
            };
            let json = serde_json::to_string(&config).expect("serialize");
            let restored: TelemetrySourceConfig = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(config, restored);
        }
    }
}
