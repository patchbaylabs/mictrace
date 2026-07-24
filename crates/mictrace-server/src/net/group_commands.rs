//! Pure apply logic for the five group-management `Command`s (spec/03 §3.3,
//! spec/04 §4.1, TODO M5.9): `CreateGroup`, `UpdateGroup`, `RemoveGroup`,
//! `SetChannelGroup`, `ReorderGroupMembers`. Mirrors `net::telemetry_commands`'s
//! own shape verbatim (that module's doc comment): small, deliberately
//! I/O-free, pure functions — no `Project`, no network runtime — so they're
//! unit-testable on their own and reusable wherever `mictrace-desktop`'s
//! `dispatch_command` chokepoint needs the *apply* step of its own
//! validate (`net::permissions::check`) -> apply (this module) -> broadcast
//! (the returned [`DeltaPayload`]) pipeline.
//!
//! `Command::SaveSnapshot`/`Command::RecallSnapshot` (spec/04 §4.4) are
//! deliberately **not** here: snapshots stay server-side/project-only (not
//! wire-synced, `mictrace_core::project::Project::snapshots`'s own doc
//! comment), so there is no `DeltaPayload` for them to produce — their apply
//! logic (`mictrace_core::groups::take_snapshot`/`apply_snapshot`) is pure
//! core logic with no group-list-broadcast step, unlike every command in
//! this module.
//!
//! Every function here takes `&mut Project::groups`/`&mut Project::snapshots`
//! directly (a plain `&mut [Group]` where only in-place edits are needed,
//! `&mut Vec<Group>` where a group is pushed or removed) rather than a whole
//! `Project`, same "stays testable without constructing one" shape
//! `net::telemetry_commands` documents for itself.

use mictrace_core::groups::{self, Group, GroupColor, GroupId, Snapshot};
use mictrace_core::wire;
use mictrace_proto::{ChannelId, DeltaPayload};

/// `Command::CreateGroup`: creates a new, empty group and returns the
/// canonical (id-sorted) full list to broadcast — full-list-replace,
/// matching [`mictrace_proto::delta::delta_kind::GROUPS_CHANGED`]'s own
/// "not worth per-entry diffing" precedent.
pub fn apply_create_group(
    groups: &mut Vec<Group>,
    name: String,
    color: GroupColor,
) -> DeltaPayload {
    groups::create_group(groups, name, color);
    groups_delta(groups)
}

/// `Command::UpdateGroup`: renames/recolors an existing group in place.
/// `None` (no broadcast) if `group` doesn't exist — nothing changed, so
/// there is nothing new to tell anyone.
pub fn apply_update_group(
    groups: &mut [Group],
    group: GroupId,
    name: Option<String>,
    color: Option<GroupColor>,
) -> Option<DeltaPayload> {
    if !groups::update_group(groups, group, name, color) {
        return None;
    }
    Some(groups_delta(groups))
}

/// `Command::RemoveGroup`: deletes the group and every snapshot scoped to
/// it (`mictrace_core::groups::remove_group`'s own doc comment).
pub fn apply_remove_group(
    groups: &mut Vec<Group>,
    snapshots: &mut Vec<Snapshot>,
    group: GroupId,
) -> DeltaPayload {
    groups::remove_group(groups, snapshots, group);
    groups_delta(groups)
}

/// `Command::SetChannelGroup`: assigns (or un-assigns, if `group` is `None`)
/// `channel` to `group` (spec/04 §4.1's at-most-one-group membership
/// invariant, `mictrace_core::groups::set_channel_group`'s own doc comment).
pub fn apply_set_channel_group(
    groups: &mut [Group],
    channel: ChannelId,
    group: Option<GroupId>,
) -> DeltaPayload {
    groups::set_channel_group(groups, channel, group);
    groups_delta(groups)
}

/// `Command::ReorderGroupMembers` (spec/05 §5.2's "Drag to reorder within a
/// group"): `None` (no broadcast) if the reorder was rejected — unknown
/// group, or `members` wasn't a genuine permutation of the group's current
/// members (`mictrace_core::groups::reorder_group_members`'s own doc
/// comment) — nothing changed.
pub fn apply_reorder_group_members(
    groups: &mut [Group],
    group: GroupId,
    members: Vec<ChannelId>,
) -> Option<DeltaPayload> {
    if !groups::reorder_group_members(groups, group, members) {
        return None;
    }
    Some(groups_delta(groups))
}

fn groups_delta(groups: &[Group]) -> DeltaPayload {
    // Canonical sort order MUST match `build_state_snapshot`'s (by id):
    // `state_hash` is computed over the canonical encoding, so shipping
    // insertion order here would make every client mirror's hash diverge
    // from the server's on the next `StateHash` broadcast -- a false desync
    // forcing pointless reconnects (same reasoning `net::telemetry_commands::
    // telemetry_config_delta`'s own doc comment gives).
    let mut entries: Vec<_> = groups.iter().map(wire::group_to_proto).collect();
    entries.sort_by_key(|g| g.id);
    DeltaPayload::GroupsChanged(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn color() -> GroupColor {
        GroupColor::opaque(200, 0, 0)
    }

    fn entries(delta: DeltaPayload) -> Vec<mictrace_proto::GroupEntry> {
        match delta {
            DeltaPayload::GroupsChanged(entries) => entries,
            other => panic!("expected GroupsChanged, got {other:?}"),
        }
    }

    #[test]
    fn apply_create_group_appends_and_broadcasts_the_full_list() {
        let mut groups = Vec::new();
        let delta = apply_create_group(&mut groups, "Act 1".into(), color());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Act 1");
        let list = entries(delta);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Act 1");
    }

    #[test]
    fn apply_update_group_edits_in_place_and_broadcasts() {
        let mut groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: color(),
            members: vec![],
        }];
        let delta =
            apply_update_group(&mut groups, 0, Some("Renamed".into()), None).expect("group exists");
        assert_eq!(groups[0].name, "Renamed");
        assert_eq!(entries(delta)[0].name, "Renamed");
    }

    #[test]
    fn apply_update_group_unknown_id_is_none() {
        let mut groups = Vec::new();
        assert!(apply_update_group(&mut groups, 99, Some("x".into()), None).is_none());
    }

    #[test]
    fn apply_remove_group_drops_the_group_and_its_own_snapshots_only() {
        let mut groups = vec![
            Group {
                id: 0,
                name: "A".into(),
                color: color(),
                members: vec![],
            },
            Group {
                id: 1,
                name: "B".into(),
                color: color(),
                members: vec![],
            },
        ];
        let mut snapshots = vec![Snapshot {
            id: 0,
            group: 0,
            name: "S0".into(),
            color: color(),
            members: vec![],
        }];
        let delta = apply_remove_group(&mut groups, &mut snapshots, 0);
        assert_eq!(groups.len(), 1);
        assert!(snapshots.is_empty());
        let list = entries(delta);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, 1);
    }

    #[test]
    fn apply_set_channel_group_reassigns_and_broadcasts() {
        let mut groups = vec![
            Group {
                id: 0,
                name: "A".into(),
                color: color(),
                members: vec![1],
            },
            Group {
                id: 1,
                name: "B".into(),
                color: color(),
                members: vec![],
            },
        ];
        let delta = apply_set_channel_group(&mut groups, 1, Some(1));
        assert!(!groups[0].members.contains(&1));
        assert!(groups[1].members.contains(&1));
        let list = entries(delta);
        assert!(list
            .iter()
            .find(|g| g.id == 1)
            .unwrap()
            .members
            .contains(&1));
    }

    #[test]
    fn apply_reorder_group_members_replaces_order_and_broadcasts() {
        let mut groups = vec![Group {
            id: 0,
            name: "A".into(),
            color: color(),
            members: vec![1, 2, 3],
        }];
        let delta =
            apply_reorder_group_members(&mut groups, 0, vec![3, 1, 2]).expect("valid permutation");
        assert_eq!(groups[0].members, vec![3, 1, 2]);
        assert_eq!(entries(delta)[0].members, vec![3, 1, 2]);
    }

    #[test]
    fn apply_reorder_group_members_rejects_a_bad_permutation_with_no_broadcast() {
        let mut groups = vec![Group {
            id: 0,
            name: "A".into(),
            color: color(),
            members: vec![1, 2, 3],
        }];
        assert!(apply_reorder_group_members(&mut groups, 0, vec![1, 2]).is_none());
        assert_eq!(groups[0].members, vec![1, 2, 3]);
    }

    /// The delta's list must come out in `build_state_snapshot`'s canonical
    /// order (by id) regardless of insertion order — `groups_delta`'s own
    /// comment explains the false-desync failure otherwise.
    #[test]
    fn groups_delta_is_canonically_sorted_regardless_of_insertion_order() {
        let groups = vec![
            Group {
                id: 5,
                name: "B".into(),
                color: color(),
                members: vec![],
            },
            Group {
                id: 1,
                name: "A".into(),
                color: color(),
                members: vec![],
            },
        ];
        let ids: Vec<u32> = entries(groups_delta(&groups))
            .iter()
            .map(|g| g.id)
            .collect();
        assert_eq!(ids, vec![1, 5]);
    }
}
