//! Minimal patch editor (spec/05-desktop-ui.md §5.9, TODO M1.9): device-input
//! ↔ channel mapping with "Start at input N" and per-row "Fill down" bulk tools
//! (X.74). Drag reordering is a v2/later-M1 nicety; this is the functional subset.
//!
//! Channel naming (pulled forward from its later-milestone home, see
//! `TODO.md`'s cross-cutting entry) lives here too rather than as a separate
//! screen: renaming is something an operator does while patching, not a
//! standalone task, and the two-column grid already has a natural spot for
//! it in the "Channel" column.

use mictrace_core::patch::{ChannelId, MonitorBus, OutputPatch, Patch};
use mictrace_core::project::{ChannelEntry, LtcConfig};
use mictrace_engine::ltc::{Fps, LtcFrame};

use crate::ltc_window::{build_ltc_readout, LtcReadoutState};
use crate::theme;
use patchbay_ui::md3;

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
// Ten arguments: each is a distinct slice of shared app state this screen
// edits or renders, with exactly two call sites (the deferred viewport and
// the wizard's embed) — the same shape, and the same verdict,
// `engine_thread::spawn`'s own too_many_arguments note reaches: a bundling
// struct would only move the same names one level down.
#[allow(clippy::too_many_arguments)]
pub fn show(
    ui: &mut egui::Ui,
    tab: &mut PatchTab,
    patch: &mut Patch,
    output_patch: &mut OutputPatch,
    channels: &mut [ChannelEntry],
    device_input_count: u16,
    device_output_count: u16,
    ltc: &mut LtcConfig,
    ltc_status: Option<LtcFrame>,
    audio_running: bool,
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

    // Reserve the LTC section's strip up front so the tab bodies' fill-all
    // scroll areas can't push it off the bottom of the viewport — it sits
    // below the input/output patch (spec/05 §5.9 rev. 2026-07-30) on both
    // tabs, the same "designate while patching" placement channel naming
    // already gets.
    //
    // Reserve *last frame's measured height*, not a constant (X.50): the
    // strip is two stacked selects, a conditional frame-rate hint, a
    // conditional "also patched" warning that wraps at narrow widths, and a
    // status readout, and it's all scaled by the operator's UI zoom
    // (Settings → Appearance) — no hardcoded number survives that matrix,
    // and the one that was here undercounted the stacked layout and let the
    // status readout fall off the bottom edge. The measurement converges in
    // one frame, since the reserve feeds the *tab* height and never the
    // strip's own.
    let reserve_id = ui.scope_id().with("ltc-strip-height");
    let ltc_reserved: f32 = ui
        .ctx()
        .data(|d| d.get_temp(reserve_id))
        .unwrap_or(LTC_RESERVE_SEED);
    let tab_height = (ui.available_height() - ltc_reserved).max(120.0);
    let renames = ui
        .scope(|ui| {
            ui.set_min_height(tab_height);
            ui.set_max_height(tab_height);
            match *tab {
                PatchTab::Input => show_input(ui, patch, channels, device_input_count),
                PatchTab::Output => {
                    show_output(ui, output_patch, device_output_count);
                    Vec::new()
                }
            }
        })
        .inner;
    // Measured from *above* the separator: it's part of what the reserve
    // has to pay for, and leaving it out overflowed the window by exactly
    // one separator's height.
    let ltc_top = ui.cursor().top();
    ui.separator();
    show_ltc(
        ui,
        ltc,
        patch,
        channels,
        device_input_count,
        ltc_status,
        audio_running,
    );
    let measured = ui.min_rect().bottom() - ltc_top;
    if (measured - ltc_reserved).abs() > 0.5 {
        ui.ctx().data_mut(|d| d.insert_temp(reserve_id, measured));
        // Next frame lays the tab body out against the real height; without
        // this the corrected reserve wouldn't be applied until some
        // unrelated interaction happened to repaint.
        ui.ctx().request_repaint();
    }
    renames
}

/// What [`show`] reserves for the LTC strip on the very first frame, before
/// it has measured one. Deliberately generous — an over-reserve costs the
/// patch grid a few rows for one frame, an under-reserve clips the strip.
const LTC_RESERVE_SEED: f32 = 200.0;

/// Human label for a manual frame-rate choice; `None` is auto-detect.
fn fps_override_label(fps: Option<Fps>) -> &'static str {
    match fps {
        None => "Auto",
        Some(Fps::Fps24) => "24",
        Some(Fps::Fps25) => "25",
        Some(Fps::Fps2997Df) => "29.97 DF",
        Some(Fps::Fps30) => "30",
    }
}

/// LTC source designation + live status (spec/02 §2.6, spec/05 §5.9 rev.
/// 2026-07-30): which raw device input carries timecode — a *device input*,
/// not a channel, so the feed doesn't spend one of the 128 monitored slots
/// (`mictrace_core::project::LtcConfig`'s own doc comment). Mutates `ltc`
/// directly, same responsiveness convention as the patch/output tabs; the
/// caller detects the change by before/after compare and pushes it to the
/// live engine.
fn show_ltc(
    ui: &mut egui::Ui,
    ltc: &mut LtcConfig,
    patch: &Patch,
    channels: &[ChannelEntry],
    device_input_count: u16,
    ltc_status: Option<LtcFrame>,
    audio_running: bool,
) {
    ui.strong("LTC timecode");
    // On its own line, not trailing the heading behind a separator: the
    // sentence is wider than the window is (X.50) and egui clipped it at
    // the right edge rather than wrapping it.
    ui.small("Which device input carries SMPTE timecode — it needs no channel patch.");
    ui.add_space(4.0);

    // Stacked, one labelled row each (X.50) rather than side by side: two
    // 280 px selects on one line ran past the right edge of a
    // default-width Patch Editor, and `settings.rs`'s device pickers
    // already establish the label-column grid as this app's shape for a
    // short stack of selects.
    egui::Grid::new("ltc-fields").num_columns(2).show(ui, |ui| {
        ui.label("Source");
        let current = ltc.source_input;
        md3::select(
            ui,
            "ltc-source-input",
            match current {
                Some(input) => format!("Input {}", input + 1),
                None => "None".to_string(),
            },
        )
        .show_ui(ui, |ui| {
            if ui.selectable_label(current.is_none(), "None").clicked() {
                ltc.source_input = None;
            }
            for input in 0..device_input_count {
                let selected = current == Some(input);
                if ui
                    .selectable_label(selected, format!("Input {}", input + 1))
                    .clicked()
                {
                    ltc.source_input = Some(input);
                }
            }
        });
        ui.end_row();

        ui.label("Frame rate");
        let current_fps = ltc.fps_override;
        md3::select(ui, "ltc-fps-override", fps_override_label(current_fps)).show_ui(ui, |ui| {
            for choice in [
                None,
                Some(Fps::Fps24),
                Some(Fps::Fps25),
                Some(Fps::Fps2997Df),
                Some(Fps::Fps30),
            ] {
                if ui
                    .selectable_label(current_fps == choice, fps_override_label(choice))
                    .clicked()
                {
                    ltc.fps_override = choice;
                }
            }
        });
        ui.end_row();

        if ltc.fps_override.is_none() {
            ui.label("");
            ui.small("auto-detects 24 / 25 / 29.97 DF / 30");
            ui.end_row();
        }
    });

    // A designated input that's also patched to a channel still decodes
    // (the engine reads that channel's drained block), but timecode on a
    // monitored channel wastes the slot on meters/FD/replay of a square
    // wave — worth a nudge, not a hard error.
    if let Some(input) = ltc.source_input {
        if let Some(channel_id) = patch.channel_for_input(input) {
            let name = channels
                .iter()
                .find(|c| c.id == channel_id)
                .map(|c| c.name.as_str())
                .unwrap_or("?");
            ui.small(
                egui::RichText::new(format!(
                    "Input {} is also patched to \"{name}\" — timecode still decodes, but \
                     consider unpatching it to free the channel.",
                    input + 1
                ))
                .color(theme::WARN),
            );
        }
    }

    // Live status, mirroring the transport strip's readout formatting so
    // the two never disagree about what a state looks like.
    let vm = build_ltc_readout(ltc_status);
    let (color, text) = match &vm.state {
        LtcReadoutState::NoSignal => {
            let hint = if !audio_running {
                "start audio to decode"
            } else if ltc.source_input.is_none() {
                "no source designated"
            } else {
                "no signal"
            };
            (theme::TEXT_FAINT, format!("{}  {hint}", vm.digits))
        }
        LtcReadoutState::Locked => {
            let df = if vm.drop_frame { " DF" } else { "" };
            (
                theme::OK,
                format!("{} {}{df}  LOCK", vm.digits, vm.fps_label),
            )
        }
        LtcReadoutState::Freewheel { age_label } => {
            (theme::WARN, format!("{} FREE {age_label}", vm.digits))
        }
    };
    ui.add(
        egui::Label::new(
            egui::RichText::new(text)
                .monospace()
                .size(13.0)
                .color(color),
        )
        .selectable(false),
    );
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
                            ui,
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

/// A patched input the device doesn't have: the engine reads silence for it.
fn input_missing(current: Option<u16>, device_input_count: u16) -> bool {
    current.is_some_and(|input| input >= device_input_count)
}

/// "Fill down" starts from the row's own input, and `fill_sequential` stops
/// at the first input past the device, so it only does anything from a
/// patched row whose input is on the device.
fn can_fill_down(current: Option<u16>, device_input_count: u16) -> bool {
    current.is_some_and(|input| input < device_input_count)
}

fn show_input(
    ui: &mut egui::Ui,
    patch: &mut Patch,
    channels: &mut [ChannelEntry],
    device_input_count: u16,
) -> Vec<(u16, String)> {
    let mut renames = Vec::new();
    let channel_ids: Vec<ChannelId> = channels.iter().map(|c| c.id).collect();
    // The 1-indexed value the operator typed, kept across frames. Starting
    // at input 1 is the plain 1:1 patch, so no separate "Map 1:1" tool.
    let start_id = ui.scope_id().with("patch-editor-start-input");
    let mut start: u16 = ui.data(|d| d.get_temp(start_id)).unwrap_or(1);
    start = start.clamp(1, device_input_count.max(1));
    ui.horizontal(|ui| {
        ui.label("Start at input");
        ui.add(
            egui::DragValue::new(&mut start)
                .range(1..=device_input_count.max(1))
                .speed(0.2),
        )
        .on_hover_text("The device input the first card should read from (1-indexed)");
        // Bulk tool, not the screen's one recommended action -- outlined
        // (X.39).
        if md3::outlined_button(ui, "Fill from card 1")
            .on_hover_text("Patch every card in order, starting at this input")
            .clicked()
        {
            patch.fill_sequential(&channel_ids, start - 1, device_input_count);
        }
    });
    ui.data_mut(|d| d.insert_temp(start_id, start));
    ui.add_space(4.0);

    // Without this the grid just overflows the viewport and the only way to
    // reach channel 60 is to resize the window (128 channels never fit).
    egui::ScrollArea::vertical()
        .id_salt("patch-editor-input-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Grid::new("patch-editor-grid")
                .num_columns(3)
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Channel");
                    ui.strong("Device input");
                    ui.label("");
                    ui.end_row();

                    for (row, channel) in channels.iter_mut().enumerate() {
                        let response = ui.add(
                            md3::text_field(&mut channel.name)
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
                        let missing = input_missing(current, device_input_count);
                        let selected_text = match current {
                            Some(input) if missing => egui::RichText::new(format!(
                                "Input {} (not on this device)",
                                input + 1
                            ))
                            .color(theme::AMBER_ADVISORY),
                            Some(input) => egui::RichText::new(format!("Input {}", input + 1)),
                            None => egui::RichText::new("Unpatched"),
                        };
                        let combo = md3::select(ui, ("patch-input", channel.id), selected_text)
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
                        if missing {
                            combo.response.on_hover_text(
                                "This device has no such input, so the card reads silence. \
                                 Pick an input from the list, or open a bigger interface.",
                            );
                        }
                        // Same widget whether or not the row is patched
                        // (`add_enabled_ui`), so its Id never changes.
                        ui.push_id(("patch-fill-down", channel.id), |ui| {
                            ui.add_enabled_ui(can_fill_down(current, device_input_count), |ui| {
                                if md3::outlined_button(ui, "Fill down")
                                    .on_hover_text(
                                        "Patch the cards below to the inputs after this one",
                                    )
                                    .on_disabled_hover_text(if missing {
                                        "This card's input isn't on this device; \
                                         pick one from the list first"
                                    } else {
                                        "Patch this card first"
                                    })
                                    .clicked()
                                {
                                    if let Some(input) = current {
                                        patch.fill_sequential(
                                            &channel_ids[row..],
                                            input,
                                            device_input_count,
                                        );
                                    }
                                }
                            });
                        });
                        ui.end_row();
                    }
                });
        });
    renames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_patched_past_the_device_are_flagged_and_cannot_fill_down() {
        assert!(input_missing(Some(94), 64));
        assert!(input_missing(Some(64), 64));
        assert!(!input_missing(Some(63), 64));
        assert!(!input_missing(None, 64));
        assert!(!can_fill_down(Some(94), 64));
        assert!(can_fill_down(Some(63), 64));
        assert!(!can_fill_down(None, 64));
        // A bigger device brings the row back.
        assert!(!input_missing(Some(94), 128));
        assert!(can_fill_down(Some(94), 128));
    }

    /// Lays the whole editor out in a `window`-sized viewport and returns
    /// the bottom edge of everything it painted.
    fn ltc_strip_bottom(window: egui::Vec2, warned: bool) -> f32 {
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx, crate::theme::Options::default());
        let mut tab = PatchTab::Input;
        let mut patch = Patch::new();
        let mut output_patch = OutputPatch::stereo_front();
        let mut channels: Vec<ChannelEntry> = (0..8)
            .map(|id| ChannelEntry {
                id,
                name: format!("Ch {}", id + 1),
                mic_link: None,
                mic_check: Default::default(),
                actor_link: None,
                spare: false,
            })
            .collect();
        let mut ltc = LtcConfig::default();
        if warned {
            // Designate an input that's also patched to a channel, which
            // is the tallest the strip ever gets: `show_ltc`'s
            // "consider unpatching it" warning wraps to a second line.
            patch.map_one_to_one(channels.len() as u16);
            ltc.source_input = Some(0);
        }
        let mut bottom = 0.0;
        // Two passes: the first lays the grids out, the second sees the
        // sizes egui memorised — the same reason `md3::select`'s arrow
        // needs a frame before it can point anywhere.
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, window)),
                ..Default::default()
            };
            let _ = crate::app::test_run_ui(&ctx, input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    show(
                        ui,
                        &mut tab,
                        &mut patch,
                        &mut output_patch,
                        &mut channels,
                        8,
                        2,
                        &mut ltc,
                        None,
                        false,
                    );
                    bottom = ui.min_rect().bottom();
                });
            });
        }
        bottom
    }

    /// The whole editor has to fit the window it opens at: `show` reserves
    /// the LTC strip's height out of the tab body, so if that reserve
    /// undercounts what `show_ltc` paints, the status readout falls off the
    /// bottom edge and the operator has to drag the window bigger before
    /// they can designate a timecode input (X.50).
    ///
    /// Checked at both `WindowSizes::default().patch_editor` and the
    /// viewport's `min_inner_size` — change either in `app.rs` and this is
    /// what tells you the strip stopped fitting — with and without the
    /// "also patched to a channel" warning, the tallest the strip gets.
    #[test]
    fn the_ltc_strip_fits_the_windows_it_opens_at() {
        for window in [egui::vec2(480.0, 560.0), egui::vec2(440.0, 500.0)] {
            for warned in [false, true] {
                let bottom = ltc_strip_bottom(window, warned);
                assert!(
                    bottom <= window.y,
                    "patch editor content runs {:.1} px past the bottom of a \
                     {}x{} window (warning shown: {warned})",
                    bottom - window.y,
                    window.x,
                    window.y
                );
            }
        }
    }
}
