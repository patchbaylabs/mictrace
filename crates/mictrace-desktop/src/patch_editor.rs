//! Minimal patch editor (spec/05-desktop-ui.md §5.9, TODO M1.9): two-column
//! device-input ↔ channel mapping with a "map 1:1" bulk tool. Drag reordering
//! and "shift by N" are v2/later-M1 niceties; this is the functional subset.
//!
//! Channel naming (pulled forward from its later-milestone home, see
//! `TODO.md`'s cross-cutting entry) lives here too rather than as a separate
//! screen: renaming is something an operator does while patching, not a
//! standalone task, and the two-column grid already has a natural spot for
//! it in the "Channel" column.

use mictrace_core::patch::Patch;
use mictrace_core::project::ChannelEntry;

/// Renders the patch editor body into `ui`, mutating `patch` and `channels`
/// (names only — `id`/order are fixed) directly for responsiveness (this
/// codebase's established convention for every deferred-viewport text
/// field — `settings::show`/`connect_window`'s manual-entry field — since
/// this closure has no `&mut self` to round-trip a per-keystroke command
/// through). Returns any `(channel id, new name)` edits made *this frame*
/// so the caller (`MictraceApp`'s patch-editor viewport) can additionally
/// queue a `Command::EditChannel` for each — spec/04 §4.6's "the server's
/// own UI uses the identical command path" (TODO M4.5): the direct mutation
/// above and the queued command both ultimately target the same shared
/// channel list, so this isn't double state, just an eagerly-applied UI
/// value with a one-frame-lagged command/broadcast audit trail. The
/// device-input <-> channel *mapping* itself (Map 1:1, the `ComboBox`) has
/// no corresponding `Command` (device-input mapping is server-hardware-
/// bound; spec's §3.3 excerpt doesn't cover it) — the caller detects that
/// change separately by comparing `patch` before/after this call.
pub fn show(
    ui: &mut egui::Ui,
    patch: &mut Patch,
    channels: &mut [ChannelEntry],
    device_input_count: u16,
) -> Vec<(u16, String)> {
    let mut renames = Vec::new();
    ui.horizontal(|ui| {
        ui.heading("Patch editor");
        if ui
            .button("Map 1:1")
            .on_hover_text("Device input N -> channel N, for every channel")
            .clicked()
        {
            patch.map_one_to_one(channels.len() as u16);
        }
    });
    ui.separator();

    egui::Grid::new("patch-editor-grid")
        .num_columns(2)
        .striped(true)
        .show(ui, |ui| {
            ui.strong("Channel");
            ui.strong("Device input");
            ui.end_row();

            for channel in channels.iter_mut() {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut channel.name)
                        .desired_width(140.0)
                        .id_salt(("patch-channel-name", channel.id)),
                );
                if response.changed() {
                    renames.push((channel.id, channel.name.clone()));
                }
                let current = patch.input_for_channel(channel.id);
                // `input` stays 0-indexed everywhere it touches `Patch`
                // (matching the engine's device-ring indexing) — only the
                // label shown here is 1-indexed, to read consistently with
                // `channel.name`'s "Ch N" convention.
                egui::ComboBox::from_id_salt(("patch-input", channel.id))
                    .selected_text(match current {
                        Some(input) => format!("Input {}", input + 1),
                        None => "Unpatched".to_string(),
                    })
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(current.is_none(), "Unpatched")
                            .clicked()
                        {
                            patch.unpatch_channel(channel.id);
                        }
                        for input in 0..device_input_count {
                            let selected = current == Some(input);
                            if ui
                                .selectable_label(selected, format!("Input {}", input + 1))
                                .clicked()
                            {
                                patch.set(input, channel.id);
                            }
                        }
                    });
                ui.end_row();
            }
        });
    renames
}
