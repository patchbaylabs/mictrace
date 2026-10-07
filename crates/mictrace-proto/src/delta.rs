//! `StateDelta`'s tagged-envelope wire format (spec/03-network-protocol.md
//! §3.3: "unknown-variant tolerance via postcard's forward-compat pattern
//! (wrap deltas in tagged bytes)").
//!
//! Postcard is **not** self-describing. An ordinary
//! `#[derive(Serialize, Deserialize)] enum StateDelta { ... }` would make
//! decoding a variant this build doesn't know about simply *fail* — there's
//! no length/tag framing around a postcard enum's payload for a decoder to
//! skip blindly, unlike (say) JSON where an unknown object key can just be
//! ignored. So `StateDelta` on the wire is not that derived enum; it's a
//! small, always-decodable envelope:
//!
//! ```text
//! StateDelta { kind: u16, payload: Vec<u8> }
//! ```
//!
//! `kind` is a stable numeric tag (see the [`delta_kind`] module)
//! identifying what `payload` holds — itself independently postcard-encoded
//! bytes for one [`DeltaPayload`] variant. Decoding the *envelope* never
//! fails on an unrecognized `kind`: a `u16` plus a length-prefixed
//! `Vec<u8>` decodes identically regardless of what number `kind` holds.
//! Only decoding *inside* a recognized payload can fail (real corruption,
//! not version skew). [`StateDelta::decode`] returns
//! [`DeltaPayload::Unknown`] for any `kind` this build doesn't recognize —
//! a receiver running an older `PROTO_VER` can skip it (drop it, log it,
//! whatever the caller wants) instead of the whole control stream
//! desyncing or erroring out.

use serde::{Deserialize, Serialize};

use crate::error::ProtoError;
use crate::types::{
    AlertEvent, ChannelId, ChannelSnapshot, GroupEntry, GroupId, MarkedEvent, NotebookEntry,
    PatchEntry, ReceiverBindingEntry, TelemetrySourceEntry,
};

/// Stable numeric tags for [`DeltaPayload`] variants. Never renumber an
/// existing constant — that would silently reinterpret old bytes on the
/// wire as the wrong payload type instead of failing loudly; add a new
/// constant (and a matching [`DeltaPayload`] variant) for a new delta kind
/// instead.
pub mod delta_kind {
    pub const CHANNEL_UPDATED: u16 = 1;
    pub const PATCH_CHANGED: u16 = 2;
    pub const ALERT_UPDATED: u16 = 3;
    pub const MARKED_EVENT_ADDED: u16 = 4;
    pub const MIC_CHECK_RESET: u16 = 5;
    /// TODO M4.5: the state-hash desync check (spec/03's "state-hash desync
    /// check"). Purely additive — old readers already tolerate an unknown
    /// `kind` via [`DeltaPayload::Unknown`], so this needs no `PROTO_VER`
    /// bump (same "in-place amendment while v1 is unreleased" precedent
    /// `Command::Pair`/`Event::PairRequired` set, though this one doesn't
    /// even need that excuse — it's a genuinely new, additive `kind`, not a
    /// renumbering).
    pub const STATE_HASH: u16 = 6;
    /// spec/04 §4.5/§4.6's telemetry-source/binding-table config, TODO
    /// M5.4: a full-list replace of both, matching `PATCH_CHANGED`'s own
    /// "the whole table, not per-entry" precedent (`DeltaPayload::
    /// TelemetryConfigChanged`'s own doc comment) — both lists are small
    /// enough that per-entry diffing isn't worth the complexity. Purely
    /// additive, same "old readers already tolerate an unknown `kind`"
    /// reasoning [`STATE_HASH`]'s own doc comment gives — no `PROTO_VER`
    /// bump needed.
    pub const TELEMETRY_CONFIG: u16 = 7;
    /// spec/04 §4.1's `Group` list (TODO M5.9): a full-list replace, same
    /// "not worth per-entry diffing" precedent as [`TELEMETRY_CONFIG`] —
    /// groups are expected to number in the tens at most, not per-channel.
    /// Purely additive, same reasoning as every constant above — no
    /// `PROTO_VER` bump needed.
    pub const GROUPS_CHANGED: u16 = 8;
    /// spec/04 §4.1's `Notebook` entries (spec/05 §5.7, TODO M5.11): one new
    /// entry per broadcast, matching [`MARKED_EVENT_ADDED`]'s own "append,
    /// don't replace" shape — a notebook only ever grows, entries are never
    /// edited or removed once created. Purely additive, same reasoning as
    /// every constant above — no `PROTO_VER` bump needed.
    pub const NOTEBOOK_ENTRY_ADDED: u16 = 9;
    /// spec/03 §3.8's OSC bridge, TODO M5.15: an inbound `/mictrace/focus`
    /// broadcast to every client (server UI included), stamped with the
    /// sending peer's optional `source` string. Not mirrored state — never
    /// joins `StateSnapshot` or affects `state_hash` ([`STATE_HASH`]'s own
    /// doc comment already established that a delta need not be state —
    /// this is consumed for display only. Purely additive, no `PROTO_VER`
    /// bump, same reasoning as every constant above.
    pub const FOCUS_CHANNEL: u16 = 10;
    /// spec/03 §3.8's OSC bridge, TODO M5.15: an inbound `/mictrace/cue`'s
    /// broadcast for the live-cue readout (spec/05 §5.4) — same "not
    /// mirrored state" shape as [`FOCUS_CHANNEL`]. Purely additive, no
    /// `PROTO_VER` bump.
    pub const CUE_FIRED: u16 = 11;
}

/// spec/04 §4.2: "Start mic check" resets channels to `Unchecked`, scoped
/// to everything or one group (spec/05 §5.6's "[Reset all], [Reset group
/// ▾]"). `Group(GroupId)` was added at TODO M5.10, once per-channel
/// mic-check tracking existed to actually reset — purely additive
/// (`Group` appended after `All`, never renumbering it), same "no
/// `PROTO_VER` bump" reasoning every other in-place v1 addition in this
/// module already documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum MicCheckResetScope {
    All,
    Group(GroupId),
}

/// A decoded [`StateDelta`]'s meaning, or [`DeltaPayload::Unknown`] if
/// `kind` wasn't recognized by this build — see this module's doc comment.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum DeltaPayload {
    /// A channel's editable fields changed (see [`crate::types::ChannelPatch`]'s
    /// doc comment for what's edit-able today).
    ChannelUpdated(ChannelSnapshot),
    /// The whole patch table was replaced (spec/04's `Patch` is edited
    /// atomically, not per-entry).
    PatchChanged(Vec<PatchEntry>),
    /// An alert fired, or transitioned status (Ack/Dismiss/Cleared).
    AlertUpdated(AlertEvent),
    /// A new manual fault label (spec/04 §4.8).
    MarkedEventAdded(MarkedEvent),
    /// Mic check was reset (spec/04 §4.2).
    MicCheckReset(MicCheckResetScope),
    /// The server's periodic state-hash broadcast (spec/03's desync check,
    /// TODO M4.5) — a truncated SHA-256 over the postcard encoding of a
    /// canonically-ordered `StateSnapshot`
    /// (`mictrace_core::wire::state_hash`'s doc comment covers the exact
    /// truncation/byte-order contract). A client recomputes the same hash
    /// over its own mirrored state and flags a mismatch rather than trying
    /// to reconcile it in place (v1's remedy is a full reconnect, M4.8).
    StateHash(u64),
    /// The telemetry-source list and/or receiver-binding table changed
    /// (spec/04 §4.5/§4.6, TODO M5.4) — a full-list replace of both (see
    /// [`delta_kind::TELEMETRY_CONFIG`]'s doc comment), sent whenever
    /// `Command::SetReceiverBinding`/`UpsertTelemetrySource`/
    /// `RemoveTelemetrySource` is applied.
    TelemetryConfigChanged {
        sources: Vec<TelemetrySourceEntry>,
        bindings: Vec<ReceiverBindingEntry>,
    },
    /// The group list changed — created, renamed, recolored, removed,
    /// membership edited, or member order reordered (spec/04 §4.1, spec/05
    /// §5.2's drag reorder, TODO M5.9). A full-list replace, same
    /// [`delta_kind::GROUPS_CHANGED`] "not worth per-entry diffing"
    /// reasoning [`TelemetryConfigChanged`] already established.
    GroupsChanged(Vec<GroupEntry>),
    /// A new Notebook entry (spec/04 §4.1, spec/05 §5.7, TODO M5.11) —
    /// `Command::AddNote`'s broadcast, plus every auto-note call site
    /// (`mictrace_core::notebook`'s own doc comment lists all four). An
    /// append, matching [`MARKED_EVENT_ADDED`](delta_kind::MARKED_EVENT_ADDED)'s
    /// own "entries are never edited or removed once created" shape.
    NotebookEntryAdded(NotebookEntry),
    /// spec/03 §3.8's OSC bridge, TODO M5.15: a show-control tool's "look at
    /// this channel now" gesture (`/mictrace/focus`), stamped at receipt.
    /// Display-only (spec/05 §5.2's focus pin) — never joins `StateSnapshot`,
    /// see [`delta_kind::FOCUS_CHANNEL`]'s doc comment.
    FocusChannel { channel: ChannelId, source: String },
    /// spec/03 §3.8's OSC bridge, TODO M5.15: an inbound `/mictrace/cue`,
    /// for the transport strip's live-cue readout (spec/05 §5.4). Display-only,
    /// same non-state shape as [`FocusChannel`].
    CueFired { name: String, source: String },
    /// A delta kind this build doesn't recognize — skippable, see this
    /// module's doc comment.
    Unknown { kind: u16, payload: Vec<u8> },
}

/// Wire envelope: see this module's doc comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateDelta {
    pub kind: u16,
    pub payload: Vec<u8>,
}

impl StateDelta {
    /// Encodes a payload into its tagged envelope. Encoding
    /// [`DeltaPayload::Unknown`] round-trips its `kind`/`payload` bytes
    /// as-is (mainly useful for tests exercising the envelope itself,
    /// since a real sender only ever constructs the known variants).
    pub fn encode(payload: &DeltaPayload) -> Result<Self, ProtoError> {
        let (kind, bytes) = match payload {
            DeltaPayload::ChannelUpdated(v) => {
                (delta_kind::CHANNEL_UPDATED, postcard::to_allocvec(v)?)
            }
            DeltaPayload::PatchChanged(v) => (delta_kind::PATCH_CHANGED, postcard::to_allocvec(v)?),
            DeltaPayload::AlertUpdated(v) => (delta_kind::ALERT_UPDATED, postcard::to_allocvec(v)?),
            DeltaPayload::MarkedEventAdded(v) => {
                (delta_kind::MARKED_EVENT_ADDED, postcard::to_allocvec(v)?)
            }
            DeltaPayload::MicCheckReset(v) => {
                (delta_kind::MIC_CHECK_RESET, postcard::to_allocvec(v)?)
            }
            DeltaPayload::StateHash(v) => (delta_kind::STATE_HASH, postcard::to_allocvec(v)?),
            DeltaPayload::TelemetryConfigChanged { sources, bindings } => (
                delta_kind::TELEMETRY_CONFIG,
                postcard::to_allocvec(&(sources, bindings))?,
            ),
            DeltaPayload::GroupsChanged(groups) => {
                (delta_kind::GROUPS_CHANGED, postcard::to_allocvec(groups)?)
            }
            DeltaPayload::NotebookEntryAdded(entry) => (
                delta_kind::NOTEBOOK_ENTRY_ADDED,
                postcard::to_allocvec(entry)?,
            ),
            DeltaPayload::FocusChannel { channel, source } => (
                delta_kind::FOCUS_CHANNEL,
                postcard::to_allocvec(&(channel, source))?,
            ),
            DeltaPayload::CueFired { name, source } => (
                delta_kind::CUE_FIRED,
                postcard::to_allocvec(&(name, source))?,
            ),
            DeltaPayload::Unknown { kind, payload } => (*kind, payload.clone()),
        };
        Ok(Self {
            kind,
            payload: bytes,
        })
    }

    /// Decodes the envelope's payload. Never errors on an unrecognized
    /// `kind` (returns [`DeltaPayload::Unknown`] instead) — only a
    /// recognized kind whose payload bytes don't actually decode as its
    /// expected shape (real corruption, not version skew) returns `Err`.
    pub fn decode(&self) -> Result<DeltaPayload, ProtoError> {
        Ok(match self.kind {
            delta_kind::CHANNEL_UPDATED => {
                DeltaPayload::ChannelUpdated(postcard::from_bytes(&self.payload)?)
            }
            delta_kind::PATCH_CHANGED => {
                DeltaPayload::PatchChanged(postcard::from_bytes(&self.payload)?)
            }
            delta_kind::ALERT_UPDATED => {
                DeltaPayload::AlertUpdated(postcard::from_bytes(&self.payload)?)
            }
            delta_kind::MARKED_EVENT_ADDED => {
                DeltaPayload::MarkedEventAdded(postcard::from_bytes(&self.payload)?)
            }
            delta_kind::MIC_CHECK_RESET => {
                DeltaPayload::MicCheckReset(postcard::from_bytes(&self.payload)?)
            }
            delta_kind::STATE_HASH => DeltaPayload::StateHash(postcard::from_bytes(&self.payload)?),
            delta_kind::TELEMETRY_CONFIG => {
                let (sources, bindings): (Vec<TelemetrySourceEntry>, Vec<ReceiverBindingEntry>) =
                    postcard::from_bytes(&self.payload)?;
                DeltaPayload::TelemetryConfigChanged { sources, bindings }
            }
            delta_kind::GROUPS_CHANGED => {
                DeltaPayload::GroupsChanged(postcard::from_bytes(&self.payload)?)
            }
            delta_kind::NOTEBOOK_ENTRY_ADDED => {
                DeltaPayload::NotebookEntryAdded(postcard::from_bytes(&self.payload)?)
            }
            delta_kind::FOCUS_CHANNEL => {
                let (channel, source): (ChannelId, String) = postcard::from_bytes(&self.payload)?;
                DeltaPayload::FocusChannel { channel, source }
            }
            delta_kind::CUE_FIRED => {
                let (name, source): (String, String) = postcard::from_bytes(&self.payload)?;
                DeltaPayload::CueFired { name, source }
            }
            kind => DeltaPayload::Unknown {
                kind,
                payload: self.payload.clone(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CheckState;

    fn sample_channel_snapshot() -> ChannelSnapshot {
        ChannelSnapshot {
            id: 5,
            name: "Host Mic".into(),
            mic_check: CheckState::Unchecked,
            actor: None,
            spare: false,
        }
    }

    #[test]
    fn known_kinds_round_trip_through_encode_and_decode() {
        let payload = DeltaPayload::ChannelUpdated(sample_channel_snapshot());
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::CHANNEL_UPDATED);
        let decoded = envelope.decode().expect("decode");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn patch_changed_round_trips() {
        let payload = DeltaPayload::PatchChanged(vec![PatchEntry {
            device_input: 1,
            channel: 1,
        }]);
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn mic_check_reset_round_trips() {
        let payload = DeltaPayload::MicCheckReset(MicCheckResetScope::All);
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn mic_check_reset_group_scope_round_trips() {
        let payload = DeltaPayload::MicCheckReset(MicCheckResetScope::Group(3));
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::MIC_CHECK_RESET);
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn state_hash_round_trips() {
        let payload = DeltaPayload::StateHash(0xDEAD_BEEF_0BAD_F00D);
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::STATE_HASH);
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    /// The core forward-compat guarantee this module exists for: a
    /// `StateDelta` whose `kind` this build has never heard of must still
    /// decode the *envelope* successfully, surfacing as `Unknown` rather
    /// than an error that would otherwise kill the whole control stream.
    #[test]
    fn unrecognized_kind_decodes_as_unknown_not_an_error() {
        let envelope = StateDelta {
            kind: 0xBEEF,
            payload: vec![1, 2, 3, 4, 5],
        };
        let decoded = envelope.decode().expect("unknown kind must not error");
        assert_eq!(
            decoded,
            DeltaPayload::Unknown {
                kind: 0xBEEF,
                payload: vec![1, 2, 3, 4, 5],
            }
        );
    }

    #[test]
    fn telemetry_config_changed_round_trips() {
        use crate::types::{ShureSlpFamily, TelemetrySourceKind};
        let payload = DeltaPayload::TelemetryConfigChanged {
            sources: vec![TelemetrySourceEntry::new(
                "shure-slp:10.0.0.5:2202".into(),
                "Shure ULX-D/QLX-D @ 10.0.0.5:2202".into(),
                TelemetrySourceKind::ShureSlp {
                    host: "10.0.0.5".into(),
                    port: 2202,
                    family: ShureSlpFamily::UlxQlx,
                    channels: 4,
                },
            )],
            bindings: vec![ReceiverBindingEntry {
                channel: 3,
                source_id: "shure-slp:10.0.0.5:2202".into(),
                rx_channel: 1,
            }],
        };
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::TELEMETRY_CONFIG);
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn groups_changed_round_trips() {
        use crate::types::GroupColor;
        let payload = DeltaPayload::GroupsChanged(vec![GroupEntry::new(
            0,
            "Act 1".into(),
            GroupColor::new(200, 0, 0, 255),
            vec![1, 2],
        )]);
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::GROUPS_CHANGED);
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn notebook_entry_added_round_trips() {
        use crate::types::NoteTarget;

        let payload = DeltaPayload::NotebookEntryAdded(NotebookEntry::new(
            1,
            480_000,
            "Cole".into(),
            "buzzing on cue 12".into(),
            vec!["rf".into()],
            false,
            NoteTarget::Channel(4),
            Some(7),
        ));
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::NOTEBOOK_ENTRY_ADDED);
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn notebook_entry_added_round_trips_an_auto_entry() {
        use crate::types::NoteTarget;

        let payload = DeltaPayload::NotebookEntryAdded(NotebookEntry::new(
            2,
            500_000,
            "mictrace".into(),
            "Mic check complete 18/18 — 19:42:05".into(),
            Vec::new(),
            true,
            NoteTarget::Show,
            None,
        ));
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn focus_channel_round_trips() {
        let payload = DeltaPayload::FocusChannel {
            channel: 4,
            source: "console".into(),
        };
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::FOCUS_CHANNEL);
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn focus_channel_round_trips_with_no_source() {
        let payload = DeltaPayload::FocusChannel {
            channel: 0,
            source: String::new(),
        };
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn cue_fired_round_trips() {
        let payload = DeltaPayload::CueFired {
            name: "12".into(),
            source: "osc".into(),
        };
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.kind, delta_kind::CUE_FIRED);
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn groups_changed_round_trips_when_empty() {
        let payload = DeltaPayload::GroupsChanged(Vec::new());
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    #[test]
    fn telemetry_config_changed_round_trips_when_empty() {
        let payload = DeltaPayload::TelemetryConfigChanged {
            sources: Vec::new(),
            bindings: Vec::new(),
        };
        let envelope = StateDelta::encode(&payload).expect("encode");
        assert_eq!(envelope.decode().expect("decode"), payload);
    }

    /// The envelope itself must also survive a raw postcard round trip
    /// (as a receiver would actually encounter it off the wire, not just
    /// via `StateDelta::encode`) even for an unknown kind, since a future
    /// sender might genuinely emit one this build predates.
    #[test]
    fn envelope_with_unrecognized_kind_survives_a_raw_wire_round_trip() {
        let envelope = StateDelta {
            kind: 9999,
            payload: vec![0xAA, 0xBB, 0xCC],
        };
        let bytes = postcard::to_allocvec(&envelope).expect("encode envelope");
        let decoded_envelope: StateDelta = postcard::from_bytes(&bytes).expect("decode envelope");
        assert_eq!(decoded_envelope, envelope);
        assert_eq!(
            decoded_envelope.decode().expect("decode payload"),
            DeltaPayload::Unknown {
                kind: 9999,
                payload: vec![0xAA, 0xBB, 0xCC],
            }
        );
    }
}
