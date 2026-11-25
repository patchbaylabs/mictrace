//! Mic Check mode (spec/05 §5.6, spec/04 §4.2, TODO M5.10) — the modal
//! overlay over the grid (spec/05 §5.1's "Mic Check Overlay").
//!
//! > Entering mic check dims non-essential chrome and turns every card into
//! > a big tri-state button (Unchecked / Checked / Attention). Header:
//! > progress `14/18`, [Reset all], [Reset group ▾], [Done]. Keyboard:
//! > arrows move focus, space = check, `a` = attention. All state syncs
//! > live to every client — two people can split the stage and check in
//! > parallel. (spec/05 §5.6)
//!
//! Same split as `alerts_panel`/`groups_panel`: pure view-model + action
//! logic here, thin egui painting in [`show`]; `app.rs` owns the live state
//! and routes whatever [`MicCheckAction`]s this frame produced through its
//! mode-aware mic-check chokepoint (server mode -> `dispatch_command`,
//! client mode -> `ClientSession::send_command` — the multi-client story).
//! Built from `mictrace_core` types in both modes: client mode converts its
//! mirror's wire snapshot first (`mictrace_core::wire::
//! channel_entry_from_proto` carries `mic_check` as of this task), so there
//! is exactly one builder, not a server/network pair to keep in sync.

use mictrace_core::groups::{Group, GroupId};
use mictrace_core::mic_check::{self, CheckState, Progress};
use mictrace_core::patch::ChannelId;
use mictrace_core::project::ChannelEntry;

use std::collections::HashMap;

use crate::card_photo::CardLabel;
use crate::theme;
use crate::viewmodel::lead_label;

/// One channel's big tri-state button, everything resolved for painting.
#[derive(Debug, Clone, PartialEq)]
pub struct MicCheckCardVm {
    pub channel: ChannelId,
    /// Actor name/role (per the grid's card-label setting), or the channel
    /// number when none is assigned — see [`lead_label`].
    pub lead: String,
    pub name: String,
    pub state: CheckState,
    /// Keyboard focus ring (spec/05 §5.6's "arrows move focus") — the same
    /// `focused_index` the grid's focus cycling already drives.
    pub focused: bool,
}

/// The whole overlay's snapshot: cards + header state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MicCheckVm {
    pub cards: Vec<MicCheckCardVm>,
    /// spec/04 §4.2's "a progress bar shows checked/total" (the `14/18`
    /// header readout).
    pub progress: Progress,
    /// [Reset group ▾]'s menu entries — every group, resolved to its name.
    pub groups: Vec<(GroupId, String)>,
}

/// Builds the overlay's view model — pure, no I/O. `focused_index` indexes
/// into `channels` (the grid's own focus convention).
///
/// `actors` maps a channel to its assigned actor's `(name, role)`; `label`
/// picks which leads the card, exactly as on the channel grid. Channels
/// absent from `actors` keep the bare channel-index lead.
pub fn build_mic_check_vm(
    channels: &[ChannelEntry],
    groups: &[Group],
    actors: &HashMap<ChannelId, (String, String)>,
    label: CardLabel,
    focused_index: usize,
) -> MicCheckVm {
    let cards = channels
        .iter()
        .enumerate()
        .map(|(i, ch)| MicCheckCardVm {
            channel: ch.id,
            lead: lead_label(
                actors.get(&ch.id).map(|a| a.0.as_str()),
                actors.get(&ch.id).map(|a| a.1.as_str()),
                u32::from(ch.id),
                label,
            ),
            name: ch.name.clone(),
            state: ch.mic_check.clone(),
            focused: i == focused_index,
        })
        .collect();
    let progress = mic_check::progress(channels.iter().map(|c| &c.mic_check));
    let group_rows = groups.iter().map(|g| (g.id, g.name.clone())).collect();
    MicCheckVm {
        cards,
        progress,
        groups: group_rows,
    }
}

/// User actions the overlay produces this frame — `show()` collects clicks
/// into this rather than mutating anything itself (`alerts_panel::
/// AlertAction`'s split); `app.rs` routes them through its mode-aware
/// mic-check chokepoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicCheckAction {
    /// A card's primary tap: toggle toward/away from `Checked`
    /// (`mictrace_core::mic_check::toggle_checked`'s semantics).
    Tap(ChannelId),
    /// A card's "!" tap: flag `Attention` outright (spec/04 §4.2's "checked
    /// but has an issue").
    Attention(ChannelId),
    /// spec/05 §5.6's [Reset all] — spec/04 §4.2's "Start mic check".
    ResetAll,
    /// spec/05 §5.6's [Reset group ▾].
    ResetGroup(GroupId),
    /// spec/05 §5.6's [Done] — leaves the mode.
    Done,
}

/// The per-state button visuals: label + fill color, high-contrast per
/// spec/05's booth design language. Checked = the same green as the meter
/// bars, Attention = the FD-amber every other "needs a look" accent here
/// uses, Unchecked = neutral grey.
pub fn state_visual(state: &CheckState) -> (&'static str, egui::Color32) {
    match state {
        CheckState::Unchecked => ("UNCHECKED", theme::MIC_CHECK_UNCHECKED),
        CheckState::Checked { .. } => ("CHECKED", theme::MIC_CHECK_CHECKED),
        CheckState::Attention => ("ATTENTION", theme::MIC_CHECK_ATTENTION),
    }
}

/// Big-button footprint — comfortably above spec/05's ">= 32 px" hit-target
/// floor ("techs wear gloves, use touchscreens"), sized so a 24-channel
/// rig's whole checklist still fits a laptop screen without scrolling.
const CARD_SIZE: egui::Vec2 = egui::Vec2::new(210.0, 96.0);

/// Longest actor/channel line a card shows before an ellipsis — keeps long
/// actor names from stretching the card past [`CARD_SIZE`], so the grid
/// stays uniform.
const TITLE_MAX_CHARS: usize = 26;

fn ellipsize(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let kept: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// Renders the Mic Check overlay body into `ui`. Returns whatever actions
/// were clicked this frame; never mutates `vm` or core state directly
/// (spec/05 §5.10's ViewModel split, same convention `alerts_panel::show`
/// follows).
pub fn show(ui: &mut egui::Ui, vm: &MicCheckVm) -> Vec<MicCheckAction> {
    let mut actions = Vec::new();

    // Header: progress `14/18`, [Reset all], [Reset group ▾], [Done]
    // (spec/05 §5.6, verbatim order).
    ui.horizontal(|ui| {
        ui.heading("Mic check");
        ui.label(
            egui::RichText::new(format!("{}/{}", vm.progress.done, vm.progress.total)).strong(),
        );
        let bar = egui::ProgressBar::new(if vm.progress.total == 0 {
            0.0
        } else {
            vm.progress.done as f32 / vm.progress.total as f32
        })
        .desired_width(160.0);
        ui.add(bar);
        if ui.button("Reset all").clicked() {
            actions.push(MicCheckAction::ResetAll);
        }
        egui::ComboBox::from_id_salt("mic-check-reset-group")
            .selected_text("Reset group…")
            .show_ui(ui, |ui| {
                if vm.groups.is_empty() {
                    ui.weak("No groups");
                }
                for &(id, ref name) in &vm.groups {
                    if ui.selectable_label(false, name).clicked() {
                        actions.push(MicCheckAction::ResetGroup(id));
                    }
                }
            });
        if ui.button("Done").clicked() {
            actions.push(MicCheckAction::Done);
        }
    });
    ui.separator();

    egui::ScrollArea::vertical()
        .id_salt("mic-check-grid")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                for card in &vm.cards {
                    show_card(ui, card, &mut actions);
                }
            });
        });

    actions
}

/// One big tri-state button (spec/05 §5.6's "turns every card into a big
/// tri-state button") plus a small "!" attention corner button — the mouse
/// path to `Attention` (the keyboard path is `a`; a big-button click is
/// always the primary check toggle, so a glove can't fat-finger a mic into
/// `Attention` by missing the corner).
fn show_card(ui: &mut egui::Ui, card: &MicCheckCardVm, actions: &mut Vec<MicCheckAction>) {
    let (state_label, fill) = state_visual(&card.state);
    let by_line = match &card.state {
        CheckState::Checked { by, .. } if !by.is_empty() => format!("by {by}"),
        _ => String::new(),
    };
    let text = format!(
        "{}\n{}\n{}\n{}",
        ellipsize(&card.lead, TITLE_MAX_CHARS),
        ellipsize(&card.name, TITLE_MAX_CHARS),
        state_label,
        by_line
    );
    let button =
        egui::Button::new(egui::RichText::new(text).color(theme::MIC_CHECK_ON_TILE)).fill(fill);
    let response = ui.add_sized(CARD_SIZE, button);
    if response.clicked() {
        actions.push(MicCheckAction::Tap(card.channel));
    }
    // Focus ring (spec/05 §5.6's keyboard focus). Plain white, not the
    // grid's [`theme::ACCENT`] solo ring — it has to read against any of
    // the three tile fills above, including one close to ACCENT itself
    // ([`theme::MIC_CHECK_ATTENTION`]).
    if card.focused {
        ui.painter().rect_stroke(
            response.rect.shrink(1.0),
            4.0,
            egui::Stroke::new(2.0, theme::MIC_CHECK_ON_TILE),
            egui::StrokeKind::Inside,
        );
    }
    // The "!" attention button, drawn over the card's top-right corner.
    let attn_rect = egui::Rect::from_min_size(
        egui::pos2(response.rect.right() - 26.0, response.rect.top() + 4.0),
        egui::vec2(22.0, 22.0),
    );
    let attn_id = ui.scope_id().with(("mic-check-attn", card.channel));
    let attn_response = ui.interact(attn_rect, attn_id, egui::Sense::click());
    ui.painter().rect_filled(
        attn_rect,
        3.0,
        if matches!(card.state, CheckState::Attention) {
            theme::MIC_CHECK_PIP_ATTENTION
        } else {
            theme::MIC_CHECK_ATTN_IDLE
        },
    );
    ui.painter().text(
        attn_rect.center(),
        egui::Align2::CENTER_CENTER,
        "!",
        theme::text(14.0),
        theme::MIC_CHECK_ON_TILE,
    );
    if attn_response
        .on_hover_text("Mark attention (a) — checked but has an issue")
        .clicked()
    {
        actions.push(MicCheckAction::Attention(card.channel));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(id: ChannelId, name: &str, state: CheckState) -> ChannelEntry {
        ChannelEntry {
            id,
            name: name.to_string(),
            mic_link: None,
            mic_check: state,
            actor_link: None,
            spare: false,
        }
    }

    #[test]
    fn build_mic_check_vm_resolves_states_progress_and_focus() {
        let channels = vec![
            channel(0, "Anna", CheckState::Unchecked),
            channel(
                1,
                "Ben",
                CheckState::Checked {
                    by: "Cole".into(),
                    at: 1,
                },
            ),
            channel(2, "Cleo", CheckState::Attention),
        ];
        let groups = vec![Group {
            id: 0,
            name: "Act 1".into(),
            color: mictrace_core::groups::GroupColor::default(),
            members: vec![1, 2],
        }];
        let vm = build_mic_check_vm(&channels, &groups, &HashMap::new(), CardLabel::ActorName, 1);
        assert_eq!(vm.cards.len(), 3);
        assert!(!vm.cards[0].focused);
        assert!(vm.cards[1].focused);
        assert_eq!(vm.progress, Progress { done: 2, total: 3 });
        assert_eq!(vm.groups, vec![(0, "Act 1".into())]);
    }

    #[test]
    fn build_mic_check_vm_leads_with_the_assigned_actor() {
        let channels = vec![
            channel(0, "Lav 1", CheckState::Unchecked),
            channel(1, "Lav 2", CheckState::Unchecked),
        ];
        let actors = HashMap::from([(0, ("Anna".to_string(), "Elsa".to_string()))]);
        let vm = build_mic_check_vm(&channels, &[], &actors, CardLabel::ActorName, 0);
        assert_eq!(vm.cards[0].lead, "Anna");
        assert_eq!(vm.cards[1].lead, "2");
        let vm = build_mic_check_vm(&channels, &[], &actors, CardLabel::ActorRole, 0);
        assert_eq!(vm.cards[0].lead, "Elsa");
    }

    #[test]
    fn build_mic_check_vm_of_no_channels_is_empty_and_zero_progress() {
        let vm = build_mic_check_vm(&[], &[], &HashMap::new(), CardLabel::ActorName, 0);
        assert!(vm.cards.is_empty());
        assert_eq!(vm.progress, Progress { done: 0, total: 0 });
    }

    #[test]
    fn state_visual_distinguishes_all_three_states() {
        let (unchecked_label, unchecked_fill) = state_visual(&CheckState::Unchecked);
        let (checked_label, checked_fill) = state_visual(&CheckState::Checked {
            by: "x".into(),
            at: 0,
        });
        let (attention_label, attention_fill) = state_visual(&CheckState::Attention);
        assert_eq!(unchecked_label, "UNCHECKED");
        assert_eq!(checked_label, "CHECKED");
        assert_eq!(attention_label, "ATTENTION");
        assert_ne!(unchecked_fill, checked_fill);
        assert_ne!(checked_fill, attention_fill);
        assert_ne!(unchecked_fill, attention_fill);
    }
}
