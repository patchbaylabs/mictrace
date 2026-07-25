//! Pure apply logic for the two mic-check `Command`s (spec/03 §3.3, spec/04
//! §4.2, spec/05 §5.6, TODO M5.10): `SetMicCheck` and `ResetMicCheck`.
//! Mirrors `net::group_commands`'s own shape verbatim (that module's doc
//! comment): small, deliberately I/O-free, pure functions — no `Project`,
//! no network runtime — so they're unit-testable on their own and reusable
//! wherever `mictrace-desktop`'s `dispatch_command` chokepoint needs the
//! *apply* step of its validate (`net::permissions::check`) -> apply (this
//! module) -> broadcast (the returned [`DeltaPayload`]) pipeline.
//!
//! ## Server-authoritative `by`/`at` (spec/04 §4.6)
//! A `Command::SetMicCheck` carries a full wire `CheckState`, including the
//! sender's own claimed `by`/`at` for `Checked`. [`apply_set_mic_check`]
//! deliberately does **not** trust those two fields: the server re-stamps
//! `by` with the name it resolved for the command's origin (the paired
//! client's registered name, or the local operator) and `at` with its own
//! live sample clock — a client's clock estimate is always slightly off
//! (spec/03 §3.5), and `by` must be who the *server* authenticated, not
//! whatever a client typed into the field. The client-chosen part of the
//! command is only *which* of the three states the channel should be in.
//!
//! ## Why two simultaneous taps converge (spec/07 §M5's gate)
//! Tap semantics are client-computed target state, applied here
//! last-writer-wins in the server's single arrival order (spec/04 §4.6:
//! "client `Command` -> server validates -> applies -> broadcasts
//! `StateDelta`") — never a server-side toggle, which would make two
//! near-simultaneous taps of the same card flip the state twice ("checked"
//! then immediately "unchecked" — exactly the surprise §5.6's "two people
//! can split the stage" workflow can't afford). Every apply broadcasts the
//! post-apply state, so all mirrors replay the same authoritative sequence
//! and converge no matter how the taps raced.

use mictrace_core::groups::Group;
use mictrace_core::mic_check::CheckState;
use mictrace_core::project::ChannelEntry;
use mictrace_core::wire;
use mictrace_proto::{ChannelId, DeltaPayload, MicCheckResetScope};

/// `Command::SetMicCheck`: sets `channel`'s mic-check state and returns the
/// `ChannelUpdated` delta to broadcast (mic-check state rides the ordinary
/// per-channel snapshot — spec/03 §3.3's `StateSnapshot` already carries
/// "channels (id/name/mic-check)", so no new delta kind is needed for a
/// single-channel change). `None` (no broadcast) for an unknown channel id,
/// or a wire `CheckState` variant this build doesn't recognize — skip
/// rather than guess, `mictrace_core::wire::mic_check_state_from_proto`'s
/// own "degrades to `Unchecked`" fallback is fine for a *snapshot* read but
/// an explicit mutation shouldn't apply a state the sender didn't mean.
/// `actor`/`at` re-stamp `Checked`'s `by`/`at` server-side — this module's
/// doc comment.
///
/// `bound_actor` is this channel's already-resolved `ActorProfile` (TODO
/// X.24) — `wire::channel_snapshot` needs it to fill the broadcast
/// snapshot's actor field, and the `ActorLibrary` it comes from is
/// project-only state this module has no handle on. Passing `None` here
/// would silently blank the actor on every connected client's card the
/// moment anyone marked a mic check, so the caller resolves it
/// (`ActorLibrary::profile_for(entry.actor_link)`) and hands it in.
pub fn apply_set_mic_check(
    channels: &mut [ChannelEntry],
    channel: ChannelId,
    state: &mictrace_proto::CheckState,
    actor: &str,
    at: u64,
    bound_actor: Option<&mictrace_core::actor::ActorProfile>,
) -> Option<DeltaPayload> {
    let entry = channels.iter_mut().find(|c| c.id == channel)?;
    entry.mic_check = match state {
        mictrace_proto::CheckState::Unchecked => CheckState::Unchecked,
        mictrace_proto::CheckState::Checked { .. } => CheckState::Checked {
            by: actor.to_string(),
            at,
        },
        mictrace_proto::CheckState::Attention => CheckState::Attention,
        // `proto::CheckState` is `#[non_exhaustive]`; a future variant this
        // build predates is skipped outright rather than guessed at.
        _ => return None,
    };
    Some(DeltaPayload::ChannelUpdated(wire::channel_snapshot(
        entry,
        bound_actor,
    )))
}

/// `Command::ResetMicCheck` (spec/04 §4.2's "Start mic check"): resets every
/// channel in `scope` — all of them, or one group's members — to
/// `Unchecked`, returning the `MicCheckReset` delta to broadcast (the same
/// scope, so every mirror applies the identical bulk mutation instead of
/// the server sending up-to-128 `ChannelUpdated` deltas) plus how many
/// channels actually changed (the auto-note/no-op-detection input). An
/// unknown group id resets nothing and still returns the delta — the
/// mirrors' identical lookup will also find nothing, so state stays
/// converged either way (same "harmless duplicate broadcast" convention
/// `net::telemetry_commands::apply_remove_telemetry_source` documents).
pub fn apply_mic_check_reset(
    channels: &mut [ChannelEntry],
    groups: &[Group],
    scope: MicCheckResetScope,
) -> (DeltaPayload, usize) {
    let changed = reset_channels(channels, groups, scope);
    (DeltaPayload::MicCheckReset(scope), changed)
}

/// Whether one channel id falls inside a reset `scope` — the **single**
/// membership decision both [`reset_channels`] (server-side, core types)
/// and [`reset_channel_snapshots`] (client-mirror-side, wire types) run
/// through, so the two sides can never compute different scope membership
/// for the same broadcast (a divergence here is precisely the silent state
/// drift the `StateHash` desync check exists to catch, and the bug class
/// reviews caught at M5.4/M5.9). Generic over "does this group contain
/// this channel" because the two callers hold different group
/// representations (`mictrace_core::groups::Group` vs
/// `mictrace_proto::GroupEntry`).
fn scope_contains(
    scope: MicCheckResetScope,
    channel: ChannelId,
    group_members: impl Fn(mictrace_proto::GroupId) -> Option<Vec<ChannelId>>,
) -> bool {
    match scope {
        MicCheckResetScope::All => true,
        MicCheckResetScope::Group(group) => {
            group_members(group).is_some_and(|members| members.contains(&channel))
        }
        // `MicCheckResetScope` is `#[non_exhaustive]`; a future scope this
        // build predates resets nothing (fail-safe: never wipes state it
        // can't interpret) — and does so identically on both sides, since
        // both run through this one function.
        _ => false,
    }
}

/// The server-side reset mutation ([`apply_mic_check_reset`]'s body).
/// Returns how many channels actually changed.
pub fn reset_channels(
    channels: &mut [ChannelEntry],
    groups: &[Group],
    scope: MicCheckResetScope,
) -> usize {
    let mut changed = 0usize;
    for entry in channels.iter_mut() {
        let in_scope = scope_contains(scope, entry.id, |id| {
            groups
                .iter()
                .find(|g| g.id == id)
                .map(|g| g.members.clone())
        });
        if in_scope && entry.mic_check != CheckState::Unchecked {
            entry.mic_check = CheckState::Unchecked;
            changed += 1;
        }
    }
    changed
}

/// The client-mirror-side twin of [`reset_channels`], over the wire types a
/// `ClientMirror`'s `StateSnapshot` actually holds — called from
/// `net::client_session`'s `DeltaPayload::MicCheckReset` arm. Same
/// [`scope_contains`] membership decision, so a mirror applying the
/// broadcast reaches byte-identical channel state to the server that
/// emitted it (the `StateHash` agreement this module's doc comment
/// explains). Canonical order is untouched — this only rewrites
/// `mic_check` fields in place, never reorders the list.
pub fn reset_channel_snapshots(
    channels: &mut [mictrace_proto::ChannelSnapshot],
    groups: &[mictrace_proto::GroupEntry],
    scope: MicCheckResetScope,
) -> usize {
    let mut changed = 0usize;
    for entry in channels.iter_mut() {
        let in_scope = scope_contains(scope, entry.id, |id| {
            groups
                .iter()
                .find(|g| g.id == id)
                .map(|g| g.members.clone())
        });
        if in_scope && entry.mic_check != mictrace_proto::CheckState::Unchecked {
            entry.mic_check = mictrace_proto::CheckState::Unchecked;
            changed += 1;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::groups::GroupColor;

    fn channel(id: ChannelId, mic_check: CheckState) -> ChannelEntry {
        ChannelEntry {
            id,
            name: format!("Ch {id}"),
            mic_link: None,
            mic_check,
            actor_link: None,
            legacy_actor: None,
        }
    }

    fn checked(by: &str) -> CheckState {
        CheckState::Checked {
            by: by.into(),
            at: 1_000,
        }
    }

    #[test]
    fn apply_set_mic_check_stamps_by_and_at_server_side() {
        let mut channels = vec![channel(1, CheckState::Unchecked)];
        let delta = apply_set_mic_check(
            &mut channels,
            1,
            &mictrace_proto::CheckState::Checked {
                by: "Spoofed Name".into(),
                at: 42,
            },
            "Real Client",
            480_000,
            None,
        )
        .expect("known channel");
        assert_eq!(
            channels[0].mic_check,
            CheckState::Checked {
                by: "Real Client".into(),
                at: 480_000
            },
            "the server must never trust a client-claimed by/at"
        );
        match delta {
            DeltaPayload::ChannelUpdated(snapshot) => {
                assert_eq!(snapshot.id, 1);
                assert_eq!(
                    snapshot.mic_check,
                    mictrace_proto::CheckState::Checked {
                        by: "Real Client".into(),
                        at: 480_000
                    }
                );
            }
            other => panic!("expected ChannelUpdated, got {other:?}"),
        }
    }

    #[test]
    fn apply_set_mic_check_sets_attention_and_unchecked_directly() {
        let mut channels = vec![channel(1, checked("A"))];
        apply_set_mic_check(
            &mut channels,
            1,
            &mictrace_proto::CheckState::Attention,
            "B",
            0,
            None,
        )
        .expect("known channel");
        assert_eq!(channels[0].mic_check, CheckState::Attention);

        apply_set_mic_check(
            &mut channels,
            1,
            &mictrace_proto::CheckState::Unchecked,
            "B",
            0,
            None,
        )
        .expect("known channel");
        assert_eq!(channels[0].mic_check, CheckState::Unchecked);
    }

    #[test]
    fn apply_set_mic_check_unknown_channel_is_none_and_mutates_nothing() {
        let mut channels = vec![channel(1, CheckState::Unchecked)];
        assert!(apply_set_mic_check(
            &mut channels,
            99,
            &mictrace_proto::CheckState::Attention,
            "B",
            0,
            None
        )
        .is_none());
        assert_eq!(channels[0].mic_check, CheckState::Unchecked);
    }

    /// The broadcast snapshot must carry the channel's bound actor (TODO
    /// X.24). Marking a mic check is a mic-check mutation, not an actor
    /// one — if the resolved profile didn't ride along, every connected
    /// client's card would lose its actor name the moment anyone tapped a
    /// check, and only get it back on the next full state sync.
    #[test]
    fn apply_set_mic_check_broadcast_keeps_the_channels_bound_actor() {
        use mictrace_core::actor::{ActorLibrary, ActorProfile};

        let mut library = ActorLibrary::default();
        let anna = library.add(ActorProfile::new("Anna", "Lead"));
        let mut channels = vec![channel(1, CheckState::Unchecked)];
        channels[0].actor_link = Some(anna);
        let bound = library.profile_for(channels[0].actor_link).cloned();

        let delta = apply_set_mic_check(
            &mut channels,
            1,
            &mictrace_proto::CheckState::Attention,
            "Cole",
            0,
            bound.as_ref(),
        )
        .expect("known channel");

        match delta {
            DeltaPayload::ChannelUpdated(snapshot) => {
                assert_eq!(
                    snapshot.actor.as_ref().map(|a| a.name.as_str()),
                    Some("Anna")
                );
            }
            other => panic!("expected ChannelUpdated, got {other:?}"),
        }
    }

    #[test]
    fn apply_mic_check_reset_all_resets_every_channel() {
        let mut channels = vec![
            channel(1, checked("A")),
            channel(2, CheckState::Attention),
            channel(3, CheckState::Unchecked),
        ];
        let (delta, changed) = apply_mic_check_reset(&mut channels, &[], MicCheckResetScope::All);
        assert_eq!(changed, 2, "the already-Unchecked channel doesn't count");
        assert!(channels
            .iter()
            .all(|c| c.mic_check == CheckState::Unchecked));
        assert_eq!(delta, DeltaPayload::MicCheckReset(MicCheckResetScope::All));
    }

    #[test]
    fn apply_mic_check_reset_group_scope_resets_only_that_groups_members() {
        let groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::default(),
            members: vec![1, 2],
        }];
        let mut channels = vec![
            channel(1, checked("A")),
            channel(2, CheckState::Attention),
            channel(3, checked("B")),
        ];
        let (delta, changed) =
            apply_mic_check_reset(&mut channels, &groups, MicCheckResetScope::Group(0));
        assert_eq!(changed, 2);
        assert_eq!(channels[0].mic_check, CheckState::Unchecked);
        assert_eq!(channels[1].mic_check, CheckState::Unchecked);
        assert_eq!(
            channels[2].mic_check,
            checked("B"),
            "a non-member must be left untouched"
        );
        assert_eq!(
            delta,
            DeltaPayload::MicCheckReset(MicCheckResetScope::Group(0))
        );
    }

    /// The server-side and mirror-side reset twins must land on identical
    /// wire state for the same scope — the `StateHash` agreement
    /// `reset_channel_snapshots`'s doc comment promises.
    #[test]
    fn reset_channels_and_reset_channel_snapshots_agree_for_every_scope() {
        let groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::default(),
            members: vec![1, 3],
        }];
        let proto_groups: Vec<mictrace_proto::GroupEntry> = groups
            .iter()
            .map(mictrace_core::wire::group_to_proto)
            .collect();
        for scope in [
            MicCheckResetScope::All,
            MicCheckResetScope::Group(0),
            MicCheckResetScope::Group(99),
        ] {
            let mut core_channels = vec![
                channel(1, checked("A")),
                channel(2, CheckState::Attention),
                channel(3, CheckState::Unchecked),
            ];
            let mut proto_channels: Vec<mictrace_proto::ChannelSnapshot> = core_channels
                .iter()
                .map(|c| mictrace_core::wire::channel_snapshot(c, None))
                .collect();

            let core_changed = reset_channels(&mut core_channels, &groups, scope);
            let mirror_changed = reset_channel_snapshots(&mut proto_channels, &proto_groups, scope);

            assert_eq!(core_changed, mirror_changed, "changed count for {scope:?}");
            let core_as_wire: Vec<mictrace_proto::ChannelSnapshot> = core_channels
                .iter()
                .map(|c| mictrace_core::wire::channel_snapshot(c, None))
                .collect();
            assert_eq!(
                core_as_wire, proto_channels,
                "server and mirror must land on identical wire state for {scope:?}"
            );
        }
    }

    #[test]
    fn apply_mic_check_reset_unknown_group_resets_nothing_but_still_broadcasts() {
        let mut channels = vec![channel(1, checked("A"))];
        let (delta, changed) =
            apply_mic_check_reset(&mut channels, &[], MicCheckResetScope::Group(99));
        assert_eq!(changed, 0);
        assert_eq!(channels[0].mic_check, checked("A"));
        assert_eq!(
            delta,
            DeltaPayload::MicCheckReset(MicCheckResetScope::Group(99))
        );
    }
}
