//! Command → required-permission mapping + allow/deny decision (spec/03
//! §3.6 "Permissions", TODO M4.9). Two small, deliberately pure functions —
//! no registry, no store, no network runtime — so they're unit-testable on
//! their own and reusable wherever `mictrace-desktop`'s `dispatch_command`
//! chokepoint (or its successor, if that chokepoint ever moves) needs the
//! answer; see that function's own doc comment for where the impure lookup
//! glue (`ClientId` -> fingerprint -> live `PairedClient`) lives instead.

use mictrace_proto::{Command, DeniedPermission};

use crate::net::pairing::Permissions;

/// The permission a `Command` requires before it may be applied for a
/// `CommandOrigin::Client` (spec/03 §3.6: `mark` gates "mic check, notes,
/// ack alerts", `edit` gates "patch, groups, snapshots"). Server-only
/// commands ([`is_server_only`]) also report `Edit` here — the closest
/// existing wire value — but [`check`] denies them whatever the client's
/// bits.
/// `None` means listen-level — every paired client always has `listen`
/// (spec/03 §3.6 "listen (always)", structurally unrevocable per
/// `pairing::Permissions::listen`'s doc comment), so there is nothing to
/// check.
///
/// `Command` is `#[non_exhaustive]`; a future variant this build predates
/// falls through to the wildcard arm, which defaults to `Edit` — the more
/// restrictive of the two gated permissions, rather than `None` — so an
/// unrecognized command fails **closed** (denied until this crate is
/// updated to know what it actually needs) instead of silently sailing
/// through unchecked. There is no way to construct a genuinely-unknown
/// `Command` variant from within this same compiled build to exercise that
/// arm directly (`#[non_exhaustive]` on an enum blocks external crates from
/// *adding* variants, not from constructing the ones that already exist —
/// unlike `DeltaPayload::Unknown`, `Command` has no wire-level escape hatch
/// a test could construct), so this fail-closed default is verified by
/// inspection/doc rather than a dedicated test — every variant that exists
/// today is covered by this module's `required_permission_matches_spec_*`
/// tests instead.
pub fn required_permission(command: &Command) -> Option<DeniedPermission> {
    match command {
        Command::Listen(_)
        | Command::RequestReplay { .. }
        | Command::RequestActorPhoto { .. }
        | Command::Transport(_)
        | Command::Ping { .. }
        | Command::Hello { .. }
        | Command::Pair { .. } => None,
        Command::SetMicCheck { .. }
        | Command::AddNote { .. }
        | Command::AckAlert { .. }
        | Command::MarkFault { .. }
        // Starting a mic-check session (reset all/group, spec/04 §4.2,
        // TODO M5.10) is part of the same mic-check workflow spec/03
        // §3.6's `mark` tier gates ("mic check, notes, ack alerts") --
        // `Command::ResetMicCheck`'s own doc comment.
        | Command::ResetMicCheck { .. } => Some(DeniedPermission::Mark),
        Command::EditChannel { .. }
        | Command::RecallSnapshot { .. }
        // Server-only (`is_server_only`): reported as `Edit`, the closest
        // value `DeniedPermission` has, but never granted to a client.
        | Command::SetReceiverBinding { .. }
        | Command::UpsertTelemetrySource(_)
        | Command::RemoveTelemetrySource { .. }
        // Groups + snapshots (spec/04 §4.1/§4.4, TODO M5.9) — spec/03
        // §3.6's `edit` tier is "patch, groups, snapshots".
        | Command::CreateGroup { .. }
        | Command::UpdateGroup { .. }
        | Command::RemoveGroup { .. }
        | Command::SetChannelGroup { .. }
        | Command::ReorderGroupMembers { .. }
        | Command::SaveSnapshot { .. } => Some(DeniedPermission::Edit),
        // Fail-closed default for a future `Command` variant — this
        // function's own doc comment.
        _ => Some(DeniedPermission::Edit),
    }
}

/// Commands only the server's own UI may issue — denied from every client,
/// whatever its permission bits (spec/03 §3.6 "Server-only"). Telemetry
/// source/binding config (spec/04 §4.5/§4.6) is the server's own receiver
/// wiring: the server is the one polling those receivers, on its own show
/// network. (Alert thresholds are server-only too, but have no `Command` at
/// all, so there is nothing to list for them here.)
///
/// They stay `Command`s rather than leaving the protocol because the
/// server's own UI applies them through the same `dispatch_command` path
/// (spec/04 §4.6), as `CommandOrigin::Server`, which never reaches
/// [`check`].
pub fn is_server_only(command: &Command) -> bool {
    matches!(
        command,
        Command::SetReceiverBinding { .. }
            | Command::UpsertTelemetrySource(_)
            | Command::RemoveTelemetrySource { .. }
    )
}

/// Decides allow/deny for one `Command` given a client's live permission
/// bits (spec/03 §3.6, TODO M4.9). `permissions: None` is the caller's "this
/// client's permissions can't be established right now" case
/// (`mictrace-desktop`'s `dispatch_command` doc comment: a registry lookup
/// that came back empty — the connection just ended — or a fingerprint no
/// longer in the paired store at all, i.e. revoked mid-session) and denies
/// every command that isn't already listen-level — the same fail-closed
/// default `required_permission`'s own doc comment documents for an
/// unrecognized future `Command` variant, applied here too: "can't tell"
/// and "definitely not allowed" get the same answer.
pub fn check(permissions: Option<&Permissions>, command: &Command) -> Result<(), DeniedPermission> {
    let Some(required) = required_permission(command) else {
        return Ok(());
    };
    if is_server_only(command) {
        return Err(required);
    }
    let allowed = match (permissions, required) {
        (Some(p), DeniedPermission::Mark) => p.mark,
        (Some(p), DeniedPermission::Edit) => p.edit,
        (None, _) => false,
        // `DeniedPermission` is `#[non_exhaustive]`; a future variant this
        // build predates has no known bit on `Permissions` to check against
        // yet, so it fails closed too.
        (Some(_), _) => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(required)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_proto::{
        AckVerdict, ChannelPatch, CheckState, ClientKind, FaultClass, ListenSelection, NoteTarget,
        TimeRange, TransportCommand,
    };

    fn mark_only() -> Permissions {
        Permissions::new(true, false)
    }

    fn edit_only() -> Permissions {
        Permissions::new(false, true)
    }

    fn none() -> Permissions {
        Permissions::new(false, false)
    }

    fn both() -> Permissions {
        Permissions::new(true, true)
    }

    #[test]
    fn required_permission_is_none_for_every_listen_level_command() {
        for command in [
            Command::Listen(ListenSelection::None),
            Command::RequestReplay {
                channel: 0,
                range: TimeRange::new(0, 1),
            },
            Command::RequestActorPhoto { photo_id: 1 },
            Command::Ping { t: 0 },
            Command::Hello {
                proto_ver: 1,
                name: "x".into(),
                kind: ClientKind::Desktop,
            },
            Command::Pair {
                code: "000000".into(),
            },
        ] {
            assert_eq!(
                required_permission(&command),
                None,
                "{command:?} must be listen-level (never denied)"
            );
        }
    }

    /// spec/03 §3.2 "Per-client replay transport" (TODO M4.14): a client's
    /// own scrub is listen-level — "a client may only ever affect its own
    /// ears" — same as `Command::Listen` itself, for every
    /// `TransportCommand` shape.
    #[test]
    fn required_permission_is_none_for_every_transport_command_shape() {
        for transport in [
            TransportCommand::Live,
            TransportCommand::Seek(48_000),
            TransportCommand::JumpBack(480_000),
            TransportCommand::JumpForward(480_000),
            TransportCommand::TogglePlay,
        ] {
            let command = Command::Transport(transport);
            assert_eq!(
                required_permission(&command),
                None,
                "{command:?} must be listen-level (never denied)"
            );
            assert_eq!(check(None, &command), Ok(()));
            assert_eq!(check(Some(&none()), &command), Ok(()));
        }
    }

    #[test]
    fn required_permission_is_mark_for_every_spec_03_3_6_mark_command() {
        for command in [
            Command::SetMicCheck {
                channel: 0,
                state: CheckState::Unchecked,
            },
            Command::AddNote {
                target: NoteTarget::Show,
                text: "note".into(),
            },
            Command::AckAlert {
                alert: 1,
                verdict: AckVerdict::Ack,
            },
            Command::MarkFault {
                channel: 0,
                range: TimeRange::new(0, 1),
                class: None,
                note: None,
            },
            Command::ResetMicCheck {
                scope: mictrace_proto::MicCheckResetScope::All,
            },
            Command::ResetMicCheck {
                scope: mictrace_proto::MicCheckResetScope::Group(1),
            },
        ] {
            assert_eq!(
                required_permission(&command),
                Some(DeniedPermission::Mark),
                "{command:?} must require mark"
            );
        }
    }

    #[test]
    fn required_permission_is_edit_for_every_spec_03_3_6_edit_command() {
        for command in [
            Command::EditChannel {
                channel: 0,
                patch: ChannelPatch::new(Some("x".into())),
            },
            Command::RecallSnapshot { snapshot: 1 },
        ] {
            assert_eq!(
                required_permission(&command),
                Some(DeniedPermission::Edit),
                "{command:?} must require edit"
            );
        }
    }

    /// spec/04 §4.1/§4.4, TODO M5.9: every group/snapshot command is the
    /// same `edit` tier as `EditChannel`/patch edits.
    #[test]
    fn required_permission_is_edit_for_every_group_command() {
        use mictrace_proto::GroupColor;

        for command in [
            Command::CreateGroup {
                name: "Act 1".into(),
                color: GroupColor::new(200, 0, 0, 255),
            },
            Command::UpdateGroup {
                group: 0,
                name: Some("Renamed".into()),
                color: None,
            },
            Command::RemoveGroup { group: 0 },
            Command::SetChannelGroup {
                channel: 1,
                group: Some(0),
            },
            Command::SetChannelGroup {
                channel: 1,
                group: None,
            },
            Command::ReorderGroupMembers {
                group: 0,
                members: vec![1, 2],
            },
            Command::SaveSnapshot {
                group: 0,
                name: "Act 1 cast".into(),
            },
        ] {
            assert_eq!(
                required_permission(&command),
                Some(DeniedPermission::Edit),
                "{command:?} must require edit"
            );
            assert_eq!(
                check(Some(&edit_only()), &command),
                Ok(()),
                "{command:?} must be allowed with edit"
            );
            assert_eq!(
                check(Some(&mark_only()), &command),
                Err(DeniedPermission::Edit),
                "{command:?} must be denied with only mark"
            );
        }
    }

    /// spec/03 §3.6 "Server-only": telemetry source/binding config is the
    /// server's own receiver wiring — denied from every client, even one
    /// holding both `mark` and `edit`, and reported as `Edit` (the closest
    /// existing `DeniedPermission` wire value).
    #[test]
    fn telemetry_config_commands_are_denied_to_every_client() {
        use mictrace_proto::{TelemetrySourceEntry, TelemetrySourceKind};

        for command in [
            Command::SetReceiverBinding {
                channel: 0,
                binding: Some(("mock:demo".into(), 0)),
            },
            Command::SetReceiverBinding {
                channel: 0,
                binding: None,
            },
            Command::UpsertTelemetrySource(TelemetrySourceEntry::new(
                "mock:demo".into(),
                "Demo receiver".into(),
                TelemetrySourceKind::MockDemo { channels: 4 },
            )),
            Command::RemoveTelemetrySource {
                source_id: "mock:demo".into(),
            },
        ] {
            assert!(is_server_only(&command), "{command:?}");
            assert_eq!(
                required_permission(&command),
                Some(DeniedPermission::Edit),
                "{command:?} reports as edit"
            );
            for permissions in [both(), edit_only(), mark_only(), none()] {
                assert_eq!(
                    check(Some(&permissions), &command),
                    Err(DeniedPermission::Edit),
                    "{command:?} must be denied with {permissions:?}"
                );
            }
            assert_eq!(check(None, &command), Err(DeniedPermission::Edit));
        }
    }

    /// Only the telemetry config commands are server-only — the ordinary
    /// `edit` tier (patch, groups, snapshots) stays grantable.
    #[test]
    fn edit_tier_commands_are_not_server_only() {
        let command = Command::EditChannel {
            channel: 0,
            patch: ChannelPatch::new(Some("x".into())),
        };
        assert!(!is_server_only(&command));
        assert_eq!(check(Some(&edit_only()), &command), Ok(()));
    }

    #[test]
    fn check_never_denies_a_listen_level_command_regardless_of_permissions() {
        let command = Command::Ping { t: 0 };
        assert_eq!(check(None, &command), Ok(()));
        assert_eq!(check(Some(&none()), &command), Ok(()));
    }

    #[test]
    fn check_allows_a_mark_command_only_with_mark() {
        let command = Command::AckAlert {
            alert: 1,
            verdict: AckVerdict::Ack,
        };
        assert_eq!(check(Some(&mark_only()), &command), Ok(()));
        assert_eq!(check(Some(&both()), &command), Ok(()));
        assert_eq!(
            check(Some(&edit_only()), &command),
            Err(DeniedPermission::Mark)
        );
        assert_eq!(check(Some(&none()), &command), Err(DeniedPermission::Mark));
    }

    #[test]
    fn check_allows_an_edit_command_only_with_edit() {
        let command = Command::EditChannel {
            channel: 0,
            patch: ChannelPatch::new(Some("x".into())),
        };
        assert_eq!(check(Some(&edit_only()), &command), Ok(()));
        assert_eq!(check(Some(&both()), &command), Ok(()));
        assert_eq!(
            check(Some(&mark_only()), &command),
            Err(DeniedPermission::Edit)
        );
        assert_eq!(check(Some(&none()), &command), Err(DeniedPermission::Edit));
    }

    #[test]
    fn check_denies_a_gated_command_when_permissions_cannot_be_established() {
        // `None` is `dispatch_command`'s "unresolvable fingerprint or
        // revoked mid-session" case (this function's own doc comment) —
        // must fail closed for anything above listen-level.
        assert_eq!(
            check(
                None,
                &Command::AckAlert {
                    alert: 1,
                    verdict: AckVerdict::Ack
                }
            ),
            Err(DeniedPermission::Mark)
        );
        assert_eq!(
            check(
                None,
                &Command::EditChannel {
                    channel: 0,
                    patch: ChannelPatch::new(Some("x".into()))
                }
            ),
            Err(DeniedPermission::Edit)
        );
    }

    #[test]
    fn check_treats_faultclass_carrying_mark_fault_the_same_as_any_other_mark_command() {
        let command = Command::MarkFault {
            channel: 2,
            range: TimeRange::new(0, 48_000),
            class: Some(FaultClass::Moisture),
            note: Some("damp".into()),
        };
        assert_eq!(check(Some(&mark_only()), &command), Ok(()));
        assert_eq!(
            check(Some(&edit_only()), &command),
            Err(DeniedPermission::Mark)
        );
    }
}
