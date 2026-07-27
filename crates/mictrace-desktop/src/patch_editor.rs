//! Minimal patch editor (spec/05-desktop-ui.md §5.9, TODO M1.9): two-column
//! device-input ↔ channel mapping with a "map 1:1" bulk tool. Drag reordering
//! and "shift by N" are v2/later-M1 niceties; this is the functional subset.
//!
//! Channel naming (pulled forward from its later-milestone home, see
//! `TODO.md`'s cross-cutting entry) lives here too rather than as a separate
//! screen: renaming is something an operator does while patching, not a
//! standalone task, and the two-column grid already has a natural spot for
//! it in the "Channel" column.

use mictrace_core::patch::{MonitorBus, OutputPatch, Patch};
use mictrace_core::project::ChannelEntry;

use crate::md3;

/// Which half of the patch editor is showing.
///
/// Input and output patching are different jobs at different times — input
/// patching is per-show setup, output routing is per-*venue* and changes when
/// someone moves the headphone feed. Tabs keep both reachable without either
/// scrolling past the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PatchTab {
    #[default]
    Input,
    Output,
}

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
    tab: &mut PatchTab,
    patch: &mut Patch,
    output_patch: &mut OutputPatch,
    channels: &mut [ChannelEntry],
    device_input_count: u16,
    device_output_count: u16,
) -> Vec<(u16, String)> {
    ui.horizontal(|ui| {
        ui.heading("Patch editor");
        ui.separator();
        let selected = matches!(tab, PatchTab::Output) as usize;
        if let Some(i) = md3::tabs(ui, selected, &["Input patch", "Output patch"]) {
            *tab = if i == 0 {
                PatchTab::Input
            } else {
                PatchTab::Output
            };
        }
    });
    ui.separator();

    match *tab {
        PatchTab::Input => show_input(ui, patch, channels, device_input_count),
        PatchTab::Output => {
            show_output(ui, output_patch, device_output_count);
            Vec::new()
        }
    }
}

/// Where the stereo monitor mix lands on the output device (spec/05 §5.9).
///
/// One row per physical output rather than per bus: an output carries at most
/// one signal, while a bus may legitimately fan out to several (a Dante pair
/// feeding the booth plus a local headphone jack), so enumerating outputs is
/// the shape that can express everything without a second concept.
fn show_output(ui: &mut egui::Ui, patch: &mut OutputPatch, device_output_count: u16) {
    ui.horizontal(|ui| {
        // Bulk tools, not the screen's one recommended action -- outlined
        // (X.39).
        if md3::outlined_button(ui, "Outputs 1-2")
            .on_hover_text("Left to output 1, right to output 2 — the conventional pair")
            .clicked()
        {
            *patch = OutputPatch::stereo_front();
        }
        if md3::outlined_button(ui, "Silence all")
            .on_hover_text("Route nothing; local monitoring is muted")
            .clicked()
        {
            *patch = OutputPatch::new();
        }
    });

    if device_output_count == 0 {
        ui.small("No output device selected, or it reports no channels.");
        return;
    }
    ui.small(format!(
        "Routing the monitor mix onto {device_output_count} device output(s). \
         Unrouted outputs are silent."
    ));
    ui.add_space(4.0);

    egui::ScrollArea::vertical()
        .id_salt("patch-editor-output-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("patch-editor-output-grid")
                .num_columns(2)
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Device output");
                    ui.strong("Carries");
                    ui.end_row();

                    for output in 0..device_output_count {
                        // 1-indexed label, 0-indexed everywhere it touches
                        // `OutputPatch` — same split the input grid uses.
                        ui.label(format!("Output {}", output + 1));
                        let current = patch.bus_for_output(output);
                        md3::select(
                            ("patch-output", output),
                            match current {
                                Some(MonitorBus::Left) => "Monitor L",
                                Some(MonitorBus::Right) => "Monitor R",
                                None => "Silent",
                            },
                        )
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(current.is_none(), "Silent").clicked() {
                                patch.clear_output(output);
                            }
                            for (bus, label) in [
                                (MonitorBus::Left, "Monitor L"),
                                (MonitorBus::Right, "Monitor R"),
                            ] {
                                if ui.selectable_label(current == Some(bus), label).clicked() {
                                    patch.set(output, bus);
                                }
                            }
                        });
                        ui.end_row();
                    }
                });
        });
}

fn show_input(
    ui: &mut egui::Ui,
    patch: &mut Patch,
    channels: &mut [ChannelEntry],
    device_input_count: u16,
) -> Vec<(u16, String)> {
    let mut renames = Vec::new();
    ui.horizontal(|ui| {
        // Bulk tool, not the screen's one recommended action -- outlined
        // (X.39).
        if md3::outlined_button(ui, "Map 1:1")
            .on_hover_text("Device input N -> channel N, for every channel")
            .clicked()
        {
            patch.map_one_to_one(channels.len() as u16);
        }
    });
    ui.add_space(4.0);

    // Without this the grid just overflows the viewport and the only way to
    // reach channel 60 is to resize the window (128 channels never fit).
    egui::ScrollArea::vertical()
        .id_salt("patch-editor-input-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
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
                        md3::select(
                            ("patch-input", channel.id),
                            match current {
                                Some(input) => format!("Input {}", input + 1),
                                None => "Unpatched".to_string(),
                            },
                        )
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
        });
    renames
}
