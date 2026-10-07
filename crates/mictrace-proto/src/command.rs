//! `Command`: client → server messages (spec/03-network-protocol.md §3.3).

use serde::{Deserialize, Serialize};

use crate::error::ProtoError;
use crate::types::{
    ChannelId, ChannelPatch, CheckState, ClientKind, FaultClass, GroupColor, GroupId,
    ListenSelection, NoteTarget, SnapshotId, TelemetrySourceEntry, TimeRange, TransportCommand,
};
use crate::AlertId;

/// spec/03 §3.3: `AckAlert { alert, verdict: Ack | Dismiss }` — both
/// outcomes persist as labeled events (spec/04 §4.3's
/// `Active -> Acked | Dismissed -> Cleared`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum AckVerdict {
    Ack,
    Dismiss,
}

/// Client → server (spec/03 §3.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Command {
    /// Handshake: `proto_ver` lets the server refuse clients older than its
    /// minimum (spec/03 §3.3's versioning paragraph).
    Hello {
        proto_ver: u16,
        name: String,
        kind: ClientKind,
    },
    Listen(ListenSelection),
    SetMicCheck {
        channel: ChannelId,
        state: CheckState,
    },
    AddNote {
        target: NoteTarget,
        text: String,
    },
    AckAlert {
        alert: AlertId,
        verdict: AckVerdict,
    },
    /// Manual fault label from the timeline (`mark` permission, spec/03
    /// §3.6, spec/04 §4.8).
    MarkFault {
        channel: ChannelId,
        range: TimeRange,
        class: Option<FaultClass>,
        note: Option<String>,
    },
    RecallSnapshot {
        snapshot: SnapshotId,
    },
    /// Permission-gated (`edit`, spec/03 §3.6).
    EditChannel {
        channel: ChannelId,
        patch: ChannelPatch,
    },
    RequestReplay {
        channel: ChannelId,
        range: TimeRange,
    },
    Ping {
        t: u64,
    },
    /// The operator-typed six-digit pairing code, sent in reply to
    /// [`crate::Event::PairRequired`] (spec/03 §3.1, TODO M4.3). Appended at
    /// the end of the enum rather than inserted near `Hello` — v1 has never
    /// shipped (M4 is this repo's first networking milestone, still
    /// unmerged), so this is an in-place amendment of the unreleased wire
    /// format rather than a version bump: every existing variant keeps its
    /// discriminant, so `PROTO_VER` stays `1` and the golden-byte tests in
    /// `tests/wire_compat.rs` decode unmodified.
    Pair {
        code: String,
    },
    /// Per-client replay scrub (spec/03 §3.2 "Per-client replay transport",
    /// TODO M4.14): `Live`/`Seek`/`JumpBack`/`JumpForward`/`TogglePlay`
    /// against this client's own transport, listen-level permission (a
    /// client may only ever affect its own ears — spec/03 §3.6). Appended
    /// at the end of the enum for the same in-place-v1-amendment reason
    /// [`Pair`]'s doc comment explains above — no `PROTO_VER` bump, existing
    /// variant discriminants and golden bytes are untouched.
    Transport(TransportCommand),
    /// Binds (or unbinds, if `binding` is `None`) `channel` to a receiver
    /// channel (spec/04 §4.5's binding UI, TODO M5.4). Permission-gated
    /// (`edit`, spec/03 §3.6 — same tier as `EditChannel`/patch edits: both
    /// are administrative configuration, not the moment-to-moment
    /// `mark`-level actions). Appended at the end of the enum for the same
    /// in-place-v1-amendment reason [`Pair`]'s doc comment explains above —
    /// no `PROTO_VER` bump, existing variant discriminants and golden bytes
    /// are untouched.
    SetReceiverBinding {
        channel: ChannelId,
        /// `Some((source_id, rx_channel))` to bind; `None` to unbind.
        binding: Option<(String, u16)>,
    },
    /// Adds a new configured telemetry source, or replaces the existing one
    /// with the same `source_id` (spec/05 §5.9's "add/edit receiver sources
    /// (type, IP)"). Same permission tier as [`SetReceiverBinding`].
    UpsertTelemetrySource(TelemetrySourceEntry),
    /// Removes a configured telemetry source and every binding-table entry
    /// referencing it. Same permission tier as [`SetReceiverBinding`].
    RemoveTelemetrySource {
        source_id: String,
    },
    /// Creates a new, empty group (spec/04 §4.1, TODO M5.9). Permission-gated
    /// (`edit`, spec/03 §3.6 — "patch, groups, thresholds, snapshots" is
    /// literally this tier's own spec wording). The server allocates the new
    /// `GroupId`; every client (including the sender) learns it from the
    /// resulting `DeltaPayload::GroupsChanged` broadcast, same "no direct
    /// reply, state broadcasts to everyone" shape every other id-allocating
    /// command here already uses (e.g. `Command::MarkFault`).
    CreateGroup {
        name: String,
        color: GroupColor,
    },
    /// Renames and/or recolors an existing group in place (`None` fields
    /// left untouched, matching [`ChannelPatch`]'s own shape). Same
    /// permission tier as [`CreateGroup`].
    UpdateGroup {
        group: GroupId,
        name: Option<String>,
        color: Option<GroupColor>,
    },
    /// Deletes a group and every snapshot scoped to it
    /// (`mictrace_core::groups::remove_group`'s own doc comment). Same
    /// permission tier as [`CreateGroup`].
    RemoveGroup {
        group: GroupId,
    },
    /// Assigns `channel` to `group`, or un-assigns it entirely if `group` is
    /// `None` (spec/04 §4.1: a channel belongs to at most one group at a
    /// time, `mictrace_core::groups::set_channel_group`'s own doc comment).
    /// Same permission tier as [`CreateGroup`].
    SetChannelGroup {
        channel: ChannelId,
        group: Option<GroupId>,
    },
    /// spec/05 §5.2's "Drag to reorder within a group": replaces `group`'s
    /// member order wholesale. `members` must be exactly a permutation of
    /// the group's current members or the server silently ignores it
    /// (`mictrace_core::groups::reorder_group_members`'s own doc comment —
    /// a reorder must never smuggle in a membership change). Same
    /// permission tier as [`CreateGroup`].
    ReorderGroupMembers {
        group: GroupId,
        members: Vec<ChannelId>,
    },
    /// Captures `group`'s current member state into a new, named `Snapshot`
    /// (spec/04 §4.4, TODO M5.9) — the server allocates the new
    /// `SnapshotId`, same "no direct reply" shape as [`CreateGroup`].
    /// Snapshots stay server-side/project-only (not wire-synced, see
    /// `mictrace_core::project::Project::snapshots`'s own doc comment), so
    /// unlike every other group command this one has no corresponding
    /// broadcast at all — only [`Command::RecallSnapshot`]'s *effects*
    /// (per-member name/alert-override changes) reach clients, through the
    /// ordinary per-field delta paths. Same permission tier as
    /// [`CreateGroup`].
    SaveSnapshot {
        group: GroupId,
        name: String,
    },
    /// spec/04 §4.2's "Start mic check": resets every channel (or one
    /// group's members) to `Unchecked` (spec/05 §5.6's "[Reset all], [Reset
    /// group ▾]", TODO M5.10). `mark` permission — the same tier as
    /// [`SetMicCheck`](Command::SetMicCheck) itself (spec/03 §3.6's `mark`
    /// gates "mic check", and starting a check session is part of the same
    /// workflow §5.6 expects any checking client to drive, e.g. two techs
    /// splitting the stage). Appended at the end of the enum for the same
    /// in-place-v1-amendment reason [`Pair`](Command::Pair)'s doc comment
    /// explains — no `PROTO_VER` bump, existing variant discriminants and
    /// golden bytes are untouched. The server applies the reset and
    /// broadcasts `crate::DeltaPayload::MicCheckReset` with the same scope;
    /// every mirror applies the identical reset locally.
    ResetMicCheck {
        scope: crate::delta::MicCheckResetScope,
    },
    /// Asks the server for the headshot a snapshot's
    /// `ActorProfileEntry::photo_id` named (spec/03 §3.2 "Actor photo
    /// transfer"). The reply is a `UniStreamHeader::ActorPhoto` uni stream,
    /// not a control-stream event; an id the server doesn't recognize (the
    /// photo changed or the show was swapped since the snapshot) is
    /// silently ignored — the next `ChannelUpdated` carries the new id.
    /// Listen-level: it's the same view data the client's card grid
    /// already renders. Appended at the end of the enum, same
    /// no-discriminant-shift convention as [`Pair`](Self::Pair).
    RequestActorPhoto {
        photo_id: u64,
    },
}

impl Command {
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        Ok(postcard::to_allocvec(self)?)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(postcard::from_bytes(bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ListenSelection;

    fn assert_round_trips(command: &Command) {
        let bytes = command.encode().expect("encode");
        let decoded = Command::decode(&bytes).expect("decode");
        assert_eq!(&decoded, command);
    }

    #[test]
    fn hello_round_trips() {
        assert_round_trips(&Command::Hello {
            proto_ver: 1,
            name: "FOH iPad".into(),
            kind: ClientKind::Ios,
        });
    }

    #[test]
    fn listen_round_trips_every_selection_shape() {
        assert_round_trips(&Command::Listen(ListenSelection::None));
        assert_round_trips(&Command::Listen(ListenSelection::solo(12)));
        assert_round_trips(&Command::Listen(ListenSelection::multi([
            (1, 1.0),
            (2, 0.5),
        ])));
    }

    #[test]
    fn set_mic_check_round_trips() {
        assert_round_trips(&Command::SetMicCheck {
            channel: 4,
            state: CheckState::Checked {
                by: "Cole".into(),
                at: 480_000,
            },
        });
    }

    #[test]
    fn add_note_round_trips() {
        assert_round_trips(&Command::AddNote {
            target: NoteTarget::Channel(4),
            text: "buzzing on cue 12".into(),
        });
    }

    #[test]
    fn ack_alert_round_trips_both_verdicts() {
        assert_round_trips(&Command::AckAlert {
            alert: 42,
            verdict: AckVerdict::Ack,
        });
        assert_round_trips(&Command::AckAlert {
            alert: 43,
            verdict: AckVerdict::Dismiss,
        });
    }

    #[test]
    fn mark_fault_round_trips_with_and_without_optional_fields() {
        assert_round_trips(&Command::MarkFault {
            channel: 7,
            range: TimeRange::new(48_000, 96_000),
            class: Some(FaultClass::Moisture),
            note: Some("smells damp".into()),
        });
        assert_round_trips(&Command::MarkFault {
            channel: 7,
            range: TimeRange::new(48_000, 96_000),
            class: None,
            note: None,
        });
    }

    #[test]
    fn request_actor_photo_round_trips() {
        assert_round_trips(&Command::RequestActorPhoto { photo_id: u64::MAX });
    }

    #[test]
    fn recall_snapshot_round_trips() {
        assert_round_trips(&Command::RecallSnapshot { snapshot: 3 });
    }

    #[test]
    fn edit_channel_round_trips() {
        assert_round_trips(&Command::EditChannel {
            channel: 2,
            patch: ChannelPatch {
                name: Some("Lav 12".into()),
                actor: None,
            },
        });
    }

    #[test]
    fn edit_channel_round_trips_an_actor_edit() {
        use crate::types::ActorProfileEntry;

        assert_round_trips(&Command::EditChannel {
            channel: 2,
            patch: ChannelPatch::new(None).with_actor(Some(ActorProfileEntry::new(
                "Anna".into(),
                "Lead".into(),
                Some("she/her".into()),
                Some("actors/anna.jpg".into()),
            ))),
        });
        assert_round_trips(&Command::EditChannel {
            channel: 2,
            patch: ChannelPatch::new(None).with_actor(None),
        });
    }

    #[test]
    fn request_replay_round_trips() {
        assert_round_trips(&Command::RequestReplay {
            channel: 9,
            range: TimeRange::new(0, 48_000),
        });
    }

    #[test]
    fn ping_round_trips() {
        assert_round_trips(&Command::Ping { t: 123_456_789 });
    }

    #[test]
    fn pair_round_trips() {
        assert_round_trips(&Command::Pair {
            code: "042917".into(),
        });
    }

    #[test]
    fn transport_round_trips_every_command_shape() {
        use crate::types::TransportCommand;
        assert_round_trips(&Command::Transport(TransportCommand::Live));
        assert_round_trips(&Command::Transport(TransportCommand::Seek(48_000)));
        assert_round_trips(&Command::Transport(TransportCommand::JumpBack(480_000)));
        assert_round_trips(&Command::Transport(TransportCommand::JumpForward(480_000)));
        assert_round_trips(&Command::Transport(TransportCommand::TogglePlay));
    }

    #[test]
    fn set_receiver_binding_round_trips_bind_and_unbind() {
        assert_round_trips(&Command::SetReceiverBinding {
            channel: 4,
            binding: Some(("mock:demo".into(), 2)),
        });
        assert_round_trips(&Command::SetReceiverBinding {
            channel: 4,
            binding: None,
        });
    }

    #[test]
    fn upsert_telemetry_source_round_trips() {
        use crate::types::TelemetrySourceKind;
        assert_round_trips(&Command::UpsertTelemetrySource(TelemetrySourceEntry::new(
            "mock:demo".into(),
            "Demo receiver".into(),
            TelemetrySourceKind::MockDemo { channels: 4 },
        )));
    }

    #[test]
    fn remove_telemetry_source_round_trips() {
        assert_round_trips(&Command::RemoveTelemetrySource {
            source_id: "mock:demo".into(),
        });
    }

    #[test]
    fn create_group_round_trips() {
        use crate::types::GroupColor;
        assert_round_trips(&Command::CreateGroup {
            name: "Act 1".into(),
            color: GroupColor::new(200, 0, 0, 255),
        });
    }

    #[test]
    fn update_group_round_trips_with_and_without_optional_fields() {
        use crate::types::GroupColor;
        assert_round_trips(&Command::UpdateGroup {
            group: 1,
            name: Some("Renamed".into()),
            color: Some(GroupColor::new(1, 2, 3, 255)),
        });
        assert_round_trips(&Command::UpdateGroup {
            group: 1,
            name: None,
            color: None,
        });
    }

    #[test]
    fn remove_group_round_trips() {
        assert_round_trips(&Command::RemoveGroup { group: 3 });
    }

    #[test]
    fn set_channel_group_round_trips_assign_and_unassign() {
        assert_round_trips(&Command::SetChannelGroup {
            channel: 4,
            group: Some(1),
        });
        assert_round_trips(&Command::SetChannelGroup {
            channel: 4,
            group: None,
        });
    }

    #[test]
    fn reorder_group_members_round_trips() {
        assert_round_trips(&Command::ReorderGroupMembers {
            group: 1,
            members: vec![3, 1, 2],
        });
    }

    #[test]
    fn save_snapshot_round_trips() {
        assert_round_trips(&Command::SaveSnapshot {
            group: 1,
            name: "Act 1 cast".into(),
        });
    }

    #[test]
    fn reset_mic_check_round_trips_both_scopes() {
        use crate::delta::MicCheckResetScope;
        assert_round_trips(&Command::ResetMicCheck {
            scope: MicCheckResetScope::All,
        });
        assert_round_trips(&Command::ResetMicCheck {
            scope: MicCheckResetScope::Group(2),
        });
    }
}
