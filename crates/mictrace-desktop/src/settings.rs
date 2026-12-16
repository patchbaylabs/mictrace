//! Settings (spec/05-desktop-ui.md §5.9). The window is a left rail of
//! section names ([`SettingsSection`]/[`show_nav`]) beside one section's
//! body at a time, rather than the single scroll of every section stacked
//! that it used to be — five screens' worth of controls in one column meant
//! the operator scrolled past four unrelated sections to reach the fifth.
//! Each `show_*` function below paints one section's body only; the section
//! *name* lives in the rail, so none of them re-states it as a heading.
//!
//! ## Settings→Audio (TODO X.6): independent input/
//! output device pickers and an adjustable I/O buffer size. The measured
//! round-trip display and clock-slip counter spec/05 §5.9 also calls for
//! live in Diagnostics instead (spec/05 §5.1) — this screen only owns the
//! settings that change what a *future* session negotiates, not live
//! readouts of the current one.
//!
//! `mictrace_server::capture::start` only ever negotiates a stream at each
//! device's *default* config and requires both to already share a sample
//! rate (v1 simplification — see that module's doc comment); this screen
//! surfaces that constraint up front by greying out mismatched output
//! devices with the reason, rather than letting the operator hit
//! `CaptureError::SampleRateMismatch` after clicking Start.

use std::collections::HashMap;

use mictrace_core::alerts::{AlertKind, AlertThresholds};
use mictrace_core::groups::{Group, GroupId};
use mictrace_server::device::{DeviceInfo, DeviceKind};
use serde::{Deserialize, Serialize};

use crate::alerts_panel::{self, AlertSoundSettings, SoundLevel};
use crate::card_photo::{AppearanceSettings, PhotoStyle, PHOTO_OPACITY_RANGE};
use crate::channel_card::CardZoom;
use crate::theme;
use patchbay_ui::md3;

/// The Settings window's left rail: one entry per section, in the order
/// they're listed. Purely which body is on screen right now — session UI
/// state, not project config, so it isn't persisted anywhere (a reopened
/// Settings window starts on Appearance, same as a fresh launch).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SettingsSection {
    #[default]
    Appearance,
    Audio,
    Alerts,
    Network,
    Telemetry,
}

impl SettingsSection {
    pub const ALL: [SettingsSection; 5] = [
        SettingsSection::Appearance,
        SettingsSection::Audio,
        SettingsSection::Alerts,
        SettingsSection::Network,
        SettingsSection::Telemetry,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SettingsSection::Appearance => "Appearance",
            SettingsSection::Audio => "Audio",
            SettingsSection::Alerts => "Alerts",
            SettingsSection::Network => "Network",
            SettingsSection::Telemetry => "Telemetry",
        }
    }

    /// Whether this section exists in the current mode (spec/05 §5.9).
    /// Hidden in client mode rather than shown as inert controls:
    /// - Network (port, listen interfaces, paired clients, OSC bridge,
    ///   Apply-restarts-server) configures this machine's own server, which
    ///   client mode stops.
    /// - Telemetry's sources and bindings are the server's project config,
    ///   but this window only has the local show file's copy, and its edits
    ///   dispatch locally rather than over the wire — so a client would see
    ///   the wrong data and edit nothing. Live telemetry still reaches a
    ///   client's channel cards.
    pub fn visible(self, client_mode: bool) -> bool {
        !(client_mode && matches!(self, SettingsSection::Network | SettingsSection::Telemetry))
    }
}

/// Width of the section rail. Sized to the longest label ("Appearance") at
/// [`md3::nav_item`]'s padding with room to spare, so no entry ever
/// ellipsizes and the rail's width never depends on which section is
/// selected.
pub const NAV_WIDTH: f32 = 156.0;

/// The fixed width every section body is laid out against, whatever the
/// window's own width is. Fixed rather than fluid because these bodies are
/// mostly prose-under-control explanatory text, and reflowing all of it on
/// every drag of the window edge is more distracting than useful.
///
/// The number is set by the widest thing any section draws, not by the
/// prose: Settings→Network's paired-clients row (name, kind, fingerprint,
/// last seen, three permission checkboxes, Revoke) and
/// Settings→Telemetry's source rows are ~700 px of `egui::Grid` columns,
/// and a table that needs sideways scrolling to reach its own Revoke
/// button is a table that has been cut off. The caller pairs this with a
/// matching `min_inner_size` on the viewport, so the window can't be
/// dragged narrow enough to clip it either.
pub const CONTENT_WIDTH: f32 = 700.0;

/// Renders the section rail into `ui`, mutating `section` in place (same
/// `&mut`-param convention the section bodies use for their own settings
/// structs). Returns nothing: the click's whole effect is the selection.
///
/// A selection that isn't [`visible`](SettingsSection::visible) in the
/// current mode (Network, left selected when the app switched into client
/// mode) falls back to the default section, so the body never renders a
/// section the rail doesn't offer.
pub fn show_nav(ui: &mut egui::Ui, section: &mut SettingsSection, client_mode: bool) {
    if !section.visible(client_mode) {
        *section = SettingsSection::default();
    }
    // Centred so each entry's label sits in the middle of its full-width
    // pill rather than hard against the left edge.
    ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
        ui.add_space(4.0);
        for entry in SettingsSection::ALL {
            if !entry.visible(client_mode) {
                continue;
            }
            if md3::nav_item(ui, *section == entry, entry.label()).clicked() {
                *section = entry;
            }
            ui.add_space(6.0);
        }
        // Bottom-anchored, out of the way of the entries above it — the
        // one thing an operator digging through Settings for a bug report
        // is most likely to be asked for.
        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            ui.add_space(8.0);
            ui.small(format!("App version: {}", crate::version::VERSION));
        });
    });
}

/// A manual buffer-size choice starts here when the operator first
/// unchecks "Auto" — a reasonable mid-range default (5.3 ms at 48 kHz) they
/// can then drag from, rather than opening on some arbitrary extreme.
const DEFAULT_MANUAL_BUFFER_FRAMES: u32 = 256;
const BUFFER_FRAMES_RANGE: std::ops::RangeInclusive<u32> = 16..=4096;

/// `mictrace_engine::meters::FLOOR_DB` (-120.0) at the quiet end up to 0
/// dBFS -- the full range a channel's metered RMS can actually read.
const SILENCE_DBFS_RANGE: std::ops::RangeInclusive<f32> = -120.0..=0.0;
/// A minute is already a very patient silence hold for a live show; 0
/// (fire immediately once under the trigger level) is the permissive end.
const SILENCE_HOLD_RANGE: std::ops::RangeInclusive<u16> = 0..=60;
/// 0 dBFS (fire only on actual full-scale) down to a -20 dBFS hair
/// trigger; the default (-1.0) sits at the hot end where a peak alert
/// still means "about to clip", not "sang loudly".
const PEAK_DBFS_RANGE: std::ops::RangeInclusive<f32> = -20.0..=0.0;
/// `AlertThresholds::battery_min` is a normalized percentage (spec/04
/// §4.3's "default 20 % (or bars, per receiver scale)") — the full 0-100
/// is meaningful: 0 disables the kind in practice, 100 fires on anything
/// short of a fresh battery.
const BATTERY_MIN_RANGE: std::ops::RangeInclusive<u8> = 0..=100;
/// Around the range receiver RF actually reads: -110 dBm is below any
/// usable signal, -50 dBm is a transmitter next to the antenna. Default
/// -85 (spec/04 §4.3).
const RF_MIN_DBM_RANGE: std::ops::RangeInclusive<i16> = -110..=-50;

/// Persisted across sessions only for as long as the app process lives (M1
/// has no project file yet — see `crate::app`'s FALLBACK_CHANNEL_COUNT doc
/// comment for the same caveat). `None` for either device means "use the OS
/// default," matching `capture::start`'s existing fallback behavior so
/// opening this screen is never required just to get audio running.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioSettings {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// `None` = auto (the tick-interval-matched heuristic in
    /// `capture::target_buffer_frames`); `Some(frames)` = an explicit
    /// operator override, still clamped to what the device supports at
    /// stream-open time.
    pub buffer_frames: Option<u32>,
    /// `None` = expose every channel the input device reports (today's
    /// behavior). `Some(n)` caps how many `ChannelEntry`/patch slots
    /// `resize_channels_for_device` builds for it — the rest of the
    /// device's inputs are simply never patched, so they can't trip the
    /// `Silence` alert (`mictrace_core::alerts`) the way a fully-1:1-mapped
    /// but unused Dante channel does today. Clamped to the device's actual
    /// channel count at stream-open time, same as `buffer_frames`.
    pub active_input_channels: Option<u16>,
    /// Start capture automatically when the app launches (after the last
    /// show file is reopened). Saved in the show file; off by default.
    pub start_audio_on_launch: bool,
}

/// Channel count of the input device Settings→Audio has selected (or the
/// system default when none is), straight from the enumerated device list.
///
/// The Patch Editor's "Device input" picker needs this while audio is
/// *stopped*: it must always offer every physical input the device has,
/// independent of how many channel cards are shown (`active_input_channels`).
/// Falling back to the card count there made a 128-input interface capped at
/// 31 cards offer only inputs 1-31 until audio started.
pub fn selected_input_channels(devices: &[DeviceInfo], settings: &AudioSettings) -> Option<u16> {
    let mut inputs = devices.iter().filter(|d| d.kind == DeviceKind::Input);
    settings
        .input_device
        .as_deref()
        .and_then(|name| {
            devices
                .iter()
                .find(|d| d.kind == DeviceKind::Input && d.name == name)
        })
        .or_else(|| inputs.find(|d| d.is_default))
        .map(|d| d.channels)
}

/// Channel count of the output device Settings→Audio has selected (or the
/// system default when none is), from the enumerated device list. The
/// Patch Editor's Output tab needs this while audio is *stopped*, so routing
/// can be set up before the stream opens. `None` when no output is
/// enumerable.
pub fn selected_output_channels(devices: &[DeviceInfo], settings: &AudioSettings) -> Option<u16> {
    let mut outputs = devices.iter().filter(|d| d.kind == DeviceKind::Output);
    settings
        .output_device
        .as_deref()
        .and_then(|name| {
            devices
                .iter()
                .find(|d| d.kind == DeviceKind::Output && d.name == name)
        })
        .or_else(|| outputs.find(|d| d.is_default))
        .map(|d| d.channels)
}

/// Renders the Audio settings body into `ui`, mutating `settings` directly
/// (same `&mut`-param pattern as `patch_editor::show`) — the caller owns
/// getting that mutation back out to wherever `start_audio()` reads it from.
/// `audio_running` only gates the "changes apply on next start" banner —
/// live counters (buffer size actually negotiated, clock-slip counter,
/// measured round trip) live in Diagnostics, not here.
/// Returns `Some(channel_count)` when the operator clicked **Apply** beside
/// the active-channel control, i.e. asked for the channel grid to be resized
/// to that count *now* rather than at the next audio start.
///
/// The count is resolved here rather than by the caller because this is where
/// the selected device's ceiling is already known — `None` from this function
/// means "nothing to apply", never "apply zero".
///
/// In client mode only the output device is shown: it's the one setting a
/// client uses (`poll_client_output` plays the server's listen mix through
/// it). Input device, startup, buffer size and card count all configure
/// local capture, which a client never runs — the server's card count is
/// what the grid mirrors.
pub fn show(
    ui: &mut egui::Ui,
    devices: &[DeviceInfo],
    settings: &mut AudioSettings,
    audio_running: bool,
    client_mode: bool,
) -> Option<u16> {
    if client_mode {
        if audio_running {
            ui.colored_label(
                theme::WARN,
                "Connected — an output device change applies the next time you connect.",
            );
            ui.add_space(4.0);
        }
        md3::section_heading(ui, "Devices");
        let outputs: Vec<&DeviceInfo> = devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Output)
            .collect();
        egui::Grid::new("settings-audio-devices")
            .num_columns(2)
            .show(ui, |ui| {
                // No input device to match rates against: the stream's rate
                // is the server's.
                output_device_row(ui, &outputs, settings, None);
                ui.end_row();
            });
        ui.small("Where this machine plays the listen mix it receives from the server.");
        return None;
    }
    if audio_running {
        ui.colored_label(
            theme::WARN,
            "Audio is running — device/buffer changes here apply the next time it's started \
             (Stop, then Start again).",
        );
        ui.add_space(4.0);
    }

    md3::section_heading(ui, "Devices");
    let inputs: Vec<&DeviceInfo> = devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Input)
        .collect();
    let outputs: Vec<&DeviceInfo> = devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Output)
        .collect();

    // The chosen (or default) input device — the yardstick every output
    // device's sample rate is checked against below, and the ceiling the
    // active-channel slider is bounded by.
    let selected_input = settings
        .input_device
        .as_deref()
        .and_then(|name| inputs.iter().find(|d| d.name == name))
        .or_else(|| inputs.iter().find(|d| d.is_default));
    let input_rate = selected_input.map(|d| d.sample_rate);

    egui::Grid::new("settings-audio-devices")
        .num_columns(2)
        .show(ui, |ui| {
            ui.label("Input device");
            md3::select(
                ui,
                "settings-input-device",
                device_label(settings.input_device.as_deref()),
            )
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(settings.input_device.is_none(), "System default")
                    .clicked()
                {
                    settings.input_device = None;
                }
                for d in &inputs {
                    let selected = settings.input_device.as_deref() == Some(d.name.as_str());
                    if ui
                        .selectable_label(selected, device_option_label(d))
                        .clicked()
                    {
                        settings.input_device = Some(d.name.clone());
                    }
                }
            });
            ui.end_row();

            output_device_row(ui, &outputs, settings, input_rate);
            ui.end_row();
        });

    ui.separator();
    md3::section_heading(ui, "Startup");
    ui.add(md3::switch(
        &mut settings.start_audio_on_launch,
        "Start audio on launch",
    ))
    .on_hover_text("Start audio automatically whenever mictrace launches on this machine");

    ui.separator();
    md3::section_heading(ui, "I/O buffer size");
    let mut auto = settings.buffer_frames.is_none();
    // Immediate on/off state, not a multi-select from a list -- MD3 switch,
    // not checkbox (X.39).
    if ui
        .add(md3::switch(&mut auto, "Auto (match engine tick interval)"))
        .changed()
    {
        settings.buffer_frames = if auto {
            None
        } else {
            Some(DEFAULT_MANUAL_BUFFER_FRAMES)
        };
    }
    if let Some(frames) = settings.buffer_frames.as_mut() {
        ui.add(md3::slider(frames, BUFFER_FRAMES_RANGE).text("frames"));
        if let Some(rate) = input_rate {
            ui.small(format!(
                "≈ {:.1} ms at {} Hz — clamped to what the chosen device actually supports \
                 when audio starts",
                *frames as f32 / rate as f32 * 1000.0,
                rate
            ));
        }
    }

    ui.separator();
    md3::section_heading(ui, "Channel cards");
    let mut apply = None;
    match selected_input.map(|d| d.channels) {
        Some(max_channels) => {
            let mut all = settings.active_input_channels.is_none();
            // Same immediate-state reasoning as "Auto" above -- switch, not
            // checkbox.
            if ui
                .add(md3::switch(
                    &mut all,
                    format!("One card per input ({max_channels} available)"),
                ))
                .changed()
            {
                settings.active_input_channels = if all {
                    None
                } else {
                    Some(
                        settings
                            .active_input_channels
                            .unwrap_or(max_channels)
                            .min(max_channels),
                    )
                };
            }
            if let Some(count) = settings.active_input_channels.as_mut() {
                *count = (*count).clamp(1, max_channels);
                ui.add(md3::slider(count, 1..=max_channels).text("cards"));
            }
            // Without this the grid only picks the new count up the next time
            // audio starts, so checking your work meant a Stop/Start cycle —
            // clunky, and needlessly disruptive if audio is already running.
            // The one recommended action on this screen -- Filled (X.39).
            ui.horizontal(|ui| {
                if md3::filled_button(ui, "Apply")
                    .on_hover_text("Resize the card grid to this count now")
                    .clicked()
                {
                    apply = Some(
                        settings
                            .active_input_channels
                            .map_or(max_channels, |n| n.clamp(1, max_channels)),
                    );
                }
                ui.small(match settings.active_input_channels {
                    Some(n) => format!("grid will show {n} card(s)"),
                    None => format!("grid will show {max_channels} card(s)"),
                });
            });
            ui.small(
                "How many channel cards are shown. This does not limit the device: the Patch \
                 Editor can assign any of its inputs to any card, so a 128-input interface \
                 can feed 31 cards.",
            );
        }
        None => {
            ui.small("Select an input device to set a card count.");
        }
    }
    apply
}

/// The "Output device" label + picker, one grid row (caller ends the row).
/// With `input_rate`, devices at a different sample rate are greyed out —
/// server mode's capture and monitor streams must agree; a client has no
/// input device, so it passes `None`.
fn output_device_row(
    ui: &mut egui::Ui,
    outputs: &[&DeviceInfo],
    settings: &mut AudioSettings,
    input_rate: Option<u32>,
) {
    ui.label("Output device");
    md3::select(
        ui,
        "settings-output-device",
        device_label(settings.output_device.as_deref()),
    )
    .show_ui(ui, |ui| {
        if ui
            .selectable_label(settings.output_device.is_none(), "System default")
            .clicked()
        {
            settings.output_device = None;
        }
        for d in outputs {
            let mismatched = input_rate.is_some_and(|rate| rate != d.sample_rate);
            let selected = settings.output_device.as_deref() == Some(d.name.as_str());
            ui.add_enabled_ui(!mismatched, |ui| {
                if ui
                    .selectable_label(selected, device_option_label(d))
                    .clicked()
                {
                    settings.output_device = Some(d.name.clone());
                }
            });
            if mismatched {
                ui.small(format!(
                    "↳ greyed out: this device defaults to {} Hz, input is {} Hz",
                    d.sample_rate,
                    input_rate.unwrap_or_default()
                ));
            }
        }
    });
}

/// Renders the Settings→Alerts body into `ui`, grouped by [`AlertKind`]
/// (Peak / FD / Silence / Battery / RF) rather than by control type --
/// each kind's sound preference (spec/05 §5.8's "Alert sound configurable
/// per kind (off / soft / loud)") sits next to its own threshold sliders,
/// so tuning one kind's behavior stays in one place instead of split
/// across a "Sound" section and a separate thresholds section. Every
/// kind also gets an "Alerts enabled" switch that turns it off entirely.
/// This used to live as a "Sound" collapsible section inside the Alerts
/// sidebar panel itself (`alerts_panel::show`, landed with M3.12) but moved
/// here so every settings screen lives in one window (spec/05 §5.9 groups
/// "Alerts" alongside Audio/Patch editor/Network/Telemetry) — the sidebar
/// panel is left showing only live alert rows/ack/dismiss.
///
/// `groups`/`group_overrides` feed spec/05 §5.9's "global thresholds with
/// per-group override matrix" at the bottom — see [`show_group_overrides`].
#[allow(clippy::too_many_arguments)]
pub fn show_alerts(
    ui: &mut egui::Ui,
    sound_settings: &mut AlertSoundSettings,
    thresholds: &mut AlertThresholds,
    groups: &[Group],
    group_overrides: &mut HashMap<GroupId, AlertThresholds>,
    preview: &mut Option<AlertKind>,
    audio_running: bool,
    client_mode: bool,
) {
    // A client never evaluates alerts: the only alert thread runs in server
    // mode's audio session, and clients receive its results over the wire.
    // The protocol has no threshold command either, so this machine's copy
    // would change nothing — only the per-location rows (enabled, sound,
    // auto-clear; spec/04 §4.3) are shown there.
    let thresholds_visible = !client_mode;
    if client_mode {
        ui.small(
            "Alert thresholds are set on the server. These switches, sounds and \
             auto-clear times apply to this machine only.",
        );
        ui.add_space(4.0);
    }
    md3::section_heading(ui, "Peak");
    sound_row(ui, sound_settings, preview, audio_running, AlertKind::Peak);
    if thresholds_visible {
        ui.add(md3::slider(&mut thresholds.peak_dbfs, PEAK_DBFS_RANGE).text("threshold (dBFS)"));
        ui.label(
            "A channel fires Peak the moment a block's true peak reaches this level. The \
             default (-1.0 dBFS) means \"about to clip\"; pull it down for an earlier warning \
             at the cost of firing on hot-but-fine performances.",
        );
    }

    ui.separator();
    md3::section_heading(ui, "FD");
    sound_row(ui, sound_settings, preview, audio_running, AlertKind::Fd);
    if thresholds_visible {
        ui.add(md3::slider(&mut thresholds.fd_score, 0..=100).text("threshold (score)"));
        ui.label(
            "The shipped default (60) is a placeholder pending real calibration against a \
             fault corpus (spec/08 §8.8) -- with the placeholder fusion weights, no single \
             isolated fault can cross it alone, so FD alerts effectively never fire at 60. \
             Lower this to see live FD activity before calibration lands; expect more false \
             positives the lower it goes (cargo xtask mine's own mining-tuned default is 1.5, \
             deliberately over-firing so nothing gets missed for a human to curate).",
        );
    }

    ui.separator();
    md3::section_heading(ui, "Silence");
    sound_row(
        ui,
        sound_settings,
        preview,
        audio_running,
        AlertKind::Silence,
    );
    if thresholds_visible {
        ui.add(
            md3::slider(&mut thresholds.silence_dbfs, SILENCE_DBFS_RANGE)
                .text("trigger level (dBFS)"),
        );
        ui.add(
            md3::slider(&mut thresholds.silence_hold_s, SILENCE_HOLD_RANGE)
                .text("hold before firing (s)"),
        );
        ui.label(
            "A channel fires Silence once its RMS stays at or below the trigger level for the \
             full hold duration; it clears once RMS climbs back above the trigger level with \
             some headroom, sustained.",
        );
    }

    ui.separator();
    md3::section_heading(ui, "Battery");
    sound_row(
        ui,
        sound_settings,
        preview,
        audio_running,
        AlertKind::Battery,
    );
    if thresholds_visible {
        ui.add(md3::slider(&mut thresholds.battery_min, BATTERY_MIN_RANGE).text("minimum (%)"));
        ui.label(
            "Fires when a channel's bound receiver reports battery at or below this. Only \
             channels with a receiver binding (Settings\u{2192}Telemetry) evaluate it. \
             Battery and RF alerts are silent by default \u{2014} they move at telemetry \
             pace, not audio-emergency pace \u{2014} but can be given a sound above.",
        );
    }

    ui.separator();
    md3::section_heading(ui, "RF");
    sound_row(ui, sound_settings, preview, audio_running, AlertKind::LowRf);
    if thresholds_visible {
        ui.add(md3::slider(&mut thresholds.rf_min_dbm, RF_MIN_DBM_RANGE).text("minimum (dBm)"));
        ui.label(
            "Fires when the bound receiver's RF level sits at or below this \u{2014} the \
             walked-out-of-range/dead-antenna warning. Raise it to get told earlier; the \
             default (-85 dBm) is conservative.",
        );
    }

    ui.separator();
    md3::section_heading(ui, "Interference");
    sound_row(
        ui,
        sound_settings,
        preview,
        audio_running,
        AlertKind::Interference,
    );
    ui.label(
        "Fires when the bound receiver itself reports RF interference on the channel \
         (Shure ULX-D/QLX-D and Axient Digital), and clears once it reports clear. The \
         receiver decides, so there is no threshold here. Receivers that don't report \
         interference never raise it.",
    );

    if thresholds_visible {
        ui.separator();
        md3::section_heading(ui, "Group overrides");
        show_group_overrides(ui, groups, group_overrides, *thresholds);
    }
}

/// spec/05 §5.9's "global thresholds with per-group override matrix": one
/// row per group, an Override checkbox, and — while enabled — that group's
/// own full set of threshold sliders. Enabling seeds from the *current*
/// globals (the operator tweaks from where they are, not from factory
/// defaults); disabling discards the override entirely so the group falls
/// back to global live.
///
/// Resolution order is core's (`AlertConfig::thresholds_for`, spec/04
/// §4.1): channel override (alert-row threshold suggestions) beats group,
/// group beats global. This edits the desktop's shared map — relayed into
/// the running engine every alert-thread pass (`alert_host`), exactly like
/// the global thresholds above.
fn show_group_overrides(
    ui: &mut egui::Ui,
    groups: &[Group],
    overrides: &mut HashMap<GroupId, AlertThresholds>,
    global: AlertThresholds,
) {
    ui.label(
        "A group with an override uses its own thresholds in place of the globals above \
         for every member channel. A per-channel override (applied from an alert row's \
         suggestion) still beats both.",
    );
    if groups.is_empty() {
        ui.label("No groups yet \u{2014} create one in the Groups panel and it appears here.");
        return;
    }
    for group in groups {
        let mut enabled = overrides.contains_key(&group.id);
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
            ui.painter().rect_filled(
                rect,
                2.0,
                egui::Color32::from_rgba_unmultiplied(
                    group.color.r,
                    group.color.g,
                    group.color.b,
                    group.color.a,
                ),
            );
            if ui
                .add(md3::checkbox(&mut enabled, group.name.as_str()))
                .changed()
            {
                set_group_override(overrides, group.id, enabled, global);
            }
        });
        if let Some(thresholds) = overrides.get_mut(&group.id) {
            ui.indent(("group-override", group.id), |ui| {
                ui.add(md3::slider(&mut thresholds.peak_dbfs, PEAK_DBFS_RANGE).text("peak (dBFS)"));
                ui.add(md3::slider(&mut thresholds.fd_score, 0..=100).text("FD threshold (score)"));
                ui.add(
                    md3::slider(&mut thresholds.silence_dbfs, SILENCE_DBFS_RANGE)
                        .text("silence trigger (dBFS)"),
                );
                ui.add(
                    md3::slider(&mut thresholds.silence_hold_s, SILENCE_HOLD_RANGE)
                        .text("silence hold (s)"),
                );
                ui.add(
                    md3::slider(&mut thresholds.battery_min, BATTERY_MIN_RANGE)
                        .text("battery minimum (%)"),
                );
                ui.add(
                    md3::slider(&mut thresholds.rf_min_dbm, RF_MIN_DBM_RANGE)
                        .text("RF minimum (dBm)"),
                );
            });
        }
    }
}

/// The Override checkbox's state change, split out pure for its tests:
/// enabling seeds the group's thresholds from `global` (only if absent —
/// a redundant enable never resets a tuned override), disabling removes
/// the entry so the group falls back to global.
fn set_group_override(
    overrides: &mut HashMap<GroupId, AlertThresholds>,
    group: GroupId,
    enabled: bool,
    global: AlertThresholds,
) {
    if enabled {
        overrides.entry(group).or_insert(global);
    } else {
        overrides.remove(&group);
    }
}

/// One kind's Sound row (label + cycling Off/Soft/Loud button) -- shared by
/// every group in [`show_alerts`] so the click-to-cycle behavior stays in
/// one place rather than copy-pasted per kind. Outlined: this reads as a
/// value chip (its label *is* the current setting) rather than a
/// one-shot command, so it wants a visible boundary a borderless
/// [`md3::text_button`] wouldn't give it (X.39).
fn sound_row(
    ui: &mut egui::Ui,
    sound_settings: &mut AlertSoundSettings,
    preview: &mut Option<AlertKind>,
    audio_running: bool,
    kind: AlertKind,
) {
    let mut enabled = sound_settings.enabled_for(kind);
    if ui
        .add(md3::switch(&mut enabled, "Alerts enabled"))
        .on_hover_text("Off disables this alert kind entirely: no alerts, tints, badges or sound")
        .changed()
    {
        sound_settings.set_enabled_for(kind, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal(|ui| {
            ui.label("Sound");
            let level = sound_settings.level_for(kind);
            if md3::outlined_button(ui, level.label()).clicked() {
                sound_settings.set_level_for(kind, level.cycle());
            }
            let level = sound_settings.level_for(kind);
            let can_play = audio_running && level != SoundLevel::Off;
            if ui
                .add_enabled(can_play, |ui: &mut egui::Ui| {
                    md3::outlined_button(ui, "\u{25B6} Play")
                })
                .on_hover_text(if audio_running {
                    "Play this alert's sound at the selected level"
                } else {
                    "Start audio to preview alert sounds"
                })
                .clicked()
            {
                *preview = Some(kind);
            }
            ui.weak(alerts_panel::chime_description(kind, level));
        });
        ui.horizontal(|ui| {
            ui.label("Auto-clear after");
            let mut secs = sound_settings.auto_clear_for(kind);
            if ui
                .add(
                    egui::DragValue::new(&mut secs)
                        .range(0..=3600)
                        // The unit lives in the formatter, not `.suffix()`:
                        // egui appends a suffix to every formatted value,
                        // which would render 0 as "never s".
                        .custom_formatter(|n, _| auto_clear_label(n))
                        .custom_parser(parse_auto_clear),
                )
                .on_hover_text(
                    "Seconds an alert of this kind stays listed on this machine before it \
                     reads as cleared, even if the condition persists. 0 = never (clears \
                     only when the condition resolves). Each client sets its own.",
                )
                .changed()
            {
                sound_settings.set_auto_clear_for(kind, secs);
            }
        });
    });
}

/// The auto-clear `DragValue`'s display text: `0` is "never", anything else
/// is whole seconds with its unit.
fn auto_clear_label(secs: f64) -> String {
    if secs == 0.0 {
        "never".to_owned()
    } else {
        format!("{secs:.0} s")
    }
}

/// Inverse of [`auto_clear_label`] for typed edits: accepts "never", a bare
/// number, or a number with a trailing "s".
fn parse_auto_clear(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("never") {
        return Some(0.0);
    }
    text.trim_end_matches(['s', 'S']).trim().parse().ok()
}

/// Renders the Settings→Appearance body into `ui` (spec/05 §5.9: "card
/// photo style (thumbnail / full-bleed) + global photo opacity, grid zoom
/// default"). Same `&mut`-param, caller-owns-persistence pattern as
/// `show`/`show_alerts` above.
pub fn show_appearance(ui: &mut egui::Ui, settings: &mut AppearanceSettings) {
    // spec/05 §5.9's "grid zoom default". The toolbar's -/+ stepper writes
    // the same field, so this is the place to *set the show's* density and
    // that is the place to nudge it mid-session; both persist identically.
    // A row of mutually-exclusive choices is exactly `md3::tabs` (X.39).
    md3::section_heading(ui, "Grid zoom");
    let zoom_labels: Vec<&str> = CardZoom::ALL.iter().map(|z| z.label()).collect();
    let zoom_selected = CardZoom::ALL
        .iter()
        .position(|&z| z == settings.card_zoom)
        .unwrap_or(0);
    if let Some(i) = md3::tabs(ui, zoom_selected, &zoom_labels) {
        settings.card_zoom = CardZoom::ALL[i];
    }
    ui.small(
        "How large each channel card is drawn. Micro shows the actor name and level meter only \
         -- enough to fit a 128-channel show on one screen -- and each step up adds the dB \
         readout, the audio history, then the FD/RF/battery rows. Also on the toolbar as -/+.",
    );

    ui.separator();
    md3::section_heading(ui, "Card photo style");
    const PHOTO_STYLES: [PhotoStyle; 2] = [PhotoStyle::Thumbnail, PhotoStyle::FullBleed];
    let style_labels: Vec<&str> = PHOTO_STYLES.iter().map(|s| s.label()).collect();
    let style_selected = PHOTO_STYLES
        .iter()
        .position(|&s| s == settings.photo_style)
        .unwrap_or(0);
    if let Some(i) = md3::tabs(ui, style_selected, &style_labels) {
        settings.photo_style = PHOTO_STYLES[i];
    }
    ui.small(
        "Thumbnail (default): the actor headshot sits behind the card at a modest opacity. \
         Full-bleed: the headshot fills the whole card at full prominence, with a darkening \
         gradient behind the meter/waveform/telemetry rows so they stay legible over any \
         photo.",
    );

    ui.separator();
    md3::section_heading(ui, "Photo opacity");
    ui.add(md3::slider(&mut settings.photo_opacity, PHOTO_OPACITY_RANGE).text("opacity"));
    ui.small(
        "One slider for the whole grid (never per-card) so every card stays equally scannable \
         at a glance. Channels without an actor -- or without a headshot uploaded yet -- show \
         initials instead.",
    );
}

/// `pub(crate)`, not private: the first-run setup wizard's Client Output
/// step (spec/05 §5.13, TODO X.48) paints its own output-device-only picker
/// (deliberately not the full `show` above, which also renders input
/// device/buffer/active-channel controls that don't apply to a client) and
/// reuses this instead of re-deriving the same "System default" fallback
/// text.
pub(crate) fn device_label(name: Option<&str>) -> String {
    name.map(str::to_string)
        .unwrap_or_else(|| "System default".to_string())
}

/// `pub(crate)` for the same reason as [`device_label`].
pub(crate) fn device_option_label(device: &DeviceInfo) -> String {
    let default_marker = if device.is_default { " (default)" } else { "" };
    format!(
        "{}{default_marker} — {} ch @ {} Hz",
        device.name, device.channels, device.sample_rate
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_only_sections_hidden_in_client_mode() {
        for section in SettingsSection::ALL {
            assert!(section.visible(false), "{section:?} hidden in server mode");
            assert_eq!(
                section.visible(true),
                !matches!(
                    section,
                    SettingsSection::Network | SettingsSection::Telemetry
                ),
                "{section:?} client-mode visibility"
            );
        }
        // The fallback target must itself be visible in client mode.
        assert!(SettingsSection::default().visible(true));
    }

    #[test]
    fn auto_clear_never_has_no_unit() {
        assert_eq!(auto_clear_label(0.0), "never");
        assert_eq!(auto_clear_label(30.0), "30 s");
    }

    #[test]
    fn auto_clear_parser_round_trips_its_labels() {
        for secs in [0.0, 1.0, 30.0, 3600.0] {
            assert_eq!(parse_auto_clear(&auto_clear_label(secs)), Some(secs));
        }
        assert_eq!(parse_auto_clear("45"), Some(45.0));
        assert_eq!(parse_auto_clear(" 12s "), Some(12.0));
        assert_eq!(parse_auto_clear("Never"), Some(0.0));
        assert_eq!(parse_auto_clear("soon"), None);
    }

    fn input(name: &str, sample_rate: u32, is_default: bool) -> DeviceInfo {
        DeviceInfo {
            name: name.to_string(),
            kind: DeviceKind::Input,
            channels: 2,
            sample_rate,
            is_default,
        }
    }

    fn output(name: &str, sample_rate: u32, is_default: bool) -> DeviceInfo {
        DeviceInfo {
            name: name.to_string(),
            kind: DeviceKind::Output,
            channels: 2,
            sample_rate,
            is_default,
        }
    }

    #[test]
    fn selected_output_channels_prefers_the_named_device_then_the_default() {
        let mut named = output("Dante", 48_000, false);
        named.channels = 64;
        let devices = vec![
            input("Mic in", 48_000, true),
            output("Built-in", 48_000, true),
            named,
        ];
        let mut settings = AudioSettings::default();
        assert_eq!(selected_output_channels(&devices, &settings), Some(2));
        settings.output_device = Some("Dante".into());
        assert_eq!(selected_output_channels(&devices, &settings), Some(64));
        settings.output_device = Some("Unplugged".into());
        assert_eq!(selected_output_channels(&devices, &settings), Some(2));
        assert_eq!(
            selected_output_channels(&[input("Mic in", 48_000, true)], &settings),
            None
        );
    }

    #[test]
    fn default_settings_use_system_default_devices_and_auto_buffer() {
        let settings = AudioSettings::default();
        assert_eq!(settings.input_device, None);
        assert_eq!(settings.output_device, None);
        assert_eq!(settings.buffer_frames, None);
        assert_eq!(settings.active_input_channels, None);
    }

    #[test]
    fn device_option_label_marks_the_default_device() {
        let d = input("Scarlett 18i20", 48_000, true);
        assert!(device_option_label(&d).contains("(default)"));
        let d = input("USB Mic", 44_100, false);
        assert!(!device_option_label(&d).contains("(default)"));
    }

    // The mismatch-detection logic mirrored from `show`'s output-device
    // loop: exercised directly here since `show` itself needs an egui::Ui to
    // call (covered instead by manual/UI testing, per AGENTS.md's UI-change
    // guidance).
    #[test]
    fn sample_rate_mismatch_detection_matches_capture_starts_own_check() {
        let devices = [
            input("Interface In", 48_000, true),
            output("Headphones", 48_000, true),
            output("Dante Out", 44_100, false),
        ];
        let inputs: Vec<&DeviceInfo> = devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Input)
            .collect();
        let input_rate = inputs.iter().find(|d| d.is_default).map(|d| d.sample_rate);
        assert_eq!(input_rate, Some(48_000));

        let outputs: Vec<&DeviceInfo> = devices
            .iter()
            .filter(|d| d.kind == DeviceKind::Output)
            .collect();
        let matching = outputs.iter().find(|d| d.name == "Headphones").unwrap();
        let mismatched = outputs.iter().find(|d| d.name == "Dante Out").unwrap();
        assert!(input_rate.is_none_or(|rate| rate == matching.sample_rate));
        assert!(input_rate.is_some_and(|rate| rate != mismatched.sample_rate));
    }

    #[test]
    fn enabling_a_group_override_seeds_from_the_current_globals() {
        let mut overrides = HashMap::new();
        let global = AlertThresholds {
            peak_dbfs: -6.0,
            ..AlertThresholds::default()
        };
        set_group_override(&mut overrides, 3, true, global);
        assert_eq!(
            overrides.get(&3),
            Some(&global),
            "the override starts from what the operator is looking at, not factory defaults"
        );
    }

    #[test]
    fn re_enabling_never_resets_a_tuned_override_and_disabling_removes_it() {
        let mut overrides = HashMap::new();
        set_group_override(&mut overrides, 7, true, AlertThresholds::default());
        overrides.get_mut(&7).unwrap().rf_min_dbm = -70;

        // A redundant enable (checkbox already on) must not clobber the tune.
        set_group_override(&mut overrides, 7, true, AlertThresholds::default());
        assert_eq!(overrides.get(&7).unwrap().rf_min_dbm, -70);

        set_group_override(&mut overrides, 7, false, AlertThresholds::default());
        assert!(
            !overrides.contains_key(&7),
            "disabling falls the group back to global"
        );
    }
}
