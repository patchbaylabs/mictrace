//! Settings→Audio (spec/05-desktop-ui.md §5.9, TODO X.6): independent input/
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

use mictrace_server::device::{DeviceInfo, DeviceKind};

/// A manual buffer-size choice starts here when the operator first
/// unchecks "Auto" — a reasonable mid-range default (5.3 ms at 48 kHz) they
/// can then drag from, rather than opening on some arbitrary extreme.
const DEFAULT_MANUAL_BUFFER_FRAMES: u32 = 256;
const BUFFER_FRAMES_RANGE: std::ops::RangeInclusive<u32> = 16..=4096;

/// Persisted across sessions only for as long as the app process lives (M1
/// has no project file yet — see `crate::app`'s FALLBACK_CHANNEL_COUNT doc
/// comment for the same caveat). `None` for either device means "use the OS
/// default," matching `capture::start`'s existing fallback behavior so
/// opening this screen is never required just to get audio running.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioSettings {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// `None` = auto (the tick-interval-matched heuristic in
    /// `capture::target_buffer_frames`); `Some(frames)` = an explicit
    /// operator override, still clamped to what the device supports at
    /// stream-open time.
    pub buffer_frames: Option<u32>,
}

/// Renders the Audio settings body into `ui`, mutating `settings` directly
/// (same `&mut`-param pattern as `patch_editor::show`) — the caller owns
/// getting that mutation back out to wherever `start_audio()` reads it from.
/// `audio_running` only gates the "changes apply on next start" banner —
/// live counters (buffer size actually negotiated, clock-slip counter,
/// measured round trip) live in Diagnostics, not here.
pub fn show(
    ui: &mut egui::Ui,
    devices: &[DeviceInfo],
    settings: &mut AudioSettings,
    audio_running: bool,
) {
    ui.heading("Settings — Audio");
    if audio_running {
        ui.colored_label(
            egui::Color32::from_rgb(255, 179, 0),
            "Audio is running — device/buffer changes here apply the next time it's started \
             (Stop, then Start again).",
        );
    }
    ui.separator();

    let inputs: Vec<&DeviceInfo> = devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Input)
        .collect();
    let outputs: Vec<&DeviceInfo> = devices
        .iter()
        .filter(|d| d.kind == DeviceKind::Output)
        .collect();

    // What sample rate the chosen (or default) input reports — the yardstick
    // every output device is checked against below.
    let input_rate = settings
        .input_device
        .as_deref()
        .and_then(|name| inputs.iter().find(|d| d.name == name))
        .or_else(|| inputs.iter().find(|d| d.is_default))
        .map(|d| d.sample_rate);

    egui::Grid::new("settings-audio-devices")
        .num_columns(2)
        .show(ui, |ui| {
            ui.label("Input device");
            egui::ComboBox::from_id_salt("settings-input-device")
                .selected_text(device_label(settings.input_device.as_deref()))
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

            ui.label("Output device");
            egui::ComboBox::from_id_salt("settings-output-device")
                .selected_text(device_label(settings.output_device.as_deref()))
                .show_ui(ui, |ui| {
                    if ui
                        .selectable_label(settings.output_device.is_none(), "System default")
                        .clicked()
                    {
                        settings.output_device = None;
                    }
                    for d in &outputs {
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
            ui.end_row();
        });

    ui.separator();
    ui.label("I/O buffer size");
    let mut auto = settings.buffer_frames.is_none();
    if ui
        .checkbox(&mut auto, "Auto (match engine tick interval)")
        .changed()
    {
        settings.buffer_frames = if auto {
            None
        } else {
            Some(DEFAULT_MANUAL_BUFFER_FRAMES)
        };
    }
    if let Some(frames) = settings.buffer_frames.as_mut() {
        ui.add(egui::Slider::new(frames, BUFFER_FRAMES_RANGE).text("frames"));
        if let Some(rate) = input_rate {
            ui.small(format!(
                "≈ {:.1} ms at {} Hz — clamped to what the chosen device actually supports \
                 when audio starts",
                *frames as f32 / rate as f32 * 1000.0,
                rate
            ));
        }
    }
}

fn device_label(name: Option<&str>) -> String {
    name.map(str::to_string)
        .unwrap_or_else(|| "System default".to_string())
}

fn device_option_label(device: &DeviceInfo) -> String {
    let default_marker = if device.is_default { " (default)" } else { "" };
    format!(
        "{}{default_marker} — {} ch @ {} Hz",
        device.name, device.channels, device.sample_rate
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn default_settings_use_system_default_devices_and_auto_buffer() {
        let settings = AudioSettings::default();
        assert_eq!(settings.input_device, None);
        assert_eq!(settings.output_device, None);
        assert_eq!(settings.buffer_frames, None);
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
        assert!(!input_rate.is_some_and(|rate| rate != matching.sample_rate));
        assert!(input_rate.is_some_and(|rate| rate != mismatched.sample_rate));
    }
}
