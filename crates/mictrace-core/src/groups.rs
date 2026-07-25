//! Groups + per-group Snapshots (spec/04-data-model.md §4.1/§4.4, TODO M5.9).
//!
//! > Group[] name, color (RGBA), ordered member channel ids (spec/04 §4.1)
//!
//! > Scoped to a **group**. A snapshot stores, per member channel: name,
//! > actor binding, alert overrides, mic-check reset policy, color, listen
//! > trim. Recall applies atomically and writes a Notebook entry.
//! > (Audio/DSP has no state to snapshot in v1; this is show-management
//! > state, e.g. "Act 1 cast" vs "Act 2 cast" on shared beltpacks.) (spec/04
//! > §4.4)
//!
//! ## Membership invariant
//! A channel belongs to at most one group at a time — [`set_channel_group`]
//! removes it from whatever group it previously belonged to before adding it
//! to the new one, the same "any existing entry claiming this side is
//! dropped first" rule `crate::patch::Patch::set`/
//! `crate::telemetry_cfg::BindingTable::set` already establish for their own
//! at-most-one-owner relationships. This also matches
//! `crate::alerts::AlertConfig::thresholds_for`'s resolution order, which
//! takes a single `Option<GroupId>` per channel — a channel that could
//! belong to two groups at once would have no well-defined
//! group-override to resolve against.
//!
//! ## Drag reorder (spec/05 §5.2: "Drag to reorder within a group; layout
//! persists in the project")
//! [`reorder_group_members`] replaces a group's member order wholesale, but
//! only ever as a genuine reorder: the proposed order must be exactly a
//! permutation of the group's *current* members (same set, different
//! sequence). Anything else (a channel silently added or dropped, a
//! duplicate) is rejected outright rather than guessed at — membership
//! changes only ever happen through [`set_channel_group`], never by sneaking
//! them into a reorder call.
//!
//! ## Per-member snapshot fields — what's captured today vs. deferred
//! Spec's member-state list is `name, actor binding, alert overrides,
//! mic-check reset policy, color, listen trim`. Only the fields that
//! actually exist as `mictrace-core` data today are captured in
//! [`MemberState`]:
//! - `name` — `crate::project::ChannelEntry::name`.
//! - `alert overrides` — `crate::alerts::AlertConfig::channel_overrides`.
//! - `color` — spec/04 §4.1 gives `Channel` no independent color field at
//!   all ("color-inherit-from-group": a channel's display color *is* its
//!   group's, full stop, never an override). Since a snapshot is already
//!   scoped to one group, "color" for every member it lists is one and the
//!   same value — the group's own color — so it's captured once, on
//!   [`Snapshot::color`], rather than duplicated per member. Recall restores
//!   the group's color from it (see [`apply_snapshot`]).
//! - `actor binding` — omitted. `ActorProfile`/a channel's actor link don't
//!   exist as `mictrace-core` entities yet; they land with M5.11's "actor
//!   profile editing... from card context menu" (TODO.md).
//! - `mic-check reset policy` — captured as of TODO M5.10 (`crate::
//!   mic_check` landed per-channel mic-check tracking that milestone, which
//!   is what this policy governs the recall of): [`MemberState::
//!   mic_check_reset_policy`], a [`MicCheckResetPolicy`] applied uniformly
//!   to every member of one snapshot rather than picked per member — there
//!   is no per-member UI to set it individually yet (same "captured in the
//!   data shape, no dedicated picker" scope cut `listen trim` below is
//!   explicitly *not* getting, since that one is out of v1 scope entirely).
//!   `#[serde(default)]` so snapshots saved before this task still load,
//!   defaulting to [`MicCheckResetPolicy::ResetToUnchecked`] (that type's
//!   own `#[default]`, see its doc comment for why that's the safe default).
//! - `listen trim` — omitted, on different grounds than the two above: this
//!   isn't a "lands later" gap, it's explicitly out of v1 scope by spec's
//!   own words quoted above — "Audio/DSP has no state to snapshot in v1".
//!   The operator's live monitor-mix trim (`mictrace_engine::mixbus::
//!   ListenSelection::Multi`) is session-scoped engine state, never
//!   `Project`/`ChannelEntry` data, so there is nothing here for a project
//!   file snapshot to capture or a recall to restore.
//!
//! `Snapshot`/`MemberState` are ordinary structs, not `#[non_exhaustive]`
//! (mirroring `crate::marked_events::MarkedEvent`'s own "plain struct, this
//! crate isn't the wire" convention) — growing them additively as the
//! omitted fields above land is a normal field addition, `#[serde(default)]`
//! on the project file the same way every other optional field here already
//! is.

use serde::{Deserialize, Serialize};

use crate::alerts::{AlertConfig, AlertThresholds};
use crate::mic_check::CheckState;
use crate::patch::ChannelId;
use crate::project::ChannelEntry;

/// spec/04 §4.1's `Group` id. Previously a placeholder `u32` alias living in
/// `crate::alerts` (`crate::alerts::GroupId`'s own doc comment: "the real
/// `Group` entity lands in M5.9") — that module now re-exports this
/// definition instead of defining its own, the same "placeholder promoted to
/// the real thing" move `crate::mic_inventory::MicAssetId` made for
/// `crate::marked_events` at M5.7.
pub type GroupId = u32;

/// spec/04 §4.4's `Snapshot` id. Mirrors `mictrace_proto::SnapshotId`'s own
/// identical placeholder (that module's doc comment: "`Group`... doesn't
/// exist in `mictrace-core` yet (lands M5.9)") — now a real type backing a
/// real entity on this side too.
pub type SnapshotId = u32;

/// spec/04 §4.1's group `color (RGBA)`. A plain, dependency-light RGBA
/// quad — `mictrace-core` has "No UI deps" (this crate's own top-of-`lib.rs`
/// doc comment), so this is not `egui::Color32`; `mictrace-desktop` converts
/// at the UI boundary the same way it already does for every other
/// core<->egui value (e.g. `alerts_panel::likely_cause_color`'s
/// core-enum-to-`Color32` mapping).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl GroupColor {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Fully opaque (`a = 255`) — the common case; every color in
    /// `crate::groups::palette`'s starter swatches is opaque.
    pub const fn opaque(r: u8, g: u8, b: u8) -> Self {
        Self::new(r, g, b, 255)
    }
}

impl Default for GroupColor {
    /// A neutral mid-grey — an unpainted new group before the operator picks
    /// a real swatch (spec/05 §5.9's "small palette").
    fn default() -> Self {
        Self::opaque(120, 120, 120)
    }
}

/// spec/05 §5.9's "small palette per 05 spec" for the group color picker —
/// a fixed, booth-friendly set of high-contrast, mutually-distinguishable
/// hues (spec/05 §5.1: "high-contrast meters", the same design-language
/// goal extended to group color chips). Not exhaustive — any `GroupColor`
/// value is valid on the wire/in the project file; this is only the UI's
/// quick-pick set.
pub const PALETTE: [GroupColor; 8] = [
    GroupColor::opaque(220, 60, 60),   // red
    GroupColor::opaque(230, 140, 30),  // orange
    GroupColor::opaque(220, 200, 40),  // yellow
    GroupColor::opaque(70, 170, 90),   // green
    GroupColor::opaque(60, 160, 200),  // cyan
    GroupColor::opaque(70, 110, 220),  // blue
    GroupColor::opaque(160, 90, 210),  // purple
    GroupColor::opaque(230, 110, 170), // pink
];

/// spec/04 §4.1: `Group[] name, color (RGBA), ordered member channel ids`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub id: GroupId,
    pub name: String,
    pub color: GroupColor,
    /// Ordered — spec/05 §5.2's "Drag to reorder within a group" reorders
    /// exactly this `Vec`'s sequence (see [`reorder_group_members`]).
    pub members: Vec<ChannelId>,
}

/// The next unused `GroupId` — one past the current maximum, or `0` if
/// `groups` is empty. Not a persisted counter: a deleted group's id is
/// simply forgotten and free to reuse, which is safe here because
/// [`remove_group`] also deletes every snapshot that referenced it, so no
/// dangling `Snapshot::group` can ever be misattributed to a later group
/// recycling the same id.
pub fn next_group_id(groups: &[Group]) -> GroupId {
    groups.iter().map(|g| g.id).max().map_or(0, |m| m + 1)
}

/// The group `channel` currently belongs to, if any (membership invariant:
/// at most one) — what `crate::alerts::AlertConfig::thresholds_for`'s
/// `group` argument resolves against, and what a card's group-color edge
/// looks up (spec/05 §5.2).
pub fn group_for_channel(groups: &[Group], channel: ChannelId) -> Option<GroupId> {
    groups
        .iter()
        .find(|g| g.members.contains(&channel))
        .map(|g| g.id)
}

/// Creates a new, empty group and returns its freshly assigned id.
pub fn create_group(groups: &mut Vec<Group>, name: String, color: GroupColor) -> GroupId {
    let id = next_group_id(groups);
    groups.push(Group {
        id,
        name,
        color,
        members: Vec::new(),
    });
    id
}

/// Renames and/or recolors an existing group in place (`None` fields left
/// untouched, matching `mictrace_proto::ChannelPatch`'s own "each field
/// independently optional" shape). `false` if `id` doesn't exist.
pub fn update_group(
    groups: &mut [Group],
    id: GroupId,
    name: Option<String>,
    color: Option<GroupColor>,
) -> bool {
    let Some(group) = groups.iter_mut().find(|g| g.id == id) else {
        return false;
    };
    if let Some(name) = name {
        group.name = name;
    }
    if let Some(color) = color {
        group.color = color;
    }
    true
}

/// Deletes a group and every snapshot scoped to it (a `Snapshot` can never
/// meaningfully outlive the group it was taken of — recalling it wouldn't
/// mean anything once the group itself is gone, and leaving it around would
/// also make [`next_group_id`]'s id-reuse unsafe, see this module's own doc
/// comment). Member channels simply become ungrouped, same as any other
/// `set_channel_group(.., None)`.
pub fn remove_group(groups: &mut Vec<Group>, snapshots: &mut Vec<Snapshot>, id: GroupId) {
    groups.retain(|g| g.id != id);
    snapshots.retain(|s| s.group != id);
}

/// Assigns `channel` to `group`, or un-assigns it entirely if `group` is
/// `None` — removing it from whatever group it already belonged to first
/// (this module's own "at most one group" doc comment), then appending it to
/// the end of the new group's member order. A `group` id that doesn't exist
/// is a harmless no-op for the "add" half (the channel is still removed from
/// its old group, matching `crate::telemetry_cfg::BindingTable::set`'s
/// "claim from either side dropped first" precedent even when the new claim
/// itself can't land).
pub fn set_channel_group(groups: &mut [Group], channel: ChannelId, group: Option<GroupId>) {
    for g in groups.iter_mut() {
        g.members.retain(|&c| c != channel);
    }
    if let Some(id) = group {
        if let Some(g) = groups.iter_mut().find(|g| g.id == id) {
            g.members.push(channel);
        }
    }
}

/// spec/05 §5.2's "Drag to reorder within a group": replaces `group`'s
/// member order with `new_order`. Rejected (returns `false`, nothing
/// mutated) unless `new_order` is exactly a permutation of the group's
/// *current* members — this module's own top-of-file doc comment explains
/// why a reorder must never be allowed to silently change membership too.
pub fn reorder_group_members(
    groups: &mut [Group],
    group: GroupId,
    new_order: Vec<ChannelId>,
) -> bool {
    let Some(g) = groups.iter_mut().find(|g| g.id == group) else {
        return false;
    };
    let mut current_sorted = g.members.clone();
    current_sorted.sort_unstable();
    let mut proposed_sorted = new_order.clone();
    proposed_sorted.sort_unstable();
    if current_sorted != proposed_sorted {
        return false;
    }
    g.members = new_order;
    true
}

// --- Snapshots (spec/04 §4.4) -----------------------------------------------

/// spec/04 §4.4's "mic-check reset policy" — whether recalling a snapshot
/// resets a member channel's live mic-check state ([`crate::mic_check::
/// CheckState`]) back to `Unchecked`, or leaves it exactly where it is. See
/// this module's top-of-file doc comment for the "uniform per snapshot, not
/// per member" v1 scope cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MicCheckResetPolicy {
    /// Recall leaves every member's current mic-check state untouched.
    Preserve,
    /// Recall resets every member's mic-check state to `Unchecked` — the
    /// default: spec/04 §4.4's own example ("Act 1 cast" vs "Act 2 cast" on
    /// shared beltpacks) is a cast swap, where a previous actor's "Checked"
    /// mark is meaningless (misleading, even) for whoever is now wearing the
    /// beltpack — forcing a recheck is the safe default.
    #[default]
    ResetToUnchecked,
}

/// One member channel's captured state inside a [`Snapshot`] — see this
/// module's top-of-file doc comment for exactly which spec/04 §4.4 fields
/// are captured here vs. deferred.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemberState {
    pub channel: ChannelId,
    pub name: String,
    pub alert_overrides: Option<AlertThresholds>,
    /// `#[serde(default)]` so snapshots saved before TODO M5.10 (no
    /// `mic_check_reset_policy` key at all) still load — see this module's
    /// top-of-file doc comment.
    #[serde(default)]
    pub mic_check_reset_policy: MicCheckResetPolicy,
}

/// spec/04 §4.4: "Scoped to a group. A snapshot stores, per member channel:
/// [state]." `color` is captured once here rather than per member — this
/// module's top-of-file doc comment explains why (spec/04 §4.1's channel
/// color is pure group-inheritance, never an independent per-channel value).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: SnapshotId,
    pub group: GroupId,
    /// Operator-chosen label, e.g. "Act 1 cast" (spec/04 §4.4's own example).
    pub name: String,
    pub color: GroupColor,
    pub members: Vec<MemberState>,
}

pub fn next_snapshot_id(snapshots: &[Snapshot]) -> SnapshotId {
    snapshots.iter().map(|s| s.id).max().map_or(0, |m| m + 1)
}

/// Captures `group`'s current member state into a new [`Snapshot`] (spec/04
/// §4.4) — pure, no I/O, mirroring `crate::marked_events::MarkedEvent::
/// create`'s "caller assigns the id, this function just builds the value"
/// shape. `None` if `group` doesn't exist; a group with no members yet
/// produces a snapshot with an empty `members` list rather than failing
/// (recalling it later is simply a no-op, which is the right answer for "I
/// saved before I'd assigned anyone"). `mic_check_reset_policy` is stamped
/// onto every captured member uniformly (this module's top-of-file doc
/// comment on the v1 "no per-member picker yet" scope cut).
pub fn take_snapshot(
    id: SnapshotId,
    groups: &[Group],
    channels: &[ChannelEntry],
    alert_config: &AlertConfig,
    group: GroupId,
    name: String,
    mic_check_reset_policy: MicCheckResetPolicy,
) -> Option<Snapshot> {
    let g = groups.iter().find(|g| g.id == group)?;
    let members = g
        .members
        .iter()
        .filter_map(|&channel| {
            let entry = channels.iter().find(|c| c.id == channel)?;
            Some(MemberState {
                channel,
                name: entry.name.clone(),
                alert_overrides: alert_config.channel_overrides.get(&channel).copied(),
                mic_check_reset_policy,
            })
        })
        .collect();
    Some(Snapshot {
        id,
        group,
        name,
        color: g.color,
        members,
    })
}

/// One member channel's actually-changed fields, as diffed by
/// [`apply_snapshot`] — what the host broadcasts (a `ChannelUpdated` delta
/// per changed member) and folds into the auto Notebook note's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberChange {
    pub channel: ChannelId,
    pub name_changed: bool,
    pub alert_overrides_changed: bool,
    /// Whether this member's mic-check state was reset to `Unchecked` by
    /// [`MicCheckResetPolicy::ResetToUnchecked`] (spec/04 §4.4, TODO M5.10)
    /// — `false` under `Preserve`, and `false` under `ResetToUnchecked` too
    /// when the live state was already `Unchecked` (nothing to change).
    pub mic_check_reset: bool,
}

/// spec/04 §4.4: "Recall applies atomically". Validates every member
/// channel in `snapshot` still exists in `channels` *before* mutating
/// anything — an snapshot referencing a channel that's since vanished from
/// the project is rejected wholesale (`None`) rather than applied to some
/// members and not others (this task's design brief: "a failing/invalid
/// member leaves nothing partially applied"). On success, restores every
/// member's `name`/`alert_overrides`/mic-check state (per its
/// `mic_check_reset_policy`, TODO M5.10) and the group's own `color`, and
/// returns exactly which members actually changed (`Vec::is_empty()` when
/// live state already matched the snapshot) — the auto-note/delta-broadcast
/// input; see this module's own doc comment for which spec/04 §4.4 fields
/// this covers vs. defers.
pub fn apply_snapshot(
    groups: &mut [Group],
    channels: &mut [ChannelEntry],
    alert_config: &mut AlertConfig,
    snapshot: &Snapshot,
) -> Option<Vec<MemberChange>> {
    for member in &snapshot.members {
        if !channels.iter().any(|c| c.id == member.channel) {
            return None;
        }
    }

    let mut changes = Vec::with_capacity(snapshot.members.len());
    for member in &snapshot.members {
        let Some(entry) = channels.iter_mut().find(|c| c.id == member.channel) else {
            continue; // validated above; unreachable in practice.
        };
        let name_changed = entry.name != member.name;
        if name_changed {
            entry.name = member.name.clone();
        }

        let current_override = alert_config.channel_overrides.get(&member.channel).copied();
        let alert_overrides_changed = current_override != member.alert_overrides;
        if alert_overrides_changed {
            match member.alert_overrides {
                Some(thresholds) => {
                    alert_config
                        .channel_overrides
                        .insert(member.channel, thresholds);
                }
                None => {
                    alert_config.channel_overrides.remove(&member.channel);
                }
            }
        }

        let mic_check_reset = matches!(
            member.mic_check_reset_policy,
            MicCheckResetPolicy::ResetToUnchecked
        ) && entry.mic_check != CheckState::Unchecked;
        if mic_check_reset {
            entry.mic_check = CheckState::Unchecked;
        }

        if name_changed || alert_overrides_changed || mic_check_reset {
            changes.push(MemberChange {
                channel: member.channel,
                name_changed,
                alert_overrides_changed,
                mic_check_reset,
            });
        }
    }

    if let Some(g) = groups.iter_mut().find(|g| g.id == snapshot.group) {
        g.color = snapshot.color;
    }

    Some(changes)
}

/// Auto Notebook entry text for a snapshot recall (spec/04 §4.4: "Recall...
/// writes a Notebook entry"). `Notebook` itself doesn't exist yet (lands
/// M5.11) — this is the same tracing-hook-until-then precedent
/// `crate::mic_inventory::mic_swap_note_text` already established for the
/// M5.7 mic-swap auto-note: the host calls this to get the note's text
/// without there being anywhere to actually persist it yet.
pub fn snapshot_recall_note_text(snapshot_name: &str, group_name: &str) -> String {
    format!("Snapshot \"{snapshot_name}\" recalled to group \"{group_name}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: ChannelId, name: &str) -> ChannelEntry {
        ChannelEntry {
            id,
            name: name.to_string(),
            mic_link: None,
            mic_check: Default::default(),
            actor_link: None,
            legacy_actor: None,
        }
    }

    fn thresholds(peak_dbfs: f32) -> AlertThresholds {
        AlertThresholds {
            peak_dbfs,
            ..AlertThresholds::default()
        }
    }

    #[test]
    fn next_group_id_is_zero_for_an_empty_list_and_one_past_the_max_otherwise() {
        assert_eq!(next_group_id(&[]), 0);
        let groups = vec![
            Group {
                id: 3,
                name: "A".into(),
                color: GroupColor::default(),
                members: vec![],
            },
            Group {
                id: 1,
                name: "B".into(),
                color: GroupColor::default(),
                members: vec![],
            },
        ];
        assert_eq!(next_group_id(&groups), 4);
    }

    #[test]
    fn create_group_assigns_sequential_ids_and_starts_empty() {
        let mut groups = Vec::new();
        let a = create_group(&mut groups, "Act 1".into(), GroupColor::opaque(1, 2, 3));
        let b = create_group(&mut groups, "Act 2".into(), GroupColor::opaque(4, 5, 6));
        assert_eq!(a, 0);
        assert_eq!(b, 1);
        assert_eq!(groups[0].name, "Act 1");
        assert!(groups[1].members.is_empty());
    }

    #[test]
    fn update_group_edits_only_the_fields_given() {
        let mut groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(1, 1, 1),
            members: vec![],
        }];
        assert!(update_group(&mut groups, 0, Some("Renamed".into()), None));
        assert_eq!(groups[0].name, "Renamed");
        assert_eq!(groups[0].color, GroupColor::opaque(1, 1, 1));

        assert!(update_group(
            &mut groups,
            0,
            None,
            Some(GroupColor::opaque(9, 9, 9))
        ));
        assert_eq!(groups[0].name, "Renamed");
        assert_eq!(groups[0].color, GroupColor::opaque(9, 9, 9));

        assert!(!update_group(&mut groups, 99, Some("nope".into()), None));
    }

    #[test]
    fn set_channel_group_enforces_membership_in_at_most_one_group() {
        let mut groups = vec![
            Group {
                id: 0,
                name: "A".into(),
                color: GroupColor::default(),
                members: vec![1],
            },
            Group {
                id: 1,
                name: "B".into(),
                color: GroupColor::default(),
                members: vec![],
            },
        ];
        set_channel_group(&mut groups, 1, Some(1));
        assert_eq!(group_for_channel(&groups, 1), Some(1));
        assert!(!groups[0].members.contains(&1));
        assert!(groups[1].members.contains(&1));
    }

    #[test]
    fn set_channel_group_none_unassigns() {
        let mut groups = vec![Group {
            id: 0,
            name: "A".into(),
            color: GroupColor::default(),
            members: vec![1, 2],
        }];
        set_channel_group(&mut groups, 1, None);
        assert_eq!(group_for_channel(&groups, 1), None);
        assert_eq!(groups[0].members, vec![2]);
    }

    #[test]
    fn set_channel_group_appends_to_the_end_of_the_new_groups_order() {
        let mut groups = vec![Group {
            id: 0,
            name: "A".into(),
            color: GroupColor::default(),
            members: vec![1, 2],
        }];
        set_channel_group(&mut groups, 3, Some(0));
        assert_eq!(groups[0].members, vec![1, 2, 3]);
    }

    #[test]
    fn reorder_group_members_accepts_a_true_permutation() {
        let mut groups = vec![Group {
            id: 0,
            name: "A".into(),
            color: GroupColor::default(),
            members: vec![1, 2, 3],
        }];
        assert!(reorder_group_members(&mut groups, 0, vec![3, 1, 2]));
        assert_eq!(groups[0].members, vec![3, 1, 2]);
    }

    #[test]
    fn reorder_group_members_rejects_a_membership_change_in_disguise() {
        let mut groups = vec![Group {
            id: 0,
            name: "A".into(),
            color: GroupColor::default(),
            members: vec![1, 2, 3],
        }];
        // Drops 2, duplicates 1 -- same length, not a permutation.
        assert!(!reorder_group_members(&mut groups, 0, vec![1, 1, 3]));
        assert_eq!(groups[0].members, vec![1, 2, 3], "must be left untouched");

        // A genuinely different member set, same length.
        assert!(!reorder_group_members(&mut groups, 0, vec![1, 2, 4]));
        assert_eq!(groups[0].members, vec![1, 2, 3]);
    }

    #[test]
    fn reorder_group_members_unknown_group_is_a_no_op() {
        let mut groups = vec![Group {
            id: 0,
            name: "A".into(),
            color: GroupColor::default(),
            members: vec![1],
        }];
        assert!(!reorder_group_members(&mut groups, 99, vec![1]));
    }

    #[test]
    fn remove_group_also_removes_its_own_snapshots_only() {
        let mut groups = vec![
            Group {
                id: 0,
                name: "A".into(),
                color: GroupColor::default(),
                members: vec![1],
            },
            Group {
                id: 1,
                name: "B".into(),
                color: GroupColor::default(),
                members: vec![],
            },
        ];
        let mut snapshots = vec![
            Snapshot {
                id: 0,
                group: 0,
                name: "S0".into(),
                color: GroupColor::default(),
                members: vec![],
            },
            Snapshot {
                id: 1,
                group: 1,
                name: "S1".into(),
                color: GroupColor::default(),
                members: vec![],
            },
        ];
        remove_group(&mut groups, &mut snapshots, 0);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, 1);
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].group, 1);
    }

    #[test]
    fn take_snapshot_captures_name_and_alert_overrides_of_every_member() {
        let groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1, 2],
        }];
        let channels = vec![channel(1, "Anna"), channel(2, "Ben")];
        let mut alert_config = AlertConfig::default();
        alert_config.channel_overrides.insert(1, thresholds(-3.0));

        let snap = take_snapshot(
            0,
            &groups,
            &channels,
            &alert_config,
            0,
            "Act 1 cast".into(),
            MicCheckResetPolicy::default(),
        )
        .expect("group exists");
        assert_eq!(snap.color, GroupColor::opaque(200, 0, 0));
        assert_eq!(snap.members.len(), 2);
        assert_eq!(snap.members[0].name, "Anna");
        assert_eq!(snap.members[0].alert_overrides, Some(thresholds(-3.0)));
        assert_eq!(snap.members[1].name, "Ben");
        assert_eq!(snap.members[1].alert_overrides, None);
    }

    #[test]
    fn take_snapshot_unknown_group_is_none() {
        assert_eq!(
            take_snapshot(
                0,
                &[],
                &[],
                &AlertConfig::default(),
                99,
                "x".into(),
                MicCheckResetPolicy::default(),
            ),
            None
        );
    }

    /// The milestone gate (spec/07 §M5 acceptance): "snapshot recall
    /// round-trips" — take snapshot -> mutate members -> recall -> state
    /// equals snapshot for every snapshotted field.
    #[test]
    fn snapshot_recall_round_trips_every_snapshotted_field() {
        let mut groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1, 2],
        }];
        let mut channels = vec![channel(1, "Anna"), channel(2, "Ben")];
        let mut alert_config = AlertConfig::default();
        alert_config.channel_overrides.insert(1, thresholds(-3.0));

        let snap = take_snapshot(
            0,
            &groups,
            &channels,
            &alert_config,
            0,
            "Act 1 cast".into(),
            MicCheckResetPolicy::default(),
        )
        .expect("group exists");

        // Mutate everything the snapshot covers, away from the saved state.
        channels[0].name = "Someone Else".into();
        channels[1].name = "Yet Another".into();
        alert_config.channel_overrides.remove(&1);
        alert_config.channel_overrides.insert(2, thresholds(-9.0));
        groups[0].color = GroupColor::opaque(0, 0, 0);

        let changes = apply_snapshot(&mut groups, &mut channels, &mut alert_config, &snap)
            .expect("valid recall");
        assert_eq!(
            changes.len(),
            2,
            "one MemberChange per changed channel (1: name+override, 2: name+override)"
        );

        assert_eq!(channels[0].name, "Anna");
        assert_eq!(channels[1].name, "Ben");
        assert_eq!(
            alert_config.channel_overrides.get(&1),
            Some(&thresholds(-3.0))
        );
        assert_eq!(alert_config.channel_overrides.get(&2), None);
        assert_eq!(groups[0].color, GroupColor::opaque(200, 0, 0));
    }

    #[test]
    fn apply_snapshot_is_a_no_op_change_list_when_state_already_matches() {
        let mut groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1],
        }];
        let mut channels = vec![channel(1, "Anna")];
        let mut alert_config = AlertConfig::default();

        let snap = take_snapshot(
            0,
            &groups,
            &channels,
            &alert_config,
            0,
            "Act 1 cast".into(),
            MicCheckResetPolicy::default(),
        )
        .expect("group exists");
        let changes = apply_snapshot(&mut groups, &mut channels, &mut alert_config, &snap)
            .expect("valid recall");
        assert!(changes.is_empty());
    }

    /// Atomicity (this task's design brief): a snapshot referencing a
    /// channel that no longer exists must abort the *whole* recall rather
    /// than applying to some members and not others.
    #[test]
    fn apply_snapshot_rejects_wholesale_when_any_member_channel_is_missing() {
        let mut groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1, 2],
        }];
        let mut channels = vec![channel(1, "Anna"), channel(2, "Ben")];
        let mut alert_config = AlertConfig::default();
        let snap = take_snapshot(
            0,
            &groups,
            &channels,
            &alert_config,
            0,
            "Act 1 cast".into(),
            MicCheckResetPolicy::default(),
        )
        .expect("group exists");

        // Channel 2 vanishes from the project (e.g. patch shrank) and
        // channel 1's name is mutated away from the snapshot.
        channels.remove(1);
        channels[0].name = "Changed".into();

        let result = apply_snapshot(&mut groups, &mut channels, &mut alert_config, &snap);
        assert_eq!(
            result, None,
            "must reject the whole recall, not partially apply"
        );
        assert_eq!(
            channels[0].name, "Changed",
            "must leave the surviving channel untouched too"
        );
    }

    /// spec/04 §4.4's "mic-check reset policy" (TODO M5.10):
    /// `ResetToUnchecked` forces a member's live mic-check state back to
    /// `Unchecked` on recall, and reports it in the returned `MemberChange`.
    #[test]
    fn apply_snapshot_resets_mic_check_under_reset_to_unchecked_policy() {
        let mut groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1],
        }];
        let mut channels = vec![channel(1, "Anna")];
        let mut alert_config = AlertConfig::default();
        let snap = take_snapshot(
            0,
            &groups,
            &channels,
            &alert_config,
            0,
            "Act 1 cast".into(),
            MicCheckResetPolicy::ResetToUnchecked,
        )
        .expect("group exists");

        // A later operator checks the mic between snapshot and recall.
        channels[0].mic_check = CheckState::Checked {
            by: "Cole".into(),
            at: 480_000,
        };

        let changes = apply_snapshot(&mut groups, &mut channels, &mut alert_config, &snap)
            .expect("valid recall");
        assert_eq!(channels[0].mic_check, CheckState::Unchecked);
        assert_eq!(changes.len(), 1);
        assert!(changes[0].mic_check_reset);
    }

    /// The `Preserve` policy leaves a member's live mic-check state alone.
    #[test]
    fn apply_snapshot_preserves_mic_check_under_preserve_policy() {
        let mut groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![1],
        }];
        let mut channels = vec![channel(1, "Anna")];
        let mut alert_config = AlertConfig::default();
        let snap = take_snapshot(
            0,
            &groups,
            &channels,
            &alert_config,
            0,
            "Act 1 cast".into(),
            MicCheckResetPolicy::Preserve,
        )
        .expect("group exists");

        channels[0].mic_check = CheckState::Attention;

        let changes = apply_snapshot(&mut groups, &mut channels, &mut alert_config, &snap)
            .expect("valid recall");
        assert_eq!(channels[0].mic_check, CheckState::Attention);
        assert!(changes.is_empty(), "Preserve must not report a change");
    }

    /// A snapshot saved before TODO M5.10 (no `mic_check_reset_policy` key
    /// in its members at all) must still load, defaulting to
    /// `ResetToUnchecked` (this module's own doc comment on why that's the
    /// safe default).
    #[test]
    fn member_state_without_mic_check_reset_policy_field_defaults_to_reset_to_unchecked() {
        let json = r#"{"channel":1,"name":"Anna","alert_overrides":null}"#;
        let member: MemberState = serde_json::from_str(json).expect("deserialize legacy member");
        assert_eq!(
            member.mic_check_reset_policy,
            MicCheckResetPolicy::ResetToUnchecked
        );
    }

    #[test]
    fn snapshot_recall_note_text_names_the_snapshot_and_group() {
        let text = snapshot_recall_note_text("Act 1 cast", "Ensemble");
        assert!(text.contains("Act 1 cast"));
        assert!(text.contains("Ensemble"));
    }

    #[test]
    fn group_serde_round_trips() {
        let group = Group {
            id: 3,
            name: "Ensemble".into(),
            color: GroupColor::opaque(10, 20, 30),
            members: vec![1, 2, 3],
        };
        let json = serde_json::to_string(&group).expect("serialize");
        let restored: Group = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(group, restored);
    }

    #[test]
    fn snapshot_serde_round_trips() {
        let snapshot = Snapshot {
            id: 1,
            group: 0,
            name: "Act 1 cast".into(),
            color: GroupColor::opaque(10, 20, 30),
            members: vec![MemberState {
                channel: 1,
                name: "Anna".into(),
                alert_overrides: Some(thresholds(-3.0)),
                mic_check_reset_policy: MicCheckResetPolicy::Preserve,
            }],
        };
        let json = serde_json::to_string(&snapshot).expect("serialize");
        let restored: Snapshot = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(snapshot, restored);
    }
}
