//! Notebook sidebar panel (spec/05-desktop-ui.md §5.1's "Sidebar: Groups /
//! Alerts / Notebook (tabbed)", §5.7, spec/04-data-model.md §4.1, TODO
//! M5.11). Same split as `groups_panel`/`alerts_panel`: pure view-model +
//! action logic here, thin egui painting in [`show`]; `app.rs` owns the
//! live `Notebook`/`ClientMirror` state and applies whatever
//! [`NotebookAction`]s this frame produced through `dispatch_command`
//! (spec/04 §4.6's one chokepoint).

use mictrace_core::notebook::{
    all_tags, filter_entries, sorted_reverse_chronological, NoteTarget, NotebookEntry,
    NotebookFilter,
};
use mictrace_core::patch::ChannelId;

use patchbay_ui::md3;

/// The panel's own draft/filter state, owned by `app.rs`
/// (`MictraceApp::notebook_panel_state`) across frames — same "plain field,
/// not `Arc<Mutex<>>`, since this panel renders inline (never a deferred
/// viewport)" shape `GroupsPanelState` already establishes.
#[derive(Debug, Clone, Default)]
pub struct NotebookPanelState {
    pub draft_text: String,
    pub filter_tag: Option<String>,
    pub filter_auto: Option<bool>,
    pub search_text: String,
}

/// One action the panel produced this frame — `app.rs` applies each through
/// `dispatch_command`/the client-mode wire-send chokepoint, same
/// `GroupAction`/`MicCheckAction` shape.
#[derive(Debug, Clone, PartialEq)]
pub enum NotebookAction {
    /// spec/05 §5.7's entry composer ("target picker + text, cmd-enter
    /// saves") — always targets `Show` today (a per-channel/actor target
    /// picker is a further UI refinement this pass doesn't add; every
    /// auto-note call site still targets a real `Channel`/`Actor` fine,
    /// this only affects what a *manually* composed note is filed under).
    AddNote {
        text: String,
    },
    ClearFilters,
}

/// Builds the panel's reverse-chronological, filtered row list — pure, no
/// I/O. `entries` is whatever the caller resolved this frame (server mode's
/// live `Notebook::entries()`, client mode's `ClientMirror::snapshot.
/// notebook_entries` converted back via `mictrace_core::wire::
/// notebook_entry_from_proto`).
pub fn visible_rows<'a>(
    entries: &'a [NotebookEntry],
    state: &NotebookPanelState,
) -> Vec<&'a NotebookEntry> {
    let filter = NotebookFilter {
        tag: state.filter_tag.as_deref(),
        auto: state.filter_auto,
        channel: None,
        text: if state.search_text.is_empty() {
            None
        } else {
            Some(state.search_text.as_str())
        },
    };
    let filtered = filter_entries(entries, &filter);
    // `filter_entries` preserves input order; re-sort the (already
    // filtered, so small) result reverse-chronologically for display.
    let mut sorted: Vec<&NotebookEntry> = filtered;
    sorted.sort_by(|a, b| b.at.cmp(&a.at).then(b.id.cmp(&a.id)));
    sorted
}

fn target_label(target: NoteTarget) -> String {
    match target {
        NoteTarget::Show => "Show".to_string(),
        NoteTarget::Channel(id) => format!("Ch {id}"),
        NoteTarget::Actor(id) => format!("Actor {id}"),
    }
}

/// Paints the panel: filter/tag chips, search box, reverse-chronological
/// entry list (auto entries muted, spec/05 §5.7), and the `[Add note]`
/// composer. Returns whatever [`NotebookAction`]s the operator triggered
/// this frame.
pub fn show(
    ui: &mut egui::Ui,
    entries: &[NotebookEntry],
    state: &mut NotebookPanelState,
) -> Vec<NotebookAction> {
    let mut actions = Vec::new();

    ui.heading("Notebook");
    ui.add_space(4.0);

    ui.horizontal(|ui| {
        ui.label("Search:");
        ui.add(md3::text_field(&mut state.search_text));
    });

    // A fixed set of mutually-exclusive choices -- md3::tabs, same as
    // `settings.rs`'s zoom/photo-style pickers (X.39).
    ui.horizontal_wrapped(|ui| {
        let selected = match state.filter_auto {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        };
        if let Some(i) = md3::tabs(ui, selected, &["All", "Manual", "Auto"]) {
            state.filter_auto = match i {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            };
        }
    });

    // Tag chips (spec/05 §5.7's "filter chips by tag").
    let tags = all_tags(entries);
    if !tags.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for tag in &tags {
                let selected = state.filter_tag.as_deref() == Some(tag.as_str());
                if ui.selectable_label(selected, tag).clicked() {
                    state.filter_tag = if selected { None } else { Some(tag.clone()) };
                }
            }
        });
    }

    let filters_active =
        state.filter_tag.is_some() || state.filter_auto.is_some() || !state.search_text.is_empty();
    if filters_active && md3::text_button(ui, "Clear filters").clicked() {
        actions.push(NotebookAction::ClearFilters);
    }

    ui.separator();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let rows = visible_rows(entries, state);
            if rows.is_empty() {
                ui.weak("No notes yet.");
            }
            for entry in rows {
                ui.horizontal(|ui| {
                    // spec/05 §5.7: "Auto-entries ... render in a muted
                    // style, distinguishable from human notes."
                    let text_color = if entry.auto {
                        Some(ui.visuals().weak_text_color())
                    } else {
                        None
                    };
                    ui.vertical(|ui| {
                        let header = format!("{} — {}", entry.author, target_label(entry.target));
                        match text_color {
                            Some(color) => {
                                ui.colored_label(color, header);
                                ui.colored_label(color, &entry.text);
                            }
                            None => {
                                ui.strong(header);
                                ui.label(&entry.text);
                            }
                        }
                        if !entry.tags.is_empty() {
                            ui.small(entry.tags.join(", "));
                        }
                    });
                });
                ui.separator();
            }
        });

    // spec/05 §5.7's entry composer ("target picker + text, cmd-enter
    // saves") / spec/05 §5.3's Timeline `[Add note]` — this panel's own
    // composer always targets `Show` (this module's own doc comment).
    ui.horizontal(|ui| {
        let response = ui.add(md3::text_field(&mut state.draft_text));
        let enter_pressed = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let cmd_enter = ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Enter));
        // The panel's one recommended action -- Filled (X.39).
        let clicked = md3::filled_button(ui, "Add note").clicked();
        if (clicked || enter_pressed || cmd_enter) && !state.draft_text.trim().is_empty() {
            actions.push(NotebookAction::AddNote {
                text: state.draft_text.trim().to_string(),
            });
            state.draft_text.clear();
        }
    });

    actions
}

/// The latest note for `channel` (spec/05 §5.3's Timeline header "latest
/// note"), if any — the most recent (by `at`, ties by `id`) entry whose
/// target is that channel.
pub fn latest_note_for_channel(entries: &[NotebookEntry], channel: ChannelId) -> Option<&str> {
    sorted_reverse_chronological(entries)
        .into_iter()
        .find(|e| e.target == NoteTarget::Channel(channel))
        .map(|e| e.text.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mictrace_core::notebook::Notebook;

    fn sample() -> Notebook {
        let mut n = Notebook::default();
        n.add_manual(
            100,
            "Cole",
            "buzzing",
            NoteTarget::Channel(4),
            vec!["rf".into()],
        );
        n.add_auto(
            200,
            mictrace_core::notebook::AUTO_AUTHOR,
            "Mic check complete 1/1",
            Vec::new(),
            NoteTarget::Show,
            None,
        );
        n.add_manual(50, "Dana", "tired capsule", NoteTarget::Channel(7), vec![]);
        n
    }

    #[test]
    fn visible_rows_is_reverse_chronological_by_default() {
        let notebook = sample();
        let state = NotebookPanelState::default();
        let rows = visible_rows(notebook.entries(), &state);
        let ats: Vec<u64> = rows.iter().map(|e| e.at).collect();
        assert_eq!(ats, vec![200, 100, 50]);
    }

    #[test]
    fn visible_rows_respects_the_auto_filter() {
        let notebook = sample();
        let state = NotebookPanelState {
            filter_auto: Some(true),
            ..Default::default()
        };
        let rows = visible_rows(notebook.entries(), &state);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].auto);
    }

    #[test]
    fn visible_rows_respects_the_tag_filter() {
        let notebook = sample();
        let state = NotebookPanelState {
            filter_tag: Some("rf".to_string()),
            ..Default::default()
        };
        let rows = visible_rows(notebook.entries(), &state);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "buzzing");
    }

    #[test]
    fn visible_rows_respects_the_search_text() {
        let notebook = sample();
        let state = NotebookPanelState {
            search_text: "capsule".to_string(),
            ..Default::default()
        };
        let rows = visible_rows(notebook.entries(), &state);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "tired capsule");
    }

    #[test]
    fn latest_note_for_channel_finds_the_newest_entry_targeting_that_channel() {
        let mut notebook = sample();
        notebook.add_manual(300, "Cole", "still buzzing", NoteTarget::Channel(4), vec![]);
        assert_eq!(
            latest_note_for_channel(notebook.entries(), 4),
            Some("still buzzing")
        );
        assert_eq!(latest_note_for_channel(notebook.entries(), 99), None);
    }
}
