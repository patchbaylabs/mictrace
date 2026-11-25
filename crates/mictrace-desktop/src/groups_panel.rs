//! Groups sidebar panel (spec/05 §5.1's "Sidebar: Groups / Alerts / Notebook
//! (tabbed)", §5.2's group color/drag-reorder, §4.4's per-group snapshots,
//! TODO M5.9). Same split as `alerts_panel`/`mic_asset_view`: pure
//! view-model + action logic here, thin egui painting in [`show`]; `app.rs`
//! owns the live `groups`/`snapshots`/`channels` state and applies whatever
//! [`GroupAction`]s this frame produced through `dispatch_command` (spec/04
//! §4.6's one chokepoint).
//!
//! Drag reorder (spec/05 §5.2 "Drag to reorder within a group"): each member
//! row is both an egui `dnd_drag_source` and a `dnd_drop_zone` for the same
//! `ChannelId` payload type — dropping one channel's row onto another's
//! reorders the group's member list so the dragged channel lands just before
//! the drop target (see [`reorder_after_drop`], the pure logic under that
//! painting, independently testable without an egui context).

use std::collections::HashMap;

use mictrace_core::groups::{Group, GroupColor, GroupId, PALETTE};
use mictrace_core::patch::ChannelId;
use mictrace_core::project::ChannelEntry;

use crate::theme;
use patchbay_ui::md3;

/// One group's row, everything already resolved for painting (spec/05
/// §5.10's ViewModel split — no core lookups happen inside [`show`]).
#[derive(Debug, Clone, PartialEq)]
pub struct GroupRowVm {
    pub id: GroupId,
    pub name: String,
    pub color: GroupColor,
    /// Ordered — same sequence as `Group::members` (spec/05 §5.2's drag
    /// reorder acts on exactly this order), each resolved to its current
    /// display name.
    pub members: Vec<(ChannelId, String)>,
    /// This group's saved snapshots (spec/04 §4.4), each resolved to its
    /// name for the recall list.
    pub snapshots: Vec<(u32, String)>,
}

/// The whole panel's snapshot: every group plus every channel not currently
/// in one (spec/04 §4.1: a channel belongs to at most one group) — the
/// "assign to group" picker's candidate list.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GroupsPanelVm {
    pub groups: Vec<GroupRowVm>,
    pub unassigned: Vec<(ChannelId, String)>,
}

/// Builds the panel's view model from live core state — pure, no I/O.
pub fn build_groups_panel_vm(
    groups: &[Group],
    channels: &[ChannelEntry],
    snapshots: &[mictrace_core::groups::Snapshot],
) -> GroupsPanelVm {
    let name_of = |id: ChannelId| -> String {
        channels
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| format!("Ch {id}"))
    };
    let mut assigned: Vec<ChannelId> = Vec::new();
    let group_rows = groups
        .iter()
        .map(|g| {
            assigned.extend(g.members.iter().copied());
            GroupRowVm {
                id: g.id,
                name: g.name.clone(),
                color: g.color,
                members: g.members.iter().map(|&id| (id, name_of(id))).collect(),
                snapshots: snapshots
                    .iter()
                    .filter(|s| s.group == g.id)
                    .map(|s| (s.id, s.name.clone()))
                    .collect(),
            }
        })
        .collect();
    let unassigned = channels
        .iter()
        .filter(|c| !assigned.contains(&c.id))
        .map(|c| (c.id, c.name.clone()))
        .collect();
    GroupsPanelVm {
        groups: group_rows,
        unassigned,
    }
}

/// spec/05 §5.2's "Drag to reorder within a group": moves `dragged` to just
/// before `target` in `members`' order, leaving every other member's
/// relative order untouched. A no-op (returns `members` unchanged, cloned)
/// if either id isn't actually a member, or if they're the same id — pure
/// logic under [`show`]'s drag-and-drop painting, independently testable.
pub fn reorder_after_drop(
    members: &[ChannelId],
    dragged: ChannelId,
    target: ChannelId,
) -> Vec<ChannelId> {
    if dragged == target || !members.contains(&dragged) || !members.contains(&target) {
        return members.to_vec();
    }
    let mut reordered: Vec<ChannelId> = members.iter().copied().filter(|&c| c != dragged).collect();
    let insert_at = reordered
        .iter()
        .position(|&c| c == target)
        .unwrap_or(reordered.len());
    reordered.insert(insert_at, dragged);
    reordered
}

/// User actions the panel produces this frame — `show()` collects clicks
/// into this rather than mutating anything itself (same `alerts_panel::
/// AlertAction` split); `app.rs` applies these through `dispatch_command`.
#[derive(Debug, Clone, PartialEq)]
pub enum GroupAction {
    Create {
        name: String,
        color: GroupColor,
    },
    Rename {
        group: GroupId,
        name: String,
    },
    Recolor {
        group: GroupId,
        color: GroupColor,
    },
    Remove(GroupId),
    /// Assigns `channel` to `group`, or un-assigns it if `group` is `None`.
    AssignChannel {
        channel: ChannelId,
        group: Option<GroupId>,
    },
    Reorder {
        group: GroupId,
        members: Vec<ChannelId>,
    },
    SaveSnapshot {
        group: GroupId,
        name: String,
    },
    RecallSnapshot(u32),
    Close,
}

/// Per-group text-field drafts the panel needs across frames (egui
/// immediate-mode text edits need somewhere persistent to write into) —
/// `app.rs` owns one of these alongside `show_groups_panel`, same "small
/// plain state field, not a deferred-viewport `Arc<Mutex<>>`" shape as
/// `alert_ack_all_confirm` (this panel renders inline in the main window's
/// `ui()`, never in its own OS window).
#[derive(Debug, Clone, Default)]
pub struct GroupsPanelState {
    pub new_group_name: String,
    /// The group currently being renamed, and its in-progress draft text —
    /// `None` when no row is in rename mode.
    pub renaming: Option<(GroupId, String)>,
    /// Per-group "Save snapshot" name field draft.
    pub snapshot_name_drafts: HashMap<GroupId, String>,
}

/// Renders the Groups panel body into `ui`. Returns whatever actions were
/// clicked this frame; never mutates `vm` or core state directly (spec/05
/// §5.10's ViewModel split, same convention `alerts_panel::show` follows).
pub fn show(
    ui: &mut egui::Ui,
    vm: &GroupsPanelVm,
    state: &mut GroupsPanelState,
) -> Vec<GroupAction> {
    let mut actions = Vec::new();

    ui.horizontal(|ui| {
        ui.heading("Groups");
        if ui.small_button("✕").on_hover_text("Close").clicked() {
            actions.push(GroupAction::Close);
        }
    });

    egui::ScrollArea::vertical()
        .id_salt("groups-panel-rows")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for group in &vm.groups {
                ui.group(|ui| {
                    show_group_row(ui, group, &vm.unassigned, state, &mut actions);
                });
            }

            ui.separator();
            ui.label("New group");
            ui.horizontal(|ui| {
                ui.add(md3::text_field(&mut state.new_group_name));
                // The one recommended action in this panel -- Filled
                // (X.39). Every per-group "Save snapshot" below is
                // outlined instead, since several of those can be on
                // screen at once.
                let mut create_clicked = false;
                ui.add_enabled_ui(!state.new_group_name.trim().is_empty(), |ui| {
                    create_clicked = md3::filled_button(ui, "+ Create").clicked();
                });
                if create_clicked {
                    actions.push(GroupAction::Create {
                        name: state.new_group_name.trim().to_string(),
                        color: GroupColor::default(),
                    });
                    state.new_group_name.clear();
                }
            });
        });

    actions
}

fn color32(c: GroupColor) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(c.r, c.g, c.b, c.a)
}

fn show_group_row(
    ui: &mut egui::Ui,
    group: &GroupRowVm,
    unassigned: &[(ChannelId, String)],
    state: &mut GroupsPanelState,
    actions: &mut Vec<GroupAction>,
) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, 2.0, color32(group.color));

        match &mut state.renaming {
            Some((id, draft)) if *id == group.id => {
                ui.add(md3::text_field(draft));
                if ui.small_button("Save").clicked() {
                    let name = draft.trim().to_string();
                    if !name.is_empty() {
                        actions.push(GroupAction::Rename {
                            group: group.id,
                            name,
                        });
                    }
                    state.renaming = None;
                }
                if ui.small_button("Cancel").clicked() {
                    state.renaming = None;
                }
            }
            _ => {
                ui.label(egui::RichText::new(&group.name).strong());
                if ui.small_button("Rename").clicked() {
                    state.renaming = Some((group.id, group.name.clone()));
                }
            }
        }
        if ui.small_button("Remove").clicked() {
            actions.push(GroupAction::Remove(group.id));
        }
    });

    // spec/05 §5.9's "small palette" color picker: a row of quick-pick
    // swatches; clicking one recolors immediately (no separate confirm —
    // matches the picker's own "small" framing, not a full color dialog).
    ui.horizontal(|ui| {
        for swatch in PALETTE {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::click());
            ui.painter().rect_filled(rect, 2.0, color32(swatch));
            if swatch == group.color {
                ui.painter().rect_stroke(
                    rect,
                    2.0,
                    egui::Stroke::new(2.0, theme::SWATCH_SELECTED_RING),
                    egui::StrokeKind::Inside,
                );
            }
            if response.clicked() {
                actions.push(GroupAction::Recolor {
                    group: group.id,
                    color: swatch,
                });
            }
        }
    });

    ui.label("Members (drag to reorder):");
    for &(channel, ref name) in &group.members {
        show_member_row(ui, group, channel, name, actions);
    }

    if !unassigned.is_empty() {
        egui::ComboBox::from_id_salt(("group-assign", group.id))
            .selected_text("+ Add channel…")
            .show_ui(ui, |ui| {
                for &(channel, ref name) in unassigned {
                    if ui.selectable_label(false, name).clicked() {
                        actions.push(GroupAction::AssignChannel {
                            channel,
                            group: Some(group.id),
                        });
                    }
                }
            });
    }

    ui.separator();
    ui.label("Snapshots:");
    for &(id, ref name) in &group.snapshots {
        ui.horizontal(|ui| {
            ui.label(name);
            if ui.small_button("Recall").clicked() {
                actions.push(GroupAction::RecallSnapshot(id));
            }
        });
    }
    let draft = state.snapshot_name_drafts.entry(group.id).or_default();
    ui.horizontal(|ui| {
        ui.add(md3::text_field(draft));
        // Outlined, not Filled: one of these renders per group, so none of
        // them is "the one recommended action" a Filled button marks
        // (X.39) -- that's "+ Create" above.
        let mut save_clicked = false;
        ui.add_enabled_ui(!draft.trim().is_empty(), |ui| {
            save_clicked = md3::outlined_button(ui, "Save snapshot").clicked();
        });
        if save_clicked {
            actions.push(GroupAction::SaveSnapshot {
                group: group.id,
                name: draft.trim().to_string(),
            });
            draft.clear();
        }
    });
}

fn show_member_row(
    ui: &mut egui::Ui,
    group: &GroupRowVm,
    channel: ChannelId,
    name: &str,
    actions: &mut Vec<GroupAction>,
) {
    let drop_id = egui::Id::unique(("group-member-drop", group.id, channel));
    let (_, dropped) =
        ui.dnd_drop_zone::<ChannelId, ()>(egui::Frame::default().inner_margin(2.0), |ui| {
            let drag_id = egui::Id::unique(("group-member-drag", group.id, channel));
            ui.dnd_drag_source(drag_id, channel, |ui| {
                ui.horizontal(|ui| {
                    ui.label("⠿"); // drag handle glyph
                    ui.label(name);
                    if ui
                        .small_button("✕")
                        .on_hover_text("Remove from group")
                        .clicked()
                    {
                        actions.push(GroupAction::AssignChannel {
                            channel,
                            group: None,
                        });
                    }
                });
            });
        });
    let _ = drop_id; // used only for readability of the id tuple above
    if let Some(dragged) = dropped {
        let new_order = reorder_after_drop(
            &group.members.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            *dragged,
            channel,
        );
        actions.push(GroupAction::Reorder {
            group: group.id,
            members: new_order,
        });
    }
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
            spare: false,
        }
    }

    #[test]
    fn build_groups_panel_vm_resolves_member_names_and_lists_unassigned_channels() {
        let groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: GroupColor::opaque(200, 0, 0),
            members: vec![2, 1],
        }];
        let channels = vec![channel(1, "Anna"), channel(2, "Ben"), channel(3, "Cole")];
        let vm = build_groups_panel_vm(&groups, &channels, &[]);
        assert_eq!(vm.groups.len(), 1);
        assert_eq!(
            vm.groups[0].members,
            vec![(2, "Ben".into()), (1, "Anna".into())]
        );
        assert_eq!(vm.unassigned, vec![(3, "Cole".into())]);
    }

    #[test]
    fn build_groups_panel_vm_lists_only_this_groups_snapshots() {
        use mictrace_core::groups::Snapshot;
        let groups = vec![
            Group {
                id: 0,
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
        let snapshots = vec![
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
        let vm = build_groups_panel_vm(&groups, &[], &snapshots);
        assert_eq!(vm.groups[0].snapshots, vec![(0, "S0".into())]);
        assert_eq!(vm.groups[1].snapshots, vec![(1, "S1".into())]);
    }

    #[test]
    fn reorder_after_drop_moves_dragged_just_before_target() {
        let members = vec![1, 2, 3, 4];
        assert_eq!(reorder_after_drop(&members, 4, 2), vec![1, 4, 2, 3]);
        assert_eq!(reorder_after_drop(&members, 1, 4), vec![2, 3, 1, 4]);
    }

    #[test]
    fn reorder_after_drop_same_id_is_a_no_op() {
        let members = vec![1, 2, 3];
        assert_eq!(reorder_after_drop(&members, 2, 2), members);
    }

    #[test]
    fn reorder_after_drop_unknown_id_is_a_no_op() {
        let members = vec![1, 2, 3];
        assert_eq!(reorder_after_drop(&members, 9, 2), members);
        assert_eq!(reorder_after_drop(&members, 1, 9), members);
    }
}
